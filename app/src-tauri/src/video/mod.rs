//! 映像の表示(docs/09-video-display.md).
//!
//! UI から映像枠の矩形を受け取り、OS ごとの表示先に wgpu で描く.
//! - macOS / Linux (Wayland): タイルごとの子(子ビュー / サブサーフェス)を、透明な WebView の下に置く.
//!   一番下に、ウィンドウ全体を覆う背景を置く(映像以外の場所が透けないように)
//! - Linux (X11): タイルごとの子ウィンドウを GTK のウィンドウの上に置く(UI を映像の上に重ねられない)
//! - Windows: DirectComposition のタイルごとのビジュアルを、透明な WebView2(子ウィンドウ)の下に置く.
//!   一番下に、ウィンドウ全体を覆う背景を置く

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "macos")]
mod macos;
#[cfg(windows)]
mod windows;
#[cfg(target_os = "linux")]
mod x11;

use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::Result;
use parking_lot::Mutex;
use tauri::{WebviewWindow, WindowEvent};
use tsumami_renderer::{FrameStore, Gpu, Quad, Tile, TileRenderer};

/// 背景の色(UI の --bg と同じ)
pub const CLEAR: wgpu::Color = wgpu::Color { r: 0.090, g: 0.098, b: 0.118, a: 1.0 };

/// 子を使う方式で、あらかじめ作っておくタイルの数
const MAX_CHILDREN: usize = 16;

#[derive(Default)]
pub struct VideoState {
    pub tiles: Vec<Tile>,
    /// 子ごとに割り当てたタイル(タイル ID で固定する. 順番がずれると別の映像が混ざるため)
    pub slots: Vec<Option<Tile>>,
    /// WebView の表示領域の高さ(CSS ピクセル). ビューの高さとの差が上の余白
    pub viewport_h: f32,
    /// ウィンドウの内側の大きさ(物理ピクセル)
    pub size: (u32, u32),
    pub scale: f64,
    /// 子ごとの今のバッファの大きさ(Linux の切り抜きで使う)
    pub buffers: Vec<(u32, u32)>,
    pub fps: f64,
}

pub type SharedVideo = Arc<Mutex<VideoState>>;

/// 映像の表示を始める. setup(メインスレッド)から呼ぶ
pub fn start(window: &WebviewWindow, frames: FrameStore) -> Result<SharedVideo> {
    let size = window.inner_size()?;
    let shared: SharedVideo = Arc::new(Mutex::new(VideoState {
        size: (size.width, size.height),
        scale: window.scale_factor()?,
        ..Default::default()
    }));
    {
        let shared = shared.clone();
        window.on_window_event(move |e| {
            match e {
                WindowEvent::Resized(s) => shared.lock().size = (s.width, s.height),
                WindowEvent::ScaleFactorChanged { scale_factor, new_inner_size, .. } => {
                    let mut st = shared.lock();
                    st.scale = *scale_factor;
                    st.size = (new_inner_size.width, new_inner_size.height);
                }
                _ => (),
            }
            // Windows: 背景の大きさ・タイルの位置をすぐに直す
            #[cfg(windows)]
            {
                let st = shared.lock();
                windows::update_frames(&st.slots, st.viewport_h, st.scale, st.size);
            }
        });
    }
    let instance = wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle());

    #[cfg(target_os = "macos")]
    {
        let (bg, children) = macos::create(&instance, window, MAX_CHILDREN)?;
        let s = shared.clone();
        let reapply = reapplier(window, &shared);
        std::thread::Builder::new()
            .name("video".into())
            .spawn(move || run_children(instance, Some(bg), children, s, frames, false, reapply))?;
    }
    #[cfg(target_os = "linux")]
    {
        let created = if x11::is_x11(window) {
            x11::create(&instance, window, MAX_CHILDREN).map(|c| (None, c))
        } else {
            linux::create(&instance, window, MAX_CHILDREN).map(|(bg, c)| (Some(bg), c))
        };
        match created {
            Ok((bg, children)) => {
                let s = shared.clone();
                let reapply = reapplier(window, &shared);
                std::thread::Builder::new()
                    .name("video".into())
                    .spawn(move || run_children(instance, bg, children, s, frames, true, reapply))?;
            }
            Err(e) => tracing::warn!("映像を表示できません: {e:#}"),
        }
    }
    #[cfg(windows)]
    {
        let (bg, children) = windows::create(&instance, windows::hwnd(window)?, MAX_CHILDREN)?;
        let s = shared.clone();
        let reapply = reapplier(window, &shared);
        std::thread::Builder::new()
            .name("video".into())
            .spawn(move || run_children(instance, Some(bg), children, s, frames, true, reapply))?;
    }
    Ok(shared)
}

/// 表示先の位置・切り抜きを、今のタイルでやり直す関数(描画スレッドから呼ぶ)
fn reapplier(window: &WebviewWindow, shared: &SharedVideo) -> Box<dyn Fn() + Send> {
    use tauri::Manager;
    let app = window.app_handle().clone();
    let shared = shared.clone();
    Box::new(move || {
        let tiles = shared.lock().tiles.clone();
        set_tiles(&app, &shared, tiles);
    })
}

/// UI からタイルが届いた
pub fn set_tiles(app: &tauri::AppHandle, shared: &SharedVideo, tiles: Vec<Tile>) {
    let (slots, viewport_h, scale, buffers, size) = {
        let mut s = shared.lock();
        if s.tiles.len() != tiles.len() {
            tracing::debug!(
                "video: タイル {} 個 {:?}",
                tiles.len(),
                tiles.iter().map(|t| (&t.source, t.cw, t.ch)).collect::<Vec<_>>()
            );
        }
        s.slots = assign_slots(&s.slots, &tiles, MAX_CHILDREN);
        s.tiles = tiles;
        (s.slots.clone(), s.viewport_h, s.scale, s.buffers.clone(), s.size)
    };
    #[cfg(target_os = "macos")]
    {
        let _ = (buffers, size);
        let _ = app.run_on_main_thread(move || macos::update_frames(&slots, viewport_h, scale));
    }
    #[cfg(target_os = "linux")]
    {
        let _ = size;
        let _ = app.run_on_main_thread(move || {
            linux::update_frames(&slots, viewport_h, scale, &buffers);
            x11::update_frames(&slots, viewport_h, scale);
        });
    }
    // Windows: 描画ループを待たずに、このスレッドで反映する
    #[cfg(windows)]
    {
        let _ = (app, buffers);
        windows::update_frames(&slots, viewport_h, scale, size);
    }
}

pub fn set_viewport(app: &tauri::AppHandle, shared: &SharedVideo, height: f32) {
    shared.lock().viewport_h = height;
    // 背景の位置も直す
    let tiles = shared.lock().tiles.clone();
    set_tiles(app, shared, tiles);
}

/// 描画 FPS を数える
struct FpsCounter {
    frames: u32,
    since: Instant,
}

impl FpsCounter {
    fn new() -> Self {
        FpsCounter { frames: 0, since: Instant::now() }
    }
    fn tick(&mut self, shared: &SharedVideo) {
        self.frames += 1;
        let el = self.since.elapsed();
        if el >= Duration::from_secs(1) {
            shared.lock().fps = self.frames as f64 / el.as_secs_f64();
            self.frames = 0;
            self.since = Instant::now();
        }
    }
}

/// 描画ループ. タイルごとの表示先(子ビュー・サブサーフェス・子ウィンドウ・ビジュアル)に描く.
/// `bg`: ウィンドウ全体の背景(X11 にはない).
/// `full_tile`: バッファはタイル全体の大きさで固定し、見えている範囲は合成側で切り抜く(Linux・Windows)
fn run_children(
    instance: wgpu::Instance,
    bg: Option<wgpu::Surface<'static>>,
    surfaces: Vec<wgpu::Surface<'static>>,
    shared: SharedVideo,
    frames: FrameStore,
    full_tile: bool,
    reapply: Box<dyn Fn() + Send>,
) {
    let Some(first) = bg.as_ref().or(surfaces.first()) else { return };
    let gpu = match Gpu::new(instance, first) {
        Ok(g) => g,
        Err(e) => {
            tracing::error!("映像を表示できません: {e:#}");
            return;
        }
    };
    let format = gpu.format_for(first);
    let mut r = TileRenderer::new(&gpu, format);
    let mut configured = vec![(0u32, 0u32); surfaces.len()];
    let mut bg_size = (0u32, 0u32);
    let mut fps = FpsCounter::new();
    let frame = Duration::from_micros(16_667);
    // Windows の合成用スワップチェーンは、垂直同期なし(tearing)に対応しない
    let mode = if cfg!(windows) { wgpu::PresentMode::Fifo } else { wgpu::PresentMode::AutoNoVsync };
    let mut last_bg = Instant::now();
    loop {
        let start = Instant::now();
        let before = configured.clone();
        let mut bg_changed = false;
        let (slots, scale, size) = {
            let s = shared.lock();
            (s.slots.clone(), s.scale as f32, s.size)
        };
        // 背景: Linux は 1x1 を合成側で引き伸ばす. macOS はウィンドウの大きさで塗る
        if let Some(bg) = &bg {
            let want_bg = if full_tile { (1, 1) } else { size };
            if bg_size != want_bg && want_bg.0 > 0 && want_bg.1 > 0 {
                gpu.configure(bg, format, want_bg.0, want_bg.1, mode);
                if r.draw(&gpu, bg, (want_bg.0 as f32, want_bg.1 as f32), &[], &frames, CLEAR) {
                    bg_size = want_bg;
                    bg_changed = true;
                    last_bg = Instant::now();
                }
            } else if full_tile && last_bg.elapsed() > Duration::from_millis(500) {
                // Linux: 背景の引き伸ばし(viewport)は、背景を描いたときに反映されるので、ときどき描き直す
                r.draw(&gpu, bg, (1.0, 1.0), &[], &frames, CLEAR);
                last_bg = Instant::now();
            }
        }
        for (i, slot) in slots.iter().enumerate().take(surfaces.len()) {
            let Some(t) = slot.as_ref().filter(|t| !t.hidden()) else {
                if !full_tile && configured[i] != (1, 1) {
                    gpu.configure(&surfaces[i], format, 1, 1, mode);
                    configured[i] = (1, 1);
                    r.draw(&gpu, &surfaces[i], (1.0, 1.0), &[], &frames, CLEAR);
                }
                continue;
            };
            let (w, h) = if full_tile {
                ((t.w * scale).round() as u32, (t.h * scale).round() as u32)
            } else {
                ((t.cw * scale).round() as u32, (t.ch * scale).round() as u32)
            };
            if configured[i] != (w, h) {
                gpu.configure(&surfaces[i], format, w, h, mode);
                configured[i] = (w, h);
            }
            let (u0, v0, u1, v1) = if full_tile { (0.0, 0.0, 1.0, 1.0) } else { t.uv() };
            let q = Quad {
                x: 0.0,
                y: 0.0,
                w: w as f32,
                h: h as f32,
                u0,
                v0,
                u1,
                v1,
                id: t.id as f32,
                source: t.source.clone(),
            };
            if !r.draw(&gpu, &surfaces[i], (w.max(1) as f32, h.max(1) as f32), &[q], &frames, CLEAR) {
                configured[i] = (0, 0);
            }
        }
        let alive: Vec<&str> = slots.iter().flatten().map(|t| t.source.as_str()).collect();
        r.retain_sources(&alive);
        shared.lock().buffers = configured.clone();
        // バッファが変わったら、位置・切り抜きをやり直す(Linux の切り抜きはバッファの大きさを使う.
        // Windows はスワップチェーンを作り直したら Commit が要る)
        if configured != before || bg_changed {
            reapply();
        }
        fps.tick(&shared);
        if let Some(rest) = frame.checked_sub(start.elapsed()) {
            std::thread::sleep(rest);
        }
    }
}

/// タイル ID ごとに子を割り当てる. 前回と同じ ID は同じ子のまま、新しい ID は空いている子へ
fn assign_slots(prev: &[Option<Tile>], tiles: &[Tile], n: usize) -> Vec<Option<Tile>> {
    let mut slots: Vec<Option<Tile>> = vec![None; n];
    let mut rest = vec![];
    for t in tiles {
        match prev.iter().position(|p| p.as_ref().is_some_and(|p| p.id == t.id)) {
            Some(i) if i < n => slots[i] = Some(t.clone()),
            _ => rest.push(t.clone()),
        }
    }
    for t in rest {
        match slots.iter().position(|s| s.is_none()) {
            Some(i) => slots[i] = Some(t),
            None => tracing::warn!("映像タイルが多すぎます(最大 {n})"),
        }
    }
    slots
}
