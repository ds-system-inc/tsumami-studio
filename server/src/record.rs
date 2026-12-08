//! 録画: 受け取った配信(source の映像と、受けたままの音声)だけを fMP4 のファイルに書く. 通話の中身は録らない.
//!
//! - API で開始・停止する. 配信が終わる・サーバーが止まる・容量の上限を超えると閉じる. 閉じたら Webhook `recording_done`
//! - 形式は fMP4(LL-HLS と同じ [`crate::hls::fmp4`]). 映像は H.264 のまま、音声は WHIP なら Opus、RTMP なら AAC のまま.
//!   約 1 秒ごとにフラグメントを書き足すので、途中で落ちても書けたところまで再生できる. 閉じるときに `mehd` に全体の長さを書く
//! - 時間軸の 0 は最初のキーフレーム(その前の音声は捨てる). 映像と音声は配信の時間軸のまま並ぶ
//! - 保存先は `[recording] dir`. 録画ごとに `<ID>.mp4` と情報の `<ID>.json`. 起動時に `.json` を読み直す(録画中のまま落ちたものは `interrupted`)

use std::collections::BTreeMap;
use std::io::SeekFrom;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use anyhow::{Context, Result};
use axum::http::StatusCode;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncSeekExt, AsyncWriteExt};
use tokio::sync::broadcast::error::RecvError;
use tokio::sync::watch;

use crate::Ctx;
use crate::hls::fmp4::{Fragmenter, TrackDesc, init_segment};
use crate::streams::{AudioCodec, Stream, recv_opt};
use crate::token::unix;
use crate::webhook::{Event, EventKind};

/// フラグメントの長さ(これ以上溜まったら書く)
const FRAGMENT: Duration = Duration::from_secs(1);
/// 最初のキーフレームを待つ時間
const FIRST_KEY: Duration = Duration::from_secs(30);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RecState {
    Recording,
    Done,
    Failed,
    /// 録画中にサーバーが落ちた(書けたところまでは再生できる)
    Interrupted,
}

/// 録画の情報(API の答えと `.json`)
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RecordingInfo {
    pub id: String,
    pub stream: String,
    /// ファイルの名前(保存先の中)
    pub file: String,
    pub format: String,
    pub state: RecState,
    pub started_at: u64,
    pub ended_at: Option<u64>,
    pub duration_sec: f64,
    pub size: u64,
    /// `avc1.…`
    pub video: Option<String>,
    /// `opus`・`mp4a.40.2`
    pub audio: Option<String>,
    /// 終わった理由・失敗した理由
    pub reason: Option<String>,
}

pub struct Recording {
    info: Mutex<RecordingInfo>,
    stop: watch::Sender<Option<String>>,
    finished: watch::Sender<bool>,
}

impl Recording {
    pub fn info(&self) -> RecordingInfo {
        self.info.lock().clone()
    }

    async fn wait_finished(&self, timeout: Duration) -> bool {
        let mut rx = self.finished.subscribe();
        tokio::time::timeout(timeout, rx.wait_for(|f| *f)).await.is_ok()
    }
}

/// 録画の一覧と保存先
pub struct Recordings {
    dir: PathBuf,
    max_total: u64,
    max_files: usize,
    min_free: u64,
    keep: Option<Duration>,
    list: Mutex<BTreeMap<String, Arc<Recording>>>,
}

/// 録画の API の誤り
pub type RecError = (StatusCode, String);

impl Recordings {
    /// 保存先を用意して、前の録画の情報を読む
    pub fn open(cfg: &crate::config::RecordingConfig) -> Result<Recordings> {
        std::fs::create_dir_all(&cfg.dir)
            .with_context(|| format!("録画の保存先 {} を作れません", cfg.dir.display()))?;
        let mut list = BTreeMap::new();
        for e in std::fs::read_dir(&cfg.dir)?.flatten() {
            let p = e.path();
            if p.extension().is_none_or(|x| x != "json") {
                continue;
            }
            let Ok(mut info) = std::fs::read(&p)
                .map_err(anyhow::Error::from)
                .and_then(|b| Ok(serde_json::from_slice::<RecordingInfo>(&b)?))
            else {
                tracing::warn!("録画の情報を読めません: {}", p.display());
                continue;
            };
            if !valid_id(&info.id) {
                continue;
            }
            // ファイルの名前は ID から決める(`.json` に書かれた名前をパスに使わない. 書き換えられていても保存先の外を指さない)
            info.file = format!("{}.mp4", info.id);
            if info.state == RecState::Recording {
                info.state = RecState::Interrupted;
                info.size = std::fs::metadata(cfg.dir.join(&info.file)).map(|m| m.len()).unwrap_or(0);
                let _ = std::fs::write(&p, serde_json::to_vec_pretty(&info)?);
            }
            list.insert(info.id.clone(), Arc::new(Recording::finished(info)));
        }
        tracing::info!("録画の保存先: {}(録画 {} 本)", cfg.dir.display(), list.len());
        Ok(Recordings {
            dir: cfg.dir.clone(),
            max_total: cfg.max_total_mb * 1024 * 1024,
            max_files: cfg.max_files,
            min_free: cfg.min_free_mb * 1024 * 1024,
            keep: (cfg.keep_hours > 0).then(|| Duration::from_secs(cfg.keep_hours * 3600)),
            list: Mutex::new(list),
        })
    }

    pub fn list(&self, stream: Option<&str>) -> Vec<RecordingInfo> {
        let mut v: Vec<RecordingInfo> =
            self.list.lock().values().map(|r| r.info()).filter(|i| stream.is_none_or(|s| i.stream == s)).collect();
        v.sort_by_key(|i| std::cmp::Reverse(i.started_at));
        v
    }

    pub fn get(&self, id: &str) -> Option<Arc<Recording>> {
        self.list.lock().get(id).cloned()
    }

    /// ファイルの場所
    pub fn path(&self, info: &RecordingInfo) -> PathBuf {
        self.dir.join(&info.file)
    }

    fn total_bytes(&self) -> u64 {
        self.list.lock().values().map(|r| r.info.lock().size).sum()
    }

    /// 録画を続けられない理由(容量の上限・ディスクの空き). なければ None
    fn out_of_space(&self) -> Option<String> {
        if self.max_total > 0 && self.total_bytes() >= self.max_total {
            return Some("録画の容量の上限です".into());
        }
        if self.min_free > 0
            && let Some(free) = free_bytes(&self.dir)
            && free < self.min_free
        {
            return Some(format!("ディスクの空きが少なくなりました(残り {} MB)", free / 1024 / 1024));
        }
        None
    }

    /// 残す時間を過ぎた、終わった録画を消す(`keep_hours`). 消した数を返す
    pub async fn sweep(&self) -> usize {
        let Some(keep) = self.keep else { return 0 };
        let limit = unix(SystemTime::now()).saturating_sub(keep.as_secs());
        let old: Vec<String> = self
            .list
            .lock()
            .values()
            .filter_map(|r| {
                let i = r.info.lock();
                (i.state != RecState::Recording && i.ended_at.unwrap_or(i.started_at) < limit).then(|| i.id.clone())
            })
            .collect();
        for id in &old {
            self.delete(id).await;
        }
        old.len()
    }

    /// 10 分ごとに古い録画を消す(サーバーの終了まで)
    pub async fn sweep_loop(ctx: Arc<Ctx>) -> std::io::Result<()> {
        let mut tick = tokio::time::interval(Duration::from_secs(600));
        loop {
            tokio::select! {
                _ = tick.tick() => {}
                _ = ctx.shutdown.wait() => return Ok(()),
            }
            if let Some(r) = &ctx.recordings {
                let n = r.sweep().await;
                if n > 0 {
                    tracing::info!("残す時間を過ぎた録画を {n} 本消しました");
                }
            }
        }
    }

    /// 録画を始める
    pub fn start(&self, ctx: &Arc<Ctx>, stream: Arc<Stream>) -> Result<RecordingInfo, RecError> {
        {
            let g = self.list.lock();
            if g.values().any(|r| {
                let i = r.info.lock();
                i.stream == stream.name && i.state == RecState::Recording
            }) {
                return Err((StatusCode::CONFLICT, format!("ストリーム {} は録画中です", stream.name)));
            }
            if self.max_files > 0 && g.len() >= self.max_files {
                return Err((StatusCode::INSUFFICIENT_STORAGE, format!("録画の本数の上限({})です", self.max_files)));
            }
        }
        if let Some(why) = self.out_of_space() {
            return Err((StatusCode::INSUFFICIENT_STORAGE, why));
        }
        let id = hex::encode(rand::random::<[u8; 8]>());
        let info = RecordingInfo {
            id: id.clone(),
            stream: stream.name.clone(),
            file: format!("{id}.mp4"),
            format: "mp4".into(),
            state: RecState::Recording,
            started_at: unix(SystemTime::now()),
            ended_at: None,
            duration_sec: 0.0,
            size: 0,
            video: None,
            audio: None,
            reason: None,
        };
        let rec = Arc::new(Recording {
            info: Mutex::new(info.clone()),
            stop: watch::channel(None).0,
            finished: watch::channel(false).0,
        });
        self.list.lock().insert(id, rec.clone());
        tracing::info!("録画を始めます: {}({})", stream.name, info.file);
        tokio::spawn(run(ctx.clone(), rec, stream));
        Ok(info)
    }

    /// 録画を止めて、閉じるのを待つ(5 秒まで)
    pub async fn stop(&self, id: &str, reason: &str) -> Option<RecordingInfo> {
        let r = self.get(id)?;
        r.stop.send_if_modified(|s| {
            let first = s.is_none();
            if first {
                *s = Some(reason.to_string());
            }
            first
        });
        r.wait_finished(Duration::from_secs(5)).await;
        Some(r.info())
    }

    /// 録画を消す(録画中なら止めてから)
    pub async fn delete(&self, id: &str) -> Option<RecordingInfo> {
        let info = self.stop(id, "消すので止めました").await?;
        self.list.lock().remove(id);
        let _ = tokio::fs::remove_file(self.path(&info)).await;
        let _ = tokio::fs::remove_file(self.dir.join(format!("{}.json", info.id))).await;
        tracing::info!("録画を消しました: {}({})", info.stream, info.file);
        Some(info)
    }

    /// 録画中のものがすべて閉じるまで待つ(サーバーの終了)
    pub async fn wait_all(&self, timeout: Duration) {
        let active: Vec<Arc<Recording>> = self.list.lock().values().cloned().collect();
        for r in active {
            r.wait_finished(timeout).await;
        }
    }

    async fn save(&self, info: &RecordingInfo) {
        let p = self.dir.join(format!("{}.json", info.id));
        let r = match serde_json::to_vec_pretty(info) {
            Ok(b) => tokio::fs::write(&p, b).await,
            Err(e) => Err(e.into()),
        };
        if let Err(e) = r {
            tracing::warn!("録画の情報を書けません({}): {e}", p.display());
        }
    }
}

impl Recording {
    fn finished(info: RecordingInfo) -> Recording {
        Recording { info: Mutex::new(info), stop: watch::channel(None).0, finished: watch::channel(true).0 }
    }
}

/// 録画の ID(英数字だけ. ファイルの名前に使う)
/// `dir` のあるディスクの、このプロセスが使える空き(バイト). 分からなければ None
pub fn free_bytes(dir: &Path) -> Option<u64> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        let c = std::ffi::CString::new(dir.as_os_str().as_bytes()).ok()?;
        let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
        // SAFETY: c は NUL 終端のパス、st は書き込める statvfs
        if unsafe { libc::statvfs(c.as_ptr(), &mut st) } != 0 {
            return None;
        }
        Some(st.f_bavail as u64 * st.f_frsize as u64)
    }
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        use windows::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
        use windows::core::PCWSTR;
        let wide: Vec<u16> = dir.as_os_str().encode_wide().chain([0]).collect();
        let mut free = 0u64;
        // SAFETY: wide は NUL 終端、free は書き込める u64
        unsafe { GetDiskFreeSpaceExW(PCWSTR(wide.as_ptr()), Some(&mut free as *mut u64), None, None) }.ok()?;
        Some(free)
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = dir;
        None
    }
}

pub fn valid_id(id: &str) -> bool {
    (1..=32).contains(&id.len()) && id.bytes().all(|b| b.is_ascii_alphanumeric())
}

/// 録画のタスク
async fn run(ctx: Arc<Ctx>, rec: Arc<Recording>, stream: Arc<Stream>) {
    let recs = ctx.recordings.as_ref().expect("録画が有効なときだけ動く");
    let path = recs.path(&rec.info());
    recs.save(&rec.info()).await;
    let result = write(&ctx, &rec, &stream, &path).await;
    let size = tokio::fs::metadata(&path).await.map(|m| m.len()).ok();
    let info = {
        let mut i = rec.info.lock();
        i.ended_at = Some(unix(SystemTime::now()));
        i.size = size.unwrap_or(i.size);
        match result {
            Ok(reason) => {
                i.state = RecState::Done;
                i.reason = Some(reason);
            }
            Err(e) => {
                i.state = RecState::Failed;
                i.reason = Some(format!("{e:#}"));
            }
        }
        i.clone()
    };
    recs.save(&info).await;
    rec.finished.send_replace(true);
    tracing::info!(
        "録画を閉じました: {}({}、{:.1} 秒、{} バイト、{:?}: {})",
        info.stream,
        info.file,
        info.duration_sec,
        info.size,
        info.state,
        info.reason.as_deref().unwrap_or("")
    );
    if let Some(w) = &ctx.access.webhook {
        let mut ev = Event::new(EventKind::RecordingDone, &info.stream);
        ev.recording = Some(info.id.clone());
        ev.file = Some(info.file.clone());
        ev.duration_sec = Some(info.duration_sec);
        w.notify(ev);
    }
}

/// ファイルに書く. 終わった理由を返す
async fn write(ctx: &Ctx, rec: &Recording, stream: &Arc<Stream>, path: &Path) -> Result<String> {
    let src = stream.source().track.clone();
    let mut vrx = src.subscribe();
    let (mut arx, audio) = match stream.audio_codec {
        Some(AudioCodec::Opus) => {
            (Some(stream.opus.subscribe()), Some(TrackDesc::opus(stream.opus.info().channels.max(2))))
        }
        Some(AudioCodec::Aac) => {
            let mut rx = stream.aac.watch_info();
            let ok = tokio::time::timeout(Duration::from_secs(3), rx.wait_for(|i| i.config.is_some())).await;
            match ok {
                Ok(Ok(i)) => (
                    Some(stream.aac.subscribe()),
                    Some(TrackDesc::aac(i.config.as_deref().unwrap_or_default(), i.sample_rate, i.channels)),
                ),
                _ => {
                    tracing::warn!("録画 {}: AAC の設定が分からないので音声なしで録ります", stream.name);
                    (None, None)
                }
            }
        }
        None => (None, None),
    };
    let audio_codec = match stream.audio_codec {
        Some(AudioCodec::Opus) if audio.is_some() => Some("opus".to_string()),
        Some(AudioCodec::Aac) if audio.is_some() => Some(stream.aac.info().codec),
        _ => None,
    };
    let audio_scale = audio.as_ref().map(|a| a.timescale).unwrap_or(0);
    let mut stop_rx = rec.stop.subscribe();
    let closed = stream.closed();
    tokio::pin!(closed);

    // 最初のキーフレーム
    src.request_keyframe();
    let deadline = tokio::time::Instant::now() + FIRST_KEY;
    let first = loop {
        tokio::select! {
            r = vrx.recv() => match r {
                Ok(f) if f.keyframe => break f,
                Ok(_) | Err(RecvError::Lagged(_)) => {}
                Err(RecvError::Closed) => return Ok("配信が終わりました".into()),
            },
            r = stop_reason(&mut stop_rx) => return Ok(r),
            _ = &mut closed => return Ok("配信が終わりました".into()),
            _ = ctx.shutdown.wait() => return Ok("サーバーを止めます".into()),
            _ = tokio::time::sleep_until(deadline) => anyhow::bail!("キーフレームが届きません"),
        }
    };
    let video = TrackDesc::video(&first.data).context("キーフレームに SPS・PPS がありません")?;
    {
        let mut i = rec.info.lock();
        i.video = Some(stream.source().track.info().codec);
        i.audio = audio_codec;
    }
    let mut tracks = vec![video];
    tracks.extend(audio);
    let (init, mehd) = init_segment(&tracks, true);
    let mut file = tokio::fs::File::create(path).await.with_context(|| format!("{} を作れません", path.display()))?;
    file.write_all(&init).await?;
    let mut written = init.len() as u64;
    let origin = first.dts_us;
    let mut fr = Fragmenter::new(origin, audio_scale);
    fr.hold(&first);
    let mut wait_key = false;
    let mut end_us = origin;
    let mut tick = tokio::time::interval(Duration::from_secs(1));
    let reason = loop {
        tokio::select! {
            r = vrx.recv() => match r {
                Ok(f) => {
                    if wait_key {
                        if !f.keyframe {
                            continue;
                        }
                        wait_key = false;
                        fr.hold(&f);
                        continue;
                    }
                    fr.advance(f.dts_us);
                    end_us = f.dts_us;
                    if fr.first_dts_us().is_some_and(|t| f.dts_us.saturating_sub(t) >= FRAGMENT.as_micros() as i64)
                        && let Some(frag) = fr.flush(f.dts_us)
                    {
                        file.write_all(&frag.data).await?;
                        written += frag.data.len() as u64;
                    }
                    fr.hold(&f);
                }
                Err(RecvError::Lagged(n)) => {
                    tracing::warn!("録画 {}: {n} フレーム遅れたので次のキーフレームから続けます", stream.name);
                    if let Some(e) = fr.finish() {
                        end_us = e;
                        if let Some(frag) = fr.flush(e) {
                            file.write_all(&frag.data).await?;
                            written += frag.data.len() as u64;
                        }
                    }
                    wait_key = true;
                    src.request_keyframe();
                }
                Err(RecvError::Closed) => break "配信が終わりました".to_string(),
            },
            r = recv_opt(arx.as_mut()) => match r {
                Ok(a) => fr.push_audio(a),
                Err(RecvError::Lagged(_)) => {}
                Err(RecvError::Closed) => arx = None,
            },
            _ = tick.tick() => {
                let mut i = rec.info.lock();
                i.size = written;
                i.duration_sec = end_us.saturating_sub(origin) as f64 / 1e6;
                drop(i);
                let recs = ctx.recordings.as_ref().expect("録画が有効");
                if let Some(why) = recs.out_of_space() {
                    break why;
                }
            }
            r = stop_reason(&mut stop_rx) => break r,
            _ = &mut closed => break "配信が終わりました".to_string(),
            _ = ctx.shutdown.wait() => break "サーバーを止めます".to_string(),
        }
    };
    // 残りの音声も入れて閉じる
    if let Some(rx) = arx.as_mut() {
        while let Ok(a) = rx.try_recv() {
            fr.push_audio(a);
        }
    }
    if let Some(e) = fr.finish() {
        end_us = e;
        if let Some(frag) = fr.flush(e) {
            file.write_all(&frag.data).await?;
            written += frag.data.len() as u64;
        }
    }
    let duration_ms = (end_us.saturating_sub(origin).max(0) / 1000) as u64;
    if let Some(pos) = mehd {
        file.seek(SeekFrom::Start(pos as u64)).await?;
        file.write_all(&duration_ms.to_be_bytes()).await?;
    }
    file.flush().await?;
    file.sync_all().await?;
    let mut i = rec.info.lock();
    i.size = written;
    i.duration_sec = duration_ms as f64 / 1000.0;
    Ok(reason)
}

/// 止める合図を待つ. 理由を返す
async fn stop_reason(rx: &mut watch::Receiver<Option<String>>) -> String {
    let r = rx.wait_for(|s| s.is_some()).await.map(|s| s.clone().unwrap_or_default());
    match r {
        Ok(s) => s,
        Err(_) => std::future::pending().await,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids() {
        assert!(valid_id("0123abcd"));
        assert!(!valid_id("../x") && !valid_id("") && !valid_id("a.json"));
    }

    #[tokio::test]
    async fn space_and_sweep() {
        let dir = std::env::temp_dir().join(format!("tsumami-rec-{}", hex::encode(rand::random::<[u8; 4]>())));
        std::fs::create_dir_all(&dir).unwrap();
        assert!(free_bytes(&dir).unwrap() > 0);
        // 終わって 2 時間たった録画と、今終わった録画
        let now = unix(SystemTime::now());
        for (id, ended) in [("00000001", now - 7200), ("00000002", now)] {
            let info = RecordingInfo {
                id: id.into(),
                stream: "main".into(),
                file: format!("{id}.mp4"),
                format: "mp4".into(),
                state: RecState::Done,
                started_at: ended - 10,
                ended_at: Some(ended),
                duration_sec: 10.0,
                size: 1,
                video: None,
                audio: None,
                reason: None,
            };
            std::fs::write(dir.join(&info.file), b"x").unwrap();
            std::fs::write(dir.join(format!("{id}.json")), serde_json::to_vec(&info).unwrap()).unwrap();
        }
        let cfg = |keep_hours, min_free_mb| crate::config::RecordingConfig {
            enabled: true,
            dir: dir.clone(),
            keep_hours,
            min_free_mb,
            ..Default::default()
        };
        // 残す時間がなければ消さない
        assert_eq!(Recordings::open(&cfg(0, 0)).unwrap().sweep().await, 0);
        let r = Recordings::open(&cfg(1, 0)).unwrap();
        assert!(r.out_of_space().is_none());
        assert_eq!(r.sweep().await, 1);
        assert!(r.get("00000001").is_none() && !dir.join("00000001.mp4").exists());
        assert!(r.get("00000002").is_some() && dir.join("00000002.mp4").exists());
        // 空きが足りない
        let r = Recordings::open(&cfg(0, u64::MAX / 1024 / 1024)).unwrap();
        assert!(r.out_of_space().unwrap().contains("ディスクの空き"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
