//! 参加前のチェック(docs/04-network.md「参加前のチェック」).
//!
//! - マイク: 選んだ入力をチャネルにせずに開き(`AudioEngine::open_probe`)、メーターと無音・小さい・音割れの判定を出す.
//!   数秒録って再生する・自分の声をそのまま返す(ループバック)こともできる. 鳴らすのはモニターの出力(`play_preview`)
//! - スピーカー: 試験音をモニターの出力で鳴らす
//! - カメラ: 選んだカメラを取り込み、映像の表示の仕組み(`check:camera` のタイル)で見せる
//! - 回線: ランデブーと TURN に STUN を送り、往復時間・NAT の種類・上りの帯域の目安を測って([`tsumami_transport::probe`])、
//!   「良い・注意・難しい」とすることを出す([`judge_net`])
//! - 招待リンクから入るときに、確認のダイアログの代わりにこの画面を出せる(`profile.json` の `precheck`)

use std::collections::VecDeque;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use parking_lot::Mutex;
use serde::Serialize;
use tauri::ipc::Channel;
use tauri::{AppHandle, Emitter, State};
use tsumami_engine::audio::bus::InputPick;
use tsumami_engine::audio::{Level, RATE};
use tsumami_engine::video::{CaptureSource, Capturer, fit_even, scale_rgba};
use tsumami_transport::invite::Invite;
use tsumami_transport::probe::{self, NatKind, ProbeReport};
use tsumami_transport::turn::{Transport, TurnConfig};

use crate::SharedApp;
use crate::session::Session;

/// マイクのメーターのキー(UI の `<canvas data-meter>`)とカメラのタイルの入力元のキー
const MIC_KEY: &str = "check:mic";
const CAMERA_KEY: &str = "check:camera";
/// 試し録りの長さ
const RECORD_SECS: f32 = 3.0;
/// 判定に使う直近の長さ(50ms のかたまりの数)
const WINDOW_BLOCKS: usize = 60;

static MIC: Mutex<Option<MicRun>> = Mutex::new(None);
static CAMERA: Mutex<Option<Capturer>> = Mutex::new(None);
/// OS から渡され、チェックの画面で参加を待っている招待リンク(UI がまだ開いていないときのため)
static PENDING: Mutex<Option<String>> = Mutex::new(None);

type CmdResult<T> = Result<T, String>;

// ---- マイク ----

/// マイクの判定
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum MicVerdict {
    /// まだ判定できるだけ聞いていない
    Waiting,
    Silent,
    Quiet,
    Good,
    Clipping,
}

impl MicVerdict {
    fn message(self) -> &'static str {
        match self {
            MicVerdict::Waiting => "何か話してみてください",
            MicVerdict::Silent => "音が届いていません. デバイス・ケーブル・OS のマイクの許可を確かめてください",
            MicVerdict::Quiet => "声が小さめです. マイクに近づくか、入力の音量を上げてください",
            MicVerdict::Good => "ちょうどよい大きさです",
            MicVerdict::Clipping => "音が割れています. 入力の音量(オーディオインターフェイスのゲイン)を下げてください",
        }
    }
}

/// 50ms ごとのかたまりの値
#[derive(Debug, Clone, Copy, Default)]
pub struct Block {
    /// ピーク(0〜1)
    pub peak: f32,
    /// 実効値(dBFS)
    pub rms_db: f32,
    /// 振り切ったサンプルの数
    pub clipped: u32,
}

impl Block {
    pub fn of(samples: &[f32]) -> Block {
        if samples.is_empty() {
            return Block { peak: 0.0, rms_db: -120.0, clipped: 0 };
        }
        let peak = samples.iter().fold(0f32, |m, s| m.max(s.abs()));
        let ms = samples.iter().map(|s| s * s).sum::<f32>() / samples.len() as f32;
        let clipped = samples.iter().filter(|s| s.abs() >= 0.999).count() as u32;
        Block { peak, rms_db: 10.0 * ms.max(1e-12).log10(), clipped }
    }
}

/// 直近のかたまりからマイクを判定する(1 秒以上聞いてから). 音割れ > 無音 > 小さい の順に見る
pub fn judge_mic(blocks: &[Block]) -> MicVerdict {
    if blocks.len() < 20 {
        return MicVerdict::Waiting;
    }
    let peak = blocks.iter().fold(0f32, |m, b| m.max(b.peak));
    let loudest = blocks.iter().fold(-120f32, |m, b| m.max(b.rms_db));
    let clipped: u32 = blocks.iter().map(|b| b.clipped).sum();
    if clipped >= 3 {
        MicVerdict::Clipping
    } else if peak < 0.001 {
        // -60dBFS 未満(OS がマイクを許していないと、ずっと 0 が届く)
        MicVerdict::Silent
    } else if loudest < -42.0 {
        MicVerdict::Quiet
    } else {
        MicVerdict::Good
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MicMode {
    Meter,
    Record,
    Loopback,
}

struct MicRun {
    stop: Arc<AtomicBool>,
    mode: Arc<Mutex<MicMode>>,
}

/// UI に送るマイクの様子(約 20 回/秒)
#[derive(Debug, Clone, Serialize)]
struct MicEvent {
    verdict: MicVerdict,
    message: &'static str,
    /// 直近のピーク(dBFS)
    peak_db: f32,
    /// 試し録りの進み(0〜1. 録っていなければ None)
    recording: Option<f32>,
    /// 録った声を鳴らしている
    playing: bool,
    loopback: bool,
}

fn stop_mic(state: &SharedApp) {
    if let Some(r) = MIC.lock().take() {
        r.stop.store(true, Ordering::Relaxed);
    }
    state.audio.close_probe(MIC_KEY);
}

fn mono_to_stereo(m: &[f32]) -> Vec<f32> {
    m.iter().flat_map(|s| [*s, *s]).collect()
}

/// マイクの確認を始める(device が空なら既定のマイク). 戻り値は開いたデバイス名
#[tauri::command]
pub fn precheck_mic_start(
    state: State<SharedApp>,
    device: Option<String>,
    on_event: Channel<serde_json::Value>,
) -> CmdResult<String> {
    let state = state.inner().clone();
    stop_mic(&state);
    let (ring, name) = state
        .audio
        .open_probe(MIC_KEY, device.filter(|d| !d.is_empty()), InputPick::Mix)
        .map_err(|e| format!("{e:#}"))?;
    let stop = Arc::new(AtomicBool::new(false));
    let mode = Arc::new(Mutex::new(MicMode::Meter));
    *MIC.lock() = Some(MicRun { stop: stop.clone(), mode: mode.clone() });
    std::thread::Builder::new()
        .name("precheck-mic".into())
        .spawn(move || {
            let mut window: VecDeque<Block> = VecDeque::new();
            let mut buf: Vec<f32> = vec![];
            let mut take: Vec<f32> = vec![];
            let mut playing = false;
            while !stop.load(Ordering::Relaxed) {
                std::thread::sleep(Duration::from_millis(50));
                buf.resize(ring.len_frames() * ring.channels, 0.0);
                ring.pop_into(&mut buf);
                let block = Block::of(&buf);
                state.audio.put_level(MIC_KEY, Level { l: block.peak, r: block.peak });
                let m = *mode.lock();
                // 録った声を鳴らしている間は、その音を拾うので判定に入れない
                playing = playing && state.audio.preview_left() > 0.0;
                if !playing {
                    window.push_back(block);
                    while window.len() > WINDOW_BLOCKS {
                        window.pop_front();
                    }
                }
                let mut recording = None;
                match m {
                    MicMode::Record => {
                        take.extend_from_slice(&buf);
                        let done = take.len() as f32 / RATE as f32;
                        recording = Some((done / RECORD_SECS).min(1.0));
                        if done >= RECORD_SECS {
                            state.audio.play_preview(&mono_to_stereo(&take), true);
                            take.clear();
                            playing = true;
                            *mode.lock() = MicMode::Meter;
                        }
                    }
                    // 自分の声を返す: 遅れが溜まらないよう、鳴らし残りが多ければ捨てる
                    MicMode::Loopback if state.audio.preview_left() < 0.15 => {
                        state.audio.play_preview(&mono_to_stereo(&buf), false);
                    }
                    _ => take.clear(),
                }
                let blocks: Vec<Block> = window.iter().copied().collect();
                let verdict = judge_mic(&blocks);
                let ev = MicEvent {
                    verdict,
                    message: verdict.message(),
                    peak_db: 20.0 * block.peak.max(1e-6).log10(),
                    recording,
                    playing,
                    loopback: m == MicMode::Loopback,
                };
                if on_event.send(serde_json::to_value(ev).unwrap_or_default()).is_err() {
                    break;
                }
            }
            // 自分がまだ今の確認のときだけ閉じる(止めて開き直したときに、新しいマイクを閉じない)
            let mut g = MIC.lock();
            if g.as_ref().is_some_and(|r| Arc::ptr_eq(&r.stop, &stop)) {
                g.take();
                drop(g);
                state.audio.close_probe(MIC_KEY);
            }
        })
        .map_err(|e| e.to_string())?;
    Ok(name)
}

/// マイクの確認のしかた: `meter`(メーターだけ)・`record`(数秒録って鳴らす)・`loopback`(自分の声を返す)
#[tauri::command]
pub fn precheck_mic_mode(state: State<SharedApp>, mode: String) {
    let m = match mode.as_str() {
        "record" => MicMode::Record,
        "loopback" => MicMode::Loopback,
        _ => MicMode::Meter,
    };
    if let Some(r) = MIC.lock().as_ref() {
        *r.mode.lock() = m;
    }
    if m != MicMode::Record {
        state.audio.play_preview(&[], true);
    }
}

// ---- スピーカー ----

/// 試験音(ド・ミ・ソ. 各 0.3 秒、前後をなめらかに)
pub fn chime() -> Vec<f32> {
    let note = (RATE as f32 * 0.3) as usize;
    let fade = (RATE as f32 * 0.02) as usize;
    let mut out = Vec::with_capacity(note * 3 * 2);
    for f in [523.25f32, 659.25, 783.99] {
        for i in 0..note {
            let env = (i.min(note - 1 - i) as f32 / fade as f32).min(1.0);
            let v = (2.0 * std::f32::consts::PI * f * i as f32 / RATE as f32).sin() * 0.25 * env;
            out.extend_from_slice(&[v, v]);
        }
    }
    out
}

/// 試験音をモニターの出力で鳴らす. 鳴り終わるまでの秒数を返す
#[tauri::command]
pub fn precheck_tone(state: State<SharedApp>) -> f32 {
    state.audio.play_preview(&chime(), true)
}

// ---- カメラ ----

/// カメラの確認を始める(映像は `check:camera` のタイルに出る)
#[tauri::command]
pub async fn precheck_camera_start(state: State<'_, SharedApp>, index: u32) -> CmdResult<()> {
    let state = state.inner().clone();
    precheck_camera_stop_inner(&state);
    tauri::async_runtime::spawn_blocking(move || {
        let frames = state.frames.clone();
        let cap = Capturer::start(
            CaptureSource::Camera { index },
            30,
            (640, 360),
            Box::new(move |w, h, rgba, _| {
                if w >= 2 && h >= 2 {
                    let (pw, ph) = fit_even(w, h, 640, 360);
                    frames.put(CAMERA_KEY, pw, ph, scale_rgba(&rgba, w, h, pw, ph));
                }
            }),
            None,
        )
        .map_err(|e| format!("カメラを開けません(ほかで使っていないか確かめてください): {e:#}"))?;
        *CAMERA.lock() = Some(cap);
        Ok(())
    })
    .await
    .map_err(|e| e.to_string())?
}

fn precheck_camera_stop_inner(state: &SharedApp) {
    drop(CAMERA.lock().take());
    state.frames.remove(CAMERA_KEY);
}

#[tauri::command]
pub fn precheck_camera_stop(state: State<SharedApp>) {
    precheck_camera_stop_inner(&state);
}

/// チェックの画面を閉じた: マイク・カメラ・鳴らしているものを止める
#[tauri::command]
pub fn precheck_close(state: State<SharedApp>) {
    stop_mic(&state);
    precheck_camera_stop_inner(&state);
    state.audio.play_preview(&[], true);
    PENDING.lock().take();
}

// ---- 回線 ----

/// 回線の判定
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum NetGrade {
    Good,
    Warn,
    /// TURN が要る(または補助サーバーに届かない)
    Hard,
}

/// 判定に使うこと(測った結果から)
#[derive(Debug, Clone, Default)]
pub struct NetFacts {
    /// 補助サーバー・ホストが分かっているか
    pub server_known: bool,
    /// 補助サーバー・ホストに届いたか(TCP か STUN)
    pub server_reached: bool,
    /// 往復時間(ミリ秒. STUN の中央値、なければ TCP の接続)
    pub rtt_ms: Option<f64>,
    /// 往復時間のばらつき(最大 - 最小)
    pub rtt_spread_ms: Option<f64>,
    /// STUN の要求のうち答えのなかった割合(%)
    pub loss_pct: f64,
    pub nat: Option<NatKind>,
    pub uplink_kbps: Option<f64>,
    /// TURN: 設定がなければ None、あれば届いたか
    pub turn: Option<bool>,
}

/// 回線の判定と、することの説明(悪いものから)
pub fn judge_net(f: &NetFacts) -> (NetGrade, Vec<String>) {
    use NetGrade::*;
    let mut out: Vec<(NetGrade, String)> = vec![];
    let turn_ok = f.turn == Some(true);
    if !f.server_known {
        out.push((
            Warn,
            "補助サーバー・ホストが分からないので、回線は調べていません. 接続の URL か招待リンクを入れてください"
                .into(),
        ));
    } else if !f.server_reached {
        out.push((
            Hard,
            "補助サーバー(ホスト)に届きません. URL・ポート番号と、ファイアウォールの設定を確かめてください".into(),
        ));
    }
    let need_turn = |why: &str| -> (NetGrade, String) {
        if turn_ok {
            (Warn, format!("{why}. 設定してある TURN サーバーを通してつながります(遅延は少し増えます)"))
        } else {
            (Hard, format!("{why}. 接続のパネルで TURN サーバーを設定してください"))
        }
    };
    match f.nat {
        Some(NatKind::Blocked) if f.server_reached => {
            out.push(need_turn("UDP が通らないようです(会社・学校のネットワークなど)"));
            if turn_ok {
                out.push((
                    Warn,
                    "UDP が通らないので、TURN は TCP(turn:…?transport=tcp)か TLS(turns:)にしてください".into(),
                ));
            }
        }
        Some(NatKind::Symmetric) => {
            out.push(need_turn("宛先ごとに NAT の割り当てが変わります(対称 NAT). 直接はつながりにくいです"))
        }
        Some(NatKind::Lan) => out.push((
            Good,
            "補助サーバーが同じ LAN の中にあります. インターネットの向こうの相手とつながるかは、ここでは分かりません"
                .into(),
        )),
        Some(NatKind::Unknown) => out.push((
            Good,
            "NAT の種類ははっきりしません(答えたサーバーが 1 つ). つながらないときは TURN サーバーを設定してください"
                .into(),
        )),
        _ => {}
    }
    if f.turn == Some(false) {
        out.push((Warn, "設定してある TURN サーバーに届きません. URL・ポート番号を確かめてください".into()));
    }
    if let Some(r) = f.rtt_ms {
        if r >= 300.0 {
            out.push((Warn, format!("補助サーバーまでの往復が {r:.0}ms と長いです. 相手との間も遅れるかもしれません")));
        } else if r >= 150.0 {
            out.push((Warn, format!("補助サーバーまでの往復が {r:.0}ms とやや長めです")));
        }
    }
    if f.rtt_spread_ms.is_some_and(|s| s >= 50.0) || f.loss_pct >= 20.0 {
        out.push((
            Warn,
            "往復時間のばらつき・取りこぼしが大きいです. Wi-Fi なら有線にするか、ルーターに近づいてください".into(),
        ));
    }
    if let Some(k) = f.uplink_kbps {
        if k < 500.0 {
            out.push((
                Warn,
                format!("上りが {k:.0} kbps ほどしかありません. 映像は止めて、音声だけにすると安定します"),
            ));
        } else if k < 1500.0 {
            out.push((Warn, format!("上りが {k:.0} kbps ほどです. 映像は小さく・少なめになります")));
        }
    }
    out.sort_by_key(|o| std::cmp::Reverse(o.0));
    let g = out.iter().map(|o| o.0).max().unwrap_or(Good);
    (g, out.into_iter().map(|o| o.1).collect())
}

/// 回線の確認の結果(UI 用)
#[derive(Debug, Clone, Serialize)]
pub struct NetCheck {
    pub grade: NetGrade,
    pub advice: Vec<String>,
    /// 調べた相手(表示用)
    pub server: Option<String>,
    pub rtt_ms: Option<f64>,
    pub rtt_spread_ms: Option<f64>,
    pub tcp_rtt_ms: Option<f64>,
    pub nat: Option<NatKind>,
    pub mapped: Option<String>,
    pub uplink_kbps: Option<f64>,
    pub turn: Option<bool>,
}

/// URL(`ws://ホスト:ポート/…`)か招待リンクから、ホストとポートを取り出す
fn host_port(target: &str) -> Option<(String, u16)> {
    let t = target.trim();
    let (authority, default) = if t.starts_with("tsumami:") {
        (Invite::parse(t).ok()?.addr, 7700)
    } else {
        let (scheme, rest) = t.split_once("://")?;
        let default = if matches!(scheme, "wss" | "https") { 443 } else { 80 };
        (rest.split(['/', '?', '#']).next()?.to_string(), default)
    };
    // [IPv6]:ポート・ホスト:ポート・ホスト
    let (host, port) = match authority.strip_prefix('[') {
        Some(r) => {
            let (h, p) = r.split_once(']')?;
            (h, p.strip_prefix(':'))
        }
        None => match authority.rsplit_once(':') {
            Some((h, p)) => (h, Some(p)),
            None => (authority.as_str(), None),
        },
    };
    let port = match port {
        Some(p) => p.parse().ok()?,
        None => default,
    };
    (!host.is_empty()).then(|| (host.to_string(), port))
}

async fn lookup(host: &str, port: u16) -> Option<SocketAddr> {
    tokio::net::lookup_host((host, port)).await.ok()?.find(|a| a.is_ipv4())
}

fn median(v: &[f64]) -> Option<f64> {
    let mut v = v.to_vec();
    v.sort_by(f64::total_cmp);
    v.get(v.len() / 2).copied()
}

/// 測った結果を判定に使う形にする
fn facts(r: &ProbeReport, server_known: bool, turn: Option<bool>, server_stun: &[SocketAddr]) -> NetFacts {
    let rtts: Vec<f64> =
        r.stun.iter().filter(|s| server_stun.contains(&s.server)).flat_map(|s| s.rtts_ms.clone()).collect();
    let sent: usize =
        r.stun.iter().filter(|s| server_stun.contains(&s.server) && s.mapped.is_some()).map(|s| s.sent).sum();
    let got: usize =
        r.stun.iter().filter(|s| server_stun.contains(&s.server) && s.mapped.is_some()).map(|s| s.rtts_ms.len()).sum();
    NetFacts {
        server_known,
        server_reached: r.tcp_rtt_ms.is_some() || !rtts.is_empty(),
        rtt_ms: median(&rtts).or(r.tcp_rtt_ms),
        rtt_spread_ms: (rtts.len() > 1)
            .then(|| rtts.iter().copied().fold(f64::MIN, f64::max) - rtts.iter().copied().fold(f64::MAX, f64::min)),
        loss_pct: if sent > 0 { (sent - got) as f64 * 100.0 / sent as f64 } else { 0.0 },
        nat: server_known.then_some(r.nat),
        uplink_kbps: r.uplink_bps.map(|b| b as f64 / 1000.0),
        turn,
    }
}

/// 回線を調べる. target は接続の URL か招待リンク(空なら今つないでいるもの・前回の URL)
#[tauri::command]
pub async fn precheck_network(
    state: State<'_, SharedApp>,
    session: State<'_, Session>,
    target: Option<String>,
) -> CmdResult<NetCheck> {
    let (cur_url, cur_stun, host_turn) = session.net_info();
    let (saved_url, my_turn) = {
        let me = state.me.lock();
        (me.profile.server_url.clone(), me.profile.turn.clone())
    };
    let target = target.filter(|t| !t.trim().is_empty()).or(cur_url).or((!saved_url.is_empty()).then_some(saved_url));
    let hp = target.as_deref().and_then(host_port);
    let mut stun: Vec<SocketAddr> = vec![];
    let mut tcp = None;
    if let Some((host, port)) = &hp {
        tcp = lookup(host, *port).await;
        // ホストは待ち受けのポートで、補助サーバーは 3478 で STUN に答える
        for p in [*port, 3478] {
            if let Some(a) = lookup(host, p).await.filter(|a| !stun.contains(a)) {
                stun.push(a);
            }
        }
    }
    if let Some(a) = cur_stun.filter(|a| !stun.contains(a)) {
        stun.push(a);
    }
    let server_stun = stun.clone();
    // TURN(自分の設定、なければホストから受け取ったもの): UDP なら STUN で、TCP・TLS なら接続できるかで確かめる
    let turn: Option<TurnConfig> = my_turn.filter(|t| !t.url.is_empty()).or(host_turn);
    let mut turn_tcp = None;
    if let Some(t) = &turn
        && let (Ok(u), Ok(addr)) = (tsumami_transport::turn::parse_url(&t.url), t.resolve().await)
    {
        if u.transport == Transport::Udp {
            stun.push(addr);
        } else {
            turn_tcp = Some(addr);
        }
    }
    let report = probe::run(&stun, tcp).await;
    let turn_ok = match (&turn, turn_tcp) {
        (None, _) => None,
        (Some(_), Some(addr)) => Some(matches!(
            tokio::time::timeout(Duration::from_secs(3), tokio::net::TcpStream::connect(addr)).await,
            Ok(Ok(_))
        )),
        (Some(_), None) => Some(report.stun.iter().any(|s| !server_stun.contains(&s.server) && s.mapped.is_some())),
    };
    let f = facts(&report, hp.is_some() || !server_stun.is_empty(), turn_ok, &server_stun);
    let (grade, advice) = judge_net(&f);
    tracing::info!(
        "参加前のチェック: 回線 {grade:?}(往復 {:?}ms、NAT {:?}、上り {:?}kbps、TURN {:?})",
        f.rtt_ms.map(|r| r.round()),
        f.nat,
        f.uplink_kbps.map(|k| k.round()),
        f.turn
    );
    Ok(NetCheck {
        grade,
        advice,
        server: hp.map(|(h, p)| format!("{h}:{p}")),
        rtt_ms: f.rtt_ms,
        rtt_spread_ms: f.rtt_spread_ms,
        tcp_rtt_ms: report.tcp_rtt_ms,
        nat: f.nat,
        mapped: report.stun.iter().find_map(|s| s.mapped).map(|a| a.ip().to_string()),
        uplink_kbps: f.uplink_kbps,
        turn: f.turn,
    })
}

// ---- 設定と招待リンク ----

/// 招待リンクから入るときにチェックの画面を出すか
#[tauri::command]
pub fn precheck_settings(state: State<SharedApp>) -> bool {
    state.me.lock().profile.precheck
}

#[tauri::command]
pub fn precheck_set_auto(state: State<SharedApp>, on: bool) -> CmdResult<()> {
    let mut me = state.me.lock();
    me.profile.precheck = on;
    me.save().map_err(|e| format!("{e:#}"))
}

/// OS から渡された招待リンクを、チェックの画面に出す(設定で出すとき). 出したら true
pub fn show_for_link(app: &AppHandle, state: &SharedApp, link: &str) -> bool {
    if !state.me.lock().profile.precheck {
        return false;
    }
    *PENDING.lock() = Some(link.to_string());
    let _ = app.emit("precheck_open", link);
    true
}

/// チェックの画面で参加を待っている招待リンク(起動の直後に UI が取りに来る)
#[tauri::command]
pub fn precheck_pending() -> Option<String> {
    PENDING.lock().take()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn blocks(peak: f32, rms_db: f32, clipped: u32, n: usize) -> Vec<Block> {
        vec![Block { peak, rms_db, clipped }; n]
    }

    #[test]
    fn mic_verdicts() {
        assert_eq!(judge_mic(&blocks(0.5, -20.0, 0, 5)), MicVerdict::Waiting);
        assert_eq!(judge_mic(&blocks(0.0, -120.0, 0, 30)), MicVerdict::Silent);
        assert_eq!(judge_mic(&blocks(0.01, -50.0, 0, 30)), MicVerdict::Quiet);
        assert_eq!(judge_mic(&blocks(0.4, -22.0, 0, 30)), MicVerdict::Good);
        assert_eq!(judge_mic(&blocks(1.0, -6.0, 1, 30)), MicVerdict::Clipping);
        // 振り切りが 1〜2 サンプルだけなら割れとしない
        let mut b = blocks(0.4, -22.0, 0, 30);
        b[3].clipped = 2;
        assert_eq!(judge_mic(&b), MicVerdict::Good);
    }

    #[test]
    fn block_levels() {
        let b = Block::of(&[0.5, -0.5, 0.5, -0.5]);
        assert!((b.peak - 0.5).abs() < 1e-6);
        assert!((b.rms_db - (-6.02)).abs() < 0.05);
        assert_eq!(Block::of(&[1.0, -1.0, 0.2]).clipped, 2);
        assert_eq!(Block::of(&[]).rms_db, -120.0);
    }

    #[test]
    fn chime_is_short_and_soft() {
        let c = chime();
        assert_eq!(c.len(), (RATE as f32 * 0.3) as usize * 3 * 2);
        assert!(c.iter().all(|v| v.abs() <= 0.25));
        // 始まりと終わりは 0 から(プツッと鳴らない)
        assert!(c[0].abs() < 1e-6 && c[c.len() - 1].abs() < 0.01);
    }

    #[test]
    fn net_judgement() {
        let good = NetFacts {
            server_known: true,
            server_reached: true,
            rtt_ms: Some(30.0),
            rtt_spread_ms: Some(5.0),
            nat: Some(NatKind::Cone),
            uplink_kbps: Some(20_000.0),
            ..Default::default()
        };
        assert_eq!(judge_net(&good), (NetGrade::Good, vec![]));
        // 対称 NAT: TURN がなければ難しい、あれば注意
        let sym = NetFacts { nat: Some(NatKind::Symmetric), ..good.clone() };
        assert_eq!(judge_net(&sym).0, NetGrade::Hard);
        assert_eq!(judge_net(&NetFacts { turn: Some(true), ..sym.clone() }).0, NetGrade::Warn);
        // 届いた TURN がないと難しいまま
        let (g, a) = judge_net(&NetFacts { turn: Some(false), ..sym });
        assert_eq!(g, NetGrade::Hard);
        assert_eq!(a.len(), 2);
        // UDP が通らない
        assert_eq!(judge_net(&NetFacts { nat: Some(NatKind::Blocked), ..good.clone() }).0, NetGrade::Hard);
        // 届かない・分からない
        assert_eq!(
            judge_net(&NetFacts { server_reached: false, nat: Some(NatKind::Blocked), ..good.clone() }).0,
            NetGrade::Hard
        );
        assert_eq!(judge_net(&NetFacts::default()).0, NetGrade::Warn);
        // 遠い・細い・揺れる(注意)、説明は悪いものから
        let (g, a) = judge_net(&NetFacts {
            rtt_ms: Some(320.0),
            uplink_kbps: Some(800.0),
            rtt_spread_ms: Some(80.0),
            ..good.clone()
        });
        assert_eq!((g, a.len()), (NetGrade::Warn, 3));
        // NAT が分からないのは説明だけ
        let (g, a) = judge_net(&NetFacts { nat: Some(NatKind::Unknown), ..good });
        assert_eq!((g, a.len()), (NetGrade::Good, 1));
    }

    #[test]
    fn targets_from_url_and_link() {
        assert_eq!(host_port("ws://example.com:7700/ws"), Some(("example.com".into(), 7700)));
        assert_eq!(host_port("wss://example.com/ws"), Some(("example.com".into(), 443)));
        assert_eq!(host_port("ws://[2001:db8::1]:7700/ws"), Some(("2001:db8::1".into(), 7700)));
        let link = "tsumami://join?addr=203.0.113.5:7701&room=main&key=BwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwc";
        assert_eq!(host_port(link), Some(("203.0.113.5".into(), 7701)));
        assert_eq!(host_port("なにか"), None);
    }

    #[test]
    fn facts_from_report() {
        let s: SocketAddr = "198.51.100.1:3478".parse().unwrap();
        let t: SocketAddr = "198.51.100.2:3478".parse().unwrap();
        let r = ProbeReport {
            local_ips: vec![],
            local_port: 5000,
            stun: vec![
                probe::StunResult {
                    server: s,
                    mapped: Some("203.0.113.1:5000".parse().unwrap()),
                    rtts_ms: vec![20.0, 30.0, 25.0, 80.0],
                    sent: 5,
                },
                probe::StunResult { server: t, mapped: None, rtts_ms: vec![], sent: 1 },
            ],
            uplink_bps: Some(3_000_000),
            tcp_rtt_ms: Some(40.0),
            nat: NatKind::Cone,
        };
        let f = facts(&r, true, Some(false), &[s]);
        assert_eq!(f.rtt_ms, Some(30.0));
        assert_eq!(f.rtt_spread_ms, Some(60.0));
        assert!((f.loss_pct - 20.0).abs() < 1e-9);
        assert_eq!(f.uplink_kbps, Some(3000.0));
        assert!(f.server_reached);
    }
}
