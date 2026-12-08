//! 配信(docs/06-broadcast.md). 配信バス(音声)と配信の合成(映像)を、複数の送り先(WHIP / RTMP)に送る.
//!
//! - 合成([`program`]): シーン(配置・背景・名前のラベル・重ねる要素)に従って 1 回だけ合成し、`program` という入力元に置く
//!   (UI でプレビューできる). シーンを切り替えるとクロスフェードし、重ねる要素の表示を切り替えるとフェードする
//! - 送り先([`output`]): 送り先ごとに、合成した映像を自分の解像度・フレームレートに縮めて符号化し、送る.
//!   送り先ごとに開始・停止できる
//! - 設定は `broadcast.json` に保存する

pub mod health;
mod output;
mod program;
pub mod transform;

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;

use anyhow::{Context, Result, bail};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use tsumami_renderer::{Scene, SceneLayout, TransitionKind};

use crate::SharedApp;
use crate::session::Session;
use output::OutputRun;
pub use tsumami_broadcast::redact_url;

use program::Program;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OutputConfig {
    /// 送り先の ID(設定の中で一意. 空なら保存するときに作る)
    pub id: String,
    /// 表示名(空なら URL を表示する)
    pub name: String,
    /// `whip` / `rtmp`
    pub kind: String,
    pub url: String,
    /// WHIP: Bearer トークン、RTMP: ストリームキー(URL の後ろにつける)
    pub key: String,
    /// 「すべて開始」で開始するか
    pub enabled: bool,
    /// 解像度(0 なら合成と同じ)
    pub width: u32,
    pub height: u32,
    /// フレームレート(0 なら合成と同じ. 合成より大きくはできない)
    pub fps: u32,
    pub bitrate_kbps: u32,
    /// 音声のビットレート(WHIP は Opus、RTMP は AAC)
    pub audio_kbps: u32,
    /// 配信先(tsumami-server)の状態を読む URL. 空なら WHIP のエンドポイントから作る(RTMP は空なら読まない)
    pub status_url: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BroadcastConfig {
    /// 合成の解像度・フレームレート
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    /// シーンを切り替えるときのクロスフェードの長さ(ミリ秒. 0 ならすぐ切り替える)
    pub transition_ms: u32,
    /// シーンの切り替え方(カット・フェード)
    pub transition: TransitionKind,
    /// 次のシーン方式: シーンを選ぶと次のシーン(プレビュー)に置き、「切り替え」で本番に出す. false なら選んだらすぐ出す
    pub studio: bool,
    pub scenes: Vec<Scene>,
    /// 今のシーンの ID
    pub active_scene: String,
    pub outputs: Vec<OutputConfig>,
}

impl Default for BroadcastConfig {
    fn default() -> Self {
        let mut c = BroadcastConfig {
            width: 1280,
            height: 720,
            fps: 30,
            transition_ms: 300,
            transition: TransitionKind::default(),
            studio: false,
            scenes: vec![],
            active_scene: String::new(),
            outputs: vec![],
        };
        c.normalize();
        c
    }
}

/// 設定の中で一意な ID
fn new_id(prefix: &str) -> String {
    let n = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_nanos();
    format!("{prefix}{:x}{:04x}", n & 0xffff_ffff_ffff, rand::random::<u16>())
}

impl BroadcastConfig {
    /// シーンがなければ既定のシーンを作り、ID のないものに ID を付ける
    fn normalize(&mut self) {
        if self.scenes.is_empty() {
            self.scenes = vec![
                Scene::new("grid", "グリッド", SceneLayout::Grid),
                Scene::new("speaker", "話者", SceneLayout::Speaker),
                Scene::new("solo", "1 人", SceneLayout::Solo),
                Scene::new("pip", "ワイプ", SceneLayout::Pip),
            ];
        }
        let mut seen = HashSet::new();
        for s in &mut self.scenes {
            if s.id.is_empty() || !seen.insert(s.id.clone()) {
                s.id = new_id("s");
                seen.insert(s.id.clone());
            }
        }
        let mut seen = HashSet::new();
        for o in self.scenes.iter_mut().flat_map(|s| s.overlays.iter_mut()) {
            if o.id.is_empty() || !seen.insert(o.id.clone()) {
                o.id = new_id("v");
                seen.insert(o.id.clone());
            }
            o.x = o.x.clamp(-1.0, 2.0);
            o.y = o.y.clamp(-1.0, 2.0);
            o.size = o.size.clamp(0.005, 1.0);
            o.opacity = o.opacity.clamp(0.0, 1.0);
        }
        // 自由な配置の枠は合成の 4 倍まで(大きすぎる枠で合成が重くならないように). 回転は 0〜360 度
        let (mw, mh) = (self.width.max(1) * 4, self.height.max(1) * 4);
        for l in self.scenes.iter_mut().flat_map(|s| s.layers.iter_mut()) {
            l.w = l.w.clamp(1, mw);
            l.h = l.h.clamp(1, mh);
            l.x = l.x.clamp(-(mw as i32), mw as i32);
            l.y = l.y.clamp(-(mh as i32), mh as i32);
            l.rotation = if l.rotation.is_finite() { l.rotation.rem_euclid(360.0) } else { 0.0 };
            l.crop = l.crop.map(|v| if v.is_finite() { v.clamp(0.0, 0.95) } else { 0.0 });
        }
        let mut seen = HashSet::new();
        for o in &mut self.outputs {
            if o.id.is_empty() || !seen.insert(o.id.clone()) {
                o.id = new_id("o");
                seen.insert(o.id.clone());
            }
        }
        if !self.scenes.iter().any(|s| s.id == self.active_scene) {
            self.active_scene = self.scenes[0].id.clone();
        }
    }

    fn validate(&self) -> Result<()> {
        if self.width < 160
            || self.height < 90
            || self.width > 3840
            || self.height > 2160
            || self.fps == 0
            || self.fps > 60
        {
            bail!("合成の解像度かフレームレートが範囲外です");
        }
        for o in &self.outputs {
            let size_ok =
                (o.width == 0 && o.height == 0) || ((160..=3840).contains(&o.width) && (90..=2160).contains(&o.height));
            if !size_ok || o.fps > 60 {
                bail!("送り先 {} の解像度かフレームレートが範囲外です", redact_url(&o.url));
            }
            if !(100..=50_000).contains(&o.bitrate_kbps) || !(32..=512).contains(&o.audio_kbps) {
                bail!("送り先 {} のビットレートが範囲外です", redact_url(&o.url));
            }
            match o.kind.as_str() {
                "whip" => tsumami_broadcast::check_url(&o.url, &["https", "http"])?,
                "rtmp" => tsumami_broadcast::check_url(&o.url, &["rtmp", "rtmps"])?,
                k => bail!("不明な送り先: {k}"),
            }
            if !o.status_url.trim().is_empty() {
                tsumami_broadcast::check_url(o.status_url.trim(), &["https", "http"])?;
            }
            // ストリームキーは URL の後ろに「/」でつなぐので、FFmpeg のオプションや別の場所を指す文字は使わせない
            if o.key.contains(['/', '\\', ' ', '\n', '\r']) && o.kind == "rtmp" {
                bail!("ストリームキーに使えない文字があります");
            }
        }
        Ok(())
    }

    /// 送り先の設定の 0(合成と同じ)を、実際の値にする
    fn resolve(&self, o: &OutputConfig) -> OutputConfig {
        let (w, h) = if o.width == 0 { (self.width, self.height) } else { (o.width, o.height) };
        let fps = if o.fps == 0 { self.fps } else { o.fps.min(self.fps) };
        OutputConfig { width: w & !1, height: h & !1, fps, ..o.clone() }
    }
}

#[derive(Default)]
pub struct Broadcast {
    /// 設定(読み込んだもの). 合成は毎フレーム読むので、複製せずに共有する
    config: Mutex<Option<std::sync::Arc<BroadcastConfig>>>,
    program: Mutex<Option<Program>>,
    outputs: Mutex<HashMap<String, OutputRun>>,
    /// 接続中の送り先
    starting: Mutex<HashSet<String>>,
    /// 送り先ごとの最後のエラー(UI に出す)
    errors: Mutex<HashMap<String, String>>,
    /// 送り先ごとの、このアプリを起動してから接続した回数(2 回目からはつなぎ直し)
    connects: Mutex<HashMap<String, u32>>,
    /// 次のシーン(次のシーン方式のとき. 空なら選んでいない)
    next_scene: Mutex<String>,
    /// 本番のシーンで描いたものの位置(ドラッグ操作に使う. 合成していなければ None)
    layout: Mutex<Option<std::sync::Arc<transform::LayoutView>>>,
}

#[derive(Debug, Clone, Serialize)]
pub struct OutputStatus {
    pub id: String,
    pub name: String,
    pub kind: String,
    pub url: String,
    /// `off` / `connecting` / `live` / `closed` / エラーの文
    pub state: String,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    /// 実際に送っている映像の量
    pub sent_kbps: f64,
}

#[derive(Debug, Clone, Serialize)]
pub struct BroadcastStatus {
    /// 合成(プレビュー)が動いているか
    pub composing: bool,
    /// どれかの送り先に送り出しているか
    pub live: bool,
    pub active_scene: String,
    /// 次のシーン方式か
    pub studio: bool,
    /// 次のシーン(次のシーン方式で選んだもの. 空なら選んでいない)
    pub next_scene: String,
    /// 話していると判断した人の名前
    pub speaker: Option<String>,
    pub outputs: Vec<OutputStatus>,
}

fn path(state: &SharedApp) -> PathBuf {
    state.me.lock().dir.join("broadcast.json")
}

/// 設定の写し(変えて [`set_config`] に渡すとき)
pub fn config(state: &SharedApp) -> BroadcastConfig {
    (*shared_config(state)).clone()
}

/// 設定(読むだけのとき. 複製しない)
pub fn shared_config(state: &SharedApp) -> std::sync::Arc<BroadcastConfig> {
    state
        .broadcast
        .config
        .lock()
        .get_or_insert_with(|| {
            let mut c: BroadcastConfig = crate::json_file::load(&path(state)).unwrap_or_default();
            c.normalize();
            std::sync::Arc::new(c)
        })
        .clone()
}

pub fn set_config(state: &SharedApp, c: BroadcastConfig) -> Result<BroadcastConfig> {
    apply_config(state, c, true)
}

/// 設定を変える. save なら保存もする(ドラッグ中は保存しない)
fn apply_config(state: &SharedApp, mut c: BroadcastConfig, save: bool) -> Result<BroadcastConfig> {
    c.normalize();
    c.validate()?;
    if save {
        crate::json_file::save(&path(state), &c)?;
    }
    *state.broadcast.config.lock() = Some(std::sync::Arc::new(c.clone()));
    Ok(c)
}

fn find_scene<'a>(c: &'a BroadcastConfig, id: &str) -> Result<&'a Scene> {
    c.scenes.iter().find(|s| s.id == id || s.name == id).context("シーンがありません")
}

/// シーンを本番に出す(合成中なら設定の切り替え方で切り替える). id はシーンの ID か名前.
/// シーンにミキサーの設定が結びつけてあれば、それも呼び出す. 戻り値はシーンの名前
pub fn set_scene(state: &SharedApp, session: &Session, id: &str) -> Result<String> {
    let mut c = config(state);
    let s = find_scene(&c, id)?.clone();
    c.active_scene = s.id.clone();
    set_config(state, c)?;
    let mut next = state.broadcast.next_scene.lock();
    if *next == s.id {
        next.clear();
    }
    drop(next);
    if !s.mixer_preset.is_empty() {
        match crate::mixer::load_preset(state, session, &s.mixer_preset) {
            Ok(n) => {
                tracing::info!(
                    "配信: シーン {} でミキサーの設定 {} を呼び出しました({n} チャネル)",
                    s.name,
                    s.mixer_preset
                )
            }
            Err(e) => {
                tracing::warn!("配信: ミキサーの設定 {} を呼び出せません: {e:#}", s.mixer_preset);
                let _ = tauri::Emitter::emit(
                    session.app(),
                    "toast",
                    format!("ミキサーの設定「{}」を呼び出せません: {e:#}", s.mixer_preset),
                );
            }
        }
    }
    Ok(s.name)
}

/// シーンを選ぶ. 次のシーン方式なら次のシーンに置き(戻り値 true)、そうでなければすぐ本番に出す
pub fn select_scene(state: &SharedApp, session: &Session, id: &str) -> Result<bool> {
    let c = shared_config(state);
    if !c.studio {
        set_scene(state, session, id)?;
        return Ok(false);
    }
    *state.broadcast.next_scene.lock() = find_scene(&c, id)?.id.clone();
    Ok(true)
}

/// 次のシーンを本番に出す(切り替え). 本番だったシーンが次のシーンになる. 戻り値は本番に出したシーンの名前
pub fn take(state: &SharedApp, session: &Session) -> Result<String> {
    let next = state.broadcast.next_scene.lock().clone();
    let c = config(state);
    if next.is_empty() || next == c.active_scene || find_scene(&c, &next).is_err() {
        bail!("次のシーンを選んでください");
    }
    let name = set_scene(state, session, &next)?;
    *state.broadcast.next_scene.lock() = c.active_scene;
    Ok(name)
}

/// 重ねる要素の表示・非表示を切り替える(visible が None なら反対にする). id は要素の ID か、今のシーンの n 番目(1 から)
pub fn toggle_overlay(state: &SharedApp, id: &str, visible: Option<bool>) -> Result<bool> {
    let mut c = config(state);
    let active = c.active_scene.clone();
    let o = match id.parse::<usize>() {
        Ok(n) => c
            .scenes
            .iter_mut()
            .find(|s| s.id == active)
            .and_then(|s| s.overlays.get_mut(n.wrapping_sub(1)))
            .context("今のシーンにその番号の要素はありません")?,
        Err(_) => c
            .scenes
            .iter_mut()
            .flat_map(|s| s.overlays.iter_mut())
            .find(|o| o.id == id)
            .context("重ねる要素がありません")?,
    };
    o.visible = visible.unwrap_or(!o.visible);
    let v = o.visible;
    set_config(state, c)?;
    Ok(v)
}

/// 背景画像をデータフォルダの `backgrounds/` に複製し、そのパスを返す(元のファイルを動かしても消えないように)
pub fn import_background(state: &SharedApp, src: &std::path::Path) -> Result<String> {
    import_image(state, src, "backgrounds")
}

/// 画像(背景・重ねる画像)をデータフォルダの dir に複製し、そのパスを返す
pub fn import_image(state: &SharedApp, src: &std::path::Path, dir: &str) -> Result<String> {
    tsumami_renderer::load_image(src).context("PNG か JPEG の画像を選んでください")?;
    let dir = state.me.lock().dir.join(dir);
    std::fs::create_dir_all(&dir)?;
    let name = src.file_name().context("ファイル名がありません")?;
    let dst = dir.join(name);
    if dst != src {
        std::fs::copy(src, &dst)?;
    }
    Ok(dst.display().to_string())
}

pub fn status(state: &SharedApp) -> BroadcastStatus {
    let cfg = shared_config(state);
    let program = state.broadcast.program.lock();
    let runs = state.broadcast.outputs.lock();
    let starting = state.broadcast.starting.lock();
    let errors = state.broadcast.errors.lock();
    let outputs = cfg
        .outputs
        .iter()
        .map(|o| {
            let r = cfg.resolve(o);
            let mut s = OutputStatus {
                id: o.id.clone(),
                name: o.name.clone(),
                kind: o.kind.clone(),
                url: o.url.clone(),
                state: "off".into(),
                width: r.width,
                height: r.height,
                fps: r.fps,
                sent_kbps: 0.0,
            };
            if let Some(run) = runs.get(&o.id) {
                s.state = run.state();
                s.sent_kbps = run.sent_kbps();
                (s.width, s.height, s.fps) = (run.cfg.width, run.cfg.height, run.cfg.fps);
            } else if starting.contains(&o.id) {
                s.state = "connecting".into();
            } else if let Some(e) = errors.get(&o.id) {
                s.state = e.clone();
            }
            s
        })
        .collect();
    BroadcastStatus {
        composing: program.is_some(),
        live: !runs.is_empty(),
        active_scene: cfg.active_scene.clone(),
        studio: cfg.studio,
        next_scene: if cfg.studio { state.broadcast.next_scene.lock().clone() } else { String::new() },
        speaker: program.as_ref().and_then(|p| p.speaker()),
        outputs,
    }
}

/// 合成を始める(動いていればそのまま)
fn ensure_program(state: &SharedApp, session: &Session) -> Result<()> {
    let mut g = state.broadcast.program.lock();
    if g.is_none() {
        *g = Some(Program::start(state.clone(), session.clone())?);
    }
    Ok(())
}

/// 合成を始める. live なら有効な送り先すべてにも送る
pub async fn start(state: &SharedApp, session: &Session, live: bool) -> Result<()> {
    ensure_program(state, session)?;
    if !live {
        return Ok(());
    }
    let ids: Vec<String> = shared_config(state).outputs.iter().filter(|o| o.enabled).map(|o| o.id.clone()).collect();
    if ids.is_empty() {
        bail!("送り先が設定されていません");
    }
    let mut errs = vec![];
    for id in ids {
        if let Err(e) = start_output(state, session, &id).await {
            errs.push(format!("{e:#}"));
        }
    }
    if !errs.is_empty() {
        bail!("{}", errs.join(" / "));
    }
    Ok(())
}

/// 送り先を 1 つ始める(合成が止まっていれば始める)
pub async fn start_output(state: &SharedApp, session: &Session, id: &str) -> Result<()> {
    let cfg = shared_config(state);
    let o = cfg.outputs.iter().find(|o| o.id == id).context("送り先がありません")?;
    let o = cfg.resolve(o);
    if state.broadcast.outputs.lock().contains_key(id) || !state.broadcast.starting.lock().insert(id.to_string()) {
        return Ok(());
    }
    state.broadcast.errors.lock().remove(id);
    let r = async {
        ensure_program(state, session)?;
        let out = output::open(&o).await?;
        let program = state.broadcast.program.lock();
        let p = program.as_ref().context("合成が止まりました")?;
        OutputRun::spawn(state, o.clone(), out, p.subscribe())
    }
    .await;
    state.broadcast.starting.lock().remove(id);
    match r {
        Ok(run) => {
            tracing::info!(
                "配信: {} に {}x{} {}fps {}kbps で送ります",
                redact_url(&o.url),
                o.width,
                o.height,
                o.fps,
                o.bitrate_kbps
            );
            state.broadcast.outputs.lock().insert(id.to_string(), run);
            *state.broadcast.connects.lock().entry(id.to_string()).or_default() += 1;
            Ok(())
        }
        Err(e) => {
            let e = e.context(format!("{}: {}", o.kind.to_uppercase(), redact_url(&o.url)));
            state.broadcast.errors.lock().insert(id.to_string(), format!("エラー: {e:#}"));
            Err(e)
        }
    }
}

pub fn stop_output(state: &SharedApp, id: &str) {
    let run = state.broadcast.outputs.lock().remove(id);
    if let Some(r) = run {
        r.stop();
    }
}

/// 合成とすべての送り先を止める
pub fn stop(state: &SharedApp) {
    let runs: Vec<OutputRun> = state.broadcast.outputs.lock().drain().map(|(_, r)| r).collect();
    for r in runs {
        r.stop();
    }
    let p = state.broadcast.program.lock().take();
    if let Some(p) = p {
        p.stop();
    }
}

/// 配信の状態(パネル「配信の状態」): 動いている送り先ごとの、アプリ側とサーバー側の数と問題
pub fn health(state: &SharedApp) -> Vec<health::OutputHealth> {
    let runs = state.broadcast.outputs.lock();
    let connects = state.broadcast.connects.lock();
    let mut v: Vec<health::OutputHealth> = runs
        .iter()
        .map(|(id, r)| {
            let name = if r.cfg.name.is_empty() { redact_url(&r.cfg.url) } else { r.cfg.name.clone() };
            let whip = r.whip();
            health::OutputHealth::new(health::Parts {
                id: id.clone(),
                name,
                kind: r.cfg.kind.clone(),
                state: r.state(),
                enc: r.enc.lock().clone(),
                queue: whip.as_ref().map(|w| w.0),
                whip: whip.map(|w| w.1),
                reconnects: connects.get(id).copied().unwrap_or(1).saturating_sub(1),
                server: r.server.lock().clone(),
            })
        })
        .collect();
    v.sort_by(|a, b| a.name.cmp(&b.name));
    v
}

/// UI 用: 合成できる入力元
pub fn sources(state: &SharedApp) -> Vec<String> {
    program::video_sources(state)
}

#[cfg(test)]
mod scene_tests {
    use super::*;

    /// 保存した設定を読み戻せる(シーンのミキサーの設定も)
    #[test]
    fn 設定の保存と読み込み() {
        let mut c = BroadcastConfig::default();
        c.scenes[0].mixer_preset = "本番".into();
        c.studio = true;
        let back: BroadcastConfig = serde_json::from_value(serde_json::to_value(&c).unwrap()).unwrap();
        assert_eq!((back.studio, back.transition_ms), (true, 300));
        assert_eq!(back.scenes[0].mixer_preset, "本番");
        assert_eq!(back.active_scene, c.active_scene);
    }
}
