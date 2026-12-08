//! 分離録音・録画(docs/05-recording.md).
//!
//! 自分のチャネルを、ネットワークを通る前の状態で、チャネルごとのファイルに書く.
//! - 音声: WAV(48kHz・24bit). エフェクト後と、エフェクト前(`.dry.wav`)
//! - 映像: H.264(高ビットレート)を FFmpeg で MKV に. FFmpeg がなければ生の H.264
//! - `session.json`: 収録を始めた人の時計(共通時刻)で、各ファイルの最初のサンプルの時刻を残す.
//!   収録中に時計合わせとサンプル数の進み方からドリフト(clock.rs)を求めて残す(位置をそろえた書き出しは align.rs)
//! - マーカー(印): 収録中に付け、共通時刻で `session.json` に残す. 全員に知らせて、全員の収録に同じ印を入れる

use std::collections::HashMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Emitter};
use tsumami_engine::audio::TapFrame;
use tsumami_engine::video::H264Encoder;
use tsumami_protocol::PeerMsg;

use crate::SharedApp;
use crate::clock::{Drift, DriftTracker, now_micros};
use crate::session::Session;
use crate::text::{prefix, safe_name};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FileMeta {
    pub file: String,
    pub channel: u32,
    pub label: String,
    /// `audio` / `audio_dry` / `video`
    pub kind: String,
    /// 最初のサンプルの時刻(共通時刻, マイクロ秒)
    pub start_us: i64,
    /// 音声: 最初のフレームのエンジンの tick(ドリフトから start_us を求め直すのに使う)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start_tick: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionMeta {
    pub session: String,
    /// 収録を始めた人(共通時刻の基準)
    pub initiator: String,
    pub user_id: String,
    pub nickname: String,
    /// 共通時刻 - 自分の時計(マイクロ秒)
    pub offset_us: i64,
    pub started_us: i64,
    pub stopped_us: Option<i64>,
    pub files: Vec<FileMeta>,
    /// 共通時刻に対する、録音のサンプル数と自分の時計の進み方の違い
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub drift: Option<Drift>,
    /// マーカー(時刻の順)
    pub markers: Vec<Marker>,
}

/// 収録のマーカー(印)
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Marker {
    pub id: String,
    /// 印を付けた時刻(共通時刻, マイクロ秒)
    pub time_us: i64,
    pub name: String,
    /// 付けた人の名前と ID
    pub by: String,
    pub by_id: String,
}

/// 1 つの収録に付けられるマーカーの数
const MAX_MARKERS: usize = 1000;

/// マーカーを足す. 同じ ID があれば名前を変える. 変わったかを返す
pub fn upsert_marker(list: &mut Vec<Marker>, m: Marker) -> bool {
    if let Some(x) = list.iter_mut().find(|x| x.id == m.id) {
        if x.name == m.name {
            return false;
        }
        x.name = m.name;
        return true;
    }
    if list.len() >= MAX_MARKERS {
        return false;
    }
    list.push(m);
    list.sort_by_key(|m| m.time_us);
    true
}

/// 共通時刻 - 自分の時計(マイクロ秒)を返す関数. 収録中も時計合わせの結果に合わせて変わる
type CommonOffset = Arc<dyn Fn() -> i64 + Send + Sync>;

fn common_offset(state: &SharedApp, initiator: &str, mine: bool, initial: i64) -> CommonOffset {
    let (state, initiator, last) = (state.clone(), initiator.to_string(), Arc::new(AtomicI64::new(initial)));
    Arc::new(move || {
        if mine {
            return 0;
        }
        // 基準の人が退出して分からなくなったら、最後に分かった値を使う
        match state.clocks.offset(&initiator) {
            Some(o) => {
                last.store(o, Ordering::Relaxed);
                o
            }
            None => last.load(Ordering::Relaxed),
        }
    })
}

struct Active {
    meta: Arc<Mutex<SessionMeta>>,
    offset: CommonOffset,
    dir: PathBuf,
    /// 全員の収録(自分だけの収録でない)
    group: bool,
    stop: Arc<AtomicBool>,
    threads: Vec<std::thread::JoinHandle<()>>,
}

/// 相手からの全員の収録への誘い(自分の分も録るかの答えを待っている)
#[derive(Debug, Clone, Serialize)]
pub struct Invite {
    pub session: String,
    /// 収録を始めた人
    pub initiator: String,
    pub nickname: String,
}

#[derive(Default)]
pub struct Recorder {
    active: Mutex<Option<Active>>,
    invite: Mutex<Option<Invite>>,
}

/// 今の収録の (ID, 始めた人, 全員の収録か)
fn active_info(state: &SharedApp) -> Option<(String, String, bool)> {
    let g = state.recorder.active.lock();
    let a = g.as_ref()?;
    let m = a.meta.lock();
    Some((m.session.clone(), m.initiator.clone(), a.group))
}

fn my_id(state: &SharedApp) -> String {
    state.me.lock().identity.user_id()
}

#[derive(Debug, Clone, Serialize)]
pub struct RecordStatus {
    pub recording: bool,
    pub session: Option<String>,
    pub started_us: Option<i64>,
    pub dir: Option<String>,
    /// 今の収録のマーカー
    pub markers: Vec<Marker>,
}

pub fn root(state: &SharedApp) -> PathBuf {
    state.me.lock().dir.join("recordings")
}

/// UI から渡されたパスが収録のフォルダの中にあるか確かめ、実際のパス(シンボリックリンクなどを解いたもの)と、
/// 収録のフォルダからの相対パスを返す
pub fn inside_root(state: &SharedApp, path: &Path) -> Result<(PathBuf, PathBuf)> {
    let root = root(state);
    std::fs::create_dir_all(&root)?;
    let root = root.canonicalize()?;
    let canon = path.canonicalize().with_context(|| format!("{} がありません", path.display()))?;
    match canon.strip_prefix(&root) {
        Ok(rel) => Ok((canon.clone(), rel.to_path_buf())),
        Err(_) => bail!("収録のフォルダの外は扱えません"),
    }
}

fn notify(app: &AppHandle, state: &SharedApp) {
    let _ = app.emit("recording", status(state));
}

pub fn status(state: &SharedApp) -> RecordStatus {
    let g = state.recorder.active.lock();
    match g.as_ref() {
        Some(a) => {
            let m = a.meta.lock();
            RecordStatus {
                recording: true,
                session: Some(m.session.clone()),
                started_us: Some(m.started_us),
                dir: Some(a.dir.display().to_string()),
                markers: m.markers.clone(),
            }
        }
        None => RecordStatus { recording: false, session: None, started_us: None, dir: None, markers: vec![] },
    }
}

/// 収録を始める. initiator は共通時刻の基準になる人(自分なら自分の ID). group は全員の収録か
pub fn start(
    app: &AppHandle,
    state: &SharedApp,
    session: &Session,
    id: &str,
    initiator: &str,
    group: bool,
) -> Result<()> {
    if state.recorder.active.lock().is_some() {
        bail!("すでに収録中です");
    }
    let (my_id, nickname) = {
        let me = state.me.lock();
        (me.identity.user_id(), me.profile.nickname.clone())
    };
    let mine = initiator == my_id;
    let offset_us = if mine { 0 } else { state.clocks.offset(initiator).unwrap_or(0) };
    let offset = common_offset(state, initiator, mine, offset_us);
    let stamp = chrono::Local::now().format("%Y%m%d-%H%M%S");
    // id は相手が送ってくることもあるので、フォルダの名前に使える文字だけにする
    let dir = root(state).join(format!("{stamp}-{}", safe_name(prefix(id, 8))));
    std::fs::create_dir_all(&dir)?;
    let meta = Arc::new(Mutex::new(SessionMeta {
        session: id.to_string(),
        initiator: initiator.to_string(),
        user_id: my_id,
        nickname,
        offset_us,
        started_us: now_micros() + offset_us,
        stopped_us: None,
        files: vec![],
        drift: None,
        markers: vec![],
    }));
    let stop = Arc::new(AtomicBool::new(false));
    let labels: HashMap<u32, String> = session.local_infos().into_iter().map(|c| (c.id, c.label)).collect();
    let mut threads = vec![];

    // 音声
    {
        let rx = state.audio.subscribe();
        let (dir, meta, stop, labels, offset) =
            (dir.clone(), meta.clone(), stop.clone(), labels.clone(), offset.clone());
        threads.push(std::thread::Builder::new().name("rec-audio".into()).spawn(move || {
            if let Err(e) = record_audio(rx, &dir, &meta, &stop, &labels, &*offset) {
                tracing::error!("録音に失敗しました: {e:#}");
            }
        })?);
    }
    // 映像
    {
        let rx = state.media.subscribe();
        let (dir, meta, stop, offset) = (dir.clone(), meta.clone(), stop.clone(), offset.clone());
        threads.push(std::thread::Builder::new().name("rec-video".into()).spawn(move || {
            if let Err(e) = record_video(rx, &dir, &meta, &stop, &labels, &*offset) {
                tracing::error!("録画に失敗しました: {e:#}");
            }
        })?);
    }
    *state.recorder.active.lock() = Some(Active { meta, offset, dir: dir.clone(), group, stop, threads });
    tracing::info!("収録を始めました: {}", dir.display());
    notify(app, state);
    Ok(())
}

/// 収録を止める. ファイルを閉じて session.json を書く
pub fn stop(app: &AppHandle, state: &SharedApp) -> Result<Option<PathBuf>> {
    let Some(a) = state.recorder.active.lock().take() else { return Ok(None) };
    a.stop.store(true, Ordering::Relaxed);
    for t in a.threads {
        let _ = t.join();
    }
    let mut meta = a.meta.lock().clone();
    meta.stopped_us = Some(now_micros() + (a.offset)());
    apply_drift(&mut meta);
    write_meta(&a.dir, &meta)?;
    if let Some(d) = &meta.drift {
        tracing::info!(
            "収録のドリフト: 録音 {:+.1}ppm、時計 {:+.1}ppm(記録 {} 点)",
            d.audio_ppm,
            d.clock_ppm,
            d.checkpoints.len()
        );
    }
    tracing::info!("収録を止めました: {}", a.dir.display());
    notify(app, state);
    let _ = app.emit("recordings_changed", ());
    Ok(Some(a.dir))
}

fn write_meta(dir: &Path, meta: &SessionMeta) -> Result<()> {
    // 録音のスレッドとマーカーが同時に書くことがあるので、順に書く
    static WRITING: Mutex<()> = Mutex::new(());
    let _g = WRITING.lock();
    crate::json_file::save(&dir.join("session.json"), meta)?;
    Ok(())
}

/// 収録中の session.json を今の内容で書く
fn save_active(a: &Active) -> Result<()> {
    let mut snapshot = a.meta.lock().clone();
    apply_drift(&mut snapshot);
    write_meta(&a.dir, &snapshot)
}

/// 収録中にマーカーを付け、全員に知らせる
pub fn add_marker(app: &AppHandle, state: &SharedApp, session: &Session) -> Result<Marker> {
    let (by_id, by) = {
        let me = state.me.lock();
        (me.identity.user_id(), me.profile.nickname.clone())
    };
    let (sid, m) = {
        let g = state.recorder.active.lock();
        let a = g.as_ref().context("収録していません")?;
        let time_us = now_micros() + (a.offset)();
        let mut meta = a.meta.lock();
        let name = format!("印 {}", meta.markers.len() + 1);
        let m = Marker { id: hex::encode(rand::random::<[u8; 6]>()), time_us, name, by, by_id };
        upsert_marker(&mut meta.markers, m.clone());
        let sid = meta.session.clone();
        drop(meta);
        save_active(a)?;
        (sid, m)
    };
    tracing::info!("マーカーを付けました: {}", m.name);
    session.broadcast(PeerMsg::RecordMark { session: sid, id: m.id.clone(), time_us: m.time_us, name: m.name.clone() });
    notify(app, state);
    Ok(m)
}

fn same_dir(a: &Path, b: &Path) -> bool {
    a == b || a.canonicalize().ok().is_some_and(|a| b.canonicalize().ok().is_some_and(|b| a == b))
}

/// 自分の収録のフォルダ(受け取ったものは除く)から、session の収録を探す
fn own_dirs(state: &SharedApp, session: &str) -> Vec<PathBuf> {
    let Ok(rd) = std::fs::read_dir(root(state)) else { return vec![] };
    rd.flatten()
        .map(|d| d.path())
        .filter(|p| {
            crate::json_file::load::<SessionMeta>(&p.join("session.json")).is_some_and(|m| m.session == session)
        })
        .collect()
}

/// マーカーを今の収録か、収録のフォルダ dir の session.json に入れる. 入れた収録の ID を返す
fn put_marker(state: &SharedApp, dir: Option<&Path>, m: Marker) -> Result<Option<String>> {
    {
        let g = state.recorder.active.lock();
        if let Some(a) = g.as_ref().filter(|a| dir.is_none_or(|d| same_dir(d, &a.dir))) {
            let mut meta = a.meta.lock();
            let changed = upsert_marker(&mut meta.markers, m);
            let sid = meta.session.clone();
            drop(meta);
            if changed {
                save_active(a)?;
            }
            return Ok(Some(sid));
        }
    }
    let dir = dir.context("収録していません")?;
    let mut meta: SessionMeta =
        crate::json_file::load(&dir.join("session.json")).context("このフォルダには session.json がありません")?;
    if upsert_marker(&mut meta.markers, m) {
        write_meta(dir, &meta)?;
    }
    Ok(Some(meta.session))
}

/// マーカーの名前を変え、全員に知らせる. dir は保存した収録のフォルダ(None なら今の収録)
pub fn rename_marker(
    app: &AppHandle,
    state: &SharedApp,
    session: &Session,
    dir: Option<&Path>,
    id: &str,
    name: &str,
) -> Result<()> {
    let name = prefix(name.trim(), tsumami_protocol::MAX_LABEL).to_string();
    let found = {
        let g = state.recorder.active.lock();
        match g.as_ref().filter(|a| dir.is_none_or(|d| same_dir(d, &a.dir))) {
            Some(a) => a.meta.lock().markers.iter().find(|m| m.id == id).cloned(),
            None => dir
                .and_then(|d| crate::json_file::load::<SessionMeta>(&d.join("session.json")))
                .and_then(|m| m.markers.into_iter().find(|m| m.id == id)),
        }
    };
    let m = found.context("マーカーがありません")?;
    let m = Marker { name, ..m };
    if let Some(sid) = put_marker(state, dir, m.clone())? {
        session.broadcast(PeerMsg::RecordMark { session: sid, id: m.id, time_us: m.time_us, name: m.name });
    }
    notify(app, state);
    let _ = app.emit("recordings_changed", ());
    Ok(())
}

/// 相手がマーカーを付けた・名前を変えた. 同じ収録(今の収録か、自分の保存した収録)に入れる
pub fn on_remote_mark(app: &AppHandle, state: &SharedApp, session: &Session, uid: &str, msg: PeerMsg) {
    let PeerMsg::RecordMark { session: sid, id, time_us, name } = msg else { return };
    if sid.is_empty() || id.is_empty() {
        return;
    }
    let by = session.peer_info(uid).map(|p| p.nickname).unwrap_or_default();
    let m = Marker { id, time_us, name, by, by_id: uid.to_string() };
    let active = state.recorder.active.lock().as_ref().is_some_and(|a| a.meta.lock().session == sid);
    let r = if active {
        put_marker(state, None, m).map(|_| ())
    } else {
        own_dirs(state, &sid).iter().try_for_each(|d| put_marker(state, Some(d), m.clone()).map(|_| ()))
    };
    if let Err(e) = r {
        tracing::warn!("マーカーを保存できません: {e:#}");
    }
    notify(app, state);
    if !active {
        let _ = app.emit("recordings_changed", ());
    }
}

/// ドリフトが分かっていれば、音声のファイルの最初のサンプルの時刻を求め直す
fn apply_drift(meta: &mut SessionMeta) {
    let Some(d) = meta.drift.clone() else { return };
    for f in meta.files.iter_mut() {
        if let Some(t) = f.start_tick {
            // フレームは tick の 1 つ前の間に取り込んだもの
            f.start_us = (d.tick_time(t) - d.tick_us).round() as i64;
        }
    }
}

fn wav_writer(path: &Path, channels: u16) -> Result<hound::WavWriter<std::io::BufWriter<std::fs::File>>> {
    let spec =
        hound::WavSpec { channels, sample_rate: 48_000, bits_per_sample: 24, sample_format: hound::SampleFormat::Int };
    Ok(hound::WavWriter::create(path, spec)?)
}

fn record_audio(
    rx: crossbeam_channel::Receiver<TapFrame>,
    dir: &Path,
    meta: &Mutex<SessionMeta>,
    stop: &AtomicBool,
    labels: &HashMap<u32, String>,
    offset: &(dyn Fn() -> i64 + Send + Sync),
) -> Result<()> {
    type W = hound::WavWriter<std::io::BufWriter<std::fs::File>>;
    let mut writers: HashMap<u32, (W, W)> = HashMap::new();
    let max = 8_388_607.0f32;
    let mut drift = DriftTracker::default();
    let mut last_tick = 0;
    let mut last_save = Instant::now();
    while !stop.load(Ordering::Relaxed) {
        let Ok(f) = rx.recv_timeout(Duration::from_millis(100)) else { continue };
        let TapFrame::Local { id, channels, pre, post, tick } = f else { continue };
        if tick != last_tick {
            // tick ごとに 1 回、受け取った時刻を記録する
            last_tick = tick;
            let local = now_micros();
            drift.observe(tick, local, local + offset());
            // 落ちても途中までのドリフトが残るよう、ときどき session.json を書く
            if last_save.elapsed() > Duration::from_secs(30) {
                last_save = Instant::now();
                let mut m = meta.lock();
                m.drift = drift.fit();
                let mut snapshot = m.clone();
                drop(m);
                apply_drift(&mut snapshot);
                write_meta(dir, &snapshot)?;
            }
        }
        if let std::collections::hash_map::Entry::Vacant(e) = writers.entry(id) {
            let label = labels.get(&id).cloned().unwrap_or_else(|| format!("ch{id}"));
            let base = format!("{}-{id}", safe_name(&label));
            let (wet, dry) = (format!("{base}.wav"), format!("{base}.dry.wav"));
            let w = (wav_writer(&dir.join(&wet), channels as u16)?, wav_writer(&dir.join(&dry), channels as u16)?);
            // このフレームの最初のサンプルの時刻(10ms 前に取り込んだもの)
            let mut m = meta.lock();
            let start_us = now_micros() + offset() - 10_000;
            for (file, kind) in [(wet, "audio"), (dry, "audio_dry")] {
                m.files.push(FileMeta {
                    file,
                    channel: id,
                    label: label.clone(),
                    kind: kind.into(),
                    start_us,
                    start_tick: Some(tick),
                });
            }
            e.insert(w);
        }
        let (wet, dry) = writers.get_mut(&id).unwrap();
        for s in post.iter() {
            wet.write_sample((s.clamp(-1.0, 1.0) * max) as i32)?;
        }
        for s in pre.iter() {
            dry.write_sample((s.clamp(-1.0, 1.0) * max) as i32)?;
        }
    }
    for (_, (a, b)) in writers {
        a.finalize()?;
        b.finalize()?;
    }
    meta.lock().drift = drift.fit();
    Ok(())
}

enum VideoOut {
    Ffmpeg(Child),
    Raw(std::io::BufWriter<std::fs::File>),
}

impl VideoOut {
    fn write(&mut self, data: &[u8]) -> Result<()> {
        match self {
            VideoOut::Ffmpeg(c) => c.stdin.as_mut().context("FFmpeg の入力がありません")?.write_all(data)?,
            VideoOut::Raw(w) => w.write_all(data)?,
        }
        Ok(())
    }

    fn finish(self) {
        match self {
            VideoOut::Ffmpeg(mut c) => {
                drop(c.stdin.take());
                let _ = c.wait();
            }
            VideoOut::Raw(mut w) => {
                let _ = w.flush();
            }
        }
    }
}

fn open_video_out(dir: &Path, base: &str) -> Result<(VideoOut, String)> {
    if let Some(ff) = tsumami_deps::ffmpeg() {
        let file = format!("{base}.mkv");
        // 受け取った時刻をタイムスタンプにする(取り込みのフレームレートが一定でないため)
        let child = Command::new(ff)
            .args([
                "-hide_banner",
                "-loglevel",
                "error",
                "-use_wallclock_as_timestamps",
                "1",
                "-f",
                "h264",
                "-i",
                "pipe:0",
            ])
            .args(["-c:v", "copy", "-f", "matroska", "-y"])
            .arg(dir.join(&file))
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::inherit())
            .spawn()
            .context("FFmpeg を起動できません")?;
        Ok((VideoOut::Ffmpeg(child), file))
    } else {
        tracing::warn!("FFmpeg が見つからないので、生の H.264 で録画します");
        let file = format!("{base}.h264");
        Ok((VideoOut::Raw(std::io::BufWriter::new(std::fs::File::create(dir.join(&file))?)), file))
    }
}

fn record_video(
    rx: crossbeam_channel::Receiver<crate::media::VideoTap>,
    dir: &Path,
    meta: &Mutex<SessionMeta>,
    stop: &AtomicBool,
    labels: &HashMap<u32, String>,
    offset: &(dyn Fn() -> i64 + Send + Sync),
) -> Result<()> {
    let mut outs: HashMap<u32, (H264Encoder, VideoOut)> = HashMap::new();
    while !stop.load(Ordering::Relaxed) {
        let Ok(t) = rx.recv_timeout(Duration::from_millis(100)) else { continue };
        if outs.get(&t.channel).is_some_and(|(e, _)| e.width != t.width || e.height != t.height) {
            // 大きさが変わったら(ウィンドウの大きさを変えたなど)別のファイルにする
            if let Some((_, o)) = outs.remove(&t.channel) {
                o.finish();
            }
        }
        if let std::collections::hash_map::Entry::Vacant(e) = outs.entry(t.channel) {
            let label = labels.get(&t.channel).cloned().unwrap_or_else(|| format!("video{}", t.channel));
            let n = meta.lock().files.iter().filter(|f| f.channel == t.channel).count();
            let base =
                format!("{}-{}{}", safe_name(&label), t.channel, if n > 0 { format!("-{n}") } else { String::new() });
            let enc = H264Encoder::new(t.width, t.height, 8_000_000, 30.0, false)?;
            let (out, file) = open_video_out(dir, &base)?;
            let start_us = now_micros() + offset();
            meta.lock().files.push(FileMeta {
                file,
                channel: t.channel,
                label,
                kind: "video".into(),
                start_us,
                start_tick: None,
            });
            e.insert((enc, out));
        }
        let (enc, out) = outs.get_mut(&t.channel).unwrap();
        let data = enc.encode(&t.rgba)?;
        if !data.is_empty() {
            out.write(&data)?;
        }
    }
    for (_, (_, o)) in outs {
        o.finish();
    }
    Ok(())
}

/// 全員で収録を始める(自分が共通時刻の基準になる). つながっている人に誘いを送る(答えは [`on_answer`])
pub fn start_all(app: &AppHandle, state: &SharedApp, session: &Session) -> Result<String> {
    let id = hex::encode(rand::random::<[u8; 8]>());
    start(app, state, session, &id, &my_id(state), true)?;
    if let Some(dir) = status(state).dir {
        crate::collect::on_started(state, &id, Path::new(&dir));
    }
    session.broadcast(PeerMsg::RecordStart { session: id.clone(), session_time: now_micros() });
    Ok(id)
}

/// 止める. 自分が始めた全員の収録なら、ほかの人にも止めるよう知らせる.
/// 相手が始めた収録なら、自分の分だけ止めて始めた人に送る(ほかの人の収録は続く)
pub fn stop_all(app: &AppHandle, state: &SharedApp, session: &Session) -> Result<Option<PathBuf>> {
    let info = active_info(state);
    let dir = stop(app, state)?;
    if let Some((id, initiator, true)) = info
        && initiator == my_id(state)
    {
        session.broadcast(PeerMsg::RecordStop { session: id });
    }
    if let Some(d) = &dir {
        crate::collect::on_stopped(app, state, session, d);
    }
    Ok(dir)
}

fn set_invite(app: &AppHandle, state: &SharedApp, v: Option<Invite>) {
    *state.recorder.invite.lock() = v.clone();
    let _ = app.emit("record_invite", v);
}

/// 答えを待っている誘い(UI を開き直したとき用)
pub fn invite(state: &SharedApp) -> Option<Invite> {
    state.recorder.invite.lock().clone()
}

/// 相手が全員の収録に誘った: 自分の分も録るかを UI で聞く([`answer`])
pub fn on_remote_start(app: &AppHandle, state: &SharedApp, session: &Session, uid: &str, id: String) {
    if id.is_empty() || id.len() > 64 {
        tracing::warn!("収録の ID が不正なので受けません({} バイト)", id.len());
        return;
    }
    let nick = session.peer_info(uid).map(|p| p.nickname).unwrap_or_default();
    match active_info(state) {
        // 切れてつながり直した: 同じ収録をもう録っている
        Some((cur, init, _)) if cur == id && init == uid => {
            session.peer_send(uid, PeerMsg::RecordAnswer { session: id, accept: true });
        }
        Some(_) => {
            session.peer_send(uid, PeerMsg::RecordAnswer { session: id, accept: false });
            let _ = app.emit("toast", format!("{nick} が全員の収録を始めましたが、ほかの収録中なので加わりません"));
        }
        None => set_invite(app, state, Some(Invite { session: id, initiator: uid.to_string(), nickname: nick })),
    }
}

/// 誘いに答える. accept なら自分の分も録る
pub fn answer(app: &AppHandle, state: &SharedApp, session: &Session, accept: bool) -> Result<()> {
    let inv = state.recorder.invite.lock().clone().context("答える誘いがありません")?;
    set_invite(app, state, None);
    let r = if !accept {
        Ok(())
    } else if !session.is_peer_connected(&inv.initiator) {
        Err(anyhow::anyhow!("{} が退出したので録れません", inv.nickname))
    } else {
        start(app, state, session, &inv.session, &inv.initiator, true)
    };
    let accepted = accept && r.is_ok();
    session.peer_send(&inv.initiator, PeerMsg::RecordAnswer { session: inv.session, accept: accepted });
    r
}

/// 始めた人の側: 誘った相手が答えた
pub fn on_answer(app: &AppHandle, state: &SharedApp, session: &Session, uid: &str, id: &str, accept: bool) {
    let nick = session.peer_info(uid).map(|p| p.nickname).unwrap_or_default();
    if !accept {
        crate::collect::skip(state, id, uid);
        let _ = app.emit("toast", format!("{nick} は自分の分を録りません"));
        return;
    }
    let mine = matches!(active_info(state), Some((cur, init, true)) if cur == id && init == my_id(state));
    if !mine {
        // 答えが届く前に止めた: 相手の収録も止める(録った分は回収する)
        session.peer_send(uid, PeerMsg::RecordStop { session: id.to_string() });
    }
    if crate::collect::add_participant(state, id, uid, &nick) && mine {
        let _ = app.emit("toast", format!("{nick} が収録に加わりました"));
    }
}

/// 相手が全員の収録を止めた. 収録を始めた人から届いたものだけ受け付ける.
/// 止めるとファイルを閉じるのを待つので、別のスレッドで
pub fn on_remote_stop(app: &AppHandle, state: &SharedApp, session: &Session, uid: &str, id: &str) {
    let pending = state.recorder.invite.lock().as_ref().is_some_and(|i| i.session == id && i.initiator == uid);
    if pending {
        set_invite(app, state, None);
        return;
    }
    if !matches!(active_info(state), Some((cur, init, true)) if cur == id && init == uid) {
        return;
    }
    let (app, state, session) = (app.clone(), state.clone(), session.clone());
    std::thread::spawn(move || {
        match stop(&app, &state) {
            // 始めた人に自分の分を送る
            Ok(Some(d)) => crate::collect::on_stopped(&app, &state, &session, &d),
            Ok(None) => {}
            Err(e) => tracing::warn!("{e:#}"),
        }
        let _ = app.emit("toast", "収録が終わりました. 自分の分を、収録を始めた人に送ります".to_string());
    });
}

/// 相手とつながった: 自分が始めた全員の収録の最中なら誘う.
/// 切れている間に終えた収録で、まだファイルの一覧が届いていなければ、止めるよう知らせる
pub fn on_peer_connected(state: &SharedApp, session: &Session, uid: &str) {
    let me = my_id(state);
    let current = match active_info(state) {
        Some((id, init, true)) if init == me => Some(id),
        _ => None,
    };
    for id in crate::collect::awaiting(state, uid) {
        if current.as_deref() != Some(id.as_str()) {
            session.peer_send(uid, PeerMsg::RecordStop { session: id });
        }
    }
    if let Some(id) = current {
        session.peer_send(uid, PeerMsg::RecordStart { session: id, session_time: now_micros() });
    }
}

/// ルームを出る: 誘いは捨てる. 全員の収録は終える(自分が始めたものなら全員の分も)
pub fn on_leave(app: &AppHandle, state: &SharedApp, session: &Session) {
    if state.recorder.invite.lock().is_some() {
        set_invite(app, state, None);
    }
    if matches!(active_info(state), Some((_, _, true))) {
        match stop_all(app, state, session) {
            Ok(_) => {
                let _ = app.emit("toast", "ルームを出たので、収録を止めました".to_string());
            }
            Err(e) => tracing::warn!("収録を止められません: {e:#}"),
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct RecFile {
    pub name: String,
    pub path: String,
    pub size: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct RecSession {
    pub dir: String,
    pub name: String,
    pub files: Vec<RecFile>,
    /// session.json の開始の時刻(共通時刻)とマーカー(受け取ったものだけのフォルダでは空)
    pub started_us: i64,
    pub markers: Vec<Marker>,
}

/// 保存した収録の一覧(新しい順). 受け取ったファイルも含む
pub fn list(state: &SharedApp) -> Vec<RecSession> {
    let mut out = vec![];
    let Ok(rd) = std::fs::read_dir(root(state)) else { return out };
    for d in rd.flatten().filter(|d| d.path().is_dir()) {
        let mut files = vec![];
        let mut stack = vec![d.path()];
        while let Some(p) = stack.pop() {
            for f in std::fs::read_dir(&p).into_iter().flatten().flatten() {
                let path = f.path();
                if path.is_dir() {
                    stack.push(path);
                } else if path.extension().is_some_and(|e| e != "part") {
                    let name = path.strip_prefix(d.path()).unwrap_or(&path).display().to_string();
                    files.push(RecFile {
                        name,
                        path: path.display().to_string(),
                        size: f.metadata().map(|m| m.len()).unwrap_or(0),
                    });
                }
            }
        }
        files.sort_by(|a, b| a.name.cmp(&b.name));
        let meta = crate::json_file::load::<SessionMeta>(&d.path().join("session.json"));
        out.push(RecSession {
            dir: d.path().display().to_string(),
            name: d.file_name().to_string_lossy().into(),
            files,
            started_us: meta.as_ref().map(|m| m.started_us).unwrap_or(0),
            markers: meta.map(|m| m.markers).unwrap_or_default(),
        });
    }
    out.sort_by(|a, b| b.name.cmp(&a.name));
    out
}

/// OS のファイルマネージャーでフォルダを開く
pub fn open_folder(path: &Path) -> Result<()> {
    std::fs::create_dir_all(path).ok();
    #[cfg(target_os = "macos")]
    let cmd = "open";
    #[cfg(windows)]
    let cmd = "explorer";
    #[cfg(all(unix, not(target_os = "macos")))]
    let cmd = "xdg-open";
    Command::new(cmd).arg(path).spawn().context("フォルダを開けません")?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn マーカーの追加と名前の変更() {
        let mk = |id: &str, t: i64, name: &str| Marker {
            id: id.into(),
            time_us: t,
            name: name.into(),
            by: "a".into(),
            by_id: "tsm_a".into(),
        };
        let mut v = vec![];
        assert!(upsert_marker(&mut v, mk("b", 2_000_000, "印 1")));
        assert!(upsert_marker(&mut v, mk("a", 1_000_000, "印 2")));
        // 時刻の順に並ぶ
        assert_eq!(v.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(), ["a", "b"]);
        // 同じ ID は名前の変更(時刻は変えない)
        assert!(upsert_marker(&mut v, mk("b", 9, "オープニング")));
        assert!(!upsert_marker(&mut v, mk("b", 9, "オープニング")));
        assert_eq!((v.len(), v[1].name.as_str(), v[1].time_us), (2, "オープニング", 2_000_000));
    }
}
