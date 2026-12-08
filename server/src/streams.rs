//! 配信の置き場(ハブ): 受け取り(WHIP・RTMP)が登録し、変換(ABR)・視聴(WHEP・LL-HLS)・録画がフレームを受け取る.
//!
//! - ストリームは名前ごとに 1 つ. 配信している間だけある([`Hub::publish`] の [`Publisher`] を落とすと消える)
//! - 映像は画質(レンディション)ごとの [`Track`]. `source` は受けた H.264 そのもの(変換しない). ABR が下の画質を足す
//! - 音声は Opus と AAC の [`Track`]. 受け取りが持っている方を流し、もう一方は変換が必要になったときに作る
//! - フレームは `tokio::sync::broadcast` で配る. 遅れた受け手(`Lagged`)はフレームを飛ばし、次のキーフレームから続ける
//! - キーフレームの要求は [`Track::request_keyframe`]. 作る側(受け取り・変換)が [`Track::keyframe_requested`] で待つ
//!
//! 仕組みと区切りの間の決まりは docs/11-server.md の「ストリームの置き場」.

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, Instant, SystemTime};

use anyhow::{Result, bail};
use bytes::Bytes;
use parking_lot::{Mutex, RwLock};
use serde::Serialize;
use tokio::sync::{Notify, broadcast, watch};

/// 映像の受け手が遅れてよいフレームの数(30fps で約 4 秒)
pub const VIDEO_QUEUE: usize = 128;
/// 音声の受け手が遅れてよいフレームの数(20ms で約 5 秒)
pub const AUDIO_QUEUE: usize = 256;
/// キーフレームを作る・求める間隔の下限(WHIP の PLI・ABR の IDR. 視聴者が PLI を送り続けても、毎フレームを IDR にしない)
pub const KEYFRAME_INTERVAL: Duration = Duration::from_millis(500);
/// 映像も音声もこの時間届いていない配信は、同じ名前の新しい配信に譲る(配信する側が黙って落ちて、つなぎ直したとき)
#[cfg(not(test))]
pub const TAKEOVER_IDLE: Duration = Duration::from_secs(3);
/// 受け取り口があれば次のフレームを待つ. なければいつまでも待つ(`select!` の枝を止めておくため)
pub async fn recv_opt<T: Clone>(rx: Option<&mut broadcast::Receiver<T>>) -> Result<T, broadcast::error::RecvError> {
    match rx {
        Some(r) => r.recv().await,
        None => std::future::pending().await,
    }
}

#[cfg(test)]
pub const TAKEOVER_IDLE: Duration = Duration::from_millis(300);

/// 受け取りの方式
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Ingest {
    Whip,
    Rtmp,
}

/// H.264 の 1 フレーム(アクセスユニット. Annex B の開始コード付き)
#[derive(Debug, Clone)]
pub struct VideoFrame {
    /// 表示時刻(ストリームの時間軸. 配信の開始からのマイクロ秒)
    pub pts_us: i64,
    /// 復号の順の時刻(B フレームがなければ pts と同じ)
    pub dts_us: i64,
    pub keyframe: bool,
    pub data: Bytes,
    /// サーバーに届いた時刻(遅延の測定用)
    pub arrival: Instant,
    /// `data` の写し(WHEP の送信用. str0m は `Arc<[u8]>` で受け取るので、視聴者ごとに写さず、最初の 1 人のときに 1 回だけ作る)
    pub shared: std::sync::OnceLock<Arc<[u8]>>,
}

impl VideoFrame {
    pub fn new(pts_us: i64, dts_us: i64, keyframe: bool, data: Bytes, arrival: Instant) -> VideoFrame {
        VideoFrame { pts_us, dts_us, keyframe, data, arrival, shared: Default::default() }
    }

    /// `data` を `Arc<[u8]>` にしたもの(同じフレームを送る視聴者の間で共有する)
    pub fn shared_data(&self) -> Arc<[u8]> {
        self.shared.get_or_init(|| Arc::from(&self.data[..])).clone()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum AudioCodec {
    /// 48kHz、20ms などのパケット
    Opus,
    /// AAC-LC の生のフレーム(ADTS なし). 設定は [`TrackInfo::config`]
    Aac,
}

/// 音声の 1 フレーム
#[derive(Debug, Clone)]
pub struct AudioFrame {
    pub pts_us: i64,
    pub duration_us: i64,
    pub data: Bytes,
    pub arrival: Instant,
}

/// トラックの情報(途中から受け取る側が必要なもの)
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct TrackInfo {
    /// RFC 6381 の書き方(HLS の `CODECS` にそのまま使える): `avc1.42e01f`・`opus`・`mp4a.40.2`
    pub codec: String,
    pub width: u32,
    pub height: u32,
    /// フレームレート(受け取りは測った値、変換は目標)
    pub fps: f32,
    /// 目安のビットレート(kbps. 受け取りは測った値、変換は目標)
    pub bitrate_kbps: u32,
    pub sample_rate: u32,
    pub channels: u16,
    /// H.264 の SPS・PPS(Annex B)、AAC の AudioSpecificConfig
    #[serde(skip)]
    pub config: Option<Bytes>,
}

/// 1 本の流れ(映像の 1 画質、または音声の 1 つの形式)
pub struct Track<T> {
    tx: broadcast::Sender<Arc<T>>,
    info: watch::Sender<TrackInfo>,
    keyframe: Notify,
}

impl<T> Track<T> {
    pub fn new(capacity: usize) -> Arc<Track<T>> {
        Arc::new(Track {
            tx: broadcast::channel(capacity).0,
            info: watch::channel(TrackInfo::default()).0,
            keyframe: Notify::new(),
        })
    }

    /// 配る(受け手がいなくてもよい)
    pub fn send(&self, f: T) {
        let _ = self.tx.send(Arc::new(f));
    }

    pub fn subscribe(&self) -> broadcast::Receiver<Arc<T>> {
        self.tx.subscribe()
    }

    pub fn receivers(&self) -> usize {
        self.tx.receiver_count()
    }

    pub fn info(&self) -> TrackInfo {
        self.info.borrow().clone()
    }

    pub fn watch_info(&self) -> watch::Receiver<TrackInfo> {
        self.info.subscribe()
    }

    pub fn set_info(&self, i: TrackInfo) {
        self.info.send_replace(i);
    }

    /// キーフレームを求める(何度呼んでも、作る側が待つまでに 1 回にまとまる)
    pub fn request_keyframe(&self) {
        self.keyframe.notify_one();
    }

    /// キーフレームを求められるまで待つ(作る側)
    pub async fn keyframe_requested(&self) {
        self.keyframe.notified().await;
    }
}

/// 映像の画質
pub struct Rendition {
    /// `source`(受けたまま)・`720p`・`480p`・`360p` など
    pub id: String,
    pub track: Arc<Track<VideoFrame>>,
    /// 変換の様子(ABR が作る画質だけ. ABR が 2 秒ごとに書く)
    pub transcode: Mutex<Option<TranscodeStatus>>,
}

impl Rendition {
    fn new(id: &str) -> Arc<Rendition> {
        Arc::new(Rendition { id: id.to_string(), track: Track::new(VIDEO_QUEUE), transcode: Mutex::new(None) })
    }
}

/// ABR の変換の様子(API とログ用)
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct TranscodeStatus {
    /// 変換している(見ている人がいる)
    pub active: bool,
    /// 作ったフレームの数(この画質を作り始めてから)
    pub frames: u64,
    /// 作っているフレームレート
    pub fps: f32,
    /// 1 フレームの遅れ(受け取りに届いてから、この画質のフレームができるまで. 復号・縮小・符号化と待ち)の平均と最大(ミリ秒. 直近 2 秒)
    pub delay_ms: f32,
    pub delay_max_ms: f32,
}

/// 受け取りの数え上げ(API とログ用)
#[derive(Debug, Default)]
pub struct IngestStats {
    pub video_frames: AtomicU64,
    pub keyframes: AtomicU64,
    pub audio_frames: AtomicU64,
    /// 受け取った映像と音声の合計(バイト)
    pub bytes: AtomicU64,
    /// 直前のキーフレームの間隔(ミリ秒)
    pub keyframe_interval_ms: AtomicU64,
    /// 前が欠けたまま届いた映像のフレームの数(WHIP でパケットが失われたとき. 次のキーフレームまで乱れる)
    pub gaps: AtomicU64,
    /// 直近の映像のパケットの損失率(千分率. WHIP の受信レポートから)
    pub loss_permille: AtomicU64,
    /// 届くのが遅れている目安(ミリ秒. 映像の時刻に対する到着の遅れが、直近 1 分の最小からどれだけ増えたか. [`crate::ingest::Lag`])
    pub lag_ms: AtomicU64,
    /// 最後に映像か音声が届いた時刻(ストリームの `epoch` からのミリ秒. 0 はまだ届いていない)
    last_media_ms: AtomicU64,
}

#[derive(Debug, Clone, Serialize)]
pub struct IngestStatsSnapshot {
    pub video_frames: u64,
    pub keyframes: u64,
    pub audio_frames: u64,
    pub bytes: u64,
    pub keyframe_interval_ms: u64,
    pub gaps: u64,
    pub loss_permille: u64,
    pub lag_ms: u64,
}

impl IngestStats {
    pub fn snapshot(&self) -> IngestStatsSnapshot {
        let g = |a: &AtomicU64| a.load(Ordering::Relaxed);
        IngestStatsSnapshot {
            video_frames: g(&self.video_frames),
            keyframes: g(&self.keyframes),
            audio_frames: g(&self.audio_frames),
            bytes: g(&self.bytes),
            keyframe_interval_ms: g(&self.keyframe_interval_ms),
            gaps: g(&self.gaps),
            loss_permille: g(&self.loss_permille),
            lag_ms: g(&self.lag_ms),
        }
    }
}

/// 配信中のストリーム
pub struct Stream {
    /// 配信ごとに違う ID(推測できない乱数. WHIP のリソースの URL に使う)
    pub id: String,
    pub name: String,
    pub ingest: Ingest,
    pub remote: Option<SocketAddr>,
    pub started: SystemTime,
    /// 時間軸の 0 の目安(配信を登録した時刻. WHIP はここからの経過で時刻をそろえる. RTMP の時刻は FLV の時刻で、最初のメッセージが 0)
    pub epoch: Instant,
    /// 画質の高い順. 先頭は `source`
    renditions: RwLock<Vec<Arc<Rendition>>>,
    pub opus: Arc<Track<AudioFrame>>,
    pub aac: Arc<Track<AudioFrame>>,
    /// 受け取りが持っている音声の形式(なければ音声なし)
    pub audio_codec: Option<AudioCodec>,
    pub stats: IngestStats,
    /// 下の画質にすぐ切り替えられるよう、ABR に source の復号を続けてほしい視聴者(WHEP の自動)の数
    pub abr_warm: AtomicUsize,
    /// 配信に使ったストリームキー(配信する側が自分の配信の状態を読むときに確かめる. 外には出さない)
    pub publish_key: std::sync::OnceLock<String>,
    /// 配信が終わると true
    closed: watch::Sender<bool>,
    /// 止める合図(API など). 理由が入る
    stop: watch::Sender<Option<String>>,
}

impl Stream {
    /// 映像か音声が届いた(受け取りが呼ぶ)
    pub fn touch_media(&self, arrival: Instant) {
        let ms = arrival.saturating_duration_since(self.epoch).as_millis() as u64;
        self.stats.last_media_ms.fetch_max(ms.max(1), Ordering::Relaxed);
    }

    /// 映像も音声も届いていない時間(まだ届いていなければ登録からの時間)
    pub fn media_idle(&self) -> Duration {
        let last = self.epoch + Duration::from_millis(self.stats.last_media_ms.load(Ordering::Relaxed));
        last.elapsed()
    }

    pub fn source(&self) -> Arc<Rendition> {
        self.renditions.read()[0].clone()
    }

    pub fn renditions(&self) -> Vec<Arc<Rendition>> {
        self.renditions.read().clone()
    }

    pub fn rendition(&self, id: &str) -> Option<Arc<Rendition>> {
        self.renditions.read().iter().find(|r| r.id == id).cloned()
    }

    /// 画質を足す(ABR). `source` の後ろに、高さの高い順に並べる
    pub fn add_rendition(&self, id: &str, info: TrackInfo) -> Arc<Rendition> {
        let r = Rendition::new(id);
        r.track.set_info(info);
        let mut v = self.renditions.write();
        v.push(r.clone());
        v[1..].sort_by_key(|r| std::cmp::Reverse(r.track.info().height));
        r
    }

    /// 画質を除く(ABR. source の解像度が下がって要らなくなった段). 見ていた視聴者は別の画質に移る
    pub fn remove_rendition(&self, id: &str) {
        self.renditions.write().retain(|r| r.id == "source" || r.id != id);
    }

    /// 配信が終わるまで待つ(視聴・変換・録画の終わりに使う)
    pub async fn closed(&self) {
        let mut rx = self.closed.subscribe();
        let _ = rx.wait_for(|c| *c).await;
    }

    pub fn is_closed(&self) -> bool {
        *self.closed.borrow()
    }

    /// 配信を止めるよう受け取りに合図する(API・Webhook の期限など). 受け取りが [`Publisher`] を落とすと消える
    pub fn stop(&self, reason: &str) {
        self.stop.send_if_modified(|r| {
            let first = r.is_none();
            if first {
                *r = Some(reason.to_string());
            }
            first
        });
    }

    /// 止める合図を待つ(受け取り). 理由を返す
    pub async fn stop_requested(&self) -> String {
        let mut rx = self.stop.subscribe();
        match rx.wait_for(|r| r.is_some()).await {
            Ok(r) => r.clone().unwrap_or_default(),
            Err(_) => String::new(),
        }
    }

    /// 音声のトラック(受け取ったものと、変換で作ったもの)
    fn audio_tracks(&self) -> Vec<AudioStatus> {
        let mut v = vec![];
        for (codec, t) in [(AudioCodec::Opus, &self.opus), (AudioCodec::Aac, &self.aac)] {
            let info = t.info();
            if Some(codec) == self.audio_codec || !info.codec.is_empty() {
                v.push(AudioStatus {
                    format: codec,
                    source: Some(codec) == self.audio_codec,
                    info,
                    viewers: t.receivers(),
                });
            }
        }
        v
    }

    pub fn status(&self) -> StreamStatus {
        StreamStatus {
            id: self.id.clone(),
            name: self.name.clone(),
            ingest: self.ingest,
            remote_addr: self.remote.map(|a| a.to_string()),
            started_at: crate::token::unix(self.started),
            audio: self.audio_codec,
            renditions: self
                .renditions()
                .iter()
                .map(|r| RenditionStatus {
                    id: r.id.clone(),
                    info: r.track.info(),
                    viewers: r.track.receivers(),
                    transcode: r.transcode.lock().clone(),
                })
                .collect(),
            audio_tracks: self.audio_tracks(),
            stats: self.stats.snapshot(),
            viewers: ViewerCount::default(),
        }
    }
}

/// API で見せるストリームの状態
#[derive(Debug, Clone, Serialize)]
pub struct StreamStatus {
    pub id: String,
    pub name: String,
    pub ingest: Ingest,
    pub remote_addr: Option<String>,
    pub started_at: u64,
    pub audio: Option<AudioCodec>,
    pub renditions: Vec<RenditionStatus>,
    pub audio_tracks: Vec<AudioStatus>,
    pub stats: IngestStatsSnapshot,
    /// 視聴者の数(API で埋める)
    pub viewers: ViewerCount,
}

/// 視聴者の数. `renditions[].viewers` と違い、ABR・セグメンター・録画を数えない
#[derive(Debug, Clone, Copy, Default, Serialize)]
pub struct ViewerCount {
    /// WHEP のセッションの数
    pub whep: usize,
    /// 直近 30 秒に LL-HLS を読んだ視聴トークン(なければ IP)の数
    pub hls: usize,
}

#[derive(Debug, Clone, Serialize)]
pub struct AudioStatus {
    pub format: AudioCodec,
    /// 受け取ったもの(false なら変換で作ったもの)
    pub source: bool,
    #[serde(flatten)]
    pub info: TrackInfo,
    pub viewers: usize,
}

#[derive(Debug, Clone, Serialize)]
pub struct RenditionStatus {
    pub id: String,
    #[serde(flatten)]
    pub info: TrackInfo,
    /// フレームを受け取っているもの(視聴・変換・録画)の数
    pub viewers: usize,
    /// ABR の変換の様子(source にはない)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub transcode: Option<TranscodeStatus>,
}

/// ハブのできごと(変換・録画が、配信の始まりを知るため)
#[derive(Clone)]
pub enum HubEvent {
    Published(Arc<Stream>),
    Unpublished(String),
}

pub struct Hub {
    streams: Mutex<BTreeMap<String, Arc<Stream>>>,
    events: broadcast::Sender<HubEvent>,
}

impl Hub {
    pub fn new() -> Arc<Hub> {
        Arc::new(Hub { streams: Mutex::default(), events: broadcast::channel(64).0 })
    }

    /// 配信を登録する. 同じ名前で配信中なら断る. ただし、その配信に [`TAKEOVER_IDLE`] より長く何も届いていなければ、
    /// 止める合図を送って新しい配信に替える(許可は先に [`crate::access::Access`] で確かめておく)
    pub fn publish(
        self: &Arc<Self>,
        name: &str,
        ingest: Ingest,
        remote: Option<SocketAddr>,
        audio: Option<AudioCodec>,
    ) -> Result<Publisher> {
        self.publish_limited(name, ingest, remote, audio, None)
    }

    /// [`Hub::publish`] に本数の上限を付けたもの: `limit` が `(接頭辞, 本数)` なら、その接頭辞のほかのストリームが
    /// すでにその本数あれば断る(数えるのと登録するのを同じロックの中で行うので、同時に来ても上限を超えない)
    pub fn publish_limited(
        self: &Arc<Self>,
        name: &str,
        ingest: Ingest,
        remote: Option<SocketAddr>,
        audio: Option<AudioCodec>,
        limit: Option<(&str, usize)>,
    ) -> Result<Publisher> {
        let stream = Arc::new(Stream {
            id: hex::encode(rand::random::<[u8; 16]>()),
            name: name.to_string(),
            ingest,
            remote,
            started: SystemTime::now(),
            epoch: Instant::now(),
            renditions: RwLock::new(vec![Rendition::new("source")]),
            opus: Track::new(AUDIO_QUEUE),
            aac: Track::new(AUDIO_QUEUE),
            audio_codec: audio,
            stats: IngestStats::default(),
            abr_warm: AtomicUsize::new(0),
            publish_key: Default::default(),
            closed: watch::channel(false).0,
            stop: watch::channel(None).0,
        });
        let replaced = {
            let mut g = self.streams.lock();
            if let Some((prefix, max)) = limit
                && g.keys().filter(|n| n.as_str() != name && n.starts_with(prefix)).count() >= max
            {
                bail!("ゲストの配信が上限({max} 本)に達しています");
            }
            let old = match g.get(name) {
                Some(cur) if cur.media_idle() < TAKEOVER_IDLE => bail!("ストリーム {name} はほかの配信が使っています"),
                other => other.cloned(),
            };
            g.insert(name.to_string(), stream.clone());
            old
        };
        if let Some(old) = replaced {
            tracing::info!(
                "配信 {name} に {:.1} 秒何も届いていないので、新しい配信に替えます",
                old.media_idle().as_secs_f64()
            );
            old.stop("同じ名前で新しい配信が始まりました");
        }
        tracing::info!("配信を始めました: {name}({ingest:?}, {remote:?})");
        let _ = self.events.send(HubEvent::Published(stream.clone()));
        Ok(Publisher { hub: self.clone(), stream })
    }

    pub fn get(&self, name: &str) -> Option<Arc<Stream>> {
        self.streams.lock().get(name).cloned()
    }

    pub fn list(&self) -> Vec<Arc<Stream>> {
        self.streams.lock().values().cloned().collect()
    }

    pub fn subscribe(&self) -> broadcast::Receiver<HubEvent> {
        self.events.subscribe()
    }

    fn unpublish(&self, s: &Arc<Stream>) {
        let removed = {
            let mut g = self.streams.lock();
            match g.get(&s.name) {
                Some(cur) if Arc::ptr_eq(cur, s) => g.remove(&s.name).is_some(),
                _ => false,
            }
        };
        s.closed.send_replace(true);
        if removed {
            tracing::info!("配信が終わりました: {}", s.name);
            let _ = self.events.send(HubEvent::Unpublished(s.name.clone()));
        }
    }
}

/// 配信している側(受け取り)が持つ. 落とすとストリームが消える
pub struct Publisher {
    hub: Arc<Hub>,
    pub stream: Arc<Stream>,
}

impl Drop for Publisher {
    fn drop(&mut self) {
        self.hub.unpublish(&self.stream);
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    fn frame(pts: i64, key: bool) -> VideoFrame {
        VideoFrame::new(pts, pts, key, Bytes::from_static(&[0, 0, 0, 1, 0x65]), Instant::now())
    }

    #[tokio::test]
    async fn publish_subscribe_and_close() {
        let hub = Hub::new();
        let mut events = hub.subscribe();
        let p = hub.publish("main", Ingest::Whip, None, Some(AudioCodec::Opus)).unwrap();
        assert!(hub.publish("main", Ingest::Rtmp, None, None).is_err(), "同じ名前は 1 つだけ");
        p.stream.touch_media(Instant::now());
        assert!(p.stream.media_idle() < Duration::from_secs(1));
        assert!(matches!(events.recv().await.unwrap(), HubEvent::Published(s) if s.name == "main"));

        let s = hub.get("main").unwrap();
        let mut rx = s.source().track.subscribe();
        p.stream.source().track.send(frame(0, true));
        assert!(rx.recv().await.unwrap().keyframe);
        assert_eq!(hub.list().len(), 1);

        // キーフレームの要求は、作る側が待つ前に来てもまとまって届く
        let src = s.source();
        src.track.request_keyframe();
        src.track.request_keyframe();
        tokio::time::timeout(Duration::from_secs(1), src.track.keyframe_requested()).await.unwrap();
        assert!(tokio::time::timeout(Duration::from_millis(50), src.track.keyframe_requested()).await.is_err());

        // 画質を足すと高さの高い順
        let h = |height| TrackInfo { height, ..Default::default() };
        s.add_rendition("360p", h(360));
        s.add_rendition("720p", h(720));
        s.add_rendition("480p", h(480));
        let ids: Vec<String> = s.renditions().iter().map(|r| r.id.clone()).collect();
        assert_eq!(ids, ["source", "720p", "480p", "360p"]);
        assert_eq!(s.status().renditions.len(), 4);

        // 止める合図は最初の理由だけ残る
        s.stop("API");
        s.stop("期限");
        assert_eq!(tokio::time::timeout(Duration::from_secs(1), s.stop_requested()).await.unwrap(), "API");

        s.remove_rendition("480p");
        s.remove_rendition("source");
        let ids: Vec<String> = s.renditions().iter().map(|r| r.id.clone()).collect();
        assert_eq!(ids, ["source", "720p", "360p"], "source は除かない");

        drop(p);
        tokio::time::timeout(Duration::from_secs(1), s.closed()).await.unwrap();
        assert!(hub.get("main").is_none());
        assert!(matches!(events.recv().await.unwrap(), HubEvent::Unpublished(n) if n == "main"));
    }

    #[tokio::test]
    async fn takeover_idle_stream() {
        let hub = Hub::new();
        let old = hub.publish("main", Ingest::Whip, None, None).unwrap();
        old.stream.touch_media(Instant::now());
        // 届いている間は断る
        assert!(hub.publish("main", Ingest::Whip, None, None).is_err());
        tokio::time::sleep(TAKEOVER_IDLE + Duration::from_millis(50)).await;
        let new = hub.publish("main", Ingest::Whip, None, None).unwrap();
        assert_eq!(old.stream.stop_requested().await, "同じ名前で新しい配信が始まりました");
        assert!(Arc::ptr_eq(&hub.get("main").unwrap(), &new.stream));
        // 古い配信が終わっても、新しい配信は残る
        drop(old);
        assert!(Arc::ptr_eq(&hub.get("main").unwrap(), &new.stream));
    }

    #[test]
    fn publish_limit_by_prefix() {
        let hub = Hub::new();
        let limit = Some(("guest-", 2));
        let _main = hub.publish("main", Ingest::Whip, None, None).unwrap();
        let a = hub.publish_limited("guest-a", Ingest::Whip, None, None, limit).unwrap();
        let _b = hub.publish_limited("guest-b", Ingest::Whip, None, None, limit).unwrap();
        // 接頭辞の外は数えない. 3 本目は断る
        assert!(hub.publish_limited("guest-c", Ingest::Whip, None, None, limit).is_err());
        assert!(hub.get("guest-c").is_none());
        // 1 本終われば入れる
        drop(a);
        assert!(hub.publish_limited("guest-c", Ingest::Whip, None, None, limit).is_ok());
    }

    /// 同時に来ても上限を超えない
    #[test]
    fn publish_limit_is_atomic() {
        let hub = Hub::new();
        let ok: Vec<_> = std::thread::scope(|sc| {
            let hs: Vec<_> = (0..16)
                .map(|i| {
                    let hub = hub.clone();
                    sc.spawn(move || {
                        hub.publish_limited(&format!("guest-{i}"), Ingest::Whip, None, None, Some(("guest-", 3))).ok()
                    })
                })
                .collect();
            hs.into_iter().filter_map(|h| h.join().unwrap()).collect()
        });
        assert_eq!(ok.len(), 3);
    }
}
