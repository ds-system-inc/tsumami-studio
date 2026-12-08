//! Tsumami Studio のデスクトップアプリ.
//!
//! UI(app/frontend, Scalactive)は Tauri の WebView に表示し、音声・映像・通信は Rust の各 crate で行う.

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod align;
mod auto;
mod broadcast;
mod clock;
mod collect;
mod commands;
mod comments;
mod disk;
mod files;
mod friends;
mod instance;
mod json_file;
mod media;
mod mics;
mod mixer;
mod panels;
mod players;
mod precheck;
mod profile;
mod quality;
mod recording;
mod session;
mod telop;
mod text;
mod video;
mod whep_input;

use std::sync::Arc;
use std::time::Duration;

use parking_lot::Mutex;
use tauri::{Emitter, Manager};
use tsumami_engine::audio::AudioEngine;
use tsumami_renderer::FrameStore;

/// アプリ全体の状態
pub struct AppState {
    pub me: Mutex<profile::Me>,
    pub frames: FrameStore,
    pub audio: AudioEngine,
    pub clocks: clock::Clocks,
    pub media: media::Media,
    pub recorder: recording::Recorder,
    pub files: files::Files,
    pub players: players::Players,
    pub broadcast: broadcast::Broadcast,
    pub friends: friends::Friends,
    pub whep_inputs: whep_input::WhepInputs,
    pub comments: comments::Comments,
    pub telop: telop::Telops,
}

pub type SharedApp = Arc<AppState>;

/// データフォルダ: `TSUMAMI_DATA_DIR`、なければ Tauri の app_data_dir と同じ場所(OS のデータフォルダ/識別子)
fn data_dir(identifier: &str) -> std::path::PathBuf {
    std::env::var_os("TSUMAMI_DATA_DIR")
        .map(std::path::PathBuf::from)
        .or_else(|| dirs::data_dir().map(|d| d.join(identifier)))
        .unwrap_or_else(|| std::path::PathBuf::from(".tsumami"))
}

/// 2 つ目に起動されたアプリから渡された引数: ウィンドウを前に出し、招待リンクを開く
fn on_second_instance(app: &tauri::AppHandle, session: &session::Session, args: Vec<String>) {
    if let Some(w) = app.get_webview_window("main") {
        let _ = w.unminimize();
        let _ = w.show();
        let _ = w.set_focus();
    }
    for l in args.into_iter().filter(|a| a.starts_with("tsumami://")) {
        tracing::info!("ほかに起動したアプリから招待リンクを受け取りました");
        session.open_link(l);
    }
}

/// OS から招待リンク(tsumami://join?...)を受け取る. 起動時の引数で渡されたもの(Windows・Linux)も見る
fn deep_link(app: &tauri::App, session: &session::Session) {
    use tauri_plugin_deep_link::DeepLinkExt;
    // Windows・Linux は実行時に URL スキームを登録する(macOS はバンドルの Info.plist で登録される)
    #[cfg(any(windows, target_os = "linux"))]
    if let Err(e) = app.deep_link().register_all() {
        tracing::warn!("tsumami:// を登録できません: {e}");
    }
    let s = session.clone();
    app.deep_link().on_open_url(move |e| {
        for u in e.urls() {
            s.open_link(u.to_string());
        }
    });
    let mut links: Vec<String> =
        app.deep_link().get_current().ok().flatten().unwrap_or_default().iter().map(|u| u.to_string()).collect();
    links.extend(std::env::args().skip(1).filter(|a| a.starts_with("tsumami://")));
    links.dedup();
    for l in links {
        session.open_link(l);
    }
}

/// データフォルダは本人だけが読めるようにする(配信のストリームキー・TURN の秘密・収録が入っている)
fn restrict_data_dir(dir: &std::path::Path) {
    let _ = std::fs::create_dir_all(dir);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Err(e) = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700)) {
            tracing::warn!("データフォルダの権限を変えられません: {e}");
        }
    }
}

/// FFmpeg がなければ、裏で自動でダウンロードする(D12)
fn deps(app: tauri::AppHandle) {
    if let Some(p) = tsumami_deps::ffmpeg() {
        tracing::info!("FFmpeg: {}", p.display());
        return;
    }
    if !tsumami_deps::auto_download_enabled() {
        tracing::info!("FFmpeg がありません(自動ダウンロードはしない設定です)");
        return;
    }
    let _ = std::thread::Builder::new().name("deps".into()).spawn(move || {
        tracing::info!("FFmpeg がないので、{} からダウンロードします", tsumami_deps::base_url());
        match tsumami_deps::install_ffmpeg() {
            Ok(p) => {
                tracing::info!("FFmpeg を用意しました: {}", p.display());
                let _ = app.emit("toast", "FFmpeg をダウンロードしました(録画の MKV・RTMP 配信に使います)");
            }
            Err(e) => {
                tracing::warn!("FFmpeg をダウンロードできません(録画は生の H.264 になり、RTMP 配信は使えません): {e:#}")
            }
        }
    });
}

fn main() {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "info,wgpu_core=warn,wgpu_hal=warn,naga=warn,str0m=warn".into()),
        )
        .init();

    let context = tauri::generate_context!();
    let dir = data_dir(&context.config().identifier);
    restrict_data_dir(&dir);
    // 同じデータフォルダのアプリがもう起動していれば、引数(招待リンク)を渡して終わる
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut primary = match instance::acquire(&dir, &args) {
        Ok(instance::Instance::Forwarded) => {
            tracing::info!("同じデータフォルダのアプリが起動中なので、そちらに渡して終わります({})", dir.display());
            return;
        }
        Ok(instance::Instance::Primary(p)) => Some(p),
        Err(e) => {
            tracing::warn!("起動中のアプリを確かめられません: {e:#}");
            None
        }
    };

    tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_deep_link::init())
        .invoke_handler(commands::handler())
        .setup(move |app| {
            let me = profile::Me::load(&dir)?;
            tsumami_deps::init(&dir);
            tracing::info!("ユーザー ID: {} ({})", me.identity.user_id(), me.profile.nickname);
            let frames = FrameStore::default();
            let audio = AudioEngine::start();
            let state: SharedApp = Arc::new(AppState {
                me: Mutex::new(me),
                frames: frames.clone(),
                audio,
                clocks: Default::default(),
                media: Default::default(),
                recorder: Default::default(),
                files: Default::default(),
                players: Default::default(),
                broadcast: Default::default(),
                friends: Default::default(),
                whep_inputs: Default::default(),
                comments: Default::default(),
                telop: Default::default(),
            });
            app.manage(state.clone());
            mixer::restore(&state);

            let session = session::Session::new(app.handle().clone(), state.clone());
            // 自分のチャネルの音声(Opus)を、つながっている全員に送る
            {
                let s = session.clone();
                state.audio.set_sender(Some(Arc::new(move |id, rtp, data| s.write_media(id, rtp, Arc::from(data)))));
            }
            app.manage(session.clone());
            players::restore(&state, &session);
            files::restore(&state);
            comments::start(&state);
            // 前回の起動で取り消せなかったポート開放(アプリが落ちたときなど)を取り消す
            let journal = session.portmap_journal();
            tauri::async_runtime::spawn(async move { journal.cleanup().await });
            deep_link(app, &session);
            if let Some(p) = primary.take() {
                let (handle, s) = (app.handle().clone(), session.clone());
                p.serve(move |args| on_second_instance(&handle, &s, args));
            }
            deps(app.handle().clone());
            auto::spawn(state.clone(), session.clone());
            // 時計合わせと状態の通知
            let handle = app.handle().clone();
            tauri::async_runtime::spawn(async move {
                loop {
                    tokio::time::sleep(Duration::from_secs(2)).await;
                    session.tick();
                    media::tick(&handle, &session);
                }
            });

            let window = app.get_webview_window("main").expect("main ウィンドウがありません");
            // 同じ PC で複数起動して試すときに見分けるため
            if let Ok(t) = std::env::var("TSUMAMI_TITLE") {
                let _ = window.set_title(&t);
            }
            // 位置と大きさ: TSUMAMI_POS="x,y,幅,高さ"(論理ピクセル)
            if let Ok(p) = std::env::var("TSUMAMI_POS") {
                let v: Vec<f64> = p.split(',').filter_map(|x| x.trim().parse().ok()).collect();
                if v.len() == 4 {
                    let _ = window.set_position(tauri::LogicalPosition::new(v[0], v[1]));
                    let _ = window.set_size(tauri::LogicalSize::new(v[2], v[3]));
                }
            }
            // 主のウィンドウを閉じたら、別ウィンドウに出したパネルも閉じる
            {
                let handle = app.handle().clone();
                window.on_window_event(move |e| {
                    if matches!(e, tauri::WindowEvent::CloseRequested { .. } | tauri::WindowEvent::Destroyed) {
                        panels::close_all(&handle);
                    }
                });
            }
            let video = video::start(&window, frames)?;
            app.manage(video);
            Ok(())
        })
        .run(context)
        .expect("起動に失敗しました");
}
