//! 映像の取り込み: カメラ(nokhwa)、画面全体・範囲・ウィンドウ(OS のストリーミング API. [`super::screen`])、テストパターン.
//!
//! 取り込みは専用のスレッドで行い、フレーム(RGBA)ができるたびに `on_frame` を呼ぶ.
//! 画面・ウィンドウの一覧は xcap で作る(ID は OS の画面 ID・ウィンドウ ID).

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow};

use super::screen;
use serde::{Deserialize, Serialize};

/// 取り込む対象
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum CaptureSource {
    Camera {
        index: u32,
    },
    /// 画面全体. region を指定すると、その範囲だけ(画面の画素で)
    Screen {
        monitor: u32,
        region: Option<[u32; 4]>,
    },
    Window {
        id: u32,
    },
    TestPattern,
}

impl CaptureSource {
    pub fn is_screen(&self) -> bool {
        matches!(self, CaptureSource::Screen { .. } | CaptureSource::Window { .. })
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct Target {
    pub id: u32,
    pub name: String,
    pub width: u32,
    pub height: u32,
}

pub fn list_cameras() -> Vec<Target> {
    match nokhwa::query(nokhwa::utils::ApiBackend::Auto) {
        Ok(v) => v
            .into_iter()
            .enumerate()
            .map(|(i, c)| Target {
                id: match c.index() {
                    nokhwa::utils::CameraIndex::Index(n) => *n,
                    _ => i as u32,
                },
                name: c.human_name(),
                width: 0,
                height: 0,
            })
            .collect(),
        Err(e) => {
            tracing::warn!("カメラの一覧を取れません: {e}");
            vec![]
        }
    }
}

pub fn list_screens() -> Vec<Target> {
    xcap::Monitor::all()
        .unwrap_or_default()
        .into_iter()
        .filter_map(|m| {
            Some(Target {
                id: m.id().ok()?,
                name: m.friendly_name().or_else(|_| m.name()).unwrap_or_default(),
                width: m.width().ok()?,
                height: m.height().ok()?,
            })
        })
        .collect()
}

pub fn list_windows() -> Vec<Target> {
    xcap::Window::all()
        .unwrap_or_default()
        .into_iter()
        .filter(|w| !w.is_minimized().unwrap_or(true))
        .filter_map(|w| {
            let title = w.title().unwrap_or_default();
            let app = w.app_name().unwrap_or_default();
            if title.is_empty() && app.is_empty() {
                return None;
            }
            let (width, height) = (w.width().ok()?, w.height().ok()?);
            if width < 50 || height < 50 {
                return None;
            }
            Some(Target {
                id: w.id().ok()?,
                name: if title.is_empty() { app } else { format!("{app} — {title}") },
                width,
                height,
            })
        })
        .collect()
}

/// フレームを受け取る関数: (幅, 高さ, RGBA, 取り込んだ時刻)
pub type FrameFn = Box<dyn FnMut(u32, u32, Vec<u8>, Instant) + Send>;

/// 取り込みが途中で止まったとき(共有していたウィンドウが閉じた・カメラが外れたなど)に呼ぶ関数
pub type EndFn = Box<dyn FnOnce() + Send>;

/// 取り込み中のスレッド. drop すると止まる
pub struct Capturer {
    stop: Arc<AtomicBool>,
}

impl Drop for Capturer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

impl Capturer {
    /// 取り込みを始める. fps は上限(画面は変化がなければ減る)、max は OS 側で縮小できる場合の出力の最大の大きさ.
    /// 始めたあとに取り込みが止まったら on_end を呼ぶ(drop で止めたときは呼ばない)
    pub fn start(
        source: CaptureSource,
        fps: u32,
        max: (u32, u32),
        mut on_frame: FrameFn,
        on_end: Option<EndFn>,
    ) -> Result<Capturer> {
        let stop = Arc::new(AtomicBool::new(false));
        let st = stop.clone();
        let screen = source.is_screen();
        let period = Duration::from_secs_f64(1.0 / fps.max(1) as f64);
        // 開けるかどうかを先に確かめる(エラーを呼び出し元に返すため)
        let (ok_tx, ok_rx) = std::sync::mpsc::channel::<Result<()>>();
        std::thread::Builder::new().name("video-capture".into()).spawn(move || {
            let r = match &source {
                CaptureSource::Camera { index } => run_camera(*index, period, &st, &mut on_frame, &ok_tx),
                CaptureSource::Screen { monitor, region } => screen::run(
                    screen::Target::Screen { monitor: *monitor, region: *region },
                    fps,
                    max,
                    &st,
                    &mut on_frame,
                    &ok_tx,
                ),
                CaptureSource::Window { id } => {
                    screen::run(screen::Target::Window { id: *id }, fps, max, &st, &mut on_frame, &ok_tx)
                }
                CaptureSource::TestPattern => {
                    let _ = ok_tx.send(Ok(()));
                    run_pattern(period, &st, &mut on_frame);
                    Ok(())
                }
            };
            if let Err(e) = r {
                tracing::warn!("映像の取り込みが止まりました: {e:#}");
                // 始めたあと(待っている呼び出し元がもういない)なら、止まったことを知らせる
                if ok_tx.send(Err(e)).is_err()
                    && !st.load(Ordering::Relaxed)
                    && let Some(f) = on_end
                {
                    f();
                }
            }
        })?;
        // 画面は OS のダイアログで選ぶことがある(Linux の portal)ので長めに待つ
        let wait = Duration::from_secs(if screen { 120 } else { 10 });
        ok_rx.recv_timeout(wait).map_err(|_| anyhow!("取り込みを始められません(タイムアウト)"))??;
        Ok(Capturer { stop })
    }
}

fn pace(start: Instant, period: Duration) {
    if let Some(rest) = period.checked_sub(start.elapsed()) {
        std::thread::sleep(rest);
    }
}

fn run_camera(
    index: u32,
    period: Duration,
    stop: &AtomicBool,
    on_frame: &mut FrameFn,
    ok: &std::sync::mpsc::Sender<Result<()>>,
) -> Result<()> {
    use nokhwa::pixel_format::RgbAFormat;
    use nokhwa::utils::{CameraIndex, RequestedFormat, RequestedFormatType};
    #[cfg(target_os = "macos")]
    {
        // macOS: カメラの利用の許可を確かめる
        if !nokhwa::nokhwa_check() {
            let (tx, rx) = std::sync::mpsc::channel();
            nokhwa::nokhwa_initialize(move |granted| {
                let _ = tx.send(granted);
            });
            if !rx.recv_timeout(Duration::from_secs(30)).unwrap_or(false) {
                return Err(anyhow!("カメラの利用が許可されていません"));
            }
        }
    }
    let req = RequestedFormat::new::<RgbAFormat>(RequestedFormatType::AbsoluteHighestFrameRate);
    let mut cam = nokhwa::Camera::new(CameraIndex::Index(index), req).context("カメラを開けません")?;
    cam.open_stream().context("カメラの映像を受け取れません")?;
    let _ = ok.send(Ok(()));
    while !stop.load(Ordering::Relaxed) {
        let start = Instant::now();
        let buf = cam.frame().context("カメラのフレームを読めません")?;
        let img = buf.decode_image::<RgbAFormat>().context("カメラのフレームを変換できません")?;
        let (w, h) = (img.width(), img.height());
        on_frame(w, h, img.into_raw(), start);
        pace(start, period);
    }
    let _ = cam.stop_stream();
    Ok(())
}

/// 7 セグメントの数字の、点灯する部分(a〜g)
const SEGMENTS: [u8; 10] = [0x3f, 0x06, 0x5b, 0x4f, 0x66, 0x6d, 0x7d, 0x07, 0x7f, 0x6f];

/// 時計(UNIX 時刻の 1 分の中の秒とミリ秒. `SS.mmm`)を 7 セグメントで左上に描く(遅延を目で測るため)
fn draw_clock(img: &mut [u8], w: u32) {
    let ms =
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_millis() % 60_000;
    let digits = [ms / 10_000, ms / 1000 % 10, 10, ms / 100 % 10, ms / 10 % 10, ms % 10];
    let (dw, dh, t, gap) = (20u32, 36u32, 5u32, 8u32);
    let mut rect = |x0: u32, y0: u32, rw: u32, rh: u32, c: u8| {
        for y in y0..y0 + rh {
            for x in x0..(x0 + rw).min(w) {
                let i = ((y * w + x) * 4) as usize;
                img[i..i + 4].copy_from_slice(&[c, c, c, 255]);
            }
        }
    };
    rect(0, 0, 6 * (dw + gap) + gap, dh + 2 * gap, 0);
    for (k, &d) in digits.iter().enumerate() {
        let x = gap + k as u32 * (dw + gap);
        let y = gap;
        if d == 10 {
            rect(x + dw / 2 - t / 2, y + dh - t, t, t, 255);
            continue;
        }
        let m = SEGMENTS[d as usize];
        let h2 = dh / 2;
        let segs = [
            (x, y, dw, t),
            (x + dw - t, y, t, h2),
            (x + dw - t, y + h2, t, h2),
            (x, y + dh - t, dw, t),
            (x, y + h2, t, h2),
            (x, y, t, h2),
            (x, y + h2 - t / 2, dw, t),
        ];
        for (i, &(sx, sy, sw, sh)) in segs.iter().enumerate() {
            if m & (1 << i) != 0 {
                rect(sx, sy, sw, sh, 255);
            }
        }
    }
}

/// テストパターン(カメラのない環境での確認用): 色の帯と、時刻とともに動く白い縦線、左上に時計(秒.ミリ秒)
fn run_pattern(period: Duration, stop: &AtomicBool, on_frame: &mut FrameFn) {
    let (w, h) = (640u32, 360u32);
    let t0 = Instant::now();
    while !stop.load(Ordering::Relaxed) {
        let start = Instant::now();
        let t = t0.elapsed().as_secs_f32();
        let line = ((t * 0.5).fract() * w as f32) as u32;
        let mut img = vec![0u8; (w * h * 4) as usize];
        for y in 0..h {
            for x in 0..w {
                let i = ((y * w + x) * 4) as usize;
                let band = (x * 8 / w) as u8;
                let (r, g, b) = if x.abs_diff(line) < 3 {
                    (255, 255, 255)
                } else {
                    [
                        (200, 40, 40),
                        (200, 140, 30),
                        (180, 180, 40),
                        (40, 160, 60),
                        (40, 160, 160),
                        (40, 80, 200),
                        (120, 50, 190),
                        (190, 50, 140),
                    ][band as usize]
                };
                img[i..i + 4].copy_from_slice(&[r, g, b, 255]);
            }
        }
        draw_clock(&mut img, w);
        on_frame(w, h, img, start);
        pace(start, period);
    }
}
