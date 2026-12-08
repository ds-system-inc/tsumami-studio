//! 配信の受け取り(WHIP・RTMP). 仕組みは docs/11-server.md の「受け取り」.
//!
//! | モジュール | 内容 |
//! |---|---|
//! | [`whip`] | WHIP(`POST /whip/{stream}`). WebRTC のセッションは [`crate::webrtc`] |
//! | [`rtmp`] | RTMP のサーバー(ハンドシェイク・チャンク・AMF0・FLV) |
//! | [`aac`] | AAC → Opus(RTMP の音声を WebRTC で流すため) |
//! | [`h264`] | NAL の切り出し・SPS |
//! | [`status`] | 配信する側が自分の配信の状態を読む(`GET /whip/{stream}/status`) |
//!
//! ここには方式によらない部分を置く: 許可を確かめて配信を登録する [`Live::start`]、止める合図 [`Live::stopped`]、
//! 映像をフレームごとに流す [`VideoIn`](SPS・PPS をキーフレームの前に付ける・解像度・fps・ビットレートを測る)、音声の [`AudioIn`].

pub mod aac;
pub mod h264;
pub mod rtmp;
pub mod status;
pub mod whip;

use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant, SystemTime};

use bytes::Bytes;

use crate::Ctx;
use crate::access::{Grant, Request};
use crate::config::valid_stream_name;
use crate::streams::{AudioCodec, AudioFrame, Ingest, Publisher, Stream, Track, TrackInfo, VideoFrame};
use crate::webhook::EventKind;

/// 配信を断った理由
#[derive(Debug)]
pub enum Reject {
    /// ストリーム名が不正
    BadName,
    /// キーがない
    Unauthorized(String),
    /// キーが違う・Webhook が断った
    Forbidden(String),
    /// 同じ名前で配信中・ゲストの本数の上限
    Busy(String),
    /// 鍵の誤りが多すぎる([`crate::access::Failures`])
    TooMany,
}

impl std::fmt::Display for Reject {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Reject::BadName => f.write_str(crate::config::BAD_STREAM_NAME),
            Reject::Unauthorized(s) | Reject::Forbidden(s) | Reject::Busy(s) => write!(f, "{s}"),
            Reject::TooMany => f.write_str(TOO_MANY_FAILURES),
        }
    }
}

/// 受け取り中の配信. 落とすとストリームが消え、Webhook に `publish_done` を送る
pub struct Live {
    pub publisher: Publisher,
    ctx: Arc<Ctx>,
    req: Request,
    until: Option<SystemTime>,
}

impl Live {
    /// 許可を確かめて配信を登録する
    pub async fn start(
        ctx: &Arc<Ctx>,
        ingest: Ingest,
        stream: &str,
        remote: Option<SocketAddr>,
        key: Option<String>,
        audio: Option<AudioCodec>,
    ) -> Result<Live, Reject> {
        if !valid_stream_name(stream) {
            return Err(Reject::BadName);
        }
        let protocol = match ingest {
            Ingest::Whip => "whip",
            Ingest::Rtmp => "rtmp",
        };
        let ip = remote.map(|a| a.ip());
        let target = ctx.access.target(stream);
        if ctx.access.failures.blocked(ip, &target) {
            tracing::info!("配信を断りました: {stream}({protocol}, {remote:?}): {TOO_MANY_FAILURES}");
            return Err(Reject::TooMany);
        }
        let req = Request { stream: stream.to_string(), protocol, remote, secret: key, session: None };
        let (until, token) = match ctx.access.authorize_publish(&req).await {
            Grant::Allowed { until, token } => (until, token),
            Grant::Denied(reason) => {
                tracing::info!("配信を断りました: {stream}({protocol}, {remote:?}): {reason}");
                return Err(if req.secret.as_deref().unwrap_or("").is_empty() {
                    Reject::Unauthorized(reason)
                } else {
                    ctx.access.failures.fail(ip, target);
                    Reject::Forbidden(reason)
                });
            }
        };
        let guest = &ctx.config.guest;
        let limit = guest.is_guest(stream).then_some((guest.prefix.as_str(), guest.max_streams));
        let publisher = ctx.hub.publish_limited(stream, ingest, remote, audio, limit).map_err(|e| {
            tracing::info!("配信を断りました: {stream}({protocol}, {remote:?}): {e}");
            Reject::Busy(e.to_string())
        })?;
        // 許可を確かめてから登録するまでの間に、配信用トークンが取り消された(発行し直された)ときは、
        // 取り消した側がこの配信を見つけられずに切り損ねているので、ここで断る(登録を戻す)
        if token.as_ref().is_some_and(|c| ctx.access.publish_revocations.is_revoked(c)) {
            drop(publisher);
            return Err(Reject::Forbidden(crate::token::TokenError::Revoked.to_string()));
        }
        if let Some(k) = req.secret.clone().filter(|k| !k.is_empty()) {
            let _ = publisher.stream.publish_key.set(k);
        }
        Ok(Live { publisher, ctx: ctx.clone(), req, until })
    }

    pub fn stream(&self) -> &Arc<Stream> {
        &self.publisher.stream
    }

    /// 止める合図(API の `DELETE`・許可の期限・サーバーの終了)を待つ. 理由を返す
    pub async fn stopped(&self) -> String {
        let expire = async {
            match self.until {
                Some(t) => {
                    let left = t.duration_since(SystemTime::now()).unwrap_or_default();
                    tokio::time::sleep(left).await
                }
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            r = self.stream().stop_requested() => r,
            _ = expire => "許可の期限が切れました".into(),
            _ = self.ctx.shutdown.wait() => "サーバーを止めます".into(),
        }
    }
}

impl Drop for Live {
    fn drop(&mut self) {
        let s = self.stream().stats.snapshot();
        tracing::info!(
            "受け取りを終えました: {}(映像 {} フレーム・キーフレーム {}、音声 {} フレーム、{} バイト)",
            self.req.stream,
            s.video_frames,
            s.keyframes,
            s.audio_frames,
            s.bytes
        );
        self.ctx.access.notify_done(EventKind::PublishDone, &self.req);
    }
}

/// 鍵の誤りが多すぎて断ったときのメッセージ
pub const TOO_MANY_FAILURES: &str = "鍵の誤りが多すぎます. しばらく待ってからやり直してください";

/// 配信が始まってから、映像も音声もこの時間届かなければ切る(配信する側が黙って落ちたとき.
/// 同じ名前でつなぎ直したときは、これを待たずに [`crate::streams::TAKEOVER_IDLE`] で新しい配信に替わる)
pub const MEDIA_TIMEOUT: Duration = Duration::from_secs(8);

/// ビットレートとフレームレートを 2 秒ごとに測る
struct Meter {
    since: Instant,
    bytes: u64,
    frames: u32,
}

impl Meter {
    fn new() -> Meter {
        Meter { since: Instant::now(), bytes: 0, frames: 0 }
    }

    /// 測り終えたら (kbps, fps)
    fn add(&mut self, bytes: usize, now: Instant) -> Option<(u32, f32)> {
        self.bytes += bytes as u64;
        self.frames += 1;
        let el = now.duration_since(self.since);
        if el < Duration::from_secs(2) {
            return None;
        }
        let secs = el.as_secs_f64();
        let r = (
            (self.bytes as f64 * 8.0 / 1000.0 / secs) as u32,
            (self.frames as f64 / secs * 10.0).round() as f32 / 10.0,
        );
        *self = Meter { since: now, bytes: 0, frames: 0 };
        Some(r)
    }
}

/// 映像(H.264)を source の Track に流す
pub struct VideoIn {
    stream: Arc<Stream>,
    track: Arc<Track<VideoFrame>>,
    sps: Option<Vec<u8>>,
    pps: Option<Vec<u8>>,
    info: TrackInfo,
    meter: Meter,
    last_key: Option<Instant>,
    last_log: Instant,
    logged_frames: u64,
    lag: Lag,
}

impl VideoIn {
    pub fn new(stream: &Arc<Stream>) -> VideoIn {
        VideoIn {
            stream: stream.clone(),
            track: stream.source().track.clone(),
            sps: None,
            pps: None,
            info: TrackInfo { codec: "avc1".into(), ..Default::default() },
            meter: Meter::new(),
            last_key: None,
            last_log: Instant::now(),
            logged_frames: 0,
            lag: Lag::default(),
        }
    }

    /// 帯域外の SPS・PPS(RTMP の AVC sequence header)
    pub fn set_parameter_sets(&mut self, sps: Option<&[u8]>, pps: Option<&[u8]>) {
        if let Some(s) = sps {
            self.update_sps(s);
        }
        if let Some(p) = pps {
            self.pps = Some(p.to_vec());
            self.publish_info();
        }
    }

    fn update_sps(&mut self, sps: &[u8]) {
        if self.sps.as_deref() == Some(sps) {
            return;
        }
        match h264::parse_sps(sps) {
            Ok(i) => {
                if (i.width, i.height) != (self.info.width, self.info.height) {
                    tracing::info!("受け取り {}: 映像 {}x{}({})", self.stream.name, i.width, i.height, i.codec);
                }
                (self.info.width, self.info.height, self.info.codec) = (i.width, i.height, i.codec);
            }
            Err(e) => tracing::debug!("SPS を読めません: {e:#}"),
        }
        self.sps = Some(sps.to_vec());
        self.publish_info();
    }

    fn publish_info(&mut self) {
        if let (Some(s), Some(p)) = (&self.sps, &self.pps) {
            self.info.config = Some(Bytes::from(h264::annexb([s.as_slice(), p.as_slice()])));
        }
        self.track.set_info(self.info.clone());
    }

    /// アクセスユニット 1 つ(Annex B). キーフレームに SPS・PPS がなければ前に付ける
    pub fn push(&mut self, pts_us: i64, dts_us: i64, au: &[u8], arrival: Instant) {
        let nals = h264::split_annexb(au);
        let mut keyframe = false;
        let (mut has_sps, mut has_pps) = (false, false);
        for n in &nals {
            match h264::nal_type(n) {
                h264::NAL_IDR => keyframe = true,
                h264::NAL_SPS => {
                    has_sps = true;
                    self.update_sps(n);
                }
                h264::NAL_PPS => {
                    has_pps = true;
                    if self.pps.as_deref() != Some(*n) {
                        self.pps = Some(n.to_vec());
                        self.publish_info();
                    }
                }
                _ => {}
            }
        }
        if nals.is_empty() {
            return;
        }
        let data = if keyframe && !(has_sps && has_pps) {
            let mut v: Vec<&[u8]> = vec![];
            if let (false, Some(s)) = (has_sps, &self.sps) {
                v.push(s);
            }
            if let (false, Some(p)) = (has_pps, &self.pps) {
                v.push(p);
            }
            v.extend(nals.iter().copied());
            Bytes::from(h264::annexb(v))
        } else {
            Bytes::copy_from_slice(au)
        };
        self.stream.touch_media(arrival);
        let st = &self.stream.stats;
        st.video_frames.fetch_add(1, Ordering::Relaxed);
        st.bytes.fetch_add(data.len() as u64, Ordering::Relaxed);
        if keyframe {
            st.keyframes.fetch_add(1, Ordering::Relaxed);
            if let Some(k) = self.last_key {
                st.keyframe_interval_ms.store(arrival.duration_since(k).as_millis() as u64, Ordering::Relaxed);
            }
            self.last_key = Some(arrival);
        }
        let late_us = arrival.saturating_duration_since(self.stream.epoch).as_micros() as i64 - dts_us;
        st.lag_ms.store(self.lag.push(late_us, arrival), Ordering::Relaxed);
        if let Some((kbps, fps)) = self.meter.add(data.len(), arrival) {
            (self.info.bitrate_kbps, self.info.fps) = (kbps, fps);
            self.track.set_info(self.info.clone());
        }
        self.track.send(VideoFrame::new(pts_us, dts_us, keyframe, data, arrival));
        self.log();
    }

    /// 10 秒ごとに受け取りの様子をログに出す
    fn log(&mut self) {
        if self.last_log.elapsed() < Duration::from_secs(10) {
            return;
        }
        self.last_log = Instant::now();
        let s = self.stream.stats.snapshot();
        tracing::info!(
            "受け取り {}: 映像 {} フレーム(この 10 秒で {}、{:.1}fps、{}kbps)、キーフレーム {}(間隔 {:.2} 秒)、音声 {} フレーム、{}x{}",
            self.stream.name,
            s.video_frames,
            s.video_frames - self.logged_frames,
            self.info.fps,
            self.info.bitrate_kbps,
            s.keyframes,
            s.keyframe_interval_ms as f64 / 1000.0,
            s.audio_frames,
            self.info.width,
            self.info.height
        );
        self.logged_frames = s.video_frames;
    }
}

/// 届くのが遅れている目安. 映像のフレームの「到着 − 時刻」は、送る側と回線が追いついていれば一定で、
/// 上り回線が足りずに送る側や途中に溜まると増えていく. その値が直近の最小からどれだけ増えたかを返す.
/// 最小は 10 秒ごとの区切りの最小を 6 つ(約 1 分)覚えておく(送る側とサーバーの時計の小さな進み方の違いを追うため).
/// 時刻の基準が置き直されて([`Clock::sync`]・RTMP のつなぎ直し)値が大きく跳んだときは、覚えた最小を捨てる
#[derive(Default)]
pub struct Lag {
    /// 区切りごとの最小(マイクロ秒). 末尾が今の区切り
    windows: std::collections::VecDeque<i64>,
    window_start: Option<Instant>,
    last: Option<i64>,
}

impl Lag {
    const WINDOW: Duration = Duration::from_secs(10);
    const WINDOWS: usize = 6;
    /// これより大きく跳んだら基準が置き直されたとみなす
    const JUMP_US: i64 = 5_000_000;

    /// `late_us` は「到着 − 時刻」(マイクロ秒). 増えた分(ミリ秒)を返す
    pub fn push(&mut self, late_us: i64, now: Instant) -> u64 {
        if self.last.is_some_and(|l| (late_us - l).abs() > Self::JUMP_US) {
            self.windows.clear();
        }
        self.last = Some(late_us);
        let new_window = self.window_start.is_none_or(|t| now.duration_since(t) >= Self::WINDOW);
        if new_window || self.windows.is_empty() {
            self.windows.push_back(late_us);
            self.window_start = Some(now);
            while self.windows.len() > Self::WINDOWS {
                self.windows.pop_front();
            }
        } else if let Some(m) = self.windows.back_mut() {
            *m = (*m).min(late_us);
        }
        let min = self.windows.iter().copied().min().unwrap_or(late_us);
        ((late_us - min).max(0) / 1000) as u64
    }
}

/// 音声を Track に流す(ビットレートを測る)
pub struct AudioIn {
    stream: Arc<Stream>,
    pub track: Arc<Track<AudioFrame>>,
    info: TrackInfo,
    meter: Meter,
}

impl AudioIn {
    pub fn new(stream: &Arc<Stream>, codec: AudioCodec, info: TrackInfo) -> AudioIn {
        let track = match codec {
            AudioCodec::Opus => stream.opus.clone(),
            AudioCodec::Aac => stream.aac.clone(),
        };
        track.set_info(info.clone());
        AudioIn { stream: stream.clone(), track, info, meter: Meter::new() }
    }

    pub fn set_info(&mut self, info: TrackInfo) {
        self.info = info;
        self.track.set_info(self.info.clone());
    }

    pub fn push(&mut self, pts_us: i64, duration_us: i64, data: Bytes, arrival: Instant) {
        self.stream.touch_media(arrival);
        let st = &self.stream.stats;
        st.audio_frames.fetch_add(1, Ordering::Relaxed);
        st.bytes.fetch_add(data.len() as u64, Ordering::Relaxed);
        if let Some((kbps, _)) = self.meter.add(data.len(), arrival) {
            self.info.bitrate_kbps = kbps;
            self.track.set_info(self.info.clone());
        }
        self.track.send(AudioFrame { pts_us, duration_us, data, arrival });
    }
}

/// RTCP の送信者レポートで合わせ直すずれ(これより小さいずれは直さない. 時刻が小刻みに跳ばないように)
const SYNC_TOLERANCE_US: i64 = 20_000;

/// RTP などの時刻(周波数 `rate`)を、最初のものが届いた時刻に合わせてストリームの時間軸(マイクロ秒)に直す.
/// 映像と音声は、初めはそれぞれの最初のパケットが届いた時刻でそろい、送信者レポートが届くと [`Clock::sync`] で送る側の時計に合わせる
pub struct Clock {
    rate: u64,
    /// (基準の RTP の時刻, その時刻のストリームの時刻)
    first: Option<(u64, i64)>,
}

impl Clock {
    pub fn new(rate: u32) -> Clock {
        Clock { rate: rate as u64, first: None }
    }

    /// `ts` は桁あふれを直した時刻(str0m の `MediaTime` の分子)
    pub fn to_us(&mut self, ts: u64, arrival: Instant, epoch: Instant) -> i64 {
        let (t0, base) = *self.first.get_or_insert((ts, arrival.saturating_duration_since(epoch).as_micros() as i64));
        base + (ts as i64 - t0 as i64) * 1_000_000 / self.rate as i64
    }

    /// RTCP の送信者レポート(RTP の時刻 `sr_rtp` が送る側の時計の `sr_ntp`)で、映像と音声を同じ時計にそろえる.
    /// `offset`(送る側の時計 − ストリームの時刻. マイクロ秒)は映像と音声で共有する. 先にレポートが届いた方が決め(その方は跳ばない)、
    /// 後の方と、その後のずれは、`SYNC_TOLERANCE_US` を超えたら基準を置き直す. `to_us` の後に呼ぶ(次のパケットから効く)
    pub fn sync(&mut self, ts: u64, sr_rtp: u32, sr_ntp: SystemTime, offset: &mut Option<i64>) {
        let (Some((t0, base)), Ok(ntp)) = (self.first, sr_ntp.duration_since(std::time::UNIX_EPOCH)) else { return };
        let rate = self.rate as i64;
        // レポートの RTP の時刻は 32 ビット. `ts` の近くに桁あふれを直す
        let sr_ts = ts as i64 + sr_rtp.wrapping_sub(ts as u32) as i32 as i64;
        let wall = ntp.as_micros() as i64 + (ts as i64 - sr_ts) * 1_000_000 / rate;
        let now = base + (ts as i64 - t0 as i64) * 1_000_000 / rate;
        match *offset {
            None => *offset = Some(wall - now),
            Some(o) if (wall - o - now).abs() > SYNC_TOLERANCE_US => self.first = Some((ts, wall - o)),
            Some(_) => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn lag_grows_with_queue() {
        let t0 = Instant::now();
        let mut lag = Lag::default();
        let at = |ms: u64| t0 + Duration::from_millis(ms);
        // 一定の遅れ(揺れ 5ms)なら 0 に近い
        for i in 0..30u64 {
            let late = 80_000 + (i % 2) as i64 * 5_000;
            assert!(lag.push(late, at(i * 33)) <= 5);
        }
        // 溜まり始めると増える
        assert_eq!(lag.push(380_000, at(1_100)), 300);
        // 基準が置き直されて大きく跳んだら、そこを新しい最小にする
        assert_eq!(lag.push(-20_000_000, at(1_200)), 0);
        assert_eq!(lag.push(-19_900_000, at(1_300)), 100);
        // 1 分より前の最小は忘れる(時計の進み方の違いを追う)
        let mut lag = Lag::default();
        lag.push(0, at(0));
        for i in 1..=7u64 {
            lag.push(50_000, at(i * 10_000));
        }
        assert_eq!(lag.push(50_000, at(75_000)), 0);
    }

    #[test]
    fn clock_sync_by_sender_report() {
        let epoch = Instant::now();
        let wall = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        let (mut v, mut a) = (Clock::new(90_000), Clock::new(48_000));
        let mut off = None;
        // 映像は 100ms、音声は 300ms に最初のパケットが届いた(音声の経路が 200ms 遅い)が、送る側ではどちらも時計の wall で取った
        assert_eq!(v.to_us(9_000, epoch + Duration::from_millis(100), epoch), 100_000);
        assert_eq!(a.to_us(4_800, epoch + Duration::from_millis(300), epoch), 300_000);
        // 映像のレポートが先: 映像は跳ばない
        v.sync(9_000, 9_000, wall, &mut off);
        assert_eq!(v.to_us(18_000, epoch, epoch), 200_000);
        // 音声のレポート: 音声を映像と同じ時計に合わせる(RTP の時刻 4800 は映像の 9000 と同じ瞬間)
        a.sync(4_800, 4_800, wall, &mut off);
        assert_eq!(a.to_us(9_600, epoch, epoch), 200_000);
        // 小さなずれ(10ms)は直さない. 大きなずれ(50ms)は直す
        a.sync(9_600, 9_600, wall + Duration::from_millis(110), &mut off);
        assert_eq!(a.to_us(9_600, epoch, epoch), 200_000);
        a.sync(9_600, 9_600, wall + Duration::from_millis(150), &mut off);
        assert_eq!(a.to_us(9_600, epoch, epoch), 250_000);
        // 32 ビットの桁あふれ
        let mut c = Clock::new(48_000);
        let mut off = Some(0i64);
        let ts = (1u64 << 32) + 480;
        c.to_us(ts, epoch, epoch);
        c.sync(ts, u32::MAX - 479, wall, &mut off);
        assert_eq!(
            c.to_us(ts, epoch, epoch),
            (wall.duration_since(SystemTime::UNIX_EPOCH).unwrap().as_micros() + 20_000) as i64
        );
    }
}
