//! 音声エンジン(デバイスを使う部分. feature `devices`). 仕組みは [`super`] の説明.

use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Result, anyhow};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};

use super::aec::{AecStats, EchoCanceller, EchoReference};
use super::bus::{DuckSettings, Ducker, InputPick, LookaheadLimiter, LoudnessMeter};
use super::effects::{EffectChain, EffectSpec, db_to_gain, gain_to_db};
use super::io::{Io, Ring};
use super::player::Player;
use super::playout::Playout;

use super::{FRAME, RATE, io};

/// チャネルの設定
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ChannelSettings {
    /// 入力ゲイン(自分のチャネルだけ. 送信・録音の前に効く)
    pub gain_db: f32,
    /// 送信を止める(自分のチャネルだけ)
    pub mute: bool,
    pub monitor_db: f32,
    /// -1(左)〜 1(右)
    pub monitor_pan: f32,
    pub monitor_mute: bool,
    pub program_db: f32,
    pub program_pan: f32,
    pub program_mute: bool,
    /// エフェクト(自分のチャネルだけ. 送信前にかける)
    pub effects: Vec<EffectSpec>,
    /// エコーキャンセル(自分のマイクのチャネルだけ. D7: 初期値は off)
    #[serde(default)]
    pub aec: bool,
    /// SOLO: どれかのチャネルが SOLO なら、モニターには SOLO のチャネルだけを流す(`monitor_mute` でも聞こえる).
    /// 配信のバスは変えない(SOLO の操作で配信が無音にならないように). 保存しない(次に開いたときは off)
    #[serde(default)]
    pub solo: bool,
    /// ダッキング(このチャネルを、話す側の音があるあいだ下げる. モニター・配信の両方)
    #[serde(default)]
    pub duck: DuckSettings,
}

impl ChannelSettings {
    /// モニターに流すか(`any_solo` はどれかのチャネルが SOLO)
    pub fn to_monitor(&self, any_solo: bool) -> bool {
        if any_solo { self.solo } else { !self.monitor_mute }
    }

    /// 自分のマイクは、初期状態では自分では聞かない(ヘッドホン前提でも自分の声は邪魔なので)
    pub fn local_mic() -> ChannelSettings {
        ChannelSettings { monitor_mute: true, ..Default::default() }
    }
}

impl Default for ChannelSettings {
    fn default() -> Self {
        ChannelSettings {
            gain_db: 0.0,
            mute: false,
            monitor_db: 0.0,
            monitor_pan: 0.0,
            monitor_mute: false,
            program_db: 0.0,
            program_pan: 0.0,
            program_mute: false,
            effects: vec![],
            aec: false,
            solo: false,
            duck: DuckSettings::default(),
        }
    }
}

/// 自分のチャネルの入力元
pub enum LocalSource {
    /// マイク(None は既定のデバイス. pick は使う端子)
    Mic { device: Option<String>, pick: InputPick },
    /// SE・BGM のプレイヤー
    Player(Arc<Player>),
    /// テスト用の音(440Hz)
    Tone,
    /// マイクとして扱うテスト用の音(話す側・トークバック・遠隔操作を試す)
    TestVoice,
    /// 外から届く音声(ステレオ. サーバーの配信の受信など). [`super::feed::OpusFeed`] が入れる
    Feed(Arc<Ring>),
}

impl LocalSource {
    /// 声のチャネル(ダッキングの「話す側」・トークバック・プロデューサーの操作の対象)
    pub fn is_voice(&self) -> bool {
        matches!(self, LocalSource::Mic { .. } | LocalSource::TestVoice)
    }
}

/// 相手のチャネルの種類(`ChannelInfo` から決める)
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RemoteRole {
    /// 相手のマイク(ダッキングの「話す側」)
    pub voice: bool,
    /// トークバック(モニターにだけ流し、配信バス・タップには入れない)
    pub talkback: bool,
}

/// 配信バスの仕上げの設定
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ProgramSettings {
    /// 最後のリミッター(先読み)
    pub limiter: bool,
    pub ceiling_db: f32,
}

impl Default for ProgramSettings {
    fn default() -> Self {
        ProgramSettings { limiter: true, ceiling_db: -1.0 }
    }
}

/// 配信バスの状態(リミッターとラウドネス. LUFS は無音なら None)
#[derive(Debug, Clone, Serialize)]
pub struct ProgramStatus {
    pub settings: ProgramSettings,
    /// リミッターが下げている量(dB, 0 以下)
    pub reduction_db: f32,
    pub momentary: Option<f32>,
    pub short_term: Option<f32>,
    pub integrated: Option<f32>,
}

/// エンジンから外に渡すフレーム(録音・配信用)
#[derive(Debug, Clone)]
pub enum TapFrame {
    /// 自分のチャネル. pre はエフェクト前、post はエフェクト後(どちらも入力ゲイン後)
    Local { tick: u64, id: u32, channels: usize, pre: Arc<Vec<f32>>, post: Arc<Vec<f32>> },
    /// 相手のチャネル(ステレオ)
    Remote { tick: u64, key: String, samples: Arc<Vec<f32>> },
    /// 配信バス(ステレオ)
    Program { tick: u64, samples: Arc<Vec<f32>> },
}

/// 符号化した音声を送る関数: (チャネル ID, RTP 時刻, Opus のデータ)
pub type SendFn = Arc<dyn Fn(u32, u64, Vec<u8>) + Send + Sync>;

/// トークバックの送り先(マイクのチャネルごとに 1 つ. 別のチャネル ID・トラックで送る)
struct Talkback {
    id: u32,
    encoder: opus::Encoder,
    rtp: u64,
    on: bool,
}

struct LocalChannel {
    /// [`local_key`](10ms ごとに作らないように持っておく)
    key: String,
    label: String,
    channels: usize,
    source: LocalSource,
    /// この 10ms のフレーム(処理後)
    frame: Vec<f32>,
    talkback: Option<Talkback>,
    ducker: Ducker,
    ring: Option<Arc<Ring>>,
    encoder: opus::Encoder,
    rtp: u64,
    chain: EffectChain,
    /// エコーキャンセラー(マイクで on のときだけ)
    aec: Option<Box<EchoCanceller>>,
    settings: ChannelSettings,
    tone_phase: f32,
    /// 外から届く音声: 鳴らしているか(溜め直し中は false)
    primed: bool,
}

impl LocalChannel {
    /// 設定に合わせてエフェクトとエコーキャンセラーを用意する
    fn apply(&mut self, settings: ChannelSettings) {
        self.chain.set(&settings.effects);
        let mic = matches!(self.source, LocalSource::Mic { .. }) && self.channels == 1;
        if !(settings.aec && mic) {
            self.aec = None;
        } else if self.aec.is_none() {
            self.aec = Some(Box::new(EchoCanceller::new()));
        }
        self.settings = settings;
    }
}

struct RemoteChannel {
    label: String,
    playout: Playout,
    settings: ChannelSettings,
    role: RemoteRole,
    /// この 10ms のフレーム(ステレオ)があるか
    frame: Vec<f32>,
    has_frame: bool,
    ducker: Ducker,
    /// 最後にフレームが届いた時刻
    last_seen: Instant,
}

/// メーターの値(直近のピーク, 0〜1)
#[derive(Debug, Clone, Copy, Default, Serialize)]
pub struct Level {
    pub l: f32,
    pub r: f32,
}

#[derive(Debug, Clone, Serialize)]
pub struct ChannelStatus {
    pub key: String,
    pub label: String,
    pub settings: ChannelSettings,
    pub level: Level,
    /// 相手のチャネル: ジッターバッファの待ち時間(ミリ秒)
    pub delay_ms: Option<f32>,
    /// マイクのチャネル(エコーキャンセルを使える)
    pub mic: bool,
    /// エコーキャンセルの状態(on のとき)
    pub aec: Option<AecStats>,
    /// 声のチャネル(自分のマイク・相手のマイク)
    pub voice: bool,
    /// トークバック. 自分の声のチャネル: 今トークバック中か. 相手のトークバックのチャネル: 今届いているか. ほかは None
    pub talkback: Option<bool>,
    /// 相手のトークバックのチャネル
    pub talkback_channel: bool,
    /// ダッキングで今下げている量(dB, 0 以下)
    pub duck_db: f32,
}

struct Inner {
    locals: HashMap<u32, LocalChannel>,
    remotes: HashMap<String, RemoteChannel>,
    levels: HashMap<String, Level>,
    send: Option<SendFn>,
    taps: Vec<crossbeam_channel::Sender<TapFrame>>,
    out_ring: Arc<Ring>,
    /// エコーキャンセルの参照信号(モニター出力)
    echo_ref: EchoReference,
    master_monitor_db: f32,
    /// 選んだ出力デバイス(None は既定のデバイス)
    output_device: Option<String>,
    program: ProgramBus,
    tick: u64,
    /// 試しに鳴らす音(参加前のチェックの試験音・録った声. 48kHz ステレオ). モニターの出力に足す
    preview: VecDeque<f32>,
}

struct ProgramBus {
    settings: ProgramSettings,
    limiter: LookaheadLimiter,
    loudness: LoudnessMeter,
}

/// 音声エンジン. 複製して共有する
#[derive(Clone)]
pub struct AudioEngine {
    inner: Arc<Mutex<Inner>>,
    io: Io,
}

pub fn remote_key(peer: &str, id: u32) -> String {
    format!("peer:{peer}:{id}")
}

pub fn local_key(id: u32) -> String {
    format!("local:{id}")
}

impl AudioEngine {
    pub fn start() -> AudioEngine {
        let io = Io::start();
        let out_ring = Ring::new(2);
        let inner = Arc::new(Mutex::new(Inner {
            locals: HashMap::new(),
            remotes: HashMap::new(),
            levels: HashMap::new(),
            send: None,
            taps: vec![],
            out_ring: out_ring.clone(),
            echo_ref: EchoReference::new(),
            master_monitor_db: 0.0,
            output_device: None,
            program: ProgramBus {
                settings: ProgramSettings::default(),
                limiter: LookaheadLimiter::new(ProgramSettings::default().ceiling_db),
                loudness: LoudnessMeter::default(),
            },
            tick: 0,
            preview: VecDeque::new(),
        }));
        let eng = AudioEngine { inner: inner.clone(), io };
        // 自動テストなどで音を出したくないときは TSUMAMI_NO_OUTPUT=1
        if std::env::var_os("TSUMAMI_NO_OUTPUT").is_none()
            && let Err(e) = eng.set_output_device(None)
        {
            tracing::warn!("音声出力を開けません: {e:#}");
        }
        std::thread::Builder::new()
            .name("audio-engine".into())
            .spawn(move || run(inner))
            .expect("音声エンジンを起動できません");
        eng
    }

    pub fn devices() -> io::Devices {
        io::list_devices()
    }

    /// 送信先を設定する
    pub fn set_sender(&self, send: Option<SendFn>) {
        self.inner.lock().send = send;
    }

    pub fn set_output_device(&self, device: Option<String>) -> Result<String> {
        let ring = self.inner.lock().out_ring.clone();
        ring.clear();
        let name = self.io.open_output(device.clone(), ring)?;
        self.inner.lock().output_device = device;
        Ok(name)
    }

    pub fn set_master_monitor(&self, db: f32) {
        self.inner.lock().master_monitor_db = db;
    }

    /// 今の出力(選んだデバイス. None は既定)と、モニター全体の音量(dB). パネルを開き直したときに表示を合わせる
    pub fn output_state(&self) -> (Option<String>, f32) {
        let g = self.inner.lock();
        (g.output_device.clone(), g.master_monitor_db)
    }

    /// 配信バスの仕上げ(リミッター)の設定
    pub fn set_program(&self, settings: ProgramSettings) {
        let mut g = self.inner.lock();
        g.program.limiter.set_ceiling(settings.ceiling_db);
        g.program.settings = settings;
    }

    /// 積分ラウドネスを数え直す(配信を始めたとき・利用者が押したとき)
    pub fn reset_loudness(&self) {
        self.inner.lock().program.loudness.reset_integrated();
    }

    pub fn program_status(&self) -> ProgramStatus {
        let g = self.inner.lock();
        let p = &g.program;
        ProgramStatus {
            settings: p.settings.clone(),
            reduction_db: if p.settings.limiter { p.limiter.reduction_db } else { 0.0 },
            momentary: p.loudness.momentary,
            short_term: p.loudness.short_term,
            integrated: p.loudness.integrated(),
        }
    }

    /// チャネルにしない入力を開く(参加前のチェックのメーター・試し録り). 戻り値は 48kHz のリングバッファと、開いたデバイス名.
    /// 同じデバイスをチャネルで使っていても、入力は共有する
    pub fn open_probe(&self, key: &str, device: Option<String>, pick: InputPick) -> Result<(Arc<Ring>, String)> {
        let ring = Ring::new(pick.channels());
        let name = self.io.open_input(key, device, pick, ring.clone())?;
        Ok((ring, name))
    }

    pub fn close_probe(&self, key: &str) {
        self.io.close_input(key);
        self.inner.lock().levels.remove(key);
    }

    /// メーターの値を外から入れる(チャネルにしない入力のメーター. UI のメーターと同じ仕組みで描く)
    pub fn put_level(&self, key: &str, level: Level) {
        self.inner.lock().levels.insert(key.to_string(), level);
    }

    /// 試しに鳴らす音を足す(48kHz ステレオ). replace なら今鳴っているものを止めてから. 鳴らし終わるまでの残りの秒数を返す
    pub fn play_preview(&self, samples: &[f32], replace: bool) -> f32 {
        let mut g = self.inner.lock();
        if replace {
            g.preview.clear();
        }
        g.preview.extend(samples.iter().copied());
        g.preview.len() as f32 / 2.0 / RATE as f32
    }

    /// 試しに鳴らす音の残り(秒)
    pub fn preview_left(&self) -> f32 {
        self.inner.lock().preview.len() as f32 / 2.0 / RATE as f32
    }

    /// 自分のチャネルを追加する
    pub fn add_local(&self, id: u32, label: &str, source: LocalSource, settings: ChannelSettings) -> Result<()> {
        let channels = match &source {
            LocalSource::Mic { pick, .. } => pick.channels(),
            LocalSource::Tone | LocalSource::TestVoice => 1,
            LocalSource::Player(_) | LocalSource::Feed(_) => 2,
        };
        let ring = match &source {
            LocalSource::Mic { device, pick } => {
                let ring = Ring::new(channels);
                self.io.open_input(&local_key(id), device.clone(), *pick, ring.clone())?;
                Some(ring)
            }
            _ => None,
        };
        let encoder = new_encoder(channels)?;
        let mut c = LocalChannel {
            key: local_key(id),
            label: label.into(),
            channels,
            source,
            frame: vec![0.0; FRAME * channels],
            talkback: None,
            ducker: Ducker::default(),
            ring,
            encoder,
            rtp: 0,
            chain: EffectChain::new(channels),
            aec: None,
            settings: ChannelSettings::default(),
            tone_phase: 0.0,
            primed: false,
        };
        c.apply(settings);
        self.inner.lock().locals.insert(id, c);
        Ok(())
    }

    pub fn remove_local(&self, id: u32) {
        self.io.close_input(&local_key(id));
        let mut g = self.inner.lock();
        g.locals.remove(&id);
        g.levels.remove(&local_key(id));
    }

    pub fn rename(&self, key: &str, label: &str) {
        let mut g = self.inner.lock();
        if let Some(id) = key.strip_prefix("local:").and_then(|s| s.parse::<u32>().ok()) {
            if let Some(c) = g.locals.get_mut(&id) {
                c.label = label.into();
            }
        } else if let Some(c) = g.remotes.get_mut(key) {
            c.label = label.into();
        }
    }

    /// チャネル(`local:<id>` / `peer:<uid>:<id>`)の設定を変える
    pub fn set_settings(&self, key: &str, settings: ChannelSettings) -> Result<()> {
        let mut g = self.inner.lock();
        if let Some(id) = key.strip_prefix("local:").and_then(|s| s.parse::<u32>().ok()) {
            let c = g.locals.get_mut(&id).ok_or_else(|| anyhow!("チャネルがありません: {key}"))?;
            c.apply(settings);
        } else {
            let c = g.remotes.get_mut(key).ok_or_else(|| anyhow!("チャネルがありません: {key}"))?;
            c.settings = settings;
        }
        Ok(())
    }

    /// マイクのチャネル(`local:<id>`)なら、デバイス名(既定のデバイスは空)と端子
    pub fn mic_input(&self, key: &str) -> Option<(String, InputPick)> {
        let id = key.strip_prefix("local:")?.parse::<u32>().ok()?;
        match &self.inner.lock().locals.get(&id)?.source {
            LocalSource::Mic { device, pick } => Some((device.clone().unwrap_or_default(), *pick)),
            _ => None,
        }
    }

    /// プレイヤーのチャネル(`local:<id>`)か
    pub fn is_player(&self, key: &str) -> bool {
        let Some(id) = key.strip_prefix("local:").and_then(|s| s.parse::<u32>().ok()) else { return false };
        self.inner.lock().locals.get(&id).is_some_and(|c| matches!(c.source, LocalSource::Player(_)))
    }

    /// 声のチャネル(`mic`)に、トークバックを送るチャネル ID を割り当てる
    pub fn set_talkback_channel(&self, mic: u32, id: u32) -> Result<()> {
        let mut g = self.inner.lock();
        let c = g.locals.get_mut(&mic).ok_or_else(|| anyhow!("チャネルがありません: {mic}"))?;
        if !c.source.is_voice() {
            return Err(anyhow!("マイクのチャネルではありません"));
        }
        c.talkback = Some(Talkback { id, encoder: new_encoder(c.channels)?, rtp: 0, on: false });
        Ok(())
    }

    /// トークバックを送るチャネル ID(まだなければ None)
    pub fn talkback_channel(&self, mic: u32) -> Option<u32> {
        self.inner.lock().locals.get(&mic)?.talkback.as_ref().map(|t| t.id)
    }

    /// トークバックの on / off. on のあいだ、声は通常のチャネルの代わりにトークバックのチャネルで送り、自分の配信バス・タップには入れない
    pub fn set_talkback(&self, mic: u32, on: bool) -> Result<()> {
        let mut g = self.inner.lock();
        let t = g
            .locals
            .get_mut(&mic)
            .and_then(|c| c.talkback.as_mut())
            .ok_or_else(|| anyhow!("トークバックのチャネルがありません: {mic}"))?;
        t.on = on;
        Ok(())
    }

    /// 相手のチャネルを用意する(届く前でもミキサーに出せるように). 種類が変わったら付け直す
    pub fn ensure_remote(&self, peer: &str, id: u32, label: &str, role: RemoteRole) {
        let key = remote_key(peer, id);
        let mut g = self.inner.lock();
        if let Some(c) = g.remotes.get_mut(&key) {
            c.label = label.into();
            c.role = role;
            return;
        }
        if let Some(playout) = Playout::new() {
            g.remotes.insert(
                key,
                RemoteChannel {
                    label: label.into(),
                    playout,
                    settings: ChannelSettings::default(),
                    role,
                    frame: vec![0.0; FRAME * 2],
                    has_frame: false,
                    ducker: Ducker::default(),
                    last_seen: Instant::now(),
                },
            );
        }
    }

    /// 相手から届いた音声
    pub fn push_remote(&self, peer: &str, id: u32, rtp_time: u64, data: impl Into<Arc<[u8]>>) {
        let key = remote_key(peer, id);
        let mut g = self.inner.lock();
        if !g.remotes.contains_key(&key) {
            drop(g);
            self.ensure_remote(peer, id, &format!("{peer}:{id}"), RemoteRole::default());
            g = self.inner.lock();
        }
        if let Some(c) = g.remotes.get_mut(&key) {
            c.playout.jitter.push(rtp_time, data);
            c.last_seen = Instant::now();
        }
    }

    pub fn remove_remote(&self, peer: &str, id: u32) {
        let key = remote_key(peer, id);
        let mut g = self.inner.lock();
        g.remotes.remove(&key);
        g.levels.remove(&key);
    }

    /// 相手のチャネルをすべて消す(退出したとき)
    pub fn remove_peer(&self, peer: &str) {
        let prefix = format!("peer:{peer}:");
        let mut g = self.inner.lock();
        g.remotes.retain(|k, _| !k.starts_with(&prefix));
        g.levels.retain(|k, _| !k.starts_with(&prefix));
    }

    /// 録音・配信用のフレームを受け取る
    pub fn subscribe(&self) -> crossbeam_channel::Receiver<TapFrame> {
        let (tx, rx) = crossbeam_channel::bounded(4096);
        self.inner.lock().taps.push(tx);
        rx
    }

    /// 今のエンジンの時刻(10ms 単位)
    pub fn tick(&self) -> u64 {
        self.inner.lock().tick
    }

    pub fn status(&self) -> Vec<ChannelStatus> {
        let g = self.inner.lock();
        let mut v: Vec<ChannelStatus> = g
            .locals
            .iter()
            .map(|(id, c)| ChannelStatus {
                key: local_key(*id),
                label: c.label.clone(),
                settings: c.settings.clone(),
                level: g.levels.get(&local_key(*id)).copied().unwrap_or_default(),
                delay_ms: None,
                mic: c.source.is_voice(),
                aec: c.aec.as_ref().map(|a| a.stats()),
                voice: c.source.is_voice(),
                talkback: c.source.is_voice().then(|| c.talkback.as_ref().is_some_and(|t| t.on)),
                talkback_channel: false,
                duck_db: gain_to_db(c.ducker.gain),
            })
            .chain(g.remotes.iter().map(|(k, c)| ChannelStatus {
                key: k.clone(),
                label: c.label.clone(),
                settings: c.settings.clone(),
                level: g.levels.get(k).copied().unwrap_or_default(),
                delay_ms: Some(c.playout.stats.delay_ms),
                mic: false,
                aec: None,
                voice: c.role.voice,
                talkback: c.role.talkback.then(|| c.last_seen.elapsed() < Duration::from_millis(300)),
                talkback_channel: c.role.talkback,
                duck_db: gain_to_db(c.ducker.gain),
            }))
            .collect();
        v.sort_by(|a, b| a.key.cmp(&b.key));
        v
    }

    /// 相手のチャネルごとの受信の状況(ジッターバッファと再生. 途切れの数を測る)
    pub fn remote_stats(&self) -> Vec<(String, super::jitter::JitterStats, super::playout::PlayoutStats)> {
        let g = self.inner.lock();
        let mut v: Vec<_> =
            g.remotes.iter().map(|(k, c)| (k.clone(), c.playout.jitter.stats, c.playout.stats)).collect();
        v.sort_by(|a, b| a.0.cmp(&b.0));
        v
    }

    /// バスのメーター(`bus:monitor`, `bus:program`)を含む、すべてのメーター
    pub fn levels(&self) -> HashMap<String, Level> {
        self.inner.lock().levels.clone()
    }
}

fn new_encoder(channels: usize) -> Result<opus::Encoder> {
    let ch = if channels == 1 { opus::Channels::Mono } else { opus::Channels::Stereo };
    let mut encoder = opus::Encoder::new(RATE, ch, opus::Application::LowDelay).map_err(|e| anyhow!("Opus: {e}"))?;
    let _ = encoder.set_bitrate(opus::Bitrate::Bits(if channels == 1 { 64_000 } else { 128_000 }));
    let _ = encoder.set_inband_fec(true);
    let _ = encoder.set_packet_loss_perc(5);
    Ok(encoder)
}

/// パンの係数(等パワー)
fn pan_gains(pan: f32) -> (f32, f32) {
    let p = (pan.clamp(-1.0, 1.0) + 1.0) * std::f32::consts::FRAC_PI_4;
    (p.cos(), p.sin())
}

/// src(モノラルかステレオ)を、音量とパンを付けて dst(ステレオ)に足す
#[cfg(test)]
fn mix_into(dst: &mut [f32], src: &[f32], channels: usize, gain: f32, pan: f32) {
    mix_ramp(dst, src, channels, (gain, gain), pan);
}

/// [`mix_into`] の音量をフレームの中で gain.0 から gain.1 へ動かすもの(ダッキングの変化でぷつぷつしないように)
fn mix_ramp(dst: &mut [f32], src: &[f32], channels: usize, gain: (f32, f32), pan: f32) {
    let (gl, gr) = pan_gains(pan);
    // パンが中央のとき音量が下がらないように補正する
    let norm = std::f32::consts::SQRT_2;
    let step = (gain.1 - gain.0) / FRAME as f32;
    for i in 0..FRAME {
        let gain = gain.0 + step * i as f32;
        let (l, r) = if channels == 1 { (src[i], src[i]) } else { (src[i * 2], src[i * 2 + 1]) };
        if channels == 1 {
            dst[i * 2] += l * gain * gl * norm;
            dst[i * 2 + 1] += r * gain * gr * norm;
        } else {
            // ステレオはバランスとして扱う
            let (bl, br) = if pan < 0.0 { (1.0, 1.0 + pan) } else { (1.0 - pan, 1.0) };
            dst[i * 2] += l * gain * bl;
            dst[i * 2 + 1] += r * gain * br;
        }
    }
}

fn peak(buf: &[f32], channels: usize) -> Level {
    let mut lv = Level::default();
    for f in buf.chunks_exact(channels) {
        lv.l = lv.l.max(f[0].abs());
        lv.r = lv.r.max(f[channels - 1].abs());
    }
    lv
}

/// メーターは、上がるのはすぐ、下がるのはゆっくり
fn update_level(levels: &mut HashMap<String, Level>, key: &str, lv: Level) {
    // 10ms ごとに呼ぶので、すでにあるキーは文字列を作らずに引く
    if !levels.contains_key(key) {
        levels.insert(key.to_string(), Level::default());
    }
    let e = levels.get_mut(key).expect("入れた");
    e.l = if lv.l > e.l { lv.l } else { e.l * 0.85 + lv.l * 0.15 };
    e.r = if lv.r > e.r { lv.r } else { e.r * 0.85 + lv.r * 0.15 };
}

/// ダッキングの「話す側」のチャネル. 相手のチャネルは `remotes` を回した順番(同じ 10ms の間は変わらない)
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Voice {
    Local(u32),
    Remote(usize),
}

/// ダッキングの「話す側」の今のフレームの大きさ(dB)を v に入れる(10ms ごとに確保しないよう、v は使い回す)
fn voice_levels(g: &Inner, v: &mut Vec<(Voice, f32)>) {
    v.clear();
    for (id, c) in &g.locals {
        // 送信を止めている・トークバック中の声は、配信に乗らないので数えない
        if c.source.is_voice() && !c.settings.mute && !c.talkback.as_ref().is_some_and(|t| t.on) {
            v.push((Voice::Local(*id), gain_to_db(peak_abs(&c.frame))));
        }
    }
    for (i, c) in g.remotes.values().enumerate() {
        if c.role.voice && !c.role.talkback && c.has_frame {
            v.push((Voice::Remote(i), gain_to_db(peak_abs(&c.frame))));
        }
    }
}

fn peak_abs(buf: &[f32]) -> f32 {
    buf.iter().fold(0f32, |m, v| m.max(v.abs()))
}

/// 自分以外の話す側のうち、いちばん大きいもの(dB)
fn key_for(voices: &[(Voice, f32)], me: Voice) -> f32 {
    voices.iter().filter(|(k, _)| *k != me).map(|(_, db)| *db).fold(-120.0, f32::max)
}

fn run(inner: Arc<Mutex<Inner>>) {
    let period = Duration::from_millis(10);
    let mut next = Instant::now() + period;
    let mut monitor = vec![0f32; FRAME * 2];
    let mut program = vec![0f32; FRAME * 2];
    let mut opus_out = vec![0u8; 4000];
    let mut voices: Vec<(Voice, f32)> = vec![];
    loop {
        // 次の 10ms まで待つ(最後の 1ms は回して待つ: sleep の精度が粗い OS があるため)
        let now = Instant::now();
        if next > now + Duration::from_millis(2) {
            std::thread::sleep(next - now - Duration::from_millis(1));
        }
        while Instant::now() < next {
            std::hint::spin_loop();
        }
        next += period;
        // 大きく遅れたら追いつこうとせず、今から数え直す
        if Instant::now() > next + period * 5 {
            next = Instant::now() + period;
        }

        let mut g = inner.lock();
        let g = &mut *g;
        g.tick += 1;
        let tick = g.tick;
        monitor.fill(0.0);
        program.fill(0.0);
        let send = g.send.clone();
        // 録音・配信などの受け取り手がいなければ、タップ用の複製を作らない(10ms ごとの確保を減らす)
        let tapping = !g.taps.is_empty();
        let mut taps: Vec<TapFrame> = vec![];
        let any_solo = g.locals.values().any(|c| c.settings.solo) || g.remotes.values().any(|c| c.settings.solo);

        // 1. 自分のチャネル: 入力 → エフェクト → 送信
        for (id, c) in g.locals.iter_mut() {
            let frame = &mut c.frame[..];
            match &c.source {
                LocalSource::Mic { .. } => {
                    let ring = c.ring.as_ref().unwrap();
                    // 入力が溜まりすぎていたら(デバイスのクロックが速い)、遅れを戻す
                    if ring.len_frames() > FRAME * 4 {
                        ring.skip_frames(ring.len_frames() - FRAME * 2);
                    }
                    ring.pop_into(frame);
                    if let Some(aec) = &mut c.aec {
                        aec.process(frame, &g.echo_ref);
                    }
                }
                LocalSource::Player(p) => p.fill(frame),
                LocalSource::Feed(ring) => {
                    super::feed::pop_feed(ring, frame, &mut c.primed);
                }
                LocalSource::Tone | LocalSource::TestVoice => {
                    for s in frame.iter_mut() {
                        *s = (c.tone_phase * std::f32::consts::TAU).sin() * 0.2;
                        c.tone_phase = (c.tone_phase + 440.0 / RATE as f32) % 1.0;
                    }
                }
            }
            let gain = db_to_gain(c.settings.gain_db);
            for s in frame.iter_mut() {
                *s *= gain;
            }
            let talkback = c.talkback.as_ref().is_some_and(|t| t.on);
            // トークバック中の声は収録・配信のタップにも入れない(無音にする)
            let pre = tapping.then(|| Arc::new(if talkback { vec![0.0; frame.len()] } else { frame.to_vec() }));
            c.chain.process(frame);
            update_level(&mut g.levels, &c.key, peak(frame, c.channels));
            if let Some(pre) = pre {
                let post = Arc::new(if talkback { vec![0.0; frame.len()] } else { frame.to_vec() });
                taps.push(TapFrame::Local { tick, id: *id, channels: c.channels, pre, post });
            }

            // 送信. トークバック中はトークバックのチャネルで送る(送信停止中でも). ミュートなら無音を送らず止める
            c.rtp += FRAME as u64;
            if let Some(t) = &mut c.talkback {
                t.rtp += FRAME as u64;
            }
            let Some(send) = &send else { continue };
            let enc = match &mut c.talkback {
                Some(t) if t.on => Some((t.id, t.rtp, &mut t.encoder)),
                _ if !c.settings.mute => Some((*id, c.rtp, &mut c.encoder)),
                _ => None,
            };
            if let Some((sid, rtp, encoder)) = enc {
                match encoder.encode_float(frame, &mut opus_out) {
                    Ok(len) => send(sid, rtp, opus_out[..len].to_vec()),
                    Err(e) => tracing::warn!("Opus の符号化に失敗しました: {e}"),
                }
            }
        }

        // 2. 相手のチャネル: 受信 → 復号
        for (key, c) in g.remotes.iter_mut() {
            c.has_frame = c.playout.next(&mut c.frame);
            if !c.has_frame {
                update_level(&mut g.levels, key, Level::default());
                continue;
            }
            update_level(&mut g.levels, key, peak(&c.frame, 2));
            // トークバックは収録・配信のタップに入れない
            if tapping && !c.role.talkback {
                taps.push(TapFrame::Remote { tick, key: key.clone(), samples: Arc::new(c.frame.clone()) });
            }
        }

        // 3. バスへ混ぜる(ダッキングは、話す側の今のフレームの大きさで決める)
        voice_levels(g, &mut voices);
        for (id, c) in g.locals.iter_mut() {
            let duck = c.ducker.step(&c.settings.duck, key_for(&voices, Voice::Local(*id)));
            let s = &c.settings;
            if s.to_monitor(any_solo) {
                let gain = db_to_gain(s.monitor_db);
                mix_ramp(&mut monitor, &c.frame, c.channels, (gain * duck.0, gain * duck.1), s.monitor_pan);
            }
            let talkback = c.talkback.as_ref().is_some_and(|t| t.on);
            if !s.program_mute && !s.mute && !talkback {
                let gain = db_to_gain(s.program_db);
                mix_ramp(&mut program, &c.frame, c.channels, (gain * duck.0, gain * duck.1), s.program_pan);
            }
        }
        for (i, c) in g.remotes.values_mut().enumerate() {
            let duck = c.ducker.step(&c.settings.duck, key_for(&voices, Voice::Remote(i)));
            if !c.has_frame {
                continue;
            }
            let s = &c.settings;
            if s.to_monitor(any_solo) {
                let gain = db_to_gain(s.monitor_db);
                mix_ramp(&mut monitor, &c.frame, 2, (gain * duck.0, gain * duck.1), s.monitor_pan);
            }
            // トークバックは配信バスに入れない
            if !s.program_mute && !c.role.talkback {
                let gain = db_to_gain(s.program_db);
                mix_ramp(&mut program, &c.frame, 2, (gain * duck.0, gain * duck.1), s.program_pan);
            }
        }

        // 4. バスの仕上げ
        let master = db_to_gain(g.master_monitor_db);
        for s in monitor.iter_mut() {
            *s *= master;
        }
        // 試しに鳴らす音(モニターの音量によらない)
        for (m, p) in monitor.iter_mut().zip(g.preview.drain(..g.preview.len().min(FRAME * 2))) {
            *m += p;
        }
        update_level(&mut g.levels, "bus:monitor", peak(&monitor, 2));
        g.echo_ref.push_stereo(&monitor);
        // 配信バス: リミッター(先読み)→ ラウドネスを測る
        if g.program.settings.limiter {
            g.program.limiter.process(&mut program);
        }
        g.program.loudness.push(&program);
        update_level(&mut g.levels, "bus:program", peak(&program, 2));
        if tapping {
            taps.push(TapFrame::Program { tick, samples: Arc::new(program.clone()) });
        }
        if tick.is_multiple_of(500) {
            for (k, c) in g.remotes.iter() {
                tracing::debug!(
                    "audio: {k} {:?} {:?} level={:?}",
                    c.playout.jitter.stats,
                    c.playout.stats,
                    g.levels.get(k)
                );
            }
            for (id, c) in g.locals.iter() {
                if let Some(aec) = &c.aec {
                    tracing::debug!("audio: local:{id} AEC {:?}", aec.stats());
                }
            }
            tracing::debug!("audio: monitor={:?} locals={}", g.levels.get("bus:monitor"), g.locals.len());
        }

        // 出力: 溜まりすぎていたら(デバイスのクロックが遅い)、遅れを戻す
        let out = &g.out_ring;
        if out.len_frames() > FRAME * 6 {
            out.skip_frames(out.len_frames() - FRAME * 3);
        }
        out.push(&monitor);

        // タップ: 受け取る側が詰まっていたら捨てる. 閉じたものは外す
        g.taps.retain(|t| {
            for f in &taps {
                if let Err(crossbeam_channel::TrySendError::Disconnected(_)) = t.try_send(f.clone()) {
                    return false;
                }
            }
            true
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn solo_only_changes_monitor() {
        let plain = ChannelSettings::default();
        let muted = ChannelSettings { monitor_mute: true, ..Default::default() };
        let solo = ChannelSettings { solo: true, ..Default::default() };
        let solo_muted = ChannelSettings { solo: true, monitor_mute: true, ..Default::default() };
        // SOLO がなければミュートだけを見る
        assert!(plain.to_monitor(false) && !muted.to_monitor(false));
        // SOLO があれば SOLO のチャネルだけ(モニターのミュートでも聞こえる)
        assert!(!plain.to_monitor(true) && !muted.to_monitor(true));
        assert!(solo.to_monitor(true) && solo_muted.to_monitor(true));
        // solo を省いた設定は off として読む
        let old: ChannelSettings = serde_json::from_value(serde_json::json!({
            "gain_db": 0.0, "mute": false, "monitor_db": 0.0, "monitor_pan": 0.0, "monitor_mute": false,
            "program_db": 0.0, "program_pan": 0.0, "program_mute": false, "effects": []
        }))
        .unwrap();
        assert!(!old.solo);
    }

    #[test]
    fn pan_center_keeps_level() {
        let mut dst = vec![0f32; FRAME * 2];
        mix_into(&mut dst, &vec![0.5; FRAME], 1, 1.0, 0.0);
        assert!((dst[0] - 0.5).abs() < 1e-4 && (dst[1] - 0.5).abs() < 1e-4);
        let mut dst = vec![0f32; FRAME * 2];
        mix_into(&mut dst, &vec![0.5; FRAME], 1, 1.0, -1.0);
        assert!(dst[0] > 0.6 && dst[1].abs() < 1e-4);
    }

    #[test]
    fn opus_roundtrip_through_jitter() {
        let mut enc = opus::Encoder::new(RATE, opus::Channels::Mono, opus::Application::LowDelay).unwrap();
        let mut dec = opus::Decoder::new(RATE, opus::Channels::Stereo).unwrap();
        let mut j = crate::audio::jitter::JitterBuffer::new();
        let mut out = vec![0u8; 4000];
        let mut st = vec![0f32; FRAME * 2];
        let mut decoded = 0;
        // 10ms ごとに 1 フレーム届き、1 フレーム取り出す
        for k in 0..20u64 {
            let pcm: Vec<f32> = (0..FRAME).map(|i| ((i as f32 + k as f32 * 480.0) * 0.05).sin() * 0.3).collect();
            let n = enc.encode_float(&pcm, &mut out).unwrap();
            j.push(k * 480, out[..n].to_vec());
            if let Some(Some(d)) = j.pop() {
                assert_eq!(dec.decode_float(&d, &mut st, false).unwrap(), FRAME);
                decoded += 1;
            }
        }
        assert!(decoded >= 15, "{decoded}");
    }
}
