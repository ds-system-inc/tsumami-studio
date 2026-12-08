//! macOS: タイルごとの子ビューを、透明な WKWebView の下に置く. 一番下にウィンドウ全体の背景ビューを置く.
//! NSView はメインスレッドでしか触れない.

use std::cell::RefCell;
use std::ptr::NonNull;

use anyhow::{Context, Result};
use objc2::rc::Retained;
use objc2::{MainThreadMarker, MainThreadOnly};
use objc2_app_kit::{NSAutoresizingMaskOptions, NSView, NSWindowOrderingMode};
use objc2_foundation::{NSPoint, NSRect, NSSize};
use raw_window_handle::{AppKitDisplayHandle, AppKitWindowHandle, RawDisplayHandle, RawWindowHandle};
use tsumami_renderer::Tile;

struct Views {
    webview: Retained<NSView>,
    children: Vec<Retained<NSView>>,
    _bg: Retained<NSView>,
}

thread_local! {
    static VIEWS: RefCell<Option<Views>> = const { RefCell::new(None) };
}

fn find_webview(content: &NSView) -> Option<Retained<NSView>> {
    content.subviews().iter().find(|v| v.class().name().to_string_lossy().contains("WebView"))
}

fn surface_of(instance: &wgpu::Instance, view: &NSView) -> Result<wgpu::Surface<'static>> {
    let ptr = view as *const NSView as *mut std::ffi::c_void;
    let target = wgpu::SurfaceTargetUnsafe::RawHandle {
        raw_display_handle: Some(RawDisplayHandle::AppKit(AppKitDisplayHandle::new())),
        raw_window_handle: RawWindowHandle::AppKit(AppKitWindowHandle::new(NonNull::new(ptr).unwrap())),
    };
    // ビューは VIEWS に保持し、アプリの終了まで解放しない
    Ok(unsafe { instance.create_surface_unsafe(target) }?)
}

/// 背景ビューと、タイル用の子ビューを n 個作る(メインスレッドで呼ぶ)
pub fn create(
    instance: &wgpu::Instance,
    window: &tauri::WebviewWindow,
    n: usize,
) -> Result<(wgpu::Surface<'static>, Vec<wgpu::Surface<'static>>)> {
    let mtm = MainThreadMarker::new().context("メインスレッドで呼んでください")?;
    let content: &NSView = unsafe { &*(window.ns_view()? as *const NSView) };
    let webview = find_webview(content).context("WebView が見つかりません")?;

    let bg = NSView::initWithFrame(NSView::alloc(mtm), webview.frame());
    bg.setWantsLayer(true);
    bg.setAutoresizingMask(NSAutoresizingMaskOptions::ViewWidthSizable | NSAutoresizingMaskOptions::ViewHeightSizable);
    content.addSubview_positioned_relativeTo(&bg, NSWindowOrderingMode::Below, Some(&webview));
    let bg_surface = surface_of(instance, &bg)?;

    let mut surfaces = Vec::new();
    let mut children = Vec::new();
    for _ in 0..n {
        let rect = NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(1.0, 1.0));
        let child = NSView::initWithFrame(NSView::alloc(mtm), rect);
        child.setWantsLayer(true);
        child.setHidden(true);
        // WebView の直下(背景より上)
        content.addSubview_positioned_relativeTo(&child, NSWindowOrderingMode::Below, Some(&webview));
        surfaces.push(surface_of(instance, &child)?);
        children.push(child);
    }
    VIEWS.with(|v| *v.borrow_mut() = Some(Views { webview, children, _bg: bg }));
    Ok((bg_surface, surfaces))
}

/// 子ビューを映像枠の見えている位置に動かす(メインスレッドで呼ぶ)
pub fn update_frames(slots: &[Option<Tile>], viewport_h: f32, _scale: f64) {
    VIEWS.with(|v| {
        let v = v.borrow();
        let Some(v) = v.as_ref() else { return };
        let wf = v.webview.frame();
        let flipped = unsafe { v.webview.superview() }.map(|p| p.isFlipped()).unwrap_or(false);
        // WebView の上の余白(タイトルバーの下に潜り込んでいる分)
        let top = if viewport_h > 0.0 { (wf.size.height - viewport_h as f64).max(0.0) } else { 0.0 };
        for (i, child) in v.children.iter().enumerate() {
            match slots.get(i).and_then(|t| t.as_ref()).filter(|t| !t.hidden()) {
                Some(t) => {
                    let x = wf.origin.x + t.cx as f64;
                    let y = if flipped {
                        wf.origin.y + top + t.cy as f64
                    } else {
                        wf.origin.y + wf.size.height - top - (t.cy + t.ch) as f64
                    };
                    child.setFrame(NSRect::new(NSPoint::new(x, y), NSSize::new(t.cw as f64, t.ch as f64)));
                    child.setHidden(false);
                }
                None => child.setHidden(true),
            }
        }
    });
}
