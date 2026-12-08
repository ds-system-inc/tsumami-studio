//! 複数解像度への変換(ABR). source(受けた H.264 そのもの)を一番上の画質とし、下の画質を OpenH264 で作る.
//!
//! ```text
//! source の Track ─(転送のタスク)→ 復号のスレッド(1 回. I420)─┬→ 480p のスレッド(縮小 → 符号化)→ 480p の Track
//!                                                              └→ 360p のスレッド(縮小 → 符号化)→ 360p の Track
//! ```
//!
//! - 配信が始まったら([`crate::streams::HubEvent::Published`])、source の解像度が分かるのを待って画質を足す(元の高さ以上の段は作らない)
//! - 見ている人(Track の受け手)がいる画質だけ符号化する. どの画質にもいなければ復号もやめる.
//!   WHEP の自動の視聴者がいる間([`crate::streams::Stream::abr_warm`])は、下の画質にすぐ切り替えられるよう復号だけ続ける
//! - source のキーフレームで下の画質も IDR にする(画質の間で GOP をそろえる). 画質の Track にキーフレームを求められたときも IDR にする
//! - 符号化はフレームを溜めない(OpenH264 は B フレームも先読みもない. 1 フレーム入れると、すぐ 1 フレーム出るか捨てる.
//!   ビットレートを守るため、目標を超えそうなフレームは捨てる設定にする. 捨てたフレームが IDR にするはずのものなら次を IDR にする)
//! - 遅れた画質のスレッドには古いフレームを渡さない(2 枚より溜まったら捨て、捨てたのがキーフレームなら次を IDR にする)
//! - 変換の遅れ(受け取りに届いてから、その画質のフレームができるまで)を 2 秒ごとに API([`TranscodeStatus`])に、10 秒ごとにログに出す

pub mod scale;

use std::cmp::Reverse;
use std::collections::BinaryHeap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::mpsc::{Receiver, SyncSender, TrySendError, sync_channel};
use std::time::{Duration, Instant};

use bytes::Bytes;
use parking_lot::Mutex;
use tokio::sync::{broadcast, mpsc};
use tsumami_engine::video::{H264Decoder, H264Encoder};

use crate::Ctx;
use crate::config::AbrRendition;
use crate::ingest::h264;
use crate::streams::{HubEvent, Rendition, Stream, Track, TrackInfo, TranscodeStatus, VideoFrame};

/// 画質のスレッドに溜めてよい復号済みのフレーム
const QUEUE: usize = 2;
/// 見ている人がいなくなってから、復号をやめるまで(切り替えの途中で止めないように)
const IDLE_STOP: Duration = Duration::from_secs(3);
/// 見ている人を確かめる間隔
const CHECK: Duration = Duration::from_millis(100);

/// 配信が始まるたびに ABR を始める(サーバーの終了まで)
pub async fn serve(ctx: Arc<Ctx>) -> std::io::Result<()> {
    let mut events = ctx.hub.subscribe();
    loop {
        tokio::select! {
            ev = events.recv() => match ev {
                Ok(HubEvent::Published(s)) => {
                    tokio::spawn(run_stream(s, ctx.config.abr.renditions.clone()));
                }
                Ok(HubEvent::Unpublished(_)) => {}
                Err(broadcast::error::RecvError::Lagged(n)) => tracing::warn!("ABR: 配信の始まりを {n} 件取りこぼしました"),
                Err(broadcast::error::RecvError::Closed) => return Ok(()),
            },
            _ = ctx.shutdown.wait() => return Ok(()),
        }
    }
}

/// 復号したフレーム
struct Picture {
    width: u32,
    height: u32,
    i420: Vec<u8>,
    pts_us: i64,
    dts_us: i64,
    /// source のキーフレームから復号したもの(下の画質も IDR にする)
    key: bool,
    arrival: Instant,
}

/// 画質ごとの変換(見ている人がいる間だけスレッドがある)
struct Rung {
    rendition: Arc<Rendition>,
    width: u32,
    height: u32,
    /// 目標のビットレート(source のビットレートに合わせて変わる. スレッドが読む)
    kbps: Arc<AtomicU32>,
    /// 次のフレームを IDR にする(Track へのキーフレームの要求・捨てたキーフレーム)
    force_idr: Arc<AtomicBool>,
    worker: Option<SyncSender<Arc<Picture>>>,
    /// 落とすと、キーフレームの要求を待つタスクが終わる
    _gone: Arc<tokio::sync::Notify>,
}

impl Drop for Rung {
    fn drop(&mut self) {
        self._gone.notify_one();
    }
}

/// 段の大きさと目標(source の大きさ・ビットレートから決める)
#[derive(Debug, Clone, PartialEq)]
struct Plan {
    id: String,
    width: u32,
    height: u32,
    kbps: u32,
}

/// source の目標を下回らせる下限(kbps)
const MIN_KBPS: u32 = 100;
/// 目標を変える幅(これより小さい変化は無視する. source のビットレートの揺れで符号化を揺らさない)
const RETARGET: f64 = 0.2;

/// 段を決める: 元の高さ以上の段は作らない. 目標は設定の値を 16:9 の大きさに対する画素の数の割合で縮め、
/// source のビットレート(測れていれば)を超えない(下の画質が source より重くならないように)
fn plan(info: &TrackInfo, ladder: &[AbrRendition]) -> Vec<Plan> {
    ladder
        .iter()
        .filter(|r| r.height < info.height)
        .map(|r| {
            let (width, height) = scale::size_for_height(info.width, info.height, r.height);
            let nominal = (r.height as u64 * 16 / 9).max(1) * r.height as u64;
            let ratio = ((width as u64 * height as u64) as f64 / nominal as f64).min(1.0);
            let mut kbps = (r.kbps as f64 * ratio).round() as u32;
            if info.bitrate_kbps > 0 {
                kbps = kbps.min(info.bitrate_kbps);
            }
            Plan { id: format!("{}p", r.height), width, height, kbps: kbps.max(MIN_KBPS) }
        })
        .collect()
}

fn new_rung(stream: &Arc<Stream>, p: &Plan, fps: f32) -> Rung {
    let rendition = stream.add_rendition(
        &p.id,
        TrackInfo {
            codec: "avc1.42c01f".into(),
            width: p.width,
            height: p.height,
            fps,
            bitrate_kbps: p.kbps,
            ..Default::default()
        },
    );
    *rendition.transcode.lock() = Some(TranscodeStatus::default());
    let force_idr = Arc::new(AtomicBool::new(false));
    let gone = Arc::new(tokio::sync::Notify::new());
    // 画質の Track へのキーフレームの要求(視聴者の PLI・画質の切り替え). KEYFRAME_INTERVAL に 1 回まで(間の要求はまとめる)
    {
        let (track, flag, st, gone) = (rendition.track.clone(), force_idr.clone(), stream.clone(), gone.clone());
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = track.keyframe_requested() => {
                        flag.store(true, Ordering::Relaxed);
                        tokio::time::sleep(crate::streams::KEYFRAME_INTERVAL).await;
                    }
                    _ = st.closed() => break,
                    _ = gone.notified() => break,
                }
            }
        });
    }
    Rung {
        rendition,
        width: p.width,
        height: p.height,
        kbps: Arc::new(AtomicU32::new(p.kbps)),
        force_idr,
        worker: None,
        _gone: gone,
    }
}

/// 段を source に合わせ直す. 大きさが変わった段はスレッドを作り直し(次の確認で始まる)、要らなくなった段は除く
fn reconcile(stream: &Arc<Stream>, rungs: &mut Vec<Rung>, plans: &[Plan], fps: f32) {
    rungs.retain(|r| {
        let keep = plans.iter().any(|p| p.id == r.rendition.id);
        if !keep {
            tracing::info!("ABR {}: source が小さくなったので {} を除きます", stream.name, r.rendition.id);
            stream.remove_rendition(&r.rendition.id);
        }
        keep
    });
    for p in plans {
        match rungs.iter_mut().find(|r| r.rendition.id == p.id) {
            Some(r) if (r.width, r.height) != (p.width, p.height) => {
                tracing::info!(
                    "ABR {}: {} を {}x{} から {}x{} に作り直します",
                    stream.name,
                    p.id,
                    r.width,
                    r.height,
                    p.width,
                    p.height
                );
                (r.width, r.height) = (p.width, p.height);
                r.kbps.store(p.kbps, Ordering::Relaxed);
                let mut info = r.rendition.track.info();
                (info.width, info.height, info.bitrate_kbps, info.config) = (p.width, p.height, p.kbps, None);
                r.rendition.track.set_info(info);
                r.worker = None;
            }
            Some(r) => retarget(r, p.kbps),
            None => rungs.push(new_rung(stream, p, fps)),
        }
    }
}

/// 目標のビットレートを変える(変化が小さければ変えない)
fn retarget(r: &Rung, kbps: u32) {
    let cur = r.kbps.load(Ordering::Relaxed);
    if (kbps as f64 - cur as f64).abs() < cur as f64 * RETARGET {
        return;
    }
    r.kbps.store(kbps, Ordering::Relaxed);
    let mut info = r.rendition.track.info();
    info.bitrate_kbps = kbps;
    r.rendition.track.set_info(info);
}

/// 動いている画質のスレッドへの送り口と、そのスレッドの「次を IDR に」の印
type Outputs = Arc<Mutex<Vec<(SyncSender<Arc<Picture>>, Arc<AtomicBool>)>>>;

/// 復号(source の受け手がいる間だけ)
struct Decoding {
    stop: Arc<tokio::sync::Notify>,
    /// 動いている画質のスレッドへの送り口
    outputs: Outputs,
}

impl Drop for Decoding {
    fn drop(&mut self) {
        self.stop.notify_one();
    }
}

async fn run_stream(stream: Arc<Stream>, ladder: Vec<AbrRendition>) {
    let src = stream.source().track.clone();
    let mut info_rx = src.watch_info();
    let info = tokio::select! {
        r = info_rx.wait_for(|i| i.width > 0 && i.height > 0) => match r {
            Ok(i) => i.clone(),
            Err(_) => return,
        },
        _ = stream.closed() => return,
    };
    let fps = if info.fps > 0.0 { info.fps } else { 30.0 };
    let mut size = (info.width, info.height);
    let mut rungs: Vec<Rung> = plan(&info, &ladder).iter().map(|p| new_rung(&stream, p, fps)).collect();
    if rungs.is_empty() {
        tracing::info!("ABR {}: 元が {}p なので、下の画質はまだ作りません", stream.name, info.height);
    } else {
        let ids: Vec<String> = rungs
            .iter()
            .map(|r| format!("{}({}x{} {}kbps)", r.rendition.id, r.width, r.height, r.kbps.load(Ordering::Relaxed)))
            .collect();
        tracing::info!(
            "ABR {}: 元 {}x{} の下に {} を用意しました",
            stream.name,
            info.width,
            info.height,
            ids.join("・")
        );
    }

    let mut decoding: Option<Decoding> = None;
    let mut idle_since: Option<Instant> = None;
    let mut tick = tokio::time::interval(CHECK);
    loop {
        tokio::select! {
            _ = tick.tick() => {}
            _ = stream.closed() => break,
        }
        // source の大きさ・ビットレートが変わったら、段を合わせ直す
        if info_rx.has_changed().unwrap_or(false) {
            let info = info_rx.borrow_and_update().clone();
            if info.width > 0 && info.height > 0 {
                if (info.width, info.height) != size {
                    tracing::info!(
                        "ABR {}: source が {}x{} から {}x{} に変わりました",
                        stream.name,
                        size.0,
                        size.1,
                        info.width,
                        info.height
                    );
                    size = (info.width, info.height);
                }
                reconcile(&stream, &mut rungs, &plan(&info, &ladder), fps);
            }
        }
        // 見ている人がいる画質のスレッドを動かし、いなくなった画質は止める
        for r in rungs.iter_mut() {
            let wanted = r.rendition.track.receivers() > 0;
            if wanted && r.worker.is_none() {
                let (tx, rx) = sync_channel::<Arc<Picture>>(QUEUE);
                r.force_idr.store(true, Ordering::Relaxed);
                let (rend, flag, kbps, name) =
                    (r.rendition.clone(), r.force_idr.clone(), r.kbps.clone(), stream.name.clone());
                let (w, h) = (r.width, r.height);
                let spawned = std::thread::Builder::new()
                    .name(format!("abr-{}", r.rendition.id))
                    .spawn(move || encode_loop(&name, rend, w, h, kbps, fps, flag, rx));
                match spawned {
                    Ok(_) => {
                        tracing::info!("ABR {}: {} の変換を始めます", stream.name, r.rendition.id);
                        r.worker = Some(tx);
                    }
                    Err(e) => tracing::warn!("ABR {}: スレッドを作れません: {e}", stream.name),
                }
            } else if !wanted && r.worker.is_some() {
                tracing::info!("ABR {}: {} を見ている人がいないので、変換を止めます", stream.name, r.rendition.id);
                r.worker = None;
            }
        }
        let active: Vec<_> =
            rungs.iter().filter_map(|r| r.worker.clone().map(|tx| (tx, r.force_idr.clone()))).collect();
        let need = !active.is_empty() || (stream.abr_warm.load(Ordering::Relaxed) > 0 && !rungs.is_empty());
        if need {
            idle_since = None;
            let d = decoding.get_or_insert_with(|| start_decoding(&stream, src.clone()));
            *d.outputs.lock() = active;
        } else if decoding.is_some() {
            let since = *idle_since.get_or_insert_with(Instant::now);
            if since.elapsed() >= IDLE_STOP {
                tracing::info!("ABR {}: 見ている人がいないので、復号を止めます", stream.name);
                decoding = None;
                idle_since = None;
            } else if let Some(d) = &decoding {
                d.outputs.lock().clear();
            }
        }
    }
    drop(decoding);
    for r in &rungs {
        *r.rendition.transcode.lock() = None;
    }
}

/// source の受け手になって、復号のスレッドを始める
fn start_decoding(stream: &Arc<Stream>, src: Arc<Track<VideoFrame>>) -> Decoding {
    tracing::info!("ABR {}: source の復号を始めます", stream.name);
    let stop = Arc::new(tokio::sync::Notify::new());
    let outputs: Outputs = Arc::default();
    // 転送: broadcast → 復号のスレッド(None は取りこぼし. 次のキーフレームから続ける)
    let (tx, rx) = mpsc::channel::<Option<Arc<VideoFrame>>>(8);
    let mut brx = src.subscribe();
    {
        let (stop, st) = (stop.clone(), stream.clone());
        tokio::spawn(async move {
            loop {
                let item = tokio::select! {
                    r = brx.recv() => match r {
                        Ok(f) => Some(f),
                        Err(broadcast::error::RecvError::Lagged(_)) => None,
                        Err(broadcast::error::RecvError::Closed) => break,
                    },
                    _ = stop.notified() => break,
                    _ = st.closed() => break,
                };
                if tx.send(item).await.is_err() {
                    break;
                }
            }
        });
    }
    // 途中から復号するので、キーフレームを求める
    src.request_keyframe();
    let (name, outs) = (stream.name.clone(), outputs.clone());
    if let Err(e) =
        std::thread::Builder::new().name("abr-decode".into()).spawn(move || decode_loop(&name, src, rx, outs))
    {
        tracing::warn!("ABR {}: 復号のスレッドを作れません: {e}", stream.name);
    }
    Decoding { stop, outputs }
}

fn decode_loop(
    name: &str,
    src: Arc<Track<VideoFrame>>,
    mut rx: mpsc::Receiver<Option<Arc<VideoFrame>>>,
    outputs: Outputs,
) {
    let mut dec = match H264Decoder::new() {
        Ok(d) => d,
        Err(e) => {
            tracing::warn!("ABR {name}: 復号を始められません: {e:#}");
            return;
        }
    };
    // B フレームがあれば(表示と復号の時刻が違う)、並べ替える復号に替える
    let mut reordering = false;
    let mut waiting_key = true;
    // 表示の順に出てくるので、時刻は小さい順に割り当てる(B フレームがあっても合うように)
    let mut times: BinaryHeap<Reverse<(i64, i64)>> = BinaryHeap::new();
    let mut key_pts: Option<i64> = None;
    let (mut frames, mut busy, mut report) = (0u32, Duration::ZERO, Instant::now());
    while let Some(item) = rx.blocking_recv() {
        let Some(f) = item else {
            waiting_key = true;
            src.request_keyframe();
            continue;
        };
        if !reordering && f.pts_us != f.dts_us {
            match H264Decoder::new_reordering() {
                Ok(d) => {
                    tracing::info!("ABR {name}: B フレームがあるので、並べ替えて復号します(1 フレーム遅れる)");
                    (dec, reordering, waiting_key) = (d, true, true);
                    src.request_keyframe();
                }
                Err(e) => tracing::warn!("ABR {name}: 復号を始められません: {e:#}"),
            }
        }
        if waiting_key && !f.keyframe {
            continue;
        }
        if f.keyframe {
            waiting_key = false;
            times.clear();
            key_pts = Some(f.pts_us);
        }
        times.push(Reverse((f.pts_us, f.dts_us)));
        let t = Instant::now();
        let pic = match dec.decode_i420(&f.data) {
            Ok(Some((w, h, i420))) => {
                let Some(Reverse((pts, dts))) = times.pop() else { continue };
                Picture {
                    width: w,
                    height: h,
                    i420,
                    pts_us: pts,
                    dts_us: dts,
                    key: key_pts.take_if(|k| *k == pts).is_some(),
                    arrival: f.arrival,
                }
            }
            Ok(None) => continue,
            Err(e) => {
                tracing::debug!("ABR {name}: 復号できません: {e:#}");
                waiting_key = true;
                src.request_keyframe();
                continue;
            }
        };
        frames += 1;
        busy += t.elapsed();
        if report.elapsed() >= Duration::from_secs(10) {
            tracing::debug!(
                "ABR {name}: 復号 {:.1}fps、1 フレーム {:.1}ms",
                frames as f64 / report.elapsed().as_secs_f64(),
                busy.as_secs_f64() * 1000.0 / frames.max(1) as f64
            );
            (frames, busy, report) = (0, Duration::ZERO, Instant::now());
        }
        let pic = Arc::new(pic);
        for (tx, force) in outputs.lock().iter() {
            // 遅れている画質には渡さない(キーフレームなら、次を IDR にしてもらう)
            if let Err(TrySendError::Full(p)) = tx.try_send(pic.clone())
                && p.key
            {
                force.store(true, Ordering::Relaxed);
            }
        }
    }
}

/// 2 秒ごとの変換の様子
struct Meter {
    since: Instant,
    frames: u32,
    delay_sum: Duration,
    delay_max: Duration,
    total: u64,
    /// ログ用(10 秒ごと)
    log_since: Instant,
}

#[allow(clippy::too_many_arguments)]
fn encode_loop(
    name: &str,
    rendition: Arc<Rendition>,
    width: u32,
    height: u32,
    kbps: Arc<AtomicU32>,
    fps: f32,
    force_idr: Arc<AtomicBool>,
    rx: Receiver<Arc<Picture>>,
) {
    let id = rendition.id.clone();
    let mut enc = match H264Encoder::new(width, height, kbps.load(Ordering::Relaxed) * 1000, fps, false) {
        Ok(e) => e,
        Err(e) => {
            tracing::warn!("ABR {name}: {id} の符号化を始められません: {e:#}");
            return;
        }
    };
    let mut scaler = scale::Scaler::new(width, height);
    let mut buf = vec![];
    let mut sps: Option<Vec<u8>> = None;
    let now = Instant::now();
    let mut m =
        Meter { since: now, frames: 0, delay_sum: Duration::ZERO, delay_max: Duration::ZERO, total: 0, log_since: now };
    while let Ok(pic) = rx.recv() {
        let want_bps = kbps.load(Ordering::Relaxed) * 1000;
        if want_bps != enc.bitrate() {
            enc.set_rate(want_bps, fps);
        }
        scaler.scale(&pic.i420, pic.width, pic.height, &mut buf);
        let want_idr = pic.key | force_idr.swap(false, Ordering::Relaxed);
        if want_idr {
            enc.force_keyframe();
        }
        let data = match enc.encode_i420(&buf) {
            Ok(d) => d,
            Err(e) => {
                tracing::debug!("ABR {name}: {id} を符号化できません: {e:#}");
                Vec::new()
            }
        };
        let nals = h264::split_annexb(&data);
        let keyframe = nals.iter().any(|n| h264::nal_type(n) == h264::NAL_IDR);
        if want_idr && !keyframe {
            // 捨てられた. 次のフレームを IDR にする
            force_idr.store(true, Ordering::Relaxed);
        }
        if nals.is_empty() {
            continue;
        }
        if keyframe {
            update_info(&rendition, &nals, &mut sps);
        }
        rendition.track.send(VideoFrame::new(pic.pts_us, pic.dts_us, keyframe, Bytes::from(data), pic.arrival));
        let delay = pic.arrival.elapsed();
        m.frames += 1;
        m.total += 1;
        m.delay_sum += delay;
        m.delay_max = m.delay_max.max(delay);
        let el = m.since.elapsed();
        if el >= Duration::from_secs(2) {
            let st = TranscodeStatus {
                active: true,
                frames: m.total,
                fps: (m.frames as f64 / el.as_secs_f64() * 10.0).round() as f32 / 10.0,
                delay_ms: (m.delay_sum.as_secs_f64() * 1000.0 / m.frames as f64 * 10.0).round() as f32 / 10.0,
                delay_max_ms: (m.delay_max.as_secs_f64() * 10000.0).round() as f32 / 10.0,
            };
            if m.log_since.elapsed() >= Duration::from_secs(10) {
                tracing::info!(
                    "ABR {name}: {id} {}x{} {:.1}fps、変換の遅れ 平均 {:.1}ms・最大 {:.1}ms(受け取りから)",
                    width,
                    height,
                    st.fps,
                    st.delay_ms,
                    st.delay_max_ms
                );
                m.log_since = Instant::now();
            }
            *rendition.transcode.lock() = Some(st);
            (m.since, m.frames, m.delay_sum, m.delay_max) = (Instant::now(), 0, Duration::ZERO, Duration::ZERO);
        }
    }
    if let Some(st) = rendition.transcode.lock().as_mut() {
        st.active = false;
        st.fps = 0.0;
    }
}

/// IDR の SPS からプロファイル(`avc1.PPCCLL`)を読み、SPS・PPS を Track の情報に入れる
fn update_info(rendition: &Rendition, nals: &[&[u8]], last: &mut Option<Vec<u8>>) {
    let sps = nals.iter().find(|n| h264::nal_type(n) == h264::NAL_SPS);
    let pps = nals.iter().find(|n| h264::nal_type(n) == h264::NAL_PPS);
    let (Some(sps), Some(pps)) = (sps, pps) else { return };
    if last.as_deref() == Some(*sps) {
        return;
    }
    *last = Some(sps.to_vec());
    let mut info = rendition.track.info();
    if let Ok(i) = h264::parse_sps(sps) {
        info.codec = i.codec;
    }
    info.config = Some(Bytes::from(h264::annexb([*sps, *pps])));
    rendition.track.set_info(info);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn info(width: u32, height: u32, kbps: u32) -> TrackInfo {
        TrackInfo { width, height, bitrate_kbps: kbps, ..Default::default() }
    }

    #[test]
    fn plan_ladder() {
        let ladder = crate::config::AbrConfig::default().renditions;
        let ids = |p: Vec<Plan>| p.into_iter().map(|p| (p.id, p.width, p.height, p.kbps)).collect::<Vec<_>>();
        // 16:9 は設定のまま(測る前)
        assert_eq!(
            ids(plan(&info(1920, 1080, 0), &ladder)),
            [("720p".into(), 1280, 720, 2500), ("480p".into(), 854, 480, 1200), ("360p".into(), 640, 360, 600)]
        );
        // 4:3 は画素が少ないぶん下げる
        assert_eq!(ids(plan(&info(1440, 1080, 0), &ladder))[0], ("720p".into(), 960, 720, 1875));
        // source より重くしない
        assert_eq!(ids(plan(&info(1920, 1080, 1000), &ladder))[0].3, 1000);
        // 元以上の段は作らない
        assert_eq!(ids(plan(&info(854, 480, 0), &ladder)).len(), 1);
        assert!(plan(&info(640, 360, 0), &ladder).is_empty());
    }
}
