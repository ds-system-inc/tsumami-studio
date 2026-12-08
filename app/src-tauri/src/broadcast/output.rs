//! 配信の送り先. 送り先ごとに、合成した映像を自分の解像度・フレームレートに縮めて H.264 にし、
//! 配信バスの音声を自分のビットレートで符号化して送る.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use crossbeam_channel::Receiver;
use tsumami_broadcast::rtmp::Rtmp;
use tsumami_broadcast::whip::Whip;
use tsumami_engine::audio::TapFrame;
use tsumami_engine::video::H264Encoder;
use tsumami_renderer::{Canvas, Frame, Rect};

use super::OutputConfig;
use super::health::{EncStats, ServerView};
use crate::SharedApp;

pub enum Out {
    Whip(Whip),
    Rtmp(Rtmp),
}

/// 送り先に接続する
pub async fn open(o: &OutputConfig) -> Result<Out> {
    Ok(match o.kind.as_str() {
        "whip" => {
            let token = Some(o.key.clone()).filter(|k| !k.is_empty());
            Out::Whip(Whip::connect(&o.url, token).await?)
        }
        _ => {
            let ff = tsumami_deps::ffmpeg().context("RTMP 配信には FFmpeg が必要です")?;
            let url =
                if o.key.is_empty() { o.url.clone() } else { format!("{}/{}", o.url.trim_end_matches('/'), o.key) };
            Out::Rtmp(Rtmp::start(&ff, &url, o.width, o.height, o.audio_kbps)?)
        }
    })
}

pub struct OutputRun {
    /// 実際の設定(解像度・フレームレートは決まった値)
    pub cfg: OutputConfig,
    out: Arc<Out>,
    stop: Arc<AtomicBool>,
    threads: Vec<std::thread::JoinHandle<()>>,
    /// 送った映像のバイト数と、数え始めた時刻(送っている量の表示用)
    sent: Arc<AtomicU64>,
    since: parking_lot::Mutex<(Instant, u64)>,
    /// 符号化の様子(映像のスレッドが 2 秒ごとに書く)
    pub enc: Arc<parking_lot::Mutex<EncStats>>,
    /// サーバーから見た状態(状態を読むスレッドが 2 秒ごとに書く)
    pub server: Arc<parking_lot::Mutex<ServerView>>,
}

impl OutputRun {
    pub fn spawn(state: &SharedApp, cfg: OutputConfig, out: Out, frames: Receiver<Frame>) -> Result<OutputRun> {
        let out = Arc::new(out);
        let stop = Arc::new(AtomicBool::new(false));
        let sent = Arc::new(AtomicU64::new(0));
        let enc = Arc::new(parking_lot::Mutex::new(EncStats {
            target_kbps: cfg.bitrate_kbps,
            target_fps: cfg.fps,
            ..Default::default()
        }));
        let url = tsumami_broadcast::status::status_url(&cfg.kind, &cfg.url, &cfg.status_url);
        let server = Arc::new(parking_lot::Mutex::new(ServerView { known: url.is_some(), ..Default::default() }));
        let mut threads = vec![];
        {
            let (cfg, out, stop, sent, enc) = (cfg.clone(), out.clone(), stop.clone(), sent.clone(), enc.clone());
            threads.push(
                std::thread::Builder::new()
                    .name("broadcast-video".into())
                    .spawn(move || video(cfg, &out, &stop, &sent, &enc, frames))?,
            );
        }
        if let Some(url) = url {
            // 鍵は送り先と同じホストにだけ渡す(状態の URL を別のホストにしたときに漏らさない)
            let key = if same_host(&url, &cfg.url) { cfg.key.clone() } else { String::new() };
            let (stop, server) = (stop.clone(), server.clone());
            threads.push(
                std::thread::Builder::new()
                    .name("broadcast-health".into())
                    .spawn(move || poll_server(&url, &key, &stop, &server))?,
            );
        }
        {
            let rx = state.audio.subscribe();
            let (kbps, out, stop) = (cfg.audio_kbps, out.clone(), stop.clone());
            threads.push(
                std::thread::Builder::new()
                    .name("broadcast-audio".into())
                    .spawn(move || audio(kbps, &out, &stop, rx))?,
            );
        }
        Ok(OutputRun {
            cfg,
            out,
            stop,
            threads,
            sent,
            since: parking_lot::Mutex::new((Instant::now(), 0)),
            enc,
            server,
        })
    }

    pub fn state(&self) -> String {
        match self.out.as_ref() {
            Out::Whip(w) => w.status.lock().clone(),
            Out::Rtmp(r) => (if r.is_alive() { "live" } else { "closed" }).into(),
        }
    }

    /// 送る順番を待っているフレームの数(WHIP だけ)と、WHIP の接続の様子
    pub fn whip(&self) -> Option<(usize, tsumami_broadcast::whip::WhipStats)> {
        match self.out.as_ref() {
            Out::Whip(w) => Some((w.queued(), w.stats.lock().clone())),
            Out::Rtmp(_) => None,
        }
    }

    /// 前に呼んでからの、送った映像の量(kbps)
    pub fn sent_kbps(&self) -> f64 {
        let mut g = self.since.lock();
        let now = self.sent.load(Ordering::Relaxed);
        let dt = g.0.elapsed().as_secs_f64();
        if dt < 0.5 {
            return 0.0;
        }
        let kbps = (now - g.1) as f64 * 8.0 / 1000.0 / dt;
        *g = (Instant::now(), now);
        kbps
    }

    pub fn stop(self) {
        self.stop.store(true, Ordering::Relaxed);
        for t in self.threads {
            let _ = t.join();
        }
        // out の最後の参照が消えると閉じる(WHIP は DELETE、RTMP は FFmpeg を終える)
    }
}

/// サーバーから自分の配信の状態を 2 秒ごとに読む(配信している間だけ)
/// 2 つの URL のホストが同じか(大文字・小文字は区別しない)
fn same_host(a: &str, b: &str) -> bool {
    let host = |u: &str| url::Url::parse(u).ok().and_then(|u| u.host_str().map(str::to_ascii_lowercase));
    host(a).is_some_and(|h| Some(h) == host(b))
}

fn poll_server(url: &str, key: &str, stop: &AtomicBool, server: &parking_lot::Mutex<ServerView>) {
    let agent = tsumami_broadcast::status::agent();
    while !stop.load(Ordering::Relaxed) {
        let r = tsumami_broadcast::status::fetch_with(&agent, url, Some(key)).map_err(|e| format!("{e:#}"));
        server.lock().update(r);
        for _ in 0..20 {
            if stop.load(Ordering::Relaxed) {
                return;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }
}

fn video(
    cfg: OutputConfig,
    out: &Out,
    stop: &AtomicBool,
    sent: &AtomicU64,
    stats: &parking_lot::Mutex<EncStats>,
    frames: Receiver<Frame>,
) {
    let (w, h) = (cfg.width, cfg.height);
    let period = Duration::from_secs_f64(1.0 / cfg.fps.max(1) as f64);
    let mut enc = match H264Encoder::new(w, h, cfg.bitrate_kbps * 1000, cfg.fps as f32, false) {
        Ok(e) => e,
        Err(e) => {
            tracing::error!("配信の映像を符号化できません: {e:#}");
            return;
        }
    };
    let start = Instant::now();
    let mut next = Instant::now();
    let mut last_key = Instant::now();
    let (mut count, mut busy, mut report) = (0u32, Duration::ZERO, Instant::now());
    // 状態の表示用(2 秒ごと)
    let (mut w_count, mut w_busy, mut w_max, mut w_bytes, mut w_dropped, mut w_start) =
        (0u32, Duration::ZERO, Duration::ZERO, 0u64, 0u64, Instant::now());
    while !stop.load(Ordering::Relaxed) {
        let Ok(f) = frames.recv_timeout(Duration::from_millis(100)) else { continue };
        // 合成より低いフレームレートの送り先は、間引く(少し早く届いたものは使う)
        let now = Instant::now();
        if now + period / 4 < next {
            continue;
        }
        next = (next + period).max(now.checked_sub(period).unwrap_or(now));
        // 途中から見る人のために、2 秒ごとにキーフレーム. WHIP の受け手(PLI・FIR)に求められたときも
        let asked = matches!(out, Out::Whip(wh) if wh.take_keyframe_request());
        if asked || last_key.elapsed() >= Duration::from_secs(2) {
            enc.force_keyframe();
            last_key = Instant::now();
        }
        let data = if (f.width, f.height) == (w, h) {
            enc.encode(&f.rgba)
        } else {
            let mut c = Canvas::new(w, h, [0, 0, 0, 255]);
            c.draw(&f, Rect { x: 0.0, y: 0.0, w: f.width as f32, h: f.height as f32 }, 0, 0, w, h);
            enc.encode(&c.rgba)
        };
        count += 1;
        let took = now.elapsed();
        busy += took;
        (w_count, w_busy, w_max) = (w_count + 1, w_busy + took, w_max.max(took));
        match &data {
            Ok(d) if d.is_empty() => w_dropped += 1,
            Ok(d) => w_bytes += d.len() as u64,
            Err(_) => {}
        }
        let el = w_start.elapsed();
        if el >= Duration::from_secs(2) {
            let secs = el.as_secs_f64();
            let mut g = stats.lock();
            g.out_kbps = w_bytes as f64 * 8.0 / 1000.0 / secs;
            g.out_fps = (w_count as u64 - w_dropped) as f64 / secs;
            g.encode_ms = w_busy.as_secs_f64() * 1000.0 / w_count.max(1) as f64;
            g.encode_max_ms = w_max.as_secs_f64() * 1000.0;
            g.dropped += w_dropped;
            g.dropped_recent = w_dropped;
            drop(g);
            (w_count, w_busy, w_max, w_bytes, w_dropped, w_start) =
                (0, Duration::ZERO, Duration::ZERO, 0, 0, Instant::now());
        }
        if report.elapsed() >= Duration::from_secs(10) {
            let per = busy.as_secs_f64() * 1000.0 / count.max(1) as f64;
            let fps = count as f64 / report.elapsed().as_secs_f64();
            tracing::debug!("配信 {}: {fps:.1} fps、符号化 1 枚 {per:.1} ms", super::redact_url(&cfg.url));
            (count, busy, report) = (0, Duration::ZERO, Instant::now());
        }
        let Ok(data) = data else { continue };
        if data.is_empty() {
            continue;
        }
        sent.fetch_add(data.len() as u64, Ordering::Relaxed);
        match out {
            Out::Whip(wh) => wh.send_video(start.elapsed().as_micros() as u64 * 90 / 1000, Arc::from(data)),
            Out::Rtmp(r) => r.send_video(&data),
        }
    }
}

fn audio(kbps: u32, out: &Out, stop: &AtomicBool, rx: Receiver<TapFrame>) {
    let mut opus = match out {
        Out::Whip(_) => opus::Encoder::new(48_000, opus::Channels::Stereo, opus::Application::Audio).ok(),
        Out::Rtmp(_) => None,
    };
    if let Some(o) = opus.as_mut() {
        let _ = o.set_bitrate(opus::Bitrate::Bits(kbps as i32 * 1000));
    }
    let mut buf = vec![0u8; 4000];
    let mut rtp = 0u64;
    while !stop.load(Ordering::Relaxed) {
        let Ok(f) = rx.recv_timeout(Duration::from_millis(100)) else { continue };
        let TapFrame::Program { samples, .. } = f else { continue };
        rtp += 480;
        match out {
            Out::Rtmp(r) => r.send_audio(&samples),
            Out::Whip(w) => {
                if let Some(Ok(n)) = opus.as_mut().map(|e| e.encode_float(&samples, &mut buf)) {
                    w.send_audio(rtp, Arc::from(&buf[..n]));
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 状態の URL が送り先と別のホストなら、鍵を渡さない
    #[test]
    fn 鍵を渡すホスト() {
        assert!(same_host("https://Live.example.com/whip/main/status", "https://live.example.com/whip/main"));
        assert!(same_host("https://live.example.com:8443/x/status", "rtmp://live.example.com/live"));
        assert!(!same_host("https://evil.example.net/status", "https://live.example.com/whip/main"));
        assert!(!same_host("not a url", "https://live.example.com/"));
    }
}
