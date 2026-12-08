//! Linux (X11): タイルごとに、GTK のウィンドウ(X のウィンドウ)の子ウィンドウを作って wgpu で描く.
//!
//! X11 では子ウィンドウが必ず親(GTK・WebView の描画)より上になるため、映像の上に UI を重ねられない.
//! タイルごとに 2 つのウィンドウを使う:
//! - 外側(切り抜き): 見えている範囲の大きさ・位置に置く. 子は外側で切り抜かれる
//! - 内側(描画先): タイル全体の大きさで、外側の中でずらして置く. バッファの大きさはスクロールしても変わらない
//!
//! GTK とは別に自前の XCB の接続を使う(XCB はスレッドをまたいで使える. 描画スレッドの wgpu も同じ接続を使う).
//! 映像のウィンドウは入力を受けない(Shape 拡張で入力の範囲を空にする. クリックは下の WebView に届く).

use std::cell::RefCell;
use std::num::NonZeroU32;
use std::ptr::NonNull;
use std::sync::Arc;

use anyhow::{Context, Result, anyhow, bail};
use gtk::prelude::*;
use raw_window_handle::{HasWindowHandle, RawDisplayHandle, RawWindowHandle, XcbDisplayHandle, XcbWindowHandle};
use tsumami_renderer::Tile;
use xcb::{Xid, XidNew, shape, x};

struct Children {
    conn: Arc<xcb::Connection>,
    vbox: gtk::Box,
    window: gtk::ApplicationWindow,
    /// (外側, 内側)
    pairs: Vec<(x::Window, x::Window)>,
    /// 外側を表示しているか
    mapped: RefCell<Vec<bool>>,
}

thread_local! {
    static CHILDREN: RefCell<Option<Children>> = const { RefCell::new(None) };
}

/// X11 のセッションか(GTK のウィンドウが X のウィンドウか)
pub fn is_x11(window: &tauri::WebviewWindow) -> bool {
    window.window_handle().is_ok_and(|h| matches!(h.as_raw(), RawWindowHandle::Xlib(_) | RawWindowHandle::Xcb(_)))
}

/// タイル用の子ウィンドウを n 組作る(メインスレッドで呼ぶ)
pub fn create(
    instance: &wgpu::Instance,
    window: &tauri::WebviewWindow,
    n: usize,
) -> Result<Vec<wgpu::Surface<'static>>> {
    let parent = match window.window_handle().map_err(|e| anyhow!("{e}"))?.as_raw() {
        RawWindowHandle::Xlib(w) => w.window as u32,
        RawWindowHandle::Xcb(w) => w.window.get(),
        other => bail!("X11 のウィンドウではありません: {other:?}"),
    };
    let (conn, screen_num) = xcb::Connection::connect_with_extensions(None, &[xcb::Extension::Shape], &[])
        .context("X サーバーにつなげません")?;
    let conn = Arc::new(conn);
    let screen = conn.get_setup().roots().nth(screen_num as usize).context("X の画面がありません")?;
    let (visual, depth, colormap) = (screen.root_visual(), screen.root_depth(), screen.default_colormap());
    let parent = x::Window::new(parent);
    // 背景の色(UI の --bg と同じ)
    let bg = {
        let c = super::CLEAR;
        let v = |x: f64| (x * 255.0).round() as u32;
        (v(c.r) << 16) | (v(c.g) << 8) | v(c.b)
    };
    let make = |parent: x::Window| -> Result<x::Window> {
        let w: x::Window = conn.generate_id();
        conn.send_and_check_request(&x::CreateWindow {
            depth,
            wid: w,
            parent,
            x: 0,
            y: 0,
            width: 1,
            height: 1,
            border_width: 0,
            class: x::WindowClass::InputOutput,
            visual,
            value_list: &[x::Cw::BackPixel(bg), x::Cw::BorderPixel(0), x::Cw::Colormap(colormap)],
        })?;
        // 入力を受けない(クリックやスクロールは WebView へ)
        conn.send_request(&shape::Rectangles {
            operation: shape::So::Set,
            destination_kind: shape::Sk::Input,
            ordering: x::ClipOrdering::Unsorted,
            destination_window: w,
            x_offset: 0,
            y_offset: 0,
            rectangles: &[],
        });
        Ok(w)
    };
    let mut pairs = Vec::new();
    let mut surfaces = Vec::new();
    for _ in 0..n {
        let outer = make(parent)?;
        let inner = make(outer)?;
        conn.send_request(&x::MapWindow { window: inner });
        let target = wgpu::SurfaceTargetUnsafe::RawHandle {
            raw_display_handle: Some(RawDisplayHandle::Xcb(XcbDisplayHandle::new(
                NonNull::new(conn.get_raw_conn().cast()),
                screen_num,
            ))),
            raw_window_handle: RawWindowHandle::Xcb(XcbWindowHandle::new(
                NonZeroU32::new(inner.resource_id()).context("X のウィンドウ ID が 0 です")?,
            )),
        };
        surfaces.push(unsafe { instance.create_surface_unsafe(target) }?);
        pairs.push((outer, inner));
    }
    conn.flush()?;

    // 映像は UI の上に出るので、WebView を透明にしておく必要はない. 不透明にして、映像以外の場所が透けないようにする
    let c = super::CLEAR;
    let rgb = |v: f64| (v * 255.0).round() as u8;
    window.set_background_color(Some(tauri::window::Color(rgb(c.r), rgb(c.g), rgb(c.b), 255)))?;
    let gtk_window = window.gtk_window()?;
    let vbox = window.default_vbox()?;
    let mapped = RefCell::new(vec![false; n]);
    CHILDREN.with(|c| *c.borrow_mut() = Some(Children { conn, vbox, window: gtk_window, pairs, mapped }));
    Ok(surfaces)
}

/// 子ウィンドウを映像枠の見えている位置に動かす(メインスレッドで呼ぶ). X11 では座標は物理ピクセル
pub fn update_frames(slots: &[Option<Tile>], viewport_h: f32, scale: f64) {
    CHILDREN.with(|c| {
        let c = c.borrow();
        let Some(c) = c.as_ref() else { return };
        let (ox, oy) = c.vbox.translate_coordinates(&c.window, 0, 0).unwrap_or((0, 0));
        let vh = c.vbox.allocated_height().max(1);
        let top = if viewport_h > 0.0 { (vh as f32 - viewport_h).max(0.0) } else { 0.0 };
        let s = scale as f32;
        let px = |v: f32| (v * s).round() as i32;
        let mut mapped = c.mapped.borrow_mut();
        for (i, &(outer, inner)) in c.pairs.iter().enumerate() {
            match slots.get(i).and_then(|t| t.as_ref()).filter(|t| !t.hidden()) {
                Some(t) => {
                    let (cx, cy) = (px(ox as f32 + t.cx), px(oy as f32 + t.cy + top));
                    let (cw, ch) = (px(t.cw).max(1) as u32, px(t.ch).max(1) as u32);
                    c.conn.send_request(&x::ConfigureWindow {
                        window: outer,
                        value_list: &[
                            x::ConfigWindow::X(cx),
                            x::ConfigWindow::Y(cy),
                            x::ConfigWindow::Width(cw),
                            x::ConfigWindow::Height(ch),
                        ],
                    });
                    c.conn.send_request(&x::ConfigureWindow {
                        window: inner,
                        value_list: &[
                            x::ConfigWindow::X(px(t.x - t.cx)),
                            x::ConfigWindow::Y(px(t.y - t.cy)),
                            x::ConfigWindow::Width(px(t.w).max(1) as u32),
                            x::ConfigWindow::Height(px(t.h).max(1) as u32),
                        ],
                    });
                    if !mapped[i] {
                        c.conn.send_request(&x::MapWindow { window: outer });
                        mapped[i] = true;
                    }
                }
                None if mapped[i] => {
                    c.conn.send_request(&x::UnmapWindow { window: outer });
                    mapped[i] = false;
                }
                None => {}
            }
        }
        // 届いたイベント(エラー)は使わないので捨てる
        loop {
            match c.conn.poll_for_event() {
                Ok(Some(_)) | Err(xcb::Error::Protocol(_)) => {}
                _ => break,
            }
        }
        let _ = c.conn.flush();
    });
}
