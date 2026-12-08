//! SE・BGM のプレイヤー(アプリ側). 設定は `players.json` に保存し、起動時に戻す.

use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{Context, Result};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use tsumami_engine::audio::player::{Player, load};
use tsumami_engine::audio::{ChannelSettings, LocalSource};
use tsumami_protocol::{MediaKind, SourceKind};

use crate::SharedApp;
use crate::session::Session;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ItemConfig {
    pub path: String,
    pub looped: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PlayerConfig {
    pub label: String,
    /// 同時に鳴らすのを 1 つだけにする(BGM 向け)
    pub exclusive: bool,
    pub items: Vec<ItemConfig>,
}

struct Entry {
    channel: u32,
    config: PlayerConfig,
    player: Arc<Player>,
    /// 読み込めた項目の名前と長さ(読めなかったものは None)
    loaded: Vec<Option<(String, f64)>>,
}

#[derive(Default)]
pub struct Players {
    entries: Mutex<Vec<Entry>>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ItemView {
    pub name: String,
    pub path: String,
    pub duration: f64,
    pub looped: bool,
    pub ok: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct PlayerView {
    pub channel: u32,
    pub label: String,
    pub exclusive: bool,
    pub items: Vec<ItemView>,
    pub playing: Vec<usize>,
}

fn config_path(state: &SharedApp) -> PathBuf {
    state.me.lock().dir.join("players.json")
}

fn save(state: &SharedApp) {
    let configs: Vec<PlayerConfig> = state.players.entries.lock().iter().map(|e| e.config.clone()).collect();
    crate::json_file::save_or_warn(&config_path(state), &configs, "プレイヤーの設定");
}

/// 保存してあるプレイヤーを作り直す(起動時)
pub fn restore(state: &SharedApp, session: &Session) {
    let configs: Vec<PlayerConfig> = crate::json_file::load(&config_path(state)).unwrap_or_else(|| {
        vec![
            PlayerConfig { label: "BGM".into(), exclusive: true, items: vec![] },
            PlayerConfig { label: "SE".into(), exclusive: false, items: vec![] },
        ]
    });
    for c in configs {
        if let Err(e) = create(state, session, c) {
            tracing::warn!("プレイヤーを作れません: {e:#}");
        }
    }
    save(state);
}

/// 項目を読み込む(時間がかかるので、呼ぶ側で別スレッドにする)
fn load_item(player: &Player, path: &str) -> Option<(String, f64)> {
    match load(std::path::Path::new(path)) {
        Ok(clip) => {
            let r = (clip.name.clone(), clip.duration_sec());
            player.add_clip(clip);
            Some(r)
        }
        Err(e) => {
            tracing::warn!("{path} を読めません: {e:#}");
            // 位置を合わせるため、空の音を入れておく
            player.add_clip(tsumami_engine::audio::player::Clip { name: String::new(), samples: Arc::new(vec![]) });
            None
        }
    }
}

pub fn create(state: &SharedApp, session: &Session, config: PlayerConfig) -> Result<u32> {
    let player = Arc::new(Player::new(config.exclusive));
    let info = session.add_local(MediaKind::Audio, &config.label, SourceKind::Player)?;
    state.audio.add_local(info.id, &config.label, LocalSource::Player(player.clone()), ChannelSettings::default())?;
    let loaded = config.items.iter().map(|i| load_item(&player, &i.path)).collect();
    state.players.entries.lock().push(Entry { channel: info.id, config, player, loaded });
    Ok(info.id)
}

/// チャネルが消されたとき(プレイヤーのチャネルなら設定からも消す)
pub fn on_channel_removed(state: &SharedApp, channel: u32) {
    let before = state.players.entries.lock().len();
    state.players.entries.lock().retain(|e| e.channel != channel);
    if state.players.entries.lock().len() != before {
        save(state);
    }
}

pub fn list(state: &SharedApp) -> Vec<PlayerView> {
    state
        .players
        .entries
        .lock()
        .iter()
        .map(|e| PlayerView {
            channel: e.channel,
            label: e.config.label.clone(),
            exclusive: e.config.exclusive,
            items: e
                .config
                .items
                .iter()
                .zip(&e.loaded)
                .map(|(i, l)| ItemView {
                    name: l.as_ref().map(|x| x.0.clone()).unwrap_or_else(|| i.path.clone()),
                    path: i.path.clone(),
                    duration: l.as_ref().map(|x| x.1).unwrap_or(0.0),
                    looped: i.looped,
                    ok: l.is_some(),
                })
                .collect(),
            playing: e.player.playing().into_iter().map(|p| p.clip).collect(),
        })
        .collect()
}

fn with<R>(state: &SharedApp, channel: u32, f: impl FnOnce(&mut Entry) -> R) -> Result<R> {
    let mut g = state.players.entries.lock();
    let e = g.iter_mut().find(|e| e.channel == channel).context("プレイヤーがありません")?;
    Ok(f(e))
}

pub fn add_files(state: &SharedApp, channel: u32, paths: Vec<PathBuf>) -> Result<()> {
    let player = with(state, channel, |e| e.player.clone())?;
    for p in paths {
        let path = p.display().to_string();
        let l = load_item(&player, &path);
        with(state, channel, |e| {
            e.config.items.push(ItemConfig { path, looped: e.config.exclusive });
            e.loaded.push(l);
        })?;
    }
    save(state);
    Ok(())
}

pub fn remove_item(state: &SharedApp, channel: u32, index: usize) -> Result<()> {
    with(state, channel, |e| {
        if index < e.config.items.len() {
            e.config.items.remove(index);
            e.loaded.remove(index);
            e.player.remove_clip(index);
        }
    })?;
    save(state);
    Ok(())
}

pub fn set_loop(state: &SharedApp, channel: u32, index: usize, looped: bool) -> Result<()> {
    with(state, channel, |e| {
        if let Some(i) = e.config.items.get_mut(index) {
            i.looped = looped;
        }
    })?;
    save(state);
    Ok(())
}

pub fn play(state: &SharedApp, channel: u32, index: usize, fade_ms: f32) -> Result<()> {
    with(state, channel, |e| {
        let looped = e.config.items.get(index).map(|i| i.looped).unwrap_or(false);
        e.player.play(index, looped, fade_ms);
    })
}

pub fn stop(state: &SharedApp, channel: u32, index: Option<usize>, fade_ms: f32) -> Result<()> {
    with(state, channel, |e| e.player.stop(index, fade_ms))
}
