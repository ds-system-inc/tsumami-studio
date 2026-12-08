//! UI から呼ぶコマンド. エラーは文字列で返す(UI ではそのまま表示する).

use std::time::Duration;

use serde::Serialize;
use tauri::ipc::Channel;
use tauri::{AppHandle, State};
use tsumami_engine::audio::{AudioEngine, ChannelSettings, LocalSource};
use tsumami_protocol::{MediaKind, PeerMsg, SourceKind};
use tsumami_renderer::Tile;

use crate::SharedApp;
use crate::session::{Session, SessionView};
use crate::video::{self, SharedVideo};

type CmdResult<T> = Result<T, String>;

fn err(e: impl std::fmt::Display) -> String {
    e.to_string()
}

fn errs(e: anyhow::Error) -> String {
    format!("{e:#}")
}

pub fn handler() -> impl Fn(tauri::ipc::Invoke) -> bool + Send + Sync + 'static {
    tauri::generate_handler![
        app_info,
        confirm,
        audio_output_state,
        crate::whep_input::whep_add,
        crate::whep_input::whep_list,
        crate::comments::comments_view,
        crate::comments::comments_set,
        crate::comments::comments_telop,
        crate::comments::comments_telop_clear,
        crate::panels::panel_open,
        crate::panels::panel_close,
        crate::panels::dialog_open,
        crate::panels::dialog_close,
        crate::precheck::precheck_mic_start,
        crate::precheck::precheck_mic_mode,
        crate::precheck::precheck_tone,
        crate::precheck::precheck_camera_start,
        crate::precheck::precheck_camera_stop,
        crate::precheck::precheck_close,
        crate::precheck::precheck_network,
        crate::precheck::precheck_settings,
        crate::precheck::precheck_set_auto,
        crate::precheck::precheck_pending,
        ui_log,
        set_nickname,
        identity_export,
        identity_import,
        video_set_tiles,
        video_set_viewport,
        video_stats,
        session_view,
        session_connect,
        session_host,
        session_join_link,
        set_turn,
        set_lobby,
        session_lobby_admit,
        session_disconnect,
        session_join,
        session_leave,
        chat_send,
        audio_devices,
        audio_add_mic,
        audio_add_tone,
        audio_remove,
        audio_rename,
        audio_settings,
        audio_set_output,
        audio_master,
        audio_subscribe,
        video_sources,
        video_add,
        channel_remove,
        record_start,
        record_stop,
        record_answer,
        record_invite,
        record_status,
        record_list,
        record_open,
        record_export,
        record_mark,
        record_mark_rename,
        file_send,
        file_transfers,
        record_collect,
        record_collect_auto,
        record_collect_skip,
        player_list,
        player_create,
        player_add_files,
        player_remove_item,
        player_set_loop,
        player_play,
        player_stop,
        broadcast_config,
        broadcast_set_config,
        broadcast_start,
        broadcast_stop,
        broadcast_status,
        broadcast_health,
        broadcast_sources,
        broadcast_start_output,
        broadcast_stop_output,
        broadcast_set_scene,
        broadcast_take,
        broadcast_pick_background,
        broadcast_toggle_overlay,
        broadcast_layout,
        broadcast_transform,
        audio_toggle_mute,
        audio_talkback,
        audio_program_config,
        audio_program_set,
        audio_loudness_reset,
        mixer_presets,
        mixer_preset_save,
        mixer_preset_load,
        mixer_preset_delete,
        producer_set,
        producer_states,
        producer_allowed,
        producer_set_allowed,
        ui_prefs,
        ui_set_prefs,
        friends_view,
        friends_invite,
        friends_use_invite,
        friends_request,
        friends_offer_peer,
        friends_respond,
        friends_remove,
        friends_call,
    ]
}

/// 自分のマイクのチャネルの送信停止(ミュート)を切り替える. 切り替えた後の状態を返す
#[tauri::command]
fn audio_toggle_mute(state: State<SharedApp>) -> CmdResult<bool> {
    let mics: Vec<_> = state.audio.status().into_iter().filter(|c| c.mic).collect();
    // 1 つでも出ていれば全部止め、全部止まっていれば全部出す
    let mute = mics.iter().any(|c| !c.settings.mute);
    for c in mics {
        state.audio.set_settings(&c.key, ChannelSettings { mute, ..c.settings }).map_err(errs)?;
    }
    Ok(mute)
}

/// UI の設定(ショートカット・パネルの幅など. 中身は UI が決める)
#[tauri::command]
fn ui_prefs(state: State<SharedApp>) -> serde_json::Value {
    let p = state.me.lock().dir.join("ui.json");
    crate::json_file::load(&p).unwrap_or(serde_json::json!({}))
}

#[tauri::command]
fn ui_set_prefs(state: State<SharedApp>, prefs: serde_json::Value) -> CmdResult<()> {
    let p = state.me.lock().dir.join("ui.json");
    crate::json_file::save(&p, &prefs).map_err(errs)
}

/// UI のエラーやログを、アプリのログに出す
#[tauri::command]
fn ui_log(level: String, msg: String) {
    match level.as_str() {
        "error" => tracing::error!("ui: {msg}"),
        "warn" => tracing::warn!("ui: {msg}"),
        _ => tracing::info!("ui: {msg}"),
    }
}

#[derive(Serialize)]
struct AppInfo {
    version: String,
    /// 開発用のビルド(デバッグビルド)か. 本番のビルドではテスト映像・テスト音を出さない
    dev: bool,
    user_id: String,
    nickname: String,
    public_key: String,
    os: String,
    server_url: String,
    turn: Option<crate::profile::TurnConfig>,
}

#[tauri::command]
fn app_info(state: State<SharedApp>) -> AppInfo {
    let me = state.me.lock();
    AppInfo {
        version: env!("CARGO_PKG_VERSION").to_string(),
        dev: cfg!(debug_assertions),
        user_id: me.identity.user_id(),
        nickname: me.profile.nickname.clone(),
        public_key: me.identity.public_key_b64(),
        os: std::env::consts::OS.to_string(),
        server_url: me.profile.server_url.clone(),
        turn: me.profile.turn.clone(),
    }
}

#[tauri::command]
fn set_nickname(state: State<SharedApp>, session: State<Session>, nickname: String) -> CmdResult<()> {
    let nickname = nickname.trim().to_string();
    if nickname.is_empty() || nickname.chars().count() > 32 {
        return Err("ニックネームは 1〜32 文字にしてください".into());
    }
    {
        let mut me = state.me.lock();
        me.profile.nickname = nickname.clone();
        me.save().map_err(err)?;
    }
    session.send(tsumami_protocol::ClientMsg::SetNickname { nickname: nickname.clone() });
    session.broadcast(PeerMsg::Hello { peer: state.me.lock().peer_info() });
    Ok(())
}

/// 取り消せない操作の前の確認(OS のダイアログ). ok はやる側のボタンの文言. やるなら true
#[tauri::command]
async fn confirm(app: AppHandle, title: String, message: String, ok: String) -> CmdResult<bool> {
    use tauri_plugin_dialog::{DialogExt, MessageDialogButtons, MessageDialogKind};
    let (tx, rx) = tokio::sync::oneshot::channel();
    app.dialog()
        .message(message)
        .title(title)
        .kind(MessageDialogKind::Warning)
        .buttons(MessageDialogButtons::OkCancelCustom(ok, "やめる".into()))
        .show(move |yes| {
            let _ = tx.send(yes);
        });
    Ok(rx.await.unwrap_or(false))
}

/// 秘密鍵をパスフレーズで暗号化して書き出す(保存先はダイアログで選ぶ). 書き出した場所を返す. やめたら None
#[tauri::command]
async fn identity_export(app: AppHandle, state: State<'_, SharedApp>, passphrase: String) -> CmdResult<Option<String>> {
    use tauri_plugin_dialog::DialogExt;
    let state = state.inner().clone();
    tauri::async_runtime::spawn_blocking(move || {
        let ext = tsumami_identity::export::EXTENSION;
        let name = format!("tsumami-{}.{ext}", state.me.lock().identity.user_id());
        let Some(path) =
            app.dialog().file().set_file_name(name).add_filter("Tsumami の鍵", &[ext]).blocking_save_file()
        else {
            return Ok(None);
        };
        let path = path.into_path()?;
        state.me.lock().export_key(&path, &passphrase)?;
        Ok(Some(path.display().to_string()))
    })
    .await
    .map_err(err)?
    .map_err(errs)
}

/// 書き出した鍵のファイルを読み、ID を置き換える(確認のダイアログを出す). 新しい ID を返す. やめたら None
#[tauri::command]
async fn identity_import(
    app: AppHandle,
    state: State<'_, SharedApp>,
    session: State<'_, Session>,
    passphrase: String,
) -> CmdResult<Option<String>> {
    use tauri_plugin_dialog::{DialogExt, MessageDialogButtons, MessageDialogKind};
    let (state, session) = (state.inner().clone(), session.inner().clone());
    tauri::async_runtime::spawn_blocking(move || {
        let ext = tsumami_identity::export::EXTENSION;
        let Some(path) = app.dialog().file().add_filter("Tsumami の鍵", &[ext]).blocking_pick_file() else {
            return Ok(None);
        };
        let path = path.into_path()?;
        crate::profile::import_key(&state, &session, &path, &passphrase, |old, new| {
            app.dialog()
                .message(format!(
                    "ID が {old} から {new} に置き換わります.\n\
                     今の ID の秘密鍵は消えるので、書き出していなければ元に戻せません. 今の ID で友達になった相手からは、別の人に見えます."
                ))
                .title("ID の置き換え")
                .kind(MessageDialogKind::Warning)
                .buttons(MessageDialogButtons::OkCancelCustom("置き換える".into(), "やめる".into()))
                .blocking_show()
        })
    })
    .await
    .map_err(err)?
    .map_err(errs)
}

#[tauri::command]
fn video_set_tiles(app: AppHandle, video: State<SharedVideo>, tiles: Vec<Tile>) {
    video::set_tiles(&app, &video, tiles);
}

#[tauri::command]
fn video_set_viewport(app: AppHandle, video: State<SharedVideo>, height: f32) {
    video::set_viewport(&app, &video, height);
}

#[tauri::command]
fn video_stats(video: State<SharedVideo>) -> f64 {
    video.lock().fps
}

#[tauri::command]
fn session_view(session: State<Session>) -> SessionView {
    session.view()
}

#[tauri::command]
async fn session_connect(state: State<'_, SharedApp>, session: State<'_, Session>, url: String) -> CmdResult<()> {
    let url = url.trim().to_string();
    session.connect(&url).await.map_err(errs)?;
    let mut me = state.me.lock();
    me.profile.server_url = url;
    me.save().map_err(err)
}

#[tauri::command]
async fn session_host(
    session: State<'_, Session>,
    port: u16,
    portmap: Option<bool>,
) -> CmdResult<crate::session::HostInfo> {
    session.host(port, portmap.unwrap_or(true)).await.map_err(errs)
}

/// 招待リンク(`tsumami://join?...`)で参加する
#[tauri::command]
async fn session_join_link(session: State<'_, Session>, link: String) -> CmdResult<()> {
    session.join_link(&link).await.map_err(errs)
}

/// TURN の設定(URL が空なら使わない). 次に始める接続から使う
#[tauri::command]
fn set_turn(state: State<SharedApp>, turn: crate::profile::TurnConfig) -> CmdResult<()> {
    let turn = crate::profile::TurnConfig {
        url: turn.url.trim().to_string(),
        username: turn.username.trim().to_string(),
        secret: turn.secret.trim().to_string(),
        ..turn
    };
    if !turn.url.is_empty() {
        tsumami_transport::turn::parse_url(&turn.url).map_err(errs)?;
    }
    let mut me = state.me.lock();
    me.profile.turn = (!turn.url.is_empty()).then_some(turn);
    me.save().map_err(err)
}

/// ホストのときの待合室の設定(保存する). 会議中に変えたら、すぐ効く
#[tauri::command]
fn set_lobby(session: State<Session>, enabled: bool, friends: bool) -> CmdResult<()> {
    session.set_lobby(crate::profile::LobbySettings { enabled, friends }, true).map_err(errs)
}

/// 待合室の人を入れる / 断る(ホストのとき)
#[tauri::command]
fn session_lobby_admit(session: State<Session>, user_id: String, accept: bool) {
    session.lobby_admit(&user_id, accept);
}

#[tauri::command]
fn session_disconnect(session: State<Session>) {
    session.disconnect();
}

#[tauri::command]
fn session_join(session: State<Session>, room: String) -> CmdResult<()> {
    session.join(&room).map_err(errs)
}

#[tauri::command]
fn session_leave(session: State<Session>) {
    session.leave();
}

#[tauri::command]
fn chat_send(session: State<Session>, text: String) {
    session.broadcast(PeerMsg::Chat { text });
}

#[tauri::command]
fn audio_devices() -> tsumami_engine::audio::io::Devices {
    AudioEngine::devices()
}

/// マイクを足す. pick は使う端子(省くと全端子の平均)
#[tauri::command]
fn audio_add_mic(
    state: State<SharedApp>,
    session: State<Session>,
    device: Option<String>,
    pick: Option<tsumami_engine::audio::bus::InputPick>,
    label: String,
) -> CmdResult<u32> {
    let device = device.filter(|d| !d.is_empty());
    crate::mics::add(&state, &session, device, pick.unwrap_or_default(), &label).map_err(errs)
}

/// トークバックの on / off(key を省くと自分のマイクのチャネルすべて)
#[tauri::command]
fn audio_talkback(state: State<SharedApp>, session: State<Session>, key: Option<String>, on: bool) -> CmdResult<()> {
    crate::mixer::talkback(&state, &session, key.as_deref(), on).map(|_| ()).map_err(errs)
}

#[tauri::command]
fn audio_program_config(state: State<SharedApp>) -> crate::mixer::ProgramConfig {
    crate::mixer::program_config(&state)
}

#[tauri::command]
fn audio_program_set(
    state: State<SharedApp>,
    config: crate::mixer::ProgramConfig,
) -> CmdResult<crate::mixer::ProgramConfig> {
    crate::mixer::set_program_config(&state, config).map_err(errs)
}

/// 積分ラウドネスを数え直す
#[tauri::command]
fn audio_loudness_reset(state: State<SharedApp>) {
    state.audio.reset_loudness();
}

#[tauri::command]
fn mixer_presets(state: State<SharedApp>) -> Vec<String> {
    crate::mixer::preset_names(&state)
}

#[tauri::command]
fn mixer_preset_save(state: State<SharedApp>, session: State<Session>, name: String) -> CmdResult<()> {
    crate::mixer::save_preset(&state, &session, &name).map_err(errs)
}

/// 呼び出す. 設定を変えたチャネルの数を返す
#[tauri::command]
fn mixer_preset_load(state: State<SharedApp>, session: State<Session>, name: String) -> CmdResult<usize> {
    crate::mixer::load_preset(&state, &session, &name).map_err(errs)
}

#[tauri::command]
fn mixer_preset_delete(state: State<SharedApp>, name: String) -> CmdResult<()> {
    crate::mixer::delete_preset(&state, &name).map_err(errs)
}

/// プロデューサーとして、相手のマイクのチャネル(peer:<ID>:<チャネル>)の入力の音量・送信停止を変える
#[tauri::command]
fn producer_set(session: State<Session>, key: String, gain_db: Option<f32>, mute: Option<bool>) -> CmdResult<()> {
    crate::mixer::producer_send(&session, &key, gain_db, mute).map_err(errs)
}

#[tauri::command]
fn producer_states() -> std::collections::HashMap<String, serde_json::Value> {
    crate::mixer::producer_states()
}

/// 自分のマイクの操作を許可した相手
#[tauri::command]
fn producer_allowed(state: State<SharedApp>) -> Vec<String> {
    crate::mixer::allowed(&state)
}

#[tauri::command]
fn producer_set_allowed(state: State<SharedApp>, user_id: String, allow: bool) -> CmdResult<()> {
    crate::mixer::set_allowed(&state, &user_id, allow).map_err(errs)
}

#[tauri::command]
fn audio_add_tone(state: State<SharedApp>, session: State<Session>, label: String) -> CmdResult<u32> {
    let info = session.add_local(MediaKind::Audio, &label, SourceKind::Player).map_err(errs)?;
    state.audio.add_local(info.id, &label, LocalSource::Tone, ChannelSettings::default()).map_err(errs)?;
    Ok(info.id)
}

#[tauri::command]
fn audio_remove(state: State<SharedApp>, session: State<Session>, id: u32) {
    remove_channel(&state, &session, id);
}

#[tauri::command]
fn audio_rename(state: State<SharedApp>, session: State<Session>, key: String, label: String) {
    state.audio.rename(&key, &label);
    if let Some(id) = key.strip_prefix("local:").and_then(|s| s.parse().ok()) {
        session.rename_local(id, &label);
    }
}

#[tauri::command]
fn audio_settings(state: State<SharedApp>, key: String, settings: ChannelSettings) -> CmdResult<()> {
    state.audio.set_settings(&key, settings.clone()).map_err(errs)?;
    crate::mics::on_settings(&state, &key, &settings);
    Ok(())
}

#[tauri::command]
fn audio_set_output(state: State<SharedApp>, device: Option<String>) -> CmdResult<String> {
    state.audio.set_output_device(device.filter(|d| !d.is_empty())).map_err(errs)
}

/// 今の出力デバイス(空は既定)とモニター全体の音量
#[tauri::command]
fn audio_output_state(state: State<SharedApp>) -> serde_json::Value {
    let (device, db) = state.audio.output_state();
    serde_json::json!({ "device": device.unwrap_or_default(), "master_db": db })
}

#[tauri::command]
fn audio_master(state: State<SharedApp>, db: f32) {
    state.audio.set_master_monitor(db);
}

/// チャネルの状態とメーターを、約 20 回/秒で送り続ける(UI の canvas に描く)
#[tauri::command]
fn audio_subscribe(state: State<SharedApp>, on_event: Channel<serde_json::Value>) {
    let state = state.inner().clone();
    std::thread::spawn(move || {
        loop {
            let v = serde_json::json!({
                "channels": state.audio.status(),
                "levels": state.audio.levels(),
                "program": state.audio.program_status(),
            });
            if on_event.send(v).is_err() {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    });
}

#[derive(Serialize)]
struct VideoSources {
    cameras: Vec<tsumami_engine::video::capture::Target>,
    screens: Vec<tsumami_engine::video::capture::Target>,
    windows: Vec<tsumami_engine::video::capture::Target>,
    /// 画面収録の許可(macOS. ないと、ほかのアプリのウィンドウが一覧に出ない)
    #[serde(rename = "screenAllowed")]
    screen_allowed: bool,
}

/// 映像の入力元の一覧(カメラ・画面・ウィンドウ)
#[tauri::command]
async fn video_sources() -> VideoSources {
    tauri::async_runtime::spawn_blocking(|| VideoSources {
        // 許可がなければ、ここで OS に許可を求める(一覧を開いたとき)
        screen_allowed: tsumami_engine::video::screen_capture_allowed(true),
        cameras: tsumami_engine::video::list_cameras(),
        screens: tsumami_engine::video::list_screens(),
        windows: tsumami_engine::video::list_windows(),
    })
    .await
    .unwrap_or(VideoSources { cameras: vec![], screens: vec![], windows: vec![], screen_allowed: true })
}

#[tauri::command]
async fn video_add(
    state: State<'_, SharedApp>,
    session: State<'_, Session>,
    source: tsumami_engine::video::CaptureSource,
    label: String,
) -> CmdResult<u32> {
    let (state, session) = (state.inner().clone(), session.inner().clone());
    tauri::async_runtime::spawn_blocking(move || crate::media::add_local(&state, &session, source, &label))
        .await
        .map_err(err)?
        .map(|i| i.id)
        .map_err(errs)
}

/// 自分のチャネル(音声・映像)を消す
#[tauri::command]
fn channel_remove(state: State<SharedApp>, session: State<Session>, id: u32) {
    remove_channel(&state, &session, id);
}

pub(crate) fn remove_channel(state: &SharedApp, session: &Session, id: u32) {
    crate::whep_input::on_channel_removed(state, session, id);
    crate::mixer::on_channel_removed(state, session, id);
    crate::players::on_channel_removed(state, id);
    state.audio.remove_local(id);
    crate::media::remove_local(state, id);
    session.remove_local(id);
}

/// 収録を始める. all なら全員で(自分が共通時刻の基準)
#[tauri::command]
fn record_start(app: AppHandle, state: State<SharedApp>, session: State<Session>, all: bool) -> CmdResult<()> {
    if all {
        crate::recording::start_all(&app, &state, &session).map(|_| ()).map_err(errs)
    } else {
        let id = format!("solo{}", crate::clock::now_micros());
        let me = state.me.lock().identity.user_id();
        crate::recording::start(&app, &state, &session, &id, &me, false).map_err(errs)
    }
}

#[tauri::command]
fn record_stop(app: AppHandle, state: State<SharedApp>, session: State<Session>) -> CmdResult<Option<String>> {
    crate::recording::stop_all(&app, &state, &session).map(|d| d.map(|p| p.display().to_string())).map_err(errs)
}

/// 相手からの全員の収録の誘いに答える(accept なら自分の分も録る)
#[tauri::command]
fn record_answer(app: AppHandle, state: State<SharedApp>, session: State<Session>, accept: bool) -> CmdResult<()> {
    crate::recording::answer(&app, &state, &session, accept).map_err(errs)
}

#[tauri::command]
fn record_invite(state: State<SharedApp>) -> Option<crate::recording::Invite> {
    crate::recording::invite(&state)
}

#[tauri::command]
fn record_status(state: State<SharedApp>) -> crate::recording::RecordStatus {
    crate::recording::status(&state)
}

#[tauri::command]
fn record_list(state: State<SharedApp>) -> Vec<crate::recording::RecSession> {
    crate::recording::list(&state)
}

/// 収録のフォルダを開く(path を省くと収録全体のフォルダ)
#[tauri::command]
fn record_open(state: State<SharedApp>, path: Option<String>) -> CmdResult<()> {
    let p = match path {
        // 収録のフォルダの中のフォルダだけ開く(ファイルを渡すと OS がそれを実行・表示してしまうため)
        Some(p) => {
            let (p, _) = crate::recording::inside_root(&state, std::path::Path::new(&p)).map_err(errs)?;
            if !p.is_dir() {
                return Err("フォルダではありません".into());
            }
            p
        }
        None => crate::recording::root(&state),
    };
    crate::recording::open_folder(&p).map_err(errs)
}

/// 収録を、ほかの参加者の分とあわせて位置をそろえて書き出す. 書き出したフォルダを返す
#[tauri::command]
async fn record_export(state: State<'_, SharedApp>, dir: String) -> CmdResult<String> {
    let root = crate::recording::root(&state);
    let (dir, _) = crate::recording::inside_root(&state, std::path::Path::new(&dir)).map_err(errs)?;
    tauri::async_runtime::spawn_blocking(move || crate::align::export(&root, &dir))
        .await
        .map_err(err)?
        .map(|p| p.display().to_string())
        .map_err(errs)
}

/// 収録中にマーカーを付ける(全員の収録に入る)
#[tauri::command]
fn record_mark(
    app: AppHandle,
    state: State<SharedApp>,
    session: State<Session>,
) -> CmdResult<crate::recording::Marker> {
    crate::recording::add_marker(&app, &state, &session).map_err(errs)
}

/// マーカーの名前を変える. dir は保存した収録のフォルダ(省くと今の収録)
#[tauri::command]
fn record_mark_rename(
    app: AppHandle,
    state: State<SharedApp>,
    session: State<Session>,
    dir: Option<String>,
    id: String,
    name: String,
) -> CmdResult<()> {
    let dir = match dir {
        Some(d) => Some(crate::recording::inside_root(&state, std::path::Path::new(&d)).map_err(errs)?.0),
        None => None,
    };
    crate::recording::rename_marker(&app, &state, &session, dir.as_deref(), &id, &name).map_err(errs)
}

/// ファイルを送る. to が None なら、つながっている全員に
#[tauri::command]
fn file_send(
    app: AppHandle,
    state: State<SharedApp>,
    session: State<Session>,
    path: String,
    to: Option<String>,
) -> CmdResult<()> {
    // 収録のフォルダの中のファイルだけ送れる
    let (canon, rel) = crate::recording::inside_root(&state, std::path::Path::new(&path)).map_err(errs)?;
    if !canon.is_file() {
        return Err("ファイルではありません".into());
    }
    // 受け取る側での名前は「/」区切り(Windows の「\」のままだと、ほかの OS で 1 つの名前になる)
    let name = rel.iter().map(|c| c.to_string_lossy()).collect::<Vec<_>>().join("/");
    let targets: Vec<String> = match to {
        Some(u) => vec![u],
        None => session.connected_peers().into_iter().map(|p| p.user_id).collect(),
    };
    if targets.is_empty() {
        return Err("送る相手がいません".into());
    }
    for uid in targets {
        crate::files::send(&app, &state, &session, &uid, canon.clone(), name.clone()).map_err(errs)?;
    }
    Ok(())
}

#[tauri::command]
fn file_transfers(state: State<SharedApp>) -> Vec<crate::files::Transfer> {
    crate::files::transfers(&state)
}

/// 収録の回収の進み具合(集める側・送る側)
#[tauri::command]
fn record_collect(app: AppHandle, state: State<SharedApp>, session: State<Session>) -> crate::collect::CollectStatus {
    crate::collect::status(&app, &state, &session)
}

/// 全員の分がそろったら自動で書き出すか
#[tauri::command]
fn record_collect_auto(state: State<SharedApp>, on: bool) {
    crate::collect::set_auto_export(&state, on);
}

/// 参加者を待たない(収録していなかった人など)
#[tauri::command]
fn record_collect_skip(app: AppHandle, state: State<SharedApp>, session: String, uid: String) {
    crate::collect::skip(&state, &session, &uid);
    crate::collect::check(&app, &state);
}

#[tauri::command]
fn player_list(state: State<SharedApp>) -> Vec<crate::players::PlayerView> {
    crate::players::list(&state)
}

#[tauri::command]
fn player_create(state: State<SharedApp>, session: State<Session>, label: String, exclusive: bool) -> CmdResult<u32> {
    let c = crate::players::PlayerConfig { label, exclusive, items: vec![] };
    let id = crate::players::create(&state, &session, c).map_err(errs)?;
    Ok(id)
}

/// ファイルを選んでプレイヤーに追加する
#[tauri::command]
async fn player_add_files(app: AppHandle, state: State<'_, SharedApp>, channel: u32) -> CmdResult<()> {
    use tauri_plugin_dialog::DialogExt;
    let state = state.inner().clone();
    tauri::async_runtime::spawn_blocking(move || {
        let picked =
            app.dialog().file().add_filter("音声", &["wav", "flac", "mp3", "ogg", "m4a", "aac"]).blocking_pick_files();
        let paths: Vec<std::path::PathBuf> =
            picked.unwrap_or_default().into_iter().filter_map(|p| p.into_path().ok()).collect();
        crate::players::add_files(&state, channel, paths)
    })
    .await
    .map_err(err)?
    .map_err(errs)
}

#[tauri::command]
fn player_remove_item(state: State<SharedApp>, channel: u32, index: usize) -> CmdResult<()> {
    crate::players::remove_item(&state, channel, index).map_err(errs)
}

#[tauri::command]
fn player_set_loop(state: State<SharedApp>, channel: u32, index: usize, looped: bool) -> CmdResult<()> {
    crate::players::set_loop(&state, channel, index, looped).map_err(errs)
}

#[tauri::command]
fn player_play(state: State<SharedApp>, channel: u32, index: usize, fade_ms: f32) -> CmdResult<()> {
    crate::players::play(&state, channel, index, fade_ms).map_err(errs)
}

#[tauri::command]
fn player_stop(state: State<SharedApp>, channel: u32, index: Option<usize>, fade_ms: f32) -> CmdResult<()> {
    crate::players::stop(&state, channel, index, fade_ms).map_err(errs)
}

#[tauri::command]
fn broadcast_config(state: State<SharedApp>) -> crate::broadcast::BroadcastConfig {
    crate::broadcast::config(&state)
}

#[tauri::command]
fn broadcast_set_config(
    state: State<SharedApp>,
    config: crate::broadcast::BroadcastConfig,
) -> CmdResult<crate::broadcast::BroadcastConfig> {
    crate::broadcast::set_config(&state, config).map_err(errs)
}

/// 配信の合成を始める. live なら有効な送り先すべてにも送る(false はプレビューだけ)
#[tauri::command]
async fn broadcast_start(state: State<'_, SharedApp>, session: State<'_, Session>, live: bool) -> CmdResult<()> {
    crate::broadcast::start(&state.inner().clone(), &session.inner().clone(), live).await.map_err(errs)?;
    // 積分ラウドネスは配信を始めてから数える
    if live {
        state.audio.reset_loudness();
    }
    Ok(())
}

/// 送り先を 1 つ始める
#[tauri::command]
async fn broadcast_start_output(state: State<'_, SharedApp>, session: State<'_, Session>, id: String) -> CmdResult<()> {
    crate::broadcast::start_output(&state.inner().clone(), &session.inner().clone(), &id).await.map_err(errs)
}

#[tauri::command]
fn broadcast_stop_output(state: State<SharedApp>, id: String) {
    crate::broadcast::stop_output(&state, &id);
}

/// シーンを選ぶ(ID か名前). 次のシーン方式なら次のシーンに置いて true、そうでなければすぐ本番に出して false
#[tauri::command]
fn broadcast_set_scene(state: State<SharedApp>, session: State<Session>, id: String) -> CmdResult<bool> {
    crate::broadcast::select_scene(&state, &session, &id).map_err(errs)
}

/// 次のシーンを本番に出す. 本番に出したシーンの名前を返す
#[tauri::command]
fn broadcast_take(state: State<SharedApp>, session: State<Session>) -> CmdResult<String> {
    crate::broadcast::take(&state, &session).map_err(errs)
}

/// 背景画像(overlay なら重ねる画像)を選ぶ. データフォルダに複製したパスを返す(やめたときは None)
#[tauri::command]
async fn broadcast_pick_background(
    app: AppHandle,
    state: State<'_, SharedApp>,
    overlay: Option<bool>,
) -> CmdResult<Option<String>> {
    use tauri_plugin_dialog::DialogExt;
    let state = state.inner().clone();
    tauri::async_runtime::spawn_blocking(move || {
        let Some(p) = app.dialog().file().add_filter("画像", &["png", "jpg", "jpeg"]).blocking_pick_file() else {
            return Ok(None);
        };
        let p = p.into_path().map_err(err)?;
        let dir = if overlay.unwrap_or(false) { "overlays" } else { "backgrounds" };
        crate::broadcast::import_image(&state, &p, dir).map(Some).map_err(errs)
    })
    .await
    .map_err(err)?
}

/// 重ねる要素の表示・非表示を切り替える(id は要素の ID か、今のシーンの番号). 表示しているかを返す
#[tauri::command]
fn broadcast_toggle_overlay(
    app: AppHandle,
    state: State<SharedApp>,
    id: String,
    visible: Option<bool>,
) -> CmdResult<bool> {
    let v = crate::broadcast::toggle_overlay(&state, &id, visible).map_err(errs)?;
    let _ = tauri::Emitter::emit(&app, "broadcast_config_changed", ());
    Ok(v)
}

/// 本番のシーンで描いた映像・重ねる要素の位置(合成していなければ None)
#[tauri::command]
fn broadcast_layout(state: State<SharedApp>) -> Option<crate::broadcast::transform::LayoutView> {
    crate::broadcast::transform::layout(&state)
}

/// 配信の映像のドラッグ操作: 映像・重ねる要素の位置・大きさ・回転・切り抜きを変える. save は離したとき
#[tauri::command]
fn broadcast_transform(
    app: AppHandle,
    state: State<SharedApp>,
    scene: String,
    item: crate::broadcast::transform::Transform,
    save: bool,
) -> CmdResult<()> {
    crate::broadcast::transform::transform(&state, &scene, item, save).map_err(errs)?;
    if save {
        let _ = tauri::Emitter::emit(&app, "broadcast_config_changed", ());
    }
    Ok(())
}

#[tauri::command]
fn broadcast_stop(state: State<SharedApp>) {
    crate::broadcast::stop(&state);
}

#[tauri::command]
fn broadcast_status(state: State<SharedApp>) -> crate::broadcast::BroadcastStatus {
    crate::broadcast::status(&state)
}

/// 配信の状態(送り先ごとのアプリ側・サーバー側の数と問題)
#[tauri::command]
fn broadcast_health(state: State<SharedApp>) -> Vec<crate::broadcast::health::OutputHealth> {
    crate::broadcast::health(&state)
}

#[tauri::command]
fn broadcast_sources(state: State<SharedApp>) -> Vec<String> {
    crate::broadcast::sources(&state)
}

#[tauri::command]
fn friends_view(state: State<SharedApp>) -> crate::friends::FriendsView {
    crate::friends::view(&state)
}

/// 招待コードを発行する(結果はイベント `invite` で届く)
#[tauri::command]
fn friends_invite(session: State<Session>) -> CmdResult<()> {
    if !session.is_connected() {
        return Err("ランデブーに接続していません".into());
    }
    session.send(tsumami_protocol::ClientMsg::CreateInvite);
    Ok(())
}

#[tauri::command]
fn friends_use_invite(state: State<SharedApp>, session: State<Session>, code: String) -> CmdResult<()> {
    crate::friends::use_invite(&state, &session, code.trim()).map_err(errs)
}

#[tauri::command]
fn friends_request(state: State<SharedApp>, session: State<Session>, user_id: String) -> CmdResult<()> {
    crate::friends::request(&state, &session, user_id.trim()).map_err(errs)
}

#[tauri::command]
fn friends_offer_peer(state: State<SharedApp>, session: State<Session>, user_id: String) {
    crate::friends::offer_peer(&state, &session, &user_id);
}

#[tauri::command]
fn friends_respond(
    app: AppHandle,
    state: State<SharedApp>,
    session: State<Session>,
    user_id: String,
    accept: bool,
) -> CmdResult<()> {
    crate::friends::respond(&app, &state, &session, &user_id, accept).map_err(errs)
}

#[tauri::command]
fn friends_remove(app: AppHandle, state: State<SharedApp>, session: State<Session>, user_id: String) {
    crate::friends::remove(&app, &state, &session, &user_id);
}

#[tauri::command]
fn friends_call(session: State<Session>, user_id: String) -> CmdResult<String> {
    crate::friends::call(&session, &user_id).map_err(errs)
}
