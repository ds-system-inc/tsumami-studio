//! 配信の合成. 今のシーンに従って映像チャネルを 1 枚にし、重ねる要素(テロップ・画像・時計)を重ねて、
//! `program` の入力元に置き、送り先に配る. 次のシーン方式では、次のシーンを小さく合成して `program_next` に置く(UI のプレビュー).

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use anyhow::Result;
use crossbeam_channel::{Receiver, Sender, TrySendError};
use parking_lot::Mutex;
use tsumami_protocol::{MediaKind, SourceKind};
use tsumami_renderer::{
    Frame, ImageCache, LabelPainter, OverlayClock, OverlayPainter, Scene, SceneSource, TransitionKind, compose_scene,
    mix_ratio,
};

use crate::SharedApp;
use crate::session::Session;

/// 映像チャネルの入力元(自分・相手)
pub fn video_sources(state: &SharedApp) -> Vec<String> {
    let mut v: Vec<String> =
        state.frames.sources().into_iter().filter(|s| s.starts_with("local:") || s.starts_with("peer:")).collect();
    v.sort();
    v
}

/// チャネルのキー(`local:1`、`peer:<ID>:2`)の持ち主(`local`、`peer:<ID>`)
fn owner(key: &str) -> &str {
    key.rsplit_once(':').map(|(o, _)| o).unwrap_or(key)
}

/// 合成した映像を送り先に配る
#[derive(Clone, Default)]
pub struct Hub(Arc<Mutex<Vec<Sender<Frame>>>>);

impl Hub {
    pub fn subscribe(&self) -> Receiver<Frame> {
        // 送り先の符号化が追いつかないときは、古いフレームを待たせずに捨てる
        let (tx, rx) = crossbeam_channel::bounded(2);
        self.0.lock().push(tx);
        rx
    }

    fn publish(&self, f: &Frame) {
        self.0.lock().retain(|tx| !matches!(tx.try_send(f.clone()), Err(TrySendError::Disconnected(_))));
    }
}

pub struct Program {
    stop: Arc<AtomicBool>,
    thread: std::thread::JoinHandle<()>,
    hub: Hub,
    speaker: Arc<Mutex<Option<String>>>,
}

impl Program {
    pub fn start(state: SharedApp, session: Session) -> Result<Program> {
        let stop = Arc::new(AtomicBool::new(false));
        let hub = Hub::default();
        let speaker = Arc::new(Mutex::new(None));
        let (s, h, sp) = (stop.clone(), hub.clone(), speaker.clone());
        let thread =
            std::thread::Builder::new().name("program-video".into()).spawn(move || run(state, session, s, h, sp))?;
        Ok(Program { stop, thread, hub, speaker })
    }

    pub fn subscribe(&self) -> Receiver<Frame> {
        self.hub.subscribe()
    }

    /// 話していると判断した人の名前
    pub fn speaker(&self) -> Option<String> {
        self.speaker.lock().clone()
    }

    pub fn stop(self) {
        self.stop.store(true, Ordering::Relaxed);
        let _ = self.thread.join();
    }
}

/// 参加者の名前と、話者の判断に使う音声チャネル(セッションから 0.5 秒ごとに取り直す)
#[derive(Default)]
struct Names {
    /// 映像チャネルのキー → ラベル
    labels: HashMap<String, String>,
    /// 持ち主 → 名前
    owners: HashMap<String, String>,
    /// 声のチャネル(マイクなど. SE・BGM のプレイヤーとトークバックは除く)
    voices: Vec<String>,
}

impl Names {
    fn load(state: &SharedApp, session: &Session) -> Names {
        let view = session.view();
        let me = state.me.lock().peer_info().nickname;
        // トークバック中の自分のマイクは話者に数えない(配信に乗らない声で大写しにしない)
        let in_talkback: std::collections::HashSet<String> =
            state.audio.status().into_iter().filter(|c| c.talkback == Some(true)).map(|c| c.key).collect();
        let mut n = Names::default();
        let mut add = |owner: String, name: &str, chans: &[tsumami_protocol::ChannelInfo]| {
            let videos = chans.iter().filter(|c| c.kind == MediaKind::Video).count();
            for c in chans {
                let key = format!("{owner}:{}", c.id);
                match c.kind {
                    MediaKind::Video => {
                        let label = if videos > 1 { format!("{name} / {}", c.label) } else { name.to_string() };
                        n.labels.insert(key, label);
                    }
                    MediaKind::Audio
                        if !matches!(c.source, SourceKind::Player) && !c.talkback && !in_talkback.contains(&key) =>
                    {
                        n.voices.push(key)
                    }
                    MediaKind::Audio => {}
                }
            }
            n.owners.insert(owner, name.to_string());
        };
        add("local".into(), &me, &view.locals);
        for p in &view.peers {
            add(format!("peer:{}", p.user_id), &p.nickname, &p.channels);
        }
        n
    }
}

/// 音声のメーターから、話している人(チャネルの持ち主)を決める.
/// 小さな声や短い相づちで切り替わらないように、ほかの人より十分大きい状態が続いたときだけ切り替える
#[derive(Default)]
pub struct SpeakerDetector {
    current: Option<String>,
    candidate: Option<(String, Instant)>,
}

/// 話していると見なすピーク(約 -30dB)
const TALKING: f32 = 0.03;
/// 切り替えるまでに続く時間
const HOLD: Duration = Duration::from_millis(400);

impl SpeakerDetector {
    /// levels: 持ち主ごとのピーク(0〜1)
    pub fn update(&mut self, levels: &HashMap<String, f32>, now: Instant) -> Option<&str> {
        let loudest = levels
            .iter()
            .filter(|(_, v)| **v >= TALKING)
            .max_by(|a, b| a.1.total_cmp(b.1))
            .map(|(k, v)| (k.clone(), *v));
        match (loudest, &self.current) {
            (None, _) => self.candidate = None,
            (Some((k, _)), None) => {
                self.current = Some(k);
                self.candidate = None;
            }
            (Some((k, v)), Some(cur)) if &k != cur => {
                let cur_v = levels.get(cur).copied().unwrap_or(0.0);
                // 今の人が黙っているか、約 3.5dB 以上大きい
                if cur_v < TALKING || v > cur_v * 1.5 {
                    match &self.candidate {
                        Some((c, since)) if *c == k => {
                            if now.duration_since(*since) >= HOLD {
                                self.current = Some(k);
                                self.candidate = None;
                            }
                        }
                        _ => self.candidate = Some((k, now)),
                    }
                } else {
                    self.candidate = None;
                }
            }
            _ => self.candidate = None,
        }
        self.current.as_deref()
    }
}

fn run(state: SharedApp, session: Session, stop: Arc<AtomicBool>, hub: Hub, speaker_name: Arc<Mutex<Option<String>>>) {
    let mut painter = LabelPainter::new();
    let mut backgrounds = ImageCache::default();
    let mut overlays = OverlayPainter::default();
    // 次のシーンのプレビュー用(表示・非表示のフェードの状態を本番と分ける)
    let mut next_overlays = OverlayPainter::default();
    // タイマーの基準: 送り先に送り始めた時刻(プレビューだけのときは合成を始めた時刻)
    let started = Instant::now();
    let mut live_since: Option<Instant> = None;
    let mut detector = SpeakerDetector::default();
    let mut names = Names::default();
    let mut names_at: Option<Instant> = None;
    // 今のシーンと、クロスフェード中なら前のシーンと始めた時刻
    let mut current = String::new();
    let mut fading: Option<(Scene, Instant)> = None;
    // 合成にかかった時間(10 秒ごとにログに出す)
    let (mut count, mut busy, mut report) = (0u32, Duration::ZERO, Instant::now());
    // 次のフレームの時刻(sleep が長めにずれても、平均のフレームレートが下がらないように)
    let mut next = Instant::now();
    while !stop.load(Ordering::Relaxed) {
        let t0 = Instant::now();
        let cfg = super::shared_config(&state);
        let period = Duration::from_secs_f64(1.0 / cfg.fps.max(1) as f64);
        let (w, h) = (cfg.width & !1, cfg.height & !1);
        if names_at.is_none_or(|t| t.elapsed() > Duration::from_millis(500)) {
            names = Names::load(&state, &session);
            names_at = Some(Instant::now());
        }

        // 話している人
        let mut levels: HashMap<String, f32> = HashMap::new();
        let all_levels = state.audio.levels();
        for k in &names.voices {
            if let Some(l) = all_levels.get(k) {
                let e = levels.entry(owner(k).to_string()).or_default();
                *e = e.max(l.l.max(l.r));
            }
        }
        let speaker = detector.update(&levels, Instant::now()).map(str::to_string);
        *speaker_name.lock() = speaker.as_ref().and_then(|o| names.owners.get(o).cloned());

        let frames: Vec<(String, Frame)> =
            video_sources(&state).into_iter().filter_map(|k| state.frames.get(&k).map(|f| (k, f))).collect();
        let sources: Vec<SceneSource> = frames
            .iter()
            .map(|(k, f)| SceneSource {
                key: k,
                frame: f,
                label: names.labels.get(k).map(String::as_str).unwrap_or(""),
            })
            .collect();
        let speaker_src =
            speaker.as_ref().and_then(|o| frames.iter().find(|(k, _)| owner(k) == o)).map(|(k, _)| k.as_str());

        let Some(scene) = cfg.scenes.iter().find(|s| s.id == cfg.active_scene).or(cfg.scenes.first()) else { break };
        if scene.id != current {
            let prev = cfg.scenes.iter().find(|s| s.id == current).cloned();
            fading = prev.filter(|_| cfg.transition != TransitionKind::Cut).map(|p| (p, Instant::now()));
            current = scene.id.clone();
        }
        let live = !state.broadcast.outputs.lock().is_empty();
        if live != live_since.is_some() {
            live_since = live.then(Instant::now);
        }
        let time = chrono::Local::now().format("%H:%M:%S").to_string();
        let clock = OverlayClock { time: &time, elapsed: live_since.unwrap_or(started).elapsed() };
        let fade = Duration::from_millis(cfg.transition_ms as u64);
        let mut compose = |s: &Scene, w: u32, h: u32, overlays: &mut OverlayPainter| {
            let bg = backgrounds.get(&s.background.image);
            let (mut c, placed) = compose_scene(s, &sources, speaker_src, bg, &mut painter, w, h);
            let drawn = overlays.draw(&mut c, &s.overlays, &clock, &mut painter, Instant::now(), fade);
            (c, placed, drawn)
        };
        let (mut img, placed, drawn) = compose(scene, w, h, &mut overlays);
        // 描いた位置を残す(UI のドラッグ操作が選ぶものを決めるのに使う)
        let sizes = |k: &str| frames.iter().find(|(f, _)| f == k).map(|(_, f)| (f.width, f.height)).unwrap_or((0, 0));
        let view = super::transform::LayoutView::new(scene, (w, h), &placed, &sizes, &drawn);
        *state.broadcast.layout.lock() = Some(Arc::new(view));
        if let Some((prev, since)) = &fading {
            match mix_ratio(cfg.transition, fade, since.elapsed()) {
                None => fading = None,
                Some(t) => {
                    let (mut old, ..) = compose(prev, w, h, &mut overlays);
                    old.blend(&img, t);
                    img = old;
                }
            }
        }
        // 次のシーンのプレビュー(1/4 の大きさ・3 枚に 1 回. 本番の合成を遅らせないように)
        let next_id = state.broadcast.next_scene.lock().clone();
        match cfg.scenes.iter().find(|s| cfg.studio && s.id == next_id) {
            Some(n) if count % 3 == 0 => {
                let (c, ..) = compose(n, (w / 4) & !1, (h / 4) & !1, &mut next_overlays);
                state.frames.put("program_next", c.width, c.height, c.rgba);
            }
            Some(_) => {}
            None => state.frames.remove("program_next"),
        }
        // 一時的なテロップ(視聴者コメントなど. crate::telop). シーンの重ねる要素の上に重ねる
        let telops = state.telop.overlays(Instant::now());
        if !telops.is_empty() {
            overlays.draw(&mut img, &telops, &clock, &mut painter, Instant::now(), crate::telop::FADE);
        }

        state.frames.put("program", w, h, img.rgba);
        if let Some(f) = state.frames.get("program") {
            hub.publish(&f);
        }
        count += 1;
        busy += t0.elapsed();
        if report.elapsed() >= Duration::from_secs(10) {
            let per = busy.as_secs_f64() * 1000.0 / count.max(1) as f64;
            tracing::debug!("配信の合成: {:.1} fps、1 枚 {per:.1} ms", count as f64 / report.elapsed().as_secs_f64());
            (count, busy, report) = (0, Duration::ZERO, Instant::now());
        }
        next += period;
        let now = Instant::now();
        if next > now {
            std::thread::sleep(next - now);
        } else if now - next > period {
            next = now;
        }
    }
    state.frames.remove("program");
    state.frames.remove("program_next");
    *state.broadcast.layout.lock() = None;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn speaker_switches_after_hold() {
        let mut d = SpeakerDetector::default();
        let t = Instant::now();
        let lv = |a: f32, b: f32| HashMap::from([("local".to_string(), a), ("peer:x".to_string(), b)]);
        assert_eq!(d.update(&lv(0.0, 0.0), t), None);
        assert_eq!(d.update(&lv(0.2, 0.0), t), Some("local"));
        // 少し大きいだけでは切り替えない
        assert_eq!(d.update(&lv(0.2, 0.25), t + Duration::from_secs(1)), Some("local"));
        // 今の人が黙り、相手が話し続けると切り替わる
        assert_eq!(d.update(&lv(0.01, 0.2), t + Duration::from_secs(2)), Some("local"));
        assert_eq!(d.update(&lv(0.01, 0.2), t + Duration::from_millis(2200)), Some("local"));
        assert_eq!(d.update(&lv(0.01, 0.2), t + Duration::from_millis(2500)), Some("peer:x"));
        // 誰も話していなければ、最後の人のまま
        assert_eq!(d.update(&lv(0.0, 0.0), t + Duration::from_secs(5)), Some("peer:x"));
        assert_eq!(owner("peer:tsm_abc:3"), "peer:tsm_abc");
        assert_eq!(owner("local:2"), "local");
    }
}
