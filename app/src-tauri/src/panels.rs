//! 映像以外のパネルを別のウィンドウに出す. 1 つのウィンドウに複数のパネルを入れられる.
//! ウィンドウの ID は `w1`・`w2`…、ラベルは `panel-<ID>` で、同じ UI を `index.html?win=<ID>` で開く.
//!
//! - 開く・閉じる・中のパネルは主のウィンドウの UI が決める(`ui.json` の `layout.windows` に覚える)
//! - 別ウィンドウを動かす・大きさを変えると `panel_rect`、利用者が閉じると `panel_closed` を主のウィンドウに送る(UI が中のパネルを列に戻す)
//! - 主のウィンドウが閉じたら別ウィンドウもすべて閉じる(このときは `panel_closed` を送らないので、次の起動でも別ウィンドウで開く)

use std::sync::atomic::{AtomicBool, Ordering};

use serde::Deserialize;
use tauri::{AppHandle, Emitter, Manager, WebviewUrl, WebviewWindowBuilder, WindowEvent};

const PREFIX: &str = "panel-";
/// 主のウィンドウを閉じている(別ウィンドウを閉じても列に戻さない)
static QUITTING: AtomicBool = AtomicBool::new(false);

#[derive(Debug, Clone, Copy, Deserialize)]
pub struct Rect {
    x: f64,
    y: f64,
    w: f64,
    h: f64,
}

/// 別ウィンドウの ID(英小文字・数字・`-`. ウィンドウのラベルと URL に入れる)
fn valid_id(id: &str) -> bool {
    (1..=32).contains(&id.len()) && id.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

fn label(id: &str) -> String {
    format!("{PREFIX}{id}")
}

/// 別ウィンドウを開く(開いていれば題名を直して前に出す). title は中のパネルの名前、`rect` は前回の位置と大きさ(論理ピクセル)
#[tauri::command]
pub fn panel_open(app: AppHandle, id: String, title: String, rect: Option<Rect>) -> Result<(), String> {
    if !valid_id(&id) {
        return Err("ウィンドウの ID が不正です".into());
    }
    let title = crate::text::prefix(&title, 40);
    if let Some(w) = app.get_webview_window(&label(&id)) {
        let _ = w.set_title(&format!("{title} - Tsumami Studio"));
        let _ = w.unminimize();
        let _ = w.set_focus();
        return Ok(());
    }
    let mut b = WebviewWindowBuilder::new(&app, label(&id), WebviewUrl::App(format!("index.html?win={id}").into()))
        .title(format!("{title} - Tsumami Studio"))
        .min_inner_size(220.0, 120.0);
    b = match rect.filter(|r| r.w >= 220.0 && r.h >= 120.0 && r.w <= 8000.0 && r.h <= 8000.0) {
        Some(r) => b.inner_size(r.w, r.h).position(r.x, r.y),
        None => {
            // 主のウィンドウの右上の内側に、開いている別ウィンドウの数だけずらして重ならないようにする
            let n = app.webview_windows().keys().filter(|l| l.starts_with(PREFIX)).count() as f64;
            let b = b.inner_size(360.0, 520.0);
            match app.get_webview_window("main").and_then(|m| {
                let scale = m.scale_factor().ok()?;
                Some((m.outer_position().ok()?.to_logical::<f64>(scale), m.outer_size().ok()?.to_logical::<f64>(scale)))
            }) {
                Some((p, s)) => b.position(p.x + (s.width - 400.0 - 32.0 * n).max(0.0), p.y + 80.0 + 32.0 * n),
                None => b,
            }
        }
    };
    let w = b.build().map_err(|e| format!("ウィンドウを開けません: {e}"))?;
    send_rect(&app, &w, &id);
    let (handle, win) = (app.clone(), w.clone());
    w.on_window_event(move |e| match e {
        WindowEvent::Moved(_) | WindowEvent::Resized(_) => send_rect(&handle, &win, &id),
        WindowEvent::Destroyed if !QUITTING.load(Ordering::Relaxed) => {
            let _ = handle.emit_to("main", "panel_closed", serde_json::json!({ "id": id }));
        }
        _ => {}
    });
    Ok(())
}

/// 別ウィンドウの位置と大きさ(論理ピクセル)を主のウィンドウに知らせる(次に開くときに使う)
fn send_rect(app: &AppHandle, win: &tauri::WebviewWindow, id: &str) {
    let scale = win.scale_factor().unwrap_or(1.0);
    if let (Ok(p), Ok(s)) = (win.outer_position(), win.inner_size()) {
        let (p, s) = (p.to_logical::<f64>(scale), s.to_logical::<f64>(scale));
        let v = serde_json::json!({ "id": id, "x": p.x, "y": p.y, "w": s.width, "h": s.height });
        let _ = app.emit_to("main", "panel_rect", v);
    }
}

/// 別ウィンドウを閉じる(列に戻すとき)
#[tauri::command]
pub fn panel_close(app: AppHandle, id: String) {
    if let Some(w) = app.get_webview_window(&label(&id)) {
        let _ = w.destroy();
    }
}

/// 追加のウィンドウ(映像チャネル・音声チャネルの追加). 押したときに開き、追加したら UI が閉じる
const DIALOGS: [(&str, f64, f64); 2] = [("add-video", 520.0, 240.0), ("add-audio", 520.0, 340.0)];

fn dialog_label(kind: &str) -> String {
    format!("{PREFIX}dialog-{kind}")
}

/// 追加のウィンドウを開く(開いていれば前に出す). 主のウィンドウの真ん中に、同じ UI を `index.html?dialog=<種類>` で開く
#[tauri::command]
pub fn dialog_open(app: AppHandle, kind: String, title: String) -> Result<(), String> {
    tracing::debug!("追加のウィンドウを開く: {kind}");
    let Some(&(_, w, h)) = DIALOGS.iter().find(|(k, ..)| *k == kind) else {
        return Err("ウィンドウの種類が不正です".into());
    };
    if let Some(win) = app.get_webview_window(&dialog_label(&kind)) {
        let _ = win.unminimize();
        let _ = win.set_focus();
        return Ok(());
    }
    let title = crate::text::prefix(&title, 40);
    let mut b = WebviewWindowBuilder::new(
        &app,
        dialog_label(&kind),
        WebviewUrl::App(format!("index.html?dialog={kind}").into()),
    )
    .title(format!("{title} - Tsumami Studio"))
    .inner_size(w, h)
    .min_inner_size(360.0, 160.0);
    b = match app.get_webview_window("main").and_then(|m| {
        let scale = m.scale_factor().ok()?;
        Some((m.outer_position().ok()?.to_logical::<f64>(scale), m.outer_size().ok()?.to_logical::<f64>(scale)))
    }) {
        Some((p, s)) => b.position(p.x + (s.width - w) / 2.0, p.y + (s.height - h) / 3.0),
        None => b.center(),
    };
    b.build().map_err(|e| format!("ウィンドウを開けません: {e}"))?;
    Ok(())
}

/// 追加のウィンドウを閉じる(追加したとき)
#[tauri::command]
pub fn dialog_close(app: AppHandle, kind: String) {
    if DIALOGS.iter().any(|(k, ..)| *k == kind)
        && let Some(w) = app.get_webview_window(&dialog_label(&kind))
    {
        let _ = w.destroy();
    }
}

/// 主のウィンドウが閉じるとき: 別ウィンドウ・追加のウィンドウをすべて閉じる(アプリが終わるように)
pub fn close_all(app: &AppHandle) {
    QUITTING.store(true, Ordering::Relaxed);
    for (l, w) in app.webview_windows() {
        if l.starts_with(PREFIX) {
            let _ = w.destroy();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids() {
        assert!(valid_id("w1") && valid_id("w12"));
        assert!(
            !valid_id("") && !valid_id("../x") && !valid_id("Mixer") && !valid_id("a?b") && !valid_id(&"a".repeat(33))
        );
    }
}
