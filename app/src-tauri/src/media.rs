//! 映像チャネル.
//!
//! - 自分のチャネル: 取り込み → プレビュー(`local:<id>`)→ H.264 → 全員に送る. 録音・配信用にも渡す
//! - 相手のチャネル: H.264 → 復号 → 表示(`peer:<uid>:<id>`). 欠けたらキーフレームを求める
//! - 送る解像度は、相手が表示している大きさ(`PeerMsg::VideoRequest`)に合わせる(D4)
//! - 送るビットレートは、相手ごとの回線の状況(帯域推定・ロス・往復時間)に合わせる. 符号化はふつうチャネルに 1 つで
//!   全員に同じもの(表示の最大の大きさ・配分の最小)を送る. 回線の細い相手・小さく表示している相手がいるときだけ、
//!   その相手向けに小さい符号化(層)を足す(サイマルキャスト. 層の切り替えはキーフレームから).
//!   足りなければフレームレート・解像度も下げる

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::Result;
use parking_lot::Mutex;
use serde::Serialize;
use tauri::{AppHandle, Emitter, Manager};
use tsumami_engine::video::rate::{
    Layer, LayerNeed, LayerPlanner, LinkRate, NetReport, Planner, RateChange, allocate, full_bitrate,
};
use tsumami_engine::video::{
    CaptureSource, Capturer, FrameFn, H264Decoder, H264Encoder, fit_even, is_keyframe, scale_rgba,
};
use tsumami_protocol::{ChannelInfo, MediaKind, PeerMsg, SourceKind};
use tsumami_transport::{NetStats, Slot};

use crate::SharedApp;
use crate::session::Session;

/// 送る映像の上限
const MAX_W: u32 = 1280;
const MAX_H: u32 = 720;
/// 相手から大きさの指定がないときの大きさ
const DEFAULT_W: u32 = 960;
const DEFAULT_H: u32 = 540;

/// 音声チャネルの分として最初に確保する量(実際に送った量がわかるまで). Opus のビットレート + 10ms ごとのパケットのヘッダー(約 48kbps)
fn audio_reserve(locals: &[ChannelInfo]) -> f64 {
    locals
        .iter()
        .filter(|c| c.kind == MediaKind::Audio)
        .map(|c| if matches!(c.source, SourceKind::Microphone { .. }) { 110_000.0 } else { 180_000.0 })
        .sum()
}

/// 録音・配信用に渡す映像のフレーム
#[derive(Clone)]
pub struct VideoTap {
    pub channel: u32,
    pub width: u32,
    pub height: u32,
    pub rgba: Arc<Vec<u8>>,
    pub at: Instant,
}

#[derive(Default)]
struct EncodeCtl {
    /// すべての層でキーフレームを作る
    keyframe: bool,
    /// キーフレームを求めた相手(その相手が受けている層で作る)
    keyframe_peers: HashSet<String>,
    /// つながり直した相手(受けている層を忘れ、キーフレームから送り直す)
    fresh_peers: HashSet<String>,
    /// 相手ごとの表示の大きさ
    requests: HashMap<String, (u32, u32)>,
    /// 元の映像(プレビュー)の大きさ
    source: Option<(u32, u32)>,
    /// 相手ごとの、回線の目標からこのチャネルに配ったビットレート
    rates: HashMap<String, f64>,
    /// 層の組分け(前の結果を覚えている)
    planner: LayerPlanner,
    /// 帯域の調整で決めた層(上から. 空ならまだ決めていない: 1 層で全員に表示の最大・最高画質)
    layers: Vec<Layer>,
    /// 今送っている形(層ごとに 幅, 高さ, fps, ビットレート, 受け手の数. 統計のログ用)
    sending: Vec<(u32, u32, u32, u32, usize)>,
    /// チャネルを消した. 取り込みのスレッドが止まる前に届いたフレームを置かない(消した映像が配信・プレビューに残らないように)
    removed: bool,
}

impl EncodeCtl {
    /// 相手の表示の大きさを、元の映像に収めたもの
    fn fit(&self, (w, h): (u32, u32)) -> (u32, u32) {
        let (sw, sh) = self.source.unwrap_or((DEFAULT_W, DEFAULT_H));
        fit_even(sw, sh, w.clamp(160, MAX_W), h.clamp(90, MAX_H))
    }

    /// 送る大きさの最大: 元の映像を、相手の表示の大きさの最大(指定がなければ既定)に収めたもの
    fn send_size(&self) -> (u32, u32) {
        let t = self
            .requests
            .values()
            .fold(None, |m: Option<(u32, u32)>, &(rw, rh)| Some(m.map_or((rw, rh), |(a, b)| (a.max(rw), b.max(rh)))));
        self.fit(t.unwrap_or((DEFAULT_W, DEFAULT_H)))
    }

    /// 相手ごとの層を決め直す
    fn plan_layers(&mut self, peers: &[String]) {
        let needs: Vec<LayerNeed> = peers
            .iter()
            .map(|p| LayerNeed {
                peer: p.clone(),
                size: self.requests.get(p).map(|&s| self.fit(s)),
                rate: self.rates.get(p).copied(),
            })
            .collect();
        let max = self.send_size();
        self.layers = self.planner.plan(&needs, max);
    }

    /// 送る層(まだ決めていなければ、表示の最大・最高画質の 1 層)
    fn layers_or_default(&self) -> Vec<Layer> {
        if self.layers.is_empty() {
            let (w, h) = self.send_size();
            vec![Layer { size: (w, h), bitrate: full_bitrate(w, h), peers: vec![] }]
        } else {
            self.layers.clone()
        }
    }
}

/// 層 1 つの符号化
#[derive(Default)]
struct LayerEnc {
    enc: Option<H264Encoder>,
    planner: Planner,
    /// 最後に使った (大きさ, ビットレート). 層の組分けから消えた後も、受け手が移り終わるまではこれで送る
    last: Option<((u32, u32), f64)>,
    /// 最後にログに出した形
    logged: Option<(u32, u32, u32, u32, usize)>,
}

/// 相手 1 人への回線の目標
struct Link {
    rate: LinkRate,
    /// 音声の分として先に確保する量(実際に送った量から. 増えたらすぐ合わせ、減ったらゆっくり)
    audio: f64,
    /// 最後にログに出した目標
    logged: f64,
    /// 最新の送信の状況(統計のログ用)
    last: NetStats,
}

/// 相手 1 人への送信の状況(UI 用)
#[derive(Debug, Clone, Serialize)]
pub struct NetView {
    /// 帯域推定
    pub estimate_kbps: Option<f64>,
    /// 回線の目標(音声・映像の合計)
    pub target_kbps: f64,
    /// 実際に送っている量(全部)
    pub send_kbps: f64,
    /// そのうちファイル(収録ファイルの送信)
    pub file_kbps: f64,
    /// パケットロス(%)
    pub loss_pct: Option<f64>,
}

struct LocalVideo {
    /// 取り込み(外からフレームを渡すチャネルは None)
    _capturer: Option<Capturer>,
    ctl: Arc<Mutex<EncodeCtl>>,
}

struct RemoteVideo {
    decoder: H264Decoder,
    last_keyframe_request: Option<Instant>,
    /// 復号したフレームの数と最後の大きさ(統計のログ・回線品質の表示用)
    frames: u64,
    size: (u32, u32),
    /// 欠けた(前が届いていない・復号できない)フレームと、キーフレームを求めた回数(回線品質の表示用)
    broken: u64,
    key_requests: u64,
}

#[derive(Default)]
pub struct Media {
    locals: Mutex<HashMap<u32, LocalVideo>>,
    remotes: Mutex<HashMap<String, RemoteVideo>>,
    taps: Mutex<Vec<crossbeam_channel::Sender<VideoTap>>>,
    links: Mutex<HashMap<String, Link>>,
}

impl Media {
    /// 自分の映像のフレームを受け取る(録画用)
    pub fn subscribe(&self) -> crossbeam_channel::Receiver<VideoTap> {
        let (tx, rx) = crossbeam_channel::bounded(64);
        self.taps.lock().push(tx);
        rx
    }

    fn tap(&self, t: VideoTap) {
        self.taps
            .lock()
            .retain(|tx| !matches!(tx.try_send(t.clone()), Err(crossbeam_channel::TrySendError::Disconnected(_))));
    }
}

/// 映像チャネルを追加する
pub fn add_local(state: &SharedApp, session: &Session, source: CaptureSource, label: &str) -> Result<ChannelInfo> {
    let kind = match &source {
        CaptureSource::Camera { index } => SourceKind::Camera { device: index.to_string() },
        CaptureSource::Screen { monitor, .. } => SourceKind::Screen { target: format!("monitor:{monitor}") },
        CaptureSource::Window { id } => SourceKind::Screen { target: format!("window:{id}") },
        CaptureSource::TestPattern => SourceKind::TestPattern,
    };
    let screen = source.is_screen();
    let fps = if screen { 15 } else { 30 };
    let (info, ctl, on_frame) = new_local(state, session, kind, label, screen, fps)?;
    let id = info.id;
    // 共有していたウィンドウが閉じたなどで取り込みが止まったら、チャネルごと消す
    let on_end: tsumami_engine::video::EndFn = {
        let (state, session, label) = (state.clone(), session.clone(), label.to_string());
        Box::new(move || {
            crate::commands::remove_channel(&state, &session, id);
            let _ =
                session.app().emit("toast", format!("「{label}」の映像が取り込めなくなったので、チャネルを消しました"));
        })
    };
    let capturer = match Capturer::start(source, fps, (MAX_W, MAX_H), on_frame, Some(on_end)) {
        Ok(c) => c,
        Err(e) => {
            session.remove_local(id);
            return Err(e);
        }
    };
    state.media.locals.lock().insert(id, LocalVideo { _capturer: Some(capturer), ctl });
    Ok(info)
}

/// 外からフレームを渡す映像チャネル(サーバーの配信の受信など)を追加する. 戻り値の関数に RGBA のフレームを渡す
pub fn add_feed(state: &SharedApp, session: &Session, kind: SourceKind, label: &str) -> Result<(ChannelInfo, FrameFn)> {
    let (info, ctl, on_frame) = new_local(state, session, kind, label, false, 30)?;
    state.media.locals.lock().insert(info.id, LocalVideo { _capturer: None, ctl });
    Ok((info, on_frame))
}

/// 自分の映像チャネルを登録し、フレームを受け取る関数(プレビュー・録画・配信用に渡し、相手ごとの層で符号化して送る)を作る
fn new_local(
    state: &SharedApp,
    session: &Session,
    kind: SourceKind,
    label: &str,
    screen: bool,
    fps: u32,
) -> Result<(ChannelInfo, Arc<Mutex<EncodeCtl>>, FrameFn)> {
    let info = session.add_local(MediaKind::Video, label, kind)?;
    let id = info.id;
    let ctl = Arc::new(Mutex::new(EncodeCtl { keyframe: true, ..Default::default() }));
    let on_frame = {
        let state = state.clone();
        let session = session.clone();
        let ctl = ctl.clone();
        let start = Instant::now();
        // 層ごとの符号化と、相手ごとに今受けている層
        let mut encs: Vec<LayerEnc> = vec![];
        let mut on: HashMap<String, usize> = HashMap::new();
        let mut frame_no = 0u64;
        move |w: u32, h: u32, rgba: Vec<u8>, at: Instant| {
            if w < 2 || h < 2 {
                return;
            }
            // プレビュー・録画・配信用(最大 1280x720)
            let (pw, ph) = fit_even(w, h, MAX_W, MAX_H);
            let preview = Arc::new(scale_rgba(&rgba, w, h, pw, ph));
            {
                // 消したかを確かめてから置く(remove_local と同じロックの中で)
                let c = ctl.lock();
                if c.removed {
                    return;
                }
                state.frames.put_shared(&format!("local:{id}"), pw, ph, preview.clone());
            }
            state.media.tap(VideoTap { channel: id, width: pw, height: ph, rgba: preview.clone(), at });

            let peers: Vec<String> = session.connected_peers().into_iter().map(|p| p.user_id).collect();
            let (layers, key_all, key_peers) = {
                let mut c = ctl.lock();
                c.source = Some((pw, ph));
                for p in std::mem::take(&mut c.fresh_peers) {
                    on.remove(&p);
                }
                (c.layers_or_default(), std::mem::take(&mut c.keyframe), std::mem::take(&mut c.keyframe_peers))
            };
            on.retain(|p, _| peers.contains(p));
            // 相手ごとの、送るべき層(組分けにまだない相手はいちばん上)
            let target = |p: &String| layers.iter().position(|l| l.peers.contains(p)).unwrap_or(0);
            let used = on.values().map(|k| k + 1).max().unwrap_or(0).max(layers.len());
            encs.resize_with(used.max(encs.len()), LayerEnc::default);
            frame_no += 1;
            // 取り込んだ時刻を RTP の時刻にする(どの層も同じ時刻なので、受け手から見ると 1 本の映像)
            let rtp = at.saturating_duration_since(start).as_micros() as u64 * 90 / 1000;
            let mut sending = vec![];
            for (k, le) in encs.iter_mut().enumerate() {
                // この層に移る相手(キーフレームを待っている)と、今この層を受けている相手
                let joining: Vec<&String> = peers.iter().filter(|p| target(p) == k && on.get(*p) != Some(&k)).collect();
                let receiving = on.values().filter(|&&v| v == k).count();
                if joining.is_empty() && receiving == 0 {
                    // 使わない層の符号化は止める
                    if le.enc.is_some() {
                        tracing::info!("映像の送信(チャネル {id}、層 {k}): 受け手がいないので止めます");
                    }
                    *le = LayerEnc::default();
                    continue;
                }
                let Some(((fw, fh), assigned)) = layers.get(k).map(|l| (l.size, l.bitrate)).or(le.last) else {
                    continue;
                };
                le.last = Some(((fw, fh), assigned));
                // 回線に合わせる: ビットレートが最高画質に足りなければ、フレームレート・解像度を下げる
                let full = full_bitrate(fw, fh);
                let bps = assigned.min(full) as u32;
                let plan = le.planner.plan(bps as f64 / full);
                let (ew, eh) = fit_even(
                    fw,
                    fh,
                    ((fw as f64 * plan.scale) as u32).max(2),
                    ((fh as f64 * plan.scale) as u32).max(2),
                );
                let efps = if plan.half_fps { fps / 2 } else { fps };
                let shape = (ew, eh, efps, bps / 50_000, receiving + joining.len());
                if plan.half_fps && frame_no.is_multiple_of(2) {
                    sending.push((ew, eh, efps, bps, shape.4));
                    continue;
                }
                if le.logged != Some(shape) {
                    le.logged = Some(shape);
                    tracing::info!(
                        "映像の送信(チャネル {id}、層 {k}、{} 人): {} kbps、{ew}x{eh}、{efps}fps",
                        shape.4,
                        bps / 1000
                    );
                }
                if le.enc.as_ref().is_none_or(|e| e.width != ew || e.height != eh) {
                    match H264Encoder::new(ew, eh, bps, efps as f32, screen) {
                        Ok(e) => le.enc = Some(e),
                        Err(e) => {
                            tracing::warn!("映像の符号化を始められません: {e:#}");
                            continue;
                        }
                    }
                }
                let e = le.enc.as_mut().unwrap();
                e.set_rate(bps, efps as f32);
                sending.push((ew, eh, efps, bps, shape.4));
                // 移ってくる相手・キーフレームを求めた相手がいれば、キーフレームを作る
                if key_all || !joining.is_empty() || key_peers.iter().any(|p| on.get(p) == Some(&k)) {
                    e.force_keyframe();
                }
                // 大きさが同じなら複製せずにそのまま渡す(フレームごとの処理なので)
                let scaled;
                let src: &[u8] = if (ew, eh) == (pw, ph) {
                    &preview
                } else {
                    scaled = scale_rgba(&preview, pw, ph, ew, eh);
                    &scaled
                };
                match e.encode(src) {
                    Ok(data) if !data.is_empty() => {
                        // キーフレームなら、この層に移る相手を切り替える(相手の復号器は、ここから新しい大きさで出す)
                        if is_keyframe(&data) {
                            for p in joining {
                                if let Some(old) = on.insert(p.clone(), k) {
                                    tracing::info!(
                                        "映像の送信(チャネル {id}): {p:.8} を層 {old} から層 {k} に切り替えました"
                                    );
                                }
                            }
                        }
                        let to: Vec<String> = on.iter().filter(|(_, v)| **v == k).map(|(p, _)| p.clone()).collect();
                        session.write_media_to(id, rtp, Arc::from(data), &to);
                    }
                    Ok(_) => {}
                    Err(err) => tracing::warn!("映像を符号化できません: {err:#}"),
                }
            }
            // 後ろの使わない層を片付ける
            while encs.last().is_some_and(|l| l.enc.is_none() && l.last.is_none()) {
                encs.pop();
            }
            ctl.lock().sending = sending;
        }
    };
    Ok((info, ctl, Box::new(on_frame)))
}

/// 自分のチャネルを消したとき
pub fn remove_local(state: &SharedApp, id: u32) {
    if let Some(v) = state.media.locals.lock().remove(&id) {
        v.ctl.lock().removed = true;
    }
    state.frames.remove(&format!("local:{id}"));
}

/// 相手の映像チャネルがなくなった: 復号の状態と最後のフレームを消す
pub fn remove_remote(state: &SharedApp, uid: &str, id: u32) {
    let key = format!("peer:{uid}:{id}");
    state.media.remotes.lock().remove(&key);
    state.frames.remove(&key);
}

pub fn on_peer_connected(state: &SharedApp, uid: &str) {
    // 新しい相手はキーフレームがないと映像を出せない. 受ける層のキーフレームから送る
    for v in state.media.locals.lock().values() {
        v.ctl.lock().fresh_peers.insert(uid.to_string());
    }
}

pub fn on_peer_left(state: &SharedApp, uid: &str) {
    let prefix = format!("peer:{uid}:");
    state.media.remotes.lock().retain(|k, _| !k.starts_with(&prefix));
    for v in state.media.locals.lock().values() {
        let mut c = v.ctl.lock();
        c.requests.remove(uid);
        c.rates.remove(uid);
    }
    state.media.links.lock().remove(uid);
    state.clocks.forget(uid);
}

/// 相手 1 人への送信の状況(1 秒ごと)から回線の目標を決め、映像チャネルのビットレートを配り直す
pub fn on_network(state: &SharedApp, session: &Session, uid: &str, n: NetStats) -> NetView {
    let report = NetReport { estimate_bps: n.estimate_bps.map(|b| b as f64), loss: n.loss, rtt: n.rtt };
    let demand: f64 = video_wants(&local_videos(state)).iter().map(|w| w.1).sum();
    let target = {
        let mut links = state.media.links.lock();
        let link = links.entry(uid.to_string()).or_insert_with(|| {
            let start = report.estimate_bps.unwrap_or(1_000_000.0);
            Link {
                rate: LinkRate::new(start),
                audio: audio_reserve(&session.local_infos()),
                logged: 0.0,
                last: NetStats::default(),
            }
        });
        link.last = n;
        // 音声は RTP の量の 1.2 倍(パケットのヘッダーなど)
        link.audio = (n.audio_bps as f64 * 1.2).max(link.audio * 0.8);
        let change = link.rate.update(Instant::now(), &report, link.audio + demand);
        let t = link.rate.target();
        let fmt = |v: Option<f64>, unit: &str| v.map_or("-".to_string(), |v| format!("{v:.0}{unit}"));
        let file = if n.file_bps > 0 {
            format!("(ファイル {} kbps、上限 {} kbps)", n.file_bps / 1000, n.file_rate_bps / 1000)
        } else {
            String::new()
        };
        let detail = format!(
            "推定 {}、ロス {}、往復 {}、送信 {} kbps{file}",
            fmt(report.estimate_bps.map(|e| e / 1000.0), " kbps"),
            fmt(n.loss.map(|l| l as f64 * 100.0), "%"),
            fmt(n.rtt.map(|r| r.as_secs_f64() * 1000.0), "ms"),
            n.send_bps / 1000
        );
        if change == RateChange::Doubt {
            tracing::debug!(
                "帯域 {uid:.8}: 推定が目標を下回ったが、ロス・往復時間の増えがないので様子を見ます({detail})"
            );
        }
        if matches!(change, RateChange::Loss | RateChange::Rtt | RateChange::Estimate) && t < link.logged * 0.95 {
            tracing::info!("帯域 {uid:.8}: 目標を {:.0} kbps に下げました({change:?}. {detail})", t / 1000.0);
            link.logged = t;
        } else if (t - link.logged).abs() > link.logged * 0.1 {
            tracing::info!("帯域 {uid:.8}: 目標 {:.0} kbps({detail})", t / 1000.0);
            link.logged = t;
        } else {
            tracing::debug!("帯域 {uid:.8}: 目標 {:.0} kbps({detail})", t / 1000.0);
        }
        t
    };
    rebalance(state, session);
    NetView {
        estimate_kbps: report.estimate_bps.map(|e| e / 1000.0),
        target_kbps: target / 1000.0,
        send_kbps: n.send_bps as f64 / 1000.0,
        file_kbps: n.file_bps as f64 / 1000.0,
        loss_pct: n.loss.map(|l| l as f64 * 100.0),
    }
}

/// 映像チャネルごとの、送る大きさ(全員の表示の最大)での最高画質のビットレート. 全員に同じものを送るので、相手によらない
fn video_wants(videos: &[(u32, Arc<Mutex<EncodeCtl>>)]) -> Vec<(u32, f64)> {
    videos
        .iter()
        .map(|(id, ctl)| {
            let (w, h) = ctl.lock().send_size();
            (*id, full_bitrate(w, h))
        })
        .collect()
}

fn local_videos(state: &SharedApp) -> Vec<(u32, Arc<Mutex<EncodeCtl>>)> {
    state.media.locals.lock().iter().map(|(id, v)| (*id, v.ctl.clone())).collect()
}

/// 相手ごとの回線の目標を映像チャネルに配り、チャネルごとに層(受け手の組と、組ごとの大きさ・ビットレート)を決める.
/// 帯域推定には、送りたい量(音声 + 映像の最高画質)の 1.25 倍まで探らせる(str0m はその 2 倍までプローブする)
fn rebalance(state: &SharedApp, session: &Session) {
    let videos = local_videos(state);
    let wants = video_wants(&videos);
    let video: f64 = wants.iter().map(|w| w.1).sum();
    let links: Vec<(String, f64, f64)> =
        state.media.links.lock().iter().map(|(u, l)| (u.clone(), l.rate.target(), l.audio)).collect();
    for (uid, _, audio) in &links {
        session.set_desired_bitrate(uid, ((audio + video) * 1.25) as u64);
    }
    // 相手ごとの、チャネルへの配分
    let allocs: Vec<(String, Vec<(u32, f64)>)> =
        links.iter().map(|(u, target, audio)| (u.clone(), allocate(*target, *audio, &wants))).collect();
    let peers: Vec<String> = session.connected_peers().into_iter().map(|p| p.user_id).collect();
    for (id, ctl) in videos {
        let mut c = ctl.lock();
        c.rates = allocs
            .iter()
            .filter_map(|(u, a)| a.iter().find(|(ch, _)| *ch == id).map(|(_, bps)| (u.clone(), *bps)))
            .collect();
        let before: Vec<Vec<String>> = c.layers.iter().map(|l| l.peers.clone()).collect();
        c.plan_layers(&peers);
        let after: Vec<Vec<String>> = c.layers.iter().map(|l| l.peers.clone()).collect();
        if before != after && (before.len() > 1 || after.len() > 1) {
            let desc: Vec<String> = c
                .layers
                .iter()
                .map(|l| {
                    let who: Vec<&str> = l.peers.iter().map(|p| crate::text::prefix(p, 8)).collect();
                    format!("{}x{} {} kbps [{}]", l.size.0, l.size.1, l.bitrate as u32 / 1000, who.join(" "))
                })
                .collect();
            tracing::info!("サイマルキャスト(チャネル {id}): {} 層 {}", c.layers.len(), desc.join(" / "));
        }
    }
}

pub fn on_remote_video(
    state: &SharedApp,
    session: &Session,
    uid: &str,
    ch: &ChannelInfo,
    _rtp_time: u64,
    data: Arc<[u8]>,
    contiguous: bool,
) {
    let key = format!("peer:{uid}:{}", ch.id);
    let mut remotes = state.media.remotes.lock();
    let rv = match remotes.get_mut(&key) {
        Some(r) => r,
        None => match H264Decoder::new() {
            Ok(decoder) => remotes.entry(key.clone()).or_insert(RemoteVideo {
                decoder,
                last_keyframe_request: None,
                frames: 0,
                size: (0, 0),
                broken: 0,
                key_requests: 0,
            }),
            Err(e) => {
                tracing::warn!("{e:#}");
                return;
            }
        },
    };
    let mut need_key = !contiguous;
    match rv.decoder.decode(&data) {
        Ok(Some((w, h, rgba))) => {
            rv.frames += 1;
            rv.size = (w, h);
            state.frames.put(&key, w, h, rgba)
        }
        Ok(None) => {}
        Err(e) => {
            tracing::debug!("映像を復号できません({key}): {e}");
            need_key = true;
        }
    }
    rv.broken += need_key as u64;
    if need_key && rv.last_keyframe_request.is_none_or(|t| t.elapsed() > Duration::from_millis(500)) {
        rv.last_keyframe_request = Some(Instant::now());
        rv.key_requests += 1;
        if let Some(slot) = Slot::parse(&ch.mid) {
            session.request_keyframe(uid, slot);
        }
    }
}

/// 相手の映像の受信の累計: (チャネル, 復号したフレーム, 欠けたフレーム, キーフレームを求めた回数)
pub fn remote_video_counts(state: &SharedApp, uid: &str) -> Vec<(u32, u64, u64, u64)> {
    let prefix = format!("peer:{uid}:");
    let mut v: Vec<(u32, u64, u64, u64)> = state
        .media
        .remotes
        .lock()
        .iter()
        .filter_map(|(k, r)| Some((k.strip_prefix(&prefix)?.parse().ok()?, r.frames, r.broken, r.key_requests)))
        .collect();
    v.sort();
    v
}

/// 相手がキーフレームを求めた: その相手が受けている層でだけ作る
pub fn on_keyframe_request(state: &SharedApp, session: &Session, uid: &str, slot: Slot) {
    for (id, v) in state.media.locals.lock().iter() {
        if session.local_slot(*id) == Some(slot) {
            v.ctl.lock().keyframe_peers.insert(uid.to_string());
        }
    }
}

pub fn on_video_request(state: &SharedApp, uid: &str, channel: u32, width: u32, height: u32) {
    if let Some(v) = state.media.locals.lock().get(&channel) {
        let mut c = v.ctl.lock();
        if width == 0 || height == 0 {
            c.requests.remove(uid);
        } else {
            c.requests.insert(uid.to_string(), (width, height));
        }
    }
}

/// 定期的に: 相手の映像を表示している大きさを、それぞれの相手に知らせる
pub fn tick(app: &AppHandle, session: &Session) {
    let Some(video) = app.try_state::<crate::video::SharedVideo>() else { return };
    let (tiles, scale) = {
        let v = video.lock();
        (v.tiles.clone(), v.scale)
    };
    let mut sizes: HashMap<(String, u32), (u32, u32)> = HashMap::new();
    for t in tiles.iter().filter(|t| !t.hidden()) {
        let Some(rest) = t.source.strip_prefix("peer:") else { continue };
        let Some((uid, id)) = rest.rsplit_once(':') else { continue };
        let Ok(id) = id.parse::<u32>() else { continue };
        let (w, h) = ((t.w as f64 * scale) as u32, (t.h as f64 * scale) as u32);
        let e = sizes.entry((uid.to_string(), id)).or_insert((0, 0));
        *e = (e.0.max(w), e.1.max(h));
    }
    for peer in session.connected_peers() {
        let uid = peer.user_id;
        for ch in session.peer_channels(&uid).into_iter().filter(|c| c.kind == MediaKind::Video) {
            let (w, h) = sizes.get(&(uid.clone(), ch.id)).copied().unwrap_or((0, 0));
            session.peer_send(&uid, PeerMsg::VideoRequest { channel: ch.id, width: w, height: h });
        }
    }
}

/// 動作確認用の操作(auto.rs から)
pub fn auto(state: &SharedApp, session: &Session, cmd: &str, arg: &str) -> Result<()> {
    match cmd {
        "test-video" => {
            add_local(state, session, CaptureSource::TestPattern, "テスト映像")?;
        }
        "camera" => {
            add_local(state, session, CaptureSource::Camera { index: arg.parse().unwrap_or(0) }, "カメラ")?;
        }
        "screen" => {
            let m = tsumami_engine::video::list_screens().first().map(|s| s.id).unwrap_or(0);
            add_local(state, session, CaptureSource::Screen { monitor: m, region: None }, "画面")?;
        }
        // 画面の範囲: screen-region=x:y:幅:高さ(自動操作の区切りの「,」と重ならないように「:」で区切る)
        "screen-region" => {
            let m = tsumami_engine::video::list_screens().first().map(|s| s.id).unwrap_or(0);
            let v: Vec<u32> = arg.split(':').filter_map(|s| s.trim().parse().ok()).collect();
            let region = <[u32; 4]>::try_from(v).map_err(|_| anyhow::anyhow!("x:y:幅:高さ で指定します"))?;
            add_local(state, session, CaptureSource::Screen { monitor: m, region: Some(region) }, "画面(範囲)")?;
        }
        // ウィンドウ: window=名前の一部
        "window" => {
            let w = tsumami_engine::video::list_windows()
                .into_iter()
                .find(|w| w.name.contains(arg))
                .ok_or_else(|| anyhow::anyhow!("ウィンドウが見つかりません: {arg}"))?;
            tracing::info!("auto: ウィンドウ {} ({}x{})", w.name, w.width, w.height);
            add_local(state, session, CaptureSource::Window { id: w.id }, "ウィンドウ")?;
        }
        // 統計を一定の間隔でログに出す: stats=<秒>(既定 5)
        "stats" => {
            let every = Duration::from_secs(arg.parse().unwrap_or(5).max(1));
            let (state, session) = (state.clone(), session.clone());
            tauri::async_runtime::spawn(async move {
                let mut prev = Stats::default();
                loop {
                    tokio::time::sleep(every).await;
                    prev = log_stats(&state, &session, &prev, every.as_secs_f64());
                }
            });
        }
        other => anyhow::bail!("不明な操作: {other}"),
    }
    Ok(())
}

/// 前回の統計(差分を出すため)
#[derive(Default)]
struct Stats {
    /// 相手の映像ごとの復号したフレームの数
    frames: HashMap<String, u64>,
    /// 相手の音声ごとの欠け(届かなかった・遅れた・途切れ)と、再生の不足の数
    audio: HashMap<String, (u64, u64)>,
}

/// 試験用の統計を 1 回ログに出す(`統計:` で始まる行. 相手ごとの回線、受けた映像の大きさとフレームレート、音声の途切れ)
fn log_stats(state: &SharedApp, session: &Session, prev: &Stats, secs: f64) -> Stats {
    let short = |k: &str| {
        // `peer:<uid>:<id>` を `<uid の先頭 8 文字>:<id>` に
        let rest = k.strip_prefix("peer:").unwrap_or(k);
        let (uid, id) = rest.rsplit_once(':').unwrap_or((rest, ""));
        format!("{}:{id}", crate::text::prefix(uid, 8))
    };
    let peers = session.connected_peers().len();
    let mut out = vec![format!("相手 {peers} 人")];
    for (id, v) in state.media.locals.lock().iter() {
        for (k, (w, h, fps, bps, n)) in v.ctl.lock().sending.iter().enumerate() {
            out.push(format!("送信映像 {id} 層{k} {w}x{h} {fps}fps {}kbps {n}人", bps / 1000));
        }
    }
    let mut links: Vec<(String, f64, NetStats)> =
        state.media.links.lock().iter().map(|(u, l)| (u.clone(), l.rate.target(), l.last)).collect();
    links.sort_by(|a, b| a.0.cmp(&b.0));
    for (uid, target, n) in links {
        out.push(format!(
            "回線 {:.8} 推定 {} 目標 {:.0} 送信 {} 受信 {} kbps 往復 {} ロス {} 読む遅れ {}",
            uid,
            n.estimate_bps.map_or("-".into(), |e| format!("{}", e / 1000)),
            target / 1000.0,
            n.send_bps / 1000,
            n.recv_bps / 1000,
            n.rtt.map_or("-".into(), |r| format!("{:.0}ms", r.as_secs_f64() * 1000.0)),
            n.loss.map_or("-".into(), |l| format!("{:.1}%", l * 100.0)),
            n.rx_lag.map_or("-".into(), |(avg, max)| format!(
                "{:.1}/{:.0}ms",
                avg.as_secs_f64() * 1000.0,
                max.as_secs_f64() * 1000.0
            )),
        ));
    }
    let mut next = Stats::default();
    let mut remotes: Vec<(String, u64, (u32, u32))> =
        state.media.remotes.lock().iter().map(|(k, r)| (k.clone(), r.frames, r.size)).collect();
    remotes.sort();
    for (k, frames, (w, h)) in remotes {
        let fps = frames.saturating_sub(prev.frames.get(&k).copied().unwrap_or(0)) as f64 / secs;
        out.push(format!("受信映像 {} {w}x{h} {fps:.1}fps", short(&k)));
        next.frames.insert(k, frames);
    }
    for (k, j, p) in state.audio.remote_stats() {
        let gaps = j.lost + j.late + j.starved;
        let (pg, pu) = prev.audio.get(&k).copied().unwrap_or((gaps, p.underruns));
        out.push(format!(
            "受信音声 {} 欠け {} 不足 {} 待ち {:.0}ms",
            short(&k),
            gaps.saturating_sub(pg),
            p.underruns.saturating_sub(pu),
            p.delay_ms
        ));
        next.audio.insert(k, (gaps, p.underruns));
    }
    tracing::info!("統計: {}", out.join(" | "));
    next
}
