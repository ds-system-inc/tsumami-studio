//! マイクのチャネル(アプリ側). 設定(エコーキャンセル・エフェクト・音量など)はデバイスと端子ごとに `mics.json` に保存し、
//! 次に同じデバイス・同じ端子のマイクを足したときに戻す. 送信停止は戻さない(気づかずに音が届かなくならないように).
//! キーはデバイス名(既定のデバイスは空)で、端子を選んだときは `デバイス名#1`・`デバイス名#1-2` のように端子を付ける.

use std::collections::HashMap;
use std::path::PathBuf;

use anyhow::Result;
use tsumami_engine::audio::bus::InputPick;
use tsumami_engine::audio::{ChannelSettings, LocalSource};
use tsumami_protocol::{MediaKind, SourceKind};

use crate::SharedApp;
use crate::session::Session;

fn config_path(state: &SharedApp) -> PathBuf {
    state.me.lock().dir.join("mics.json")
}

fn load_all(state: &SharedApp) -> HashMap<String, ChannelSettings> {
    crate::json_file::load(&config_path(state)).unwrap_or_default()
}

/// `mics.json` のキー(デバイスと端子)
pub fn config_key(device: &str, pick: InputPick) -> String {
    match pick {
        InputPick::Mix => device.to_string(),
        p => format!("{device}#{}", p.label()),
    }
}

/// マイクのチャネルを足す(device が None なら既定のデバイス. pick は使う端子)
pub fn add(state: &SharedApp, session: &Session, device: Option<String>, pick: InputPick, label: &str) -> Result<u32> {
    let key = config_key(device.as_deref().unwrap_or_default(), pick);
    let info = session.add_local(MediaKind::Audio, label, SourceKind::Microphone { device: key.clone() })?;
    let settings = load_all(state)
        .remove(&key)
        .map(|s| ChannelSettings { mute: false, solo: false, ..s })
        .unwrap_or_else(ChannelSettings::local_mic);
    if let Err(e) = state.audio.add_local(info.id, label, LocalSource::Mic { device, pick }, settings) {
        session.remove_local(info.id);
        return Err(e);
    }
    Ok(info.id)
}

/// チャネルの設定が変わったとき(マイクのチャネルなら保存する)
pub fn on_settings(state: &SharedApp, key: &str, settings: &ChannelSettings) {
    let Some((device, pick)) = state.audio.mic_input(key) else { return };
    let mut all = load_all(state);
    all.insert(config_key(&device, pick), settings.clone());
    crate::json_file::save_or_warn(&config_path(state), &all, "マイクの設定");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_key_includes_terminal() {
        // 全端子の平均は、端子を選べなかったときと同じキー(前の設定がそのまま使える)
        assert_eq!(config_key("IF", InputPick::Mix), "IF");
        assert_eq!(config_key("IF", InputPick::Mono { ch: 0 }), "IF#1");
        assert_eq!(config_key("IF", InputPick::Stereo { l: 2, r: 3 }), "IF#3-4");
        assert_eq!(config_key("", InputPick::Mono { ch: 1 }), "#2");
    }
}
