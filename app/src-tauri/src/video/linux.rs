//! Linux (Wayland): タイルごとの子の wl_surface を、wl_subsurface で GTK のウィンドウの下に置く.
//! 見えている範囲は wp_viewporter で切り抜く. 一番下にウィンドウ全体の背景(1x1 を引き伸ばす)を置く.
//!
//! GTK が使っている wl_display を共有し、自前のイベントキューで使う. X11 セッションでは使えない.

use std::cell::RefCell;
use std::ptr::NonNull;

use anyhow::{Context, Result, anyhow, bail};
use gtk::prelude::*;
use raw_window_handle::{
    HasDisplayHandle, HasWindowHandle, RawDisplayHandle, RawWindowHandle, WaylandDisplayHandle, WaylandWindowHandle,
};
use tsumami_renderer::Tile;
use wayland_backend::client::{Backend, ObjectId};
use wayland_client::globals::{GlobalListContents, registry_queue_init};
use wayland_client::protocol::{
    wl_compositor::WlCompositor, wl_registry::WlRegistry, wl_subcompositor::WlSubcompositor,
    wl_subsurface::WlSubsurface, wl_surface::WlSurface,
};
use wayland_client::{Connection, Dispatch, Proxy, QueueHandle, delegate_noop};
use wayland_protocols::wp::viewporter::client::{wp_viewport::WpViewport, wp_viewporter::WpViewporter};

struct State;

impl Dispatch<WlRegistry, GlobalListContents> for State {
    fn event(
        _: &mut Self,
        _: &WlRegistry,
        _: <WlRegistry as Proxy>::Event,
        _: &GlobalListContents,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}
delegate_noop!(State: ignore WlCompositor);
delegate_noop!(State: ignore WlSubcompositor);
delegate_noop!(State: ignore WlSurface);
delegate_noop!(State: ignore WlSubsurface);
delegate_noop!(State: WpViewporter);
delegate_noop!(State: WpViewport);

struct Children {
    conn: Connection,
    vbox: gtk::Box,
    window: gtk::ApplicationWindow,
    bg: (WlSubsurface, WpViewport),
    subsurfaces: Vec<WlSubsurface>,
    viewports: Vec<WpViewport>,
    _surfaces: Vec<WlSurface>,
}

thread_local! {
    static CHILDREN: RefCell<Option<Children>> = const { RefCell::new(None) };
}

/// 背景と、タイル用の子サーフェスを n 個作る(メインスレッドで呼ぶ)
pub fn create(
    instance: &wgpu::Instance,
    window: &tauri::WebviewWindow,
    n: usize,
) -> Result<(wgpu::Surface<'static>, Vec<wgpu::Surface<'static>>)> {
    let display_ptr = match window.display_handle().map_err(|e| anyhow!("{e}"))?.as_raw() {
        RawDisplayHandle::Wayland(d) => d.display,
        other => bail!("Wayland ではありません: {other:?}"),
    };
    let parent_ptr = match window.window_handle().map_err(|e| anyhow!("{e}"))?.as_raw() {
        RawWindowHandle::Wayland(w) => w.surface,
        other => bail!("Wayland のサーフェスではありません: {other:?}"),
    };

    // GTK の wl_display を共有する(GTK が所有しているので、こちらでは閉じない)
    let backend = unsafe { Backend::from_foreign_display(display_ptr.as_ptr() as *mut _) };
    let conn = Connection::from_backend(backend);
    let (globals, queue) = registry_queue_init::<State>(&conn)?;
    let qh = queue.handle();
    let compositor: WlCompositor = globals.bind(&qh, 1..=4, ())?;
    let subcompositor: WlSubcompositor = globals.bind(&qh, 1..=1, ())?;
    let viewporter: WpViewporter = globals.bind(&qh, 1..=1, ()).context("wp_viewporter がありません")?;
    let parent_id = unsafe { ObjectId::from_ptr(WlSurface::interface(), parent_ptr.as_ptr() as *mut _) }?;
    let parent = WlSurface::from_id(&conn, parent_id)?;

    let make = |surfaces: &mut Vec<WlSurface>| -> Result<(WlSubsurface, WpViewport, wgpu::Surface<'static>)> {
        let surface = compositor.create_surface(&qh, ());
        let sub = subcompositor.get_subsurface(&surface, &parent, &qh, ());
        // 子は親のコミットを待たずに、wgpu が描いたらすぐ表示する
        sub.set_desync();
        // 親の直下に置く. 後から作ったものほど上(背景を最初に作る)
        sub.place_below(&parent);
        sub.set_position(0, 0);
        let vp = viewporter.get_viewport(&surface, &qh, ());
        vp.set_source(0.0, 0.0, 1.0, 1.0);
        vp.set_destination(1, 1);
        let target = wgpu::SurfaceTargetUnsafe::RawHandle {
            raw_display_handle: Some(RawDisplayHandle::Wayland(WaylandDisplayHandle::new(display_ptr))),
            raw_window_handle: RawWindowHandle::Wayland(WaylandWindowHandle::new(
                NonNull::new(surface.id().as_ptr() as *mut std::ffi::c_void).unwrap(),
            )),
        };
        let ws = unsafe { instance.create_surface_unsafe(target) }?;
        surfaces.push(surface);
        Ok((sub, vp, ws))
    };

    let mut surfaces = Vec::new();
    let (bg_sub, bg_vp, bg_surface) = make(&mut surfaces)?;
    let mut subsurfaces = Vec::new();
    let mut viewports = Vec::new();
    let mut wgpu_surfaces = Vec::new();
    for _ in 0..n {
        let (sub, vp, ws) = make(&mut surfaces)?;
        subsurfaces.push(sub);
        viewports.push(vp);
        wgpu_surfaces.push(ws);
    }
    let gtk_window = window.gtk_window()?;
    gtk_window.queue_draw();
    conn.flush()?;
    let vbox = window.default_vbox()?;
    CHILDREN.with(|c| {
        *c.borrow_mut() = Some(Children {
            conn,
            vbox,
            window: gtk_window,
            bg: (bg_sub, bg_vp),
            subsurfaces,
            viewports,
            _surfaces: surfaces,
        })
    });
    // イベントキューはこちらで処理しない(子サーフェスのイベントは使わない)
    std::mem::forget(queue);
    Ok((bg_surface, wgpu_surfaces))
}

/// 子サーフェスを映像枠の見えている位置に動かし、見えている範囲を切り抜く(メインスレッドで呼ぶ).
/// 座標はトップレベルの wl_surface 上の位置(論理ピクセル). buffers は描画スレッドが今使っているバッファの大きさで、
/// 切り抜く範囲がバッファからはみ出さないようにする(はみ出すとプロトコルエラーで GTK ごと落ちる)
pub fn update_frames(slots: &[Option<Tile>], viewport_h: f32, scale: f64, buffers: &[(u32, u32)]) {
    CHILDREN.with(|c| {
        let c = c.borrow();
        let Some(c) = c.as_ref() else { return };
        // WebView を入れている箱の、ウィンドウ(= wl_surface)上の位置
        let (ox, oy) = c.vbox.translate_coordinates(&c.window, 0, 0).unwrap_or((0, 0));
        let vw = c.vbox.allocated_width().max(1);
        let vh = c.vbox.allocated_height().max(1);
        let top = if viewport_h > 0.0 { (vh as f32 - viewport_h).max(0.0) } else { 0.0 };
        // 背景: 1x1 をウィンドウの中身全体に引き伸ばす
        c.bg.0.set_position(ox, oy);
        c.bg.1.set_destination(vw, vh);
        let scale = scale as f32;
        for (i, (sub, vp)) in c.subsurfaces.iter().zip(&c.viewports).enumerate() {
            let buf = buffers.get(i).copied().unwrap_or((0, 0));
            match slots.get(i).and_then(|t| t.as_ref()) {
                Some(t) if !t.hidden() && buf.0 > 1 && buf.1 > 1 => {
                    let bw = buf.0 as f64;
                    let bh = buf.1 as f64;
                    let sx = (((t.cx - t.x) * scale) as f64).clamp(0.0, bw - 1.0);
                    let sy = (((t.cy - t.y) * scale) as f64).clamp(0.0, bh - 1.0);
                    let sw = ((t.cw * scale) as f64).min(bw - sx).max(1.0);
                    let sh = ((t.ch * scale) as f64).min(bh - sy).max(1.0);
                    vp.set_source(sx, sy, sw, sh);
                    vp.set_destination((t.cw.round() as i32).max(1), (t.ch.round() as i32).max(1));
                    sub.set_position(ox + t.cx.round() as i32, oy + (t.cy + top).round() as i32);
                }
                _ => {
                    // 見えない子は、1 ピクセルだけ切り抜いて背景の位置(不透明な UI の下)に置く
                    vp.set_source(0.0, 0.0, 1.0, 1.0);
                    vp.set_destination(1, 1);
                    sub.set_position(ox, oy);
                }
            }
        }
        c.window.queue_draw();
        let _ = c.conn.flush();
    });
}
