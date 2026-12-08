//! 画面・ウィンドウの取り込み(docs/03-media-engine.md の「画面の取り込み」).
//!
//! OS のストリーミング API で、画面が変わったときにフレームを受け取る.
//! - macOS: ScreenCaptureKit(`SCStream`)
//! - Windows: Windows.Graphics.Capture
//! - Linux (Wayland): xdg-desktop-portal の ScreenCast + PipeWire(対象は OS のダイアログで選ぶ)
//!
//! API が使えない環境(古い OS、X11 など)では、xcap で一定間隔ごとに撮る方式に戻る.
//! どの方式でも、変化がない間は最後のフレームを 1 秒ごとに送り直す(新しい相手がキーフレームを受け取れるように).

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "macos")]
mod macos;
#[cfg(windows)]
mod windows;

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow};

use super::capture::FrameFn;

/// 画面収録が許可されているか. macOS では許可がないと、ほかのアプリのウィンドウが一覧に出ず、取り込めない.
/// ask が真で許可がなければ、OS に許可を求める. ほかの OS では常に真
pub fn screen_capture_allowed(ask: bool) -> bool {
    #[cfg(target_os = "macos")]
    return macos::allowed(ask);
    #[cfg(not(target_os = "macos"))]
    {
        let _ = ask;
        true
    }
}

/// 取り込んだフレーム(RGBA、行の詰め物なし)
pub(crate) struct RawFrame {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
    /// OS が画面を取り込んだ時刻
    pub at: Instant,
}

/// 取り込む対象
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum Target {
    /// 画面全体. region はその範囲だけ(画面の一覧と同じ単位)
    Screen {
        monitor: u32,
        region: Option<[u32; 4]>,
    },
    Window {
        id: u32,
    },
}

/// OS の取り込みに渡す条件
#[derive(Debug, Clone, Copy)]
pub(crate) struct Request {
    pub target: Target,
    pub fps: u32,
    /// 出力の最大の大きさ(OS が縮小できる場合だけ使う)
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    pub max: (u32, u32),
}

/// OS の取り込みの開始結果. drop すると取り込みが止まる
pub(crate) struct Stream {
    pub _inner: Box<dyn std::any::Any>,
    /// 範囲(region)を OS 側で切り抜いたか. false なら受け取った後に切り抜く
    pub cropped: bool,
    /// ログに出す方式の名前
    pub name: &'static str,
}

/// フレームの受け渡し(取り込みのスレッド → 送信側). 詰まったら新しいフレームを捨てる
pub(crate) type Sink = crossbeam_channel::Sender<RawFrame>;

/// 変化がない間に、最後のフレームを送り直す間隔
const REPEAT: Duration = Duration::from_secs(1);

/// 取り込みのフレームレートを 10 秒ごとにログに出す(性能の確認用. RUST_LOG=tsumami_engine=debug)
struct RateLog {
    frames: u32,
    since: Instant,
}

impl RateLog {
    fn new() -> Self {
        RateLog { frames: 0, since: Instant::now() }
    }
    fn tick(&mut self) {
        self.frames += 1;
        let el = self.since.elapsed();
        if el >= Duration::from_secs(10) {
            tracing::debug!("画面の取り込み: {:.1} fps", self.frames as f64 / el.as_secs_f64());
            *self = RateLog::new();
        }
    }
}

/// 画面・ウィンドウを取り込む(取り込みのスレッドで呼ぶ. stop が立つまで戻らない)
pub(crate) fn run(
    target: Target,
    fps: u32,
    max: (u32, u32),
    stop: &AtomicBool,
    on_frame: &mut FrameFn,
    ok: &std::sync::mpsc::Sender<Result<()>>,
) -> Result<()> {
    let (tx, rx) = crossbeam_channel::bounded::<RawFrame>(2);
    let req = Request { target, fps, max };
    let stream = match open(&req, tx) {
        Ok(Some(s)) => s,
        Ok(None) => return run_polling(target, fps, stop, on_frame, ok),
        Err(e) => return Err(e),
    };
    tracing::info!("画面の取り込み: {}({target:?}、{fps}fps まで)", stream.name);
    let _ = ok.send(Ok(()));
    let crop = match (target, stream.cropped) {
        (Target::Screen { monitor, region: Some(r) }, false) => monitor_size(monitor).map(|size| (r, size)),
        _ => None,
    };
    let period = Duration::from_secs_f64(1.0 / fps.max(1) as f64);
    let mut last: Option<RawFrame> = None;
    let mut sent = Instant::now() - period;
    let mut rate = RateLog::new();
    while !stop.load(Ordering::Relaxed) {
        match rx.recv_timeout(Duration::from_millis(100)) {
            Ok(f) => {
                // 指定より速く届いたものは間引く(OS 側で間隔を指定できない場合)
                if f.at.saturating_duration_since(sent) < period.mul_f64(0.8) {
                    continue;
                }
                let f = match crop {
                    Some((r, size)) => crop_frame(f, r, size),
                    None => f,
                };
                sent = f.at;
                rate.tick();
                on_frame(f.width, f.height, f.rgba.clone(), f.at);
                last = Some(f);
            }
            Err(crossbeam_channel::RecvTimeoutError::Timeout) => {
                if let Some(f) = last.as_ref().filter(|_| sent.elapsed() >= REPEAT) {
                    sent = Instant::now();
                    on_frame(f.width, f.height, f.rgba.clone(), sent);
                }
            }
            Err(crossbeam_channel::RecvTimeoutError::Disconnected) => {
                return Err(anyhow!("画面の取り込みが終わりました(共有が止められたか、対象が閉じられました)"));
            }
        }
    }
    drop(stream);
    Ok(())
}

/// OS の取り込みを始める. 使えない環境なら None
fn open(req: &Request, sink: Sink) -> Result<Option<Stream>> {
    if std::env::var_os("TSUMAMI_CAPTURE_POLL").is_some() {
        return Ok(None);
    }
    #[cfg(target_os = "macos")]
    return macos::open(req, sink);
    #[cfg(windows)]
    return windows::open(req, sink);
    #[cfg(target_os = "linux")]
    return linux::open(req, sink);
    #[allow(unreachable_code)]
    {
        let _ = (req, sink);
        Ok(None)
    }
}

/// 画面の大きさ(画面の一覧と同じ単位)
fn monitor_size(monitor: u32) -> Option<(u32, u32)> {
    let m = xcap::Monitor::all().ok()?.into_iter().find(|m| m.id().ok() == Some(monitor))?;
    Some((m.width().ok()?, m.height().ok()?))
}

/// 範囲 r(画面の一覧の単位. 画面全体の大きさは size)を、フレームの画素に直して切り抜く
fn crop_frame(f: RawFrame, r: [u32; 4], size: (u32, u32)) -> RawFrame {
    let sx = f.width as f64 / size.0.max(1) as f64;
    let sy = f.height as f64 / size.1.max(1) as f64;
    let x = ((r[0] as f64 * sx) as u32).min(f.width.saturating_sub(2));
    let y = ((r[1] as f64 * sy) as u32).min(f.height.saturating_sub(2));
    let w = ((r[2] as f64 * sx) as u32).clamp(2, f.width - x);
    let h = ((r[3] as f64 * sy) as u32).clamp(2, f.height - y);
    let mut rgba = Vec::with_capacity((w * h * 4) as usize);
    for row in y..y + h {
        let s = ((row * f.width + x) * 4) as usize;
        rgba.extend_from_slice(&f.rgba[s..s + (w * 4) as usize]);
    }
    RawFrame { width: w, height: h, rgba, at: f.at }
}

/// 画素の並び
#[allow(dead_code)]
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum Layout {
    Bgra,
    Rgba,
}

/// 行の詰め物(stride)を除き、RGBA(不透明)に並べ替える
#[allow(dead_code)]
pub(crate) fn to_rgba(width: usize, height: usize, stride: usize, data: &[u8], layout: Layout) -> Vec<u8> {
    let row = width * 4;
    let mut out = vec![0u8; row * height];
    for (y, dst) in out.chunks_exact_mut(row).enumerate() {
        let src = &data[y * stride..y * stride + row];
        match layout {
            Layout::Bgra => {
                for (d, s) in dst.chunks_exact_mut(4).zip(src.chunks_exact(4)) {
                    d.copy_from_slice(&[s[2], s[1], s[0], 255]);
                }
            }
            Layout::Rgba => {
                for (d, s) in dst.chunks_exact_mut(4).zip(src.chunks_exact(4)) {
                    d.copy_from_slice(&[s[0], s[1], s[2], 255]);
                }
            }
        }
    }
    out
}

/// (w, h) を、縦横比を保って max に収まる大きさにする(OS 側で縮小するとき)
#[allow(dead_code)]
pub(crate) fn fit(w: f64, h: f64, max: (u32, u32)) -> (usize, usize) {
    let s = (max.0 as f64 / w).min(max.1 as f64 / h).min(1.0);
    (((w * s) as usize).max(2) & !1, ((h * s) as usize).max(2) & !1)
}

/// xcap で一定間隔ごとに撮る(OS のストリーミング API が使えない環境)
fn run_polling(
    target: Target,
    fps: u32,
    stop: &AtomicBool,
    on_frame: &mut FrameFn,
    ok: &std::sync::mpsc::Sender<Result<()>>,
) -> Result<()> {
    tracing::info!("画面の取り込み: xcap で一定間隔ごとに撮ります({target:?}、{fps}fps)");
    let period = Duration::from_secs_f64(1.0 / fps.max(1) as f64);
    let mut rate = RateLog::new();
    let mut pace = |start: Instant| {
        rate.tick();
        if let Some(rest) = period.checked_sub(start.elapsed()) {
            std::thread::sleep(rest);
        }
    };
    match target {
        Target::Screen { monitor, region } => {
            let m = xcap::Monitor::all()?
                .into_iter()
                .find(|m| m.id().ok() == Some(monitor))
                .ok_or_else(|| anyhow!("画面が見つかりません: {monitor}"))?;
            // 1 枚撮れるか確かめる(権限がないとここで失敗する)
            m.capture_image().context("画面を取り込めません(画面収録の許可を確認してください)")?;
            let _ = ok.send(Ok(()));
            while !stop.load(Ordering::Relaxed) {
                let start = Instant::now();
                let img = match region {
                    Some([x, y, w, h]) => m.capture_region(x, y, w, h),
                    None => m.capture_image(),
                };
                match img {
                    Ok(img) => {
                        let (w, h) = (img.width(), img.height());
                        on_frame(w, h, img.into_raw(), start);
                    }
                    Err(e) => tracing::debug!("画面を取り込めません: {e}"),
                }
                pace(start);
            }
        }
        Target::Window { id } => {
            let find = || xcap::Window::all().ok()?.into_iter().find(|w| w.id().ok() == Some(id));
            let w = find().ok_or_else(|| anyhow!("ウィンドウが見つかりません: {id}"))?;
            w.capture_image().context("ウィンドウを取り込めません(画面収録の許可を確認してください)")?;
            let _ = ok.send(Ok(()));
            while !stop.load(Ordering::Relaxed) {
                let start = Instant::now();
                match w.capture_image() {
                    Ok(img) => {
                        let (iw, ih) = (img.width(), img.height());
                        on_frame(iw, ih, img.into_raw(), start);
                    }
                    Err(e) => {
                        tracing::debug!("ウィンドウを取り込めません: {e}");
                        if find().is_none() {
                            return Err(anyhow!("ウィンドウが閉じられました"));
                        }
                    }
                }
                pace(start);
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rgba_from_bgra_with_stride() {
        // 2x2、1 行 12 バイト(詰め物 4 バイト)
        let data = [1, 2, 3, 0, 4, 5, 6, 0, 9, 9, 9, 9, 7, 8, 9, 0, 10, 11, 12, 0, 9, 9, 9, 9];
        let out = to_rgba(2, 2, 12, &data, Layout::Bgra);
        assert_eq!(out, vec![3, 2, 1, 255, 6, 5, 4, 255, 9, 8, 7, 255, 12, 11, 10, 255]);
    }

    #[test]
    fn crop_scales_region() {
        // 画面の一覧では 100x50、フレームは 200x100(2 倍)
        let (w, h) = (200u32, 100u32);
        let rgba: Vec<u8> = (0..w * h).flat_map(|i| [(i % w) as u8, (i / w) as u8, 0, 255]).collect();
        let f = crop_frame(RawFrame { width: w, height: h, rgba, at: Instant::now() }, [10, 5, 20, 10], (100, 50));
        assert_eq!((f.width, f.height), (40, 20));
        assert_eq!(&f.rgba[..4], &[20, 10, 0, 255]);
    }

    #[test]
    fn fit_keeps_aspect() {
        assert_eq!(fit(3024.0, 1964.0, (1280, 720)), (1108, 720));
        assert_eq!(fit(800.0, 600.0, (1280, 720)), (800, 600));
    }
}
