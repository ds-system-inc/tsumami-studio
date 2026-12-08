//! ミキサーまわり(アプリ側): 配信バスの仕上げの設定、トークバック、ミキサーの設定の保存と呼び出し(プリセット)、
//! プロデューサーの操作(相手のマイクの入力の音量・送信停止を遠隔で変える). 仕組みは docs/03-media-engine.md.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::LazyLock;
use std::time::{Duration, Instant};

use anyhow::{Result, anyhow, bail};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use tauri::Emitter;
use tsumami_engine::audio::bus::InputPick;
use tsumami_engine::audio::{ChannelSettings, ChannelStatus, ProgramSettings};
use tsumami_protocol::{PeerMsg, SourceKind};

use crate::SharedApp;
use crate::session::Session;

fn path(state: &SharedApp, name: &str) -> PathBuf {
    state.me.lock().dir.join(name)
}

/// ミキサーの設定が Rust の側で変わった(UI はストリップを描き直す)
fn changed(session: &Session) {
    let _ = session.app().emit("mixer_changed", ());
}

fn toast(session: &Session, msg: impl Into<String>) {
    let _ = session.app().emit("toast", msg.into());
}

// ---- 配信バスの仕上げ ----

/// 配信バスの設定(`audio_bus.json`). 目標のラウドネスは表示にだけ使う
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct ProgramConfig {
    #[serde(flatten)]
    pub settings: ProgramSettings,
    /// 目標(LUFS): -14(YouTube など)・-16(ポッドキャスト)・-23(放送)など
    pub target_lufs: f32,
}

impl Default for ProgramConfig {
    fn default() -> Self {
        ProgramConfig { settings: ProgramSettings::default(), target_lufs: -14.0 }
    }
}

pub fn program_config(state: &SharedApp) -> ProgramConfig {
    crate::json_file::load(&path(state, "audio_bus.json")).unwrap_or_default()
}

pub fn set_program_config(state: &SharedApp, mut c: ProgramConfig) -> Result<ProgramConfig> {
    if !(c.settings.ceiling_db.is_finite() && c.target_lufs.is_finite()) {
        bail!("値が正しくありません");
    }
    c.settings.ceiling_db = c.settings.ceiling_db.clamp(-20.0, 0.0);
    c.target_lufs = c.target_lufs.clamp(-40.0, -5.0);
    state.audio.set_program(c.settings.clone());
    crate::json_file::save(&path(state, "audio_bus.json"), &c)?;
    Ok(c)
}

/// 起動時に保存した設定を戻す
pub fn restore(state: &SharedApp) {
    state.audio.set_program(program_config(state).settings);
}

// ---- トークバック ----

/// 自分の声のチャネル(key が None ならすべて)のトークバックを on / off にする. 初めて on にしたとき、
/// トークバックを送るチャネル(別のトラック. 相手には `talkback` の印付きで知らせる)を作る
pub fn talkback(state: &SharedApp, session: &Session, key: Option<&str>, on: bool) -> Result<usize> {
    let targets: Vec<ChannelStatus> = state
        .audio
        .status()
        .into_iter()
        .filter(|c| c.voice && c.key.starts_with("local:") && key.is_none_or(|k| k == c.key))
        .collect();
    if targets.is_empty() {
        bail!("トークバックに使えるマイクのチャネルがありません");
    }
    for c in &targets {
        let id: u32 = c.key.trim_start_matches("local:").parse()?;
        if on && state.audio.talkback_channel(id).is_none() {
            let device = state.audio.mic_input(&c.key).map(|(d, p)| crate::mics::config_key(&d, p));
            let source = SourceKind::Microphone { device: device.unwrap_or_default() };
            let info = session.add_talkback(&format!("{} (トークバック)", c.label), source)?;
            if let Err(e) = state.audio.set_talkback_channel(id, info.id) {
                session.remove_local(info.id);
                return Err(e);
            }
        }
        if state.audio.talkback_channel(id).is_some() {
            state.audio.set_talkback(id, on)?;
        }
    }
    Ok(targets.len())
}

/// 自分のチャネルを消す前に呼ぶ: トークバックのチャネルも消す
pub fn on_channel_removed(state: &SharedApp, session: &Session, id: u32) {
    if let Some(tb) = state.audio.talkback_channel(id) {
        session.remove_local(tb);
    }
}

// ---- ミキサーの設定の保存と呼び出し ----

/// プリセットの中のチャネルの対応づけ
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ChannelRef {
    /// 自分のマイク: デバイス(既定は空)と端子
    Mic { device: String, pick: InputPick },
    /// 自分のプレイヤー: 名前
    Player { label: String },
    /// 相手のチャネル: 相手の ID と、相手が付けたチャネルの名前
    Remote { user_id: String, label: String },
    /// そのほか(テスト音など): 名前
    Other { label: String },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PresetChannel {
    pub target: ChannelRef,
    /// SOLO と送信停止は保存しない(呼び出しても今の状態のまま)
    pub settings: ChannelSettings,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Preset {
    pub name: String,
    pub channels: Vec<PresetChannel>,
}

fn presets_path(state: &SharedApp) -> PathBuf {
    path(state, "mixer_presets.json")
}

fn load_presets(state: &SharedApp) -> Vec<Preset> {
    crate::json_file::load(&presets_path(state)).unwrap_or_default()
}

fn channel_ref(state: &SharedApp, session: &Session, c: &ChannelStatus) -> ChannelRef {
    if let Some((device, pick)) = state.audio.mic_input(&c.key) {
        return ChannelRef::Mic { device, pick };
    }
    if state.audio.is_player(&c.key) {
        return ChannelRef::Player { label: c.label.clone() };
    }
    // 相手のチャネル: peer:<ID>:<チャネル>
    if let Some((uid, id)) = c.key.strip_prefix("peer:").and_then(|r| r.rsplit_once(':'))
        && let Some(info) = session.peer_channels(uid).into_iter().find(|i| i.id.to_string() == id)
    {
        return ChannelRef::Remote { user_id: uid.to_string(), label: info.label };
    }
    ChannelRef::Other { label: c.label.clone() }
}

/// プリセットのチャネルを今のチャネルに割り当てる(同じ対応づけのチャネルが複数あれば、並んだ順に 1 つずつ)
pub fn assign(preset: &[ChannelRef], current: &[ChannelRef]) -> Vec<Option<usize>> {
    let mut used = vec![false; preset.len()];
    current
        .iter()
        .map(|c| {
            let i = preset.iter().enumerate().position(|(i, p)| !used[i] && p == c)?;
            used[i] = true;
            Some(i)
        })
        .collect()
}

/// 保存した設定を今のチャネルに使う(SOLO・送信停止は今のまま)
fn merged(saved: &ChannelSettings, now: &ChannelSettings) -> ChannelSettings {
    ChannelSettings { solo: now.solo, mute: now.mute, ..saved.clone() }
}

pub fn preset_names(state: &SharedApp) -> Vec<String> {
    load_presets(state).into_iter().map(|p| p.name).collect()
}

pub fn save_preset(state: &SharedApp, session: &Session, name: &str) -> Result<()> {
    let name = name.trim();
    if name.is_empty() || name.chars().count() > 40 {
        bail!("名前は 1〜40 文字にしてください");
    }
    let channels = state
        .audio
        .status()
        .iter()
        .map(|c| PresetChannel {
            target: channel_ref(state, session, c),
            settings: ChannelSettings { solo: false, mute: false, ..c.settings.clone() },
        })
        .collect();
    let mut all = load_presets(state);
    all.retain(|p| p.name != name);
    all.push(Preset { name: name.into(), channels });
    crate::json_file::save(&presets_path(state), &all)
}

/// 呼び出す. 戻り値は設定を変えたチャネルの数
pub fn load_preset(state: &SharedApp, session: &Session, name: &str) -> Result<usize> {
    let p = load_presets(state).into_iter().find(|p| p.name == name).ok_or_else(|| anyhow!("ありません: {name}"))?;
    let status = state.audio.status();
    let refs: Vec<ChannelRef> = status.iter().map(|c| channel_ref(state, session, c)).collect();
    let saved: Vec<ChannelRef> = p.channels.iter().map(|c| c.target.clone()).collect();
    let mut n = 0;
    for (c, i) in status.iter().zip(assign(&saved, &refs)) {
        let Some(i) = i else { continue };
        let s = merged(&p.channels[i].settings, &c.settings);
        state.audio.set_settings(&c.key, s.clone())?;
        crate::mics::on_settings(state, &c.key, &s);
        n += 1;
    }
    changed(session);
    Ok(n)
}

pub fn delete_preset(state: &SharedApp, name: &str) -> Result<()> {
    let mut all = load_presets(state);
    all.retain(|p| p.name != name);
    crate::json_file::save(&presets_path(state), &all)
}

// ---- プロデューサーの操作 ----

/// 操作を許可した相手(`producers.json`)
#[derive(Debug, Default, Serialize, Deserialize)]
struct Producers {
    allowed: Vec<String>,
}

#[derive(Default)]
struct ProducerMem {
    /// 確認を出している相手と、そのあいだに届いた最後の操作
    asking: HashMap<String, PeerMsg>,
    /// 今回の起動のあいだ断った相手(何度も確認を出さない)
    denied: HashSet<String>,
    /// 最後に知らせた時刻(音量のつまみの操作で知らせが続かないように)
    toasted: HashMap<String, Instant>,
    /// 自分がプロデューサーとして受け取った相手の今の値(peer:<ID>:<チャネル> → 値)
    remote: HashMap<String, serde_json::Value>,
}

static PRODUCER: LazyLock<Mutex<ProducerMem>> = LazyLock::new(Default::default);

fn producers_path(state: &SharedApp) -> PathBuf {
    path(state, "producers.json")
}

pub fn allowed(state: &SharedApp) -> Vec<String> {
    crate::json_file::load::<Producers>(&producers_path(state)).unwrap_or_default().allowed
}

pub fn set_allowed(state: &SharedApp, user_id: &str, allow: bool) -> Result<()> {
    let mut p: Producers = crate::json_file::load(&producers_path(state)).unwrap_or_default();
    p.allowed.retain(|u| u != user_id);
    if allow {
        p.allowed.push(user_id.into());
        PRODUCER.lock().denied.remove(user_id);
    }
    crate::json_file::save(&producers_path(state), &p)
}

/// プロデューサーとして、相手のチャネルの入力の音量・送信停止を変える(peer:<ID>:<チャネル>)
pub fn producer_send(session: &Session, key: &str, gain_db: Option<f32>, mute: Option<bool>) -> Result<()> {
    let (uid, id) = key
        .strip_prefix("peer:")
        .and_then(|r| r.rsplit_once(':'))
        .ok_or_else(|| anyhow!("相手のチャネルではありません"))?;
    let channel: u32 = id.parse()?;
    if !is_peer_mic(session, uid, channel) {
        bail!("相手のマイクのチャネルではありません");
    }
    session.peer_send(uid, PeerMsg::ProducerSet { channel, gain_db, mute });
    Ok(())
}

/// 相手が知らせているマイクのチャネルか
fn is_peer_mic(session: &Session, uid: &str, channel: u32) -> bool {
    session.peer_channels(uid).iter().any(|c| c.id == channel && matches!(c.source, SourceKind::Microphone { .. }))
}

/// 自分がプロデューサーとして知っている、相手のチャネルの今の値
pub fn producer_states() -> HashMap<String, serde_json::Value> {
    PRODUCER.lock().remote.clone()
}

/// 相手からの ProducerSet / ProducerState
pub fn on_peer_msg(state: &SharedApp, session: &Session, uid: &str, m: PeerMsg) {
    match m {
        PeerMsg::ProducerState { channel, allowed, gain_db, mute } => {
            // 相手が知らせているマイクのチャネルのものだけ受け取る(知らないチャネルで一覧を増やされないように)
            if !is_peer_mic(session, uid, channel) {
                return;
            }
            let key = tsumami_engine::audio::remote_key(uid, channel);
            let v = serde_json::json!({ "key": key, "allowed": allowed, "gain_db": gain_db, "mute": mute });
            PRODUCER.lock().remote.insert(key, v.clone());
            let _ = session.app().emit("producer_state", v);
            if !allowed {
                let nick = session.peer_info(uid).map(|p| p.nickname).unwrap_or_default();
                toast(session, format!("{nick} はプロデューサーの操作を許可していません"));
            }
        }
        PeerMsg::ProducerSet { channel, .. } => {
            let key = tsumami_engine::audio::local_key(channel);
            let Some(c) = state.audio.status().into_iter().find(|c| c.key == key && c.voice) else {
                tracing::warn!("{uid}: プロデューサーの操作の先がマイクのチャネルではありません: {channel}");
                return;
            };
            if allowed(state).iter().any(|u| u == uid) {
                apply(state, session, uid, &c, &m);
                return;
            }
            let mut mem = PRODUCER.lock();
            if mem.denied.contains(uid) {
                drop(mem);
                reply(session, uid, channel, false, &c.settings);
                return;
            }
            let first = mem.asking.insert(uid.to_string(), m).is_none();
            drop(mem);
            if first {
                ask(state, session, uid);
            }
        }
        _ => {}
    }
}

fn reply(session: &Session, uid: &str, channel: u32, allowed: bool, s: &ChannelSettings) {
    session.peer_send(uid, PeerMsg::ProducerState { channel, allowed, gain_db: s.gain_db, mute: s.mute });
}

/// 許可した相手の操作を使う(値の範囲は受け取ったときに `PeerMsg::limited` で収めてある)
fn apply(state: &SharedApp, session: &Session, uid: &str, c: &ChannelStatus, m: &PeerMsg) {
    let PeerMsg::ProducerSet { channel, gain_db, mute } = *m else { return };
    let mut s = c.settings.clone();
    if let Some(g) = gain_db {
        s.gain_db = g;
    }
    if let Some(v) = mute {
        s.mute = v;
    }
    if let Err(e) = state.audio.set_settings(&c.key, s.clone()) {
        tracing::warn!("プロデューサーの操作を使えません: {e:#}");
        return;
    }
    crate::mics::on_settings(state, &c.key, &s);
    reply(session, uid, channel, true, &s);
    changed(session);
    // 知らせ: 送信停止は毎回、音量は 1.5 秒に 1 回まで
    let nick = session.peer_info(uid).map(|p| p.nickname).unwrap_or_default();
    let msg = match mute {
        Some(true) if !c.settings.mute => Some(format!("{nick}(プロデューサー)が「{}」の送信を止めました", c.label)),
        Some(false) if c.settings.mute => Some(format!("{nick}(プロデューサー)が「{}」の送信を再開しました", c.label)),
        _ => None,
    };
    let msg = msg.or_else(|| {
        let mut mem = PRODUCER.lock();
        let due = mem.toasted.get(uid).is_none_or(|t| t.elapsed() > Duration::from_millis(1500));
        (gain_db.is_some() && due).then(|| {
            mem.toasted.insert(uid.to_string(), Instant::now());
            format!("{nick}(プロデューサー)が「{}」の入力を {:+.1} dB にしました", c.label, s.gain_db)
        })
    });
    if let Some(msg) = msg {
        tracing::info!("{msg}");
        toast(session, msg);
    }
}

/// 初めて操作を頼まれた相手: 許可するかを確かめる(許可は保存する. 断ったら今回の起動のあいだは聞かない)
fn ask(state: &SharedApp, session: &Session, uid: &str) {
    use tauri_plugin_dialog::{DialogExt, MessageDialogButtons, MessageDialogKind};
    let nick = session.peer_info(uid).map(|p| p.nickname).unwrap_or_default();
    let (state, session, uid) = (state.clone(), session.clone(), uid.to_string());
    session
        .app()
        .dialog()
        .message(format!(
            "{nick}({uid})が、プロデューサーとしてあなたのマイクの入力の音量・送信停止を操作しようとしています.\n\
             許可すると、次からは確認せずに操作できます(ミキサーの「プロデューサーの操作」で取り消せます)."
        ))
        .title("プロデューサーの操作")
        .kind(MessageDialogKind::Info)
        .buttons(MessageDialogButtons::OkCancelCustom("許可する".into(), "許可しない".into()))
        .show(move |ok| {
            let m = PRODUCER.lock().asking.remove(&uid);
            if ok {
                if let Err(e) = set_allowed(&state, &uid, true) {
                    tracing::warn!("プロデューサーの許可を保存できません: {e:#}");
                }
                let _ = session.app().emit("producers_changed", ());
            } else {
                PRODUCER.lock().denied.insert(uid.clone());
            }
            if let Some(m @ PeerMsg::ProducerSet { channel, .. }) = m {
                let key = tsumami_engine::audio::local_key(channel);
                if let Some(c) = state.audio.status().into_iter().find(|c| c.key == key) {
                    if ok {
                        apply(&state, &session, &uid, &c, &m);
                    } else {
                        reply(&session, &uid, channel, false, &c.settings);
                    }
                }
            }
        });
}

/// 自動操作(動作確認用)
pub fn auto(state: &SharedApp, session: &Session, cmd: &str, arg: &str) -> Result<()> {
    match cmd {
        // talkback=on|off(自分の声のチャネルすべて)
        "talkback" => {
            talkback(state, session, None, arg == "on")?;
        }
        // duck=<名前の一部>:<on|off>[:<深さ dB>](下げられる側の設定)
        "duck" => {
            let mut it = arg.split(':');
            let (name, on) = (it.next().unwrap_or(""), it.next() != Some("off"));
            let depth = it.next().map(str::parse::<f32>).transpose()?;
            for c in state.audio.status().into_iter().filter(|c| c.label.contains(name)) {
                let mut s = c.settings.clone();
                s.duck.on = on;
                if let Some(d) = depth {
                    s.duck.depth_db = d;
                }
                state.audio.set_settings(&c.key, s)?;
            }
            changed(session);
        }
        // limiter=on|off|<上限 dB>
        "limiter" => {
            let mut c = program_config(state);
            match arg {
                "on" => c.settings.limiter = true,
                "off" => c.settings.limiter = false,
                v => c.settings.ceiling_db = v.parse()?,
            }
            set_program_config(state, c)?;
        }
        "preset-save" => save_preset(state, session, arg)?,
        "preset-load" => {
            let n = load_preset(state, session, arg)?;
            tracing::info!("auto: プリセット {arg} を {n} チャネルに使いました");
        }
        // producer-allow(つながっている全員を許可する)
        "producer-allow" => {
            for p in session.connected_peers() {
                set_allowed(state, &p.user_id, true)?;
            }
        }
        // producer-gain=<dB> / producer-mute=on|off(相手のマイクのチャネルすべてに)
        "producer-gain" | "producer-mute" => {
            for p in session.connected_peers() {
                for c in session.peer_channels(&p.user_id) {
                    if !matches!(c.source, SourceKind::Microphone { .. }) || c.talkback {
                        continue;
                    }
                    let key = tsumami_engine::audio::remote_key(&p.user_id, c.id);
                    if cmd == "producer-gain" {
                        producer_send(session, &key, Some(arg.parse()?), None)?;
                    } else {
                        producer_send(session, &key, None, Some(arg == "on"))?;
                    }
                }
            }
        }
        // audio-status(ミキサーと配信バスの状態をログに出す)
        "audio-status" => {
            for c in state.audio.status() {
                tracing::info!(
                    "auto: {} {:?} gain={:+.1} mute={} duck={:.1}dB tb={:?} tb_ch={} level={:?}",
                    c.key,
                    c.label,
                    c.settings.gain_db,
                    c.settings.mute,
                    c.duck_db,
                    c.talkback,
                    c.talkback_channel,
                    c.level
                );
            }
            let p = state.audio.program_status();
            tracing::info!(
                "auto: 配信バス {:?} 下げ={:.1}dB M={:?} S={:?} I={:?} peak={:?}",
                p.settings,
                p.reduction_db,
                p.momentary,
                p.short_term,
                p.integrated,
                state.audio.levels().get("bus:program")
            );
        }
        _ => bail!("知らない操作です: {cmd}"),
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mic(d: &str, pick: InputPick) -> ChannelRef {
        ChannelRef::Mic { device: d.into(), pick }
    }

    #[test]
    fn presets_match_channels() {
        let preset = vec![
            mic("IF", InputPick::Mono { ch: 0 }),
            mic("IF", InputPick::Mono { ch: 1 }),
            ChannelRef::Player { label: "BGM".into() },
            ChannelRef::Other { label: "テストトーン".into() },
            ChannelRef::Other { label: "テストトーン".into() },
            ChannelRef::Remote { user_id: "tsm_a".into(), label: "マイク".into() },
        ];
        let now = vec![
            // 同じデバイスでも端子が違えば別のチャネル
            mic("IF", InputPick::Mono { ch: 1 }),
            mic("IF", InputPick::Stereo { l: 0, r: 1 }),
            ChannelRef::Player { label: "SE".into() },
            ChannelRef::Player { label: "BGM".into() },
            ChannelRef::Other { label: "テストトーン".into() },
            ChannelRef::Other { label: "テストトーン".into() },
            ChannelRef::Other { label: "テストトーン".into() },
            ChannelRef::Remote { user_id: "tsm_b".into(), label: "マイク".into() },
            ChannelRef::Remote { user_id: "tsm_a".into(), label: "マイク".into() },
        ];
        assert_eq!(assign(&preset, &now), vec![Some(1), None, None, Some(2), Some(3), Some(4), None, None, Some(5)]);
    }

    #[test]
    fn preset_keeps_solo_and_mute() {
        let saved = ChannelSettings { gain_db: 6.0, monitor_db: -3.0, solo: false, mute: false, ..Default::default() };
        let now = ChannelSettings { solo: true, mute: true, ..Default::default() };
        let m = merged(&saved, &now);
        assert_eq!((m.gain_db, m.monitor_db, m.solo, m.mute), (6.0, -3.0, true, true));
        // 保存の形(端子・ダッキングも入る)
        let p = PresetChannel { target: mic("IF", InputPick::Stereo { l: 2, r: 3 }), settings: saved };
        let j = serde_json::to_value(&p).unwrap();
        assert_eq!(j["target"]["pick"]["type"], "stereo");
        assert_eq!(j["settings"]["duck"]["on"], false);
        let back: PresetChannel = serde_json::from_value(j).unwrap();
        assert_eq!(back.target, mic("IF", InputPick::Stereo { l: 2, r: 3 }));
    }
}
