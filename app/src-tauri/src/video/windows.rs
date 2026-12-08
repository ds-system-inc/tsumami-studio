//! Windows: DirectComposition のビジュアルに描き、WebView2(子ウィンドウ)の下に置く.
//!
//! - 親ウィンドウ(HWND)に `CreateTargetForHwnd(topmost = false)` で合成の木を付ける. この木は子ウィンドウ(WebView2)より下に合成され、
//!   透明な WebView2 の下から見える
//! - 木: 根 ─ 背景(1x1 をウィンドウ全体に引き伸ばす) ─ タイルごとのビジュアル(背景より上)
//! - 各ビジュアルの中身は wgpu(Direct3D 12)の合成用スワップチェーン(`SurfaceTargetUnsafe::CompositionVisual`).
//!   バッファはタイル全体の大きさで固定し、位置(オフセット)と見えている範囲(クリップ)だけを変えて `Commit` する.
//!   描画ループを待たずに、UI から矩形が届いたスレッドでそのまま反映する
//!
//! wgpu は `SetContent` だけを行い `Commit` しないので、スワップチェーンを作り直したら `commit` を呼ぶ.

use std::num::NonZeroIsize;

use anyhow::{Result, bail};
use parking_lot::Mutex;
use tsumami_renderer::Tile;
use windows::Win32::Foundation::HWND;
use windows::Win32::Graphics::Direct2D::Common::D2D_RECT_F;
use windows::Win32::Graphics::DirectComposition::{
    DCompositionCreateDevice, IDCompositionDevice, IDCompositionTarget, IDCompositionVisual,
};
use windows::core::Interface;
use windows_numerics::Matrix3x2;

struct Comp {
    device: IDCompositionDevice,
    _target: IDCompositionTarget,
    bg: IDCompositionVisual,
    tiles: Vec<IDCompositionVisual>,
}

// DirectComposition のオブジェクトはどのスレッドからでも使える. ここでは Mutex で 1 つずつ呼ぶ
unsafe impl Send for Comp {}

static COMP: Mutex<Option<Comp>> = Mutex::new(None);

/// 背景と、タイル用のビジュアルを n 個作る. hwnd は親ウィンドウ
pub fn create(
    instance: &wgpu::Instance,
    hwnd: NonZeroIsize,
    n: usize,
) -> Result<(wgpu::Surface<'static>, Vec<wgpu::Surface<'static>>)> {
    let hwnd = HWND(hwnd.get() as *mut _);
    unsafe {
        let device: IDCompositionDevice = DCompositionCreateDevice(None)?;
        // false: 子ウィンドウ(WebView2)より下に合成する
        let target = device.CreateTargetForHwnd(hwnd, false)?;
        let root = device.CreateVisual()?;
        target.SetRoot(&root)?;
        let make = |above: Option<&IDCompositionVisual>| -> Result<(IDCompositionVisual, wgpu::Surface<'static>)> {
            let v = device.CreateVisual()?;
            match above {
                // 背景のすぐ上(タイルどうしは重ならないので順番は問わない)
                Some(bg) => root.AddVisual(&v, true, bg)?,
                None => root.AddVisual(&v, true, None)?,
            }
            let s = instance.create_surface_unsafe(wgpu::SurfaceTargetUnsafe::CompositionVisual(v.as_raw()))?;
            Ok((v, s))
        };
        let (bg, bg_surface) = make(None)?;
        let mut tiles = Vec::new();
        let mut surfaces = Vec::new();
        for _ in 0..n {
            let (v, s) = make(Some(&bg))?;
            // 使うまでは何も見せない
            v.SetClip2(&D2D_RECT_F::default())?;
            tiles.push(v);
            surfaces.push(s);
        }
        device.Commit()?;
        *COMP.lock() = Some(Comp { device, _target: target, bg, tiles });
        Ok((bg_surface, surfaces))
    }
}

/// 親ウィンドウの HWND
pub fn hwnd(window: &tauri::WebviewWindow) -> Result<NonZeroIsize> {
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    match window.window_handle().map_err(|e| anyhow::anyhow!("{e}"))?.as_raw() {
        RawWindowHandle::Win32(h) => Ok(h.hwnd),
        other => bail!("Win32 のウィンドウではありません: {other:?}"),
    }
}

/// タイルのビジュアルを映像枠の位置に動かし、見えている範囲で切り抜いて反映する(どのスレッドからでもよい).
/// size はウィンドウの内側の大きさ(物理ピクセル)
pub fn update_frames(slots: &[Option<Tile>], viewport_h: f32, scale: f64, size: (u32, u32)) {
    let comp = COMP.lock();
    let Some(c) = comp.as_ref() else { return };
    let s = scale as f32;
    let top = if viewport_h > 0.0 { (size.1 as f32 / s - viewport_h).max(0.0) } else { 0.0 };
    let r = unsafe {
        // 背景: 1x1 をウィンドウ全体に引き伸ばす
        let m = Matrix3x2 { M11: size.0.max(1) as f32, M22: size.1.max(1) as f32, ..Default::default() };
        let _ = c.bg.SetTransform2(&m);
        for (i, v) in c.tiles.iter().enumerate() {
            match slots.get(i).and_then(|t| t.as_ref()).filter(|t| !t.hidden()) {
                Some(t) => {
                    let _ = v.SetOffsetX2((t.x * s).round());
                    let _ = v.SetOffsetY2(((t.y + top) * s).round());
                    let (l, tp) = ((t.cx - t.x) * s, (t.cy - t.y) * s);
                    let clip = D2D_RECT_F { left: l, top: tp, right: l + t.cw * s, bottom: tp + t.ch * s };
                    let _ = v.SetClip2(&clip);
                }
                None => {
                    let _ = v.SetClip2(&D2D_RECT_F::default());
                }
            }
        }
        c.device.Commit()
    };
    if let Err(e) = r {
        tracing::debug!("DirectComposition の反映に失敗しました: {e}");
    }
}
