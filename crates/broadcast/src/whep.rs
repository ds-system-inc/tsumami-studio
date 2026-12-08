//! WHEP(WebRTC-HTTP Egress Protocol)のクライアント. サーバー(tsumami-server)の配信を受け、アプリの入力チャネルにする.
//!
//! SDP のオファー(受信だけ. 音声 Opus・映像 H.264)を POST し、アンサーを受け取って WebRTC で受ける. 届いた音声・映像は
//! [`Media`] として受け手の関数に渡す(復号はアプリ側). つながらない・切れたときは、止めるまで数秒おきにつなぎ直す.
//! 受信の溜めは str0m の並べ替えだけにし、遅れを足さない.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use parking_lot::Mutex;
use str0m::change::SdpAnswer;
use str0m::media::{Direction, KeyframeRequestKind, MediaKind};
use str0m::net::{Protocol, Receive};
use str0m::{Event, IceConnectionState, Input, Output, RtcConfig};
use tokio::sync::watch;

/// 受け手に渡すもの
#[derive(Debug, Clone)]
pub enum Media {
    /// 新しくつながった(RTP 時刻が変わるので、受け手は溜めと復号の状態を捨てる)
    Connected,
    /// 音声(Opus. 48kHz の RTP 時刻)
    Audio { rtp: u64, data: Arc<[u8]> },
    /// 映像(H.264 Annex B). `contiguous` が false なら前のフレームから欠けている(キーフレームを待つ)
    Video { data: Arc<[u8]>, contiguous: bool },
}

/// つなぎ直すまでの待ち(配信していない・切れた)
const RETRY: Duration = Duration::from_secs(3);
/// トークンが違う・期限切れのときのつなぎ直しの待ち
const RETRY_AUTH: Duration = Duration::from_secs(15);
/// つながってから、映像も音声もこの時間届かなければ切れたとみなす
const MEDIA_TIMEOUT: Duration = Duration::from_secs(10);
/// オファーを送ってから、この時間でつながらなければやり直す
const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);

/// WHEP の受信. drop で止める(サーバーにも終わりを知らせる)
pub struct Whep {
    stop: watch::Sender<bool>,
    keyframe: KeyframeRequester,
    /// 状態(UI 用. 日本語の文)
    pub status: Arc<Mutex<String>>,
    /// 今受けているか
    pub live: Arc<AtomicBool>,
}

impl Drop for Whep {
    fn drop(&mut self) {
        let _ = self.stop.send(true);
    }
}

impl Whep {
    /// 受信を始める(tokio のランタイムの中で呼ぶ). token は視聴トークン(`Authorization: Bearer` で送る)
    pub fn start(endpoint: String, token: Option<String>, mut sink: impl FnMut(Media) + Send + 'static) -> Whep {
        let (stop, mut stop_rx) = watch::channel(false);
        let keyframe = KeyframeRequester::default();
        let status = Arc::new(Mutex::new("接続しています".to_string()));
        let live = Arc::new(AtomicBool::new(false));
        let (kf, st, lv) = (keyframe.0.clone(), status.clone(), live.clone());
        tokio::spawn(async move {
            let target = crate::redact_url(&endpoint);
            loop {
                *st.lock() = "接続しています".into();
                let r = session(&endpoint, token.as_deref(), &mut sink, &kf, &mut stop_rx, &st, &lv).await;
                lv.store(false, Ordering::Relaxed);
                if *stop_rx.borrow() {
                    break;
                }
                let wait = match r {
                    Ok(()) => {
                        *st.lock() = "切れました. つなぎ直します".into();
                        RETRY
                    }
                    Err(e) => {
                        let (msg, wait) = describe(&format!("{e:#}"));
                        tracing::info!("WHEP({target}): {msg}");
                        *st.lock() = msg;
                        wait
                    }
                };
                tokio::select! {
                    _ = tokio::time::sleep(wait) => {}
                    _ = stop_rx.changed() => break,
                }
            }
            *st.lock() = "止めました".into();
        });
        Whep { stop, keyframe, status, live }
    }

    /// キーフレームを求めるもの(復号する側に渡す)
    pub fn keyframe_requester(&self) -> KeyframeRequester {
        self.keyframe.clone()
    }
}

/// 送り手にキーフレームを求める(PLI. 欠けた・復号できなかったとき)
#[derive(Clone, Default)]
pub struct KeyframeRequester(Arc<AtomicBool>);

impl KeyframeRequester {
    pub fn request(&self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

/// 誤りを、画面に出す文とつなぎ直すまでの待ちにする
fn describe(e: &str) -> (String, Duration) {
    if e.contains("404") {
        ("配信を待っています(まだ始まっていません)".into(), RETRY)
    } else if e.contains("401") || e.contains("403") {
        ("視聴トークンが違うか、期限が切れています".into(), RETRY_AUTH)
    } else {
        (format!("つながりません: {e}"), RETRY)
    }
}

/// 1 回の接続. 止める合図か、切れるまで受ける
async fn session(
    endpoint: &str,
    token: Option<&str>,
    sink: &mut impl FnMut(Media),
    keyframe: &AtomicBool,
    stop: &mut watch::Receiver<bool>,
    status: &Mutex<String>,
    live: &AtomicBool,
) -> Result<()> {
    let mut rtc = RtcConfig::new().clear_codecs().enable_opus(true, false).enable_h264(true).build(Instant::now());
    let (socket, destination) = crate::signal::bind(&mut rtc).await?;
    let mut ch = rtc.sdp_api();
    let video = ch.add_media(MediaKind::Video, Direction::RecvOnly, None, None, None);
    let audio = ch.add_media(MediaKind::Audio, Direction::RecvOnly, None, None, None);
    let (offer, pending) = ch.apply().context("オファーを作れません")?;
    let (answer, location) = crate::signal::post_offer(endpoint, token, offer.to_sdp_string()).await?;
    rtc.sdp_api().accept_answer(pending, SdpAnswer::from_sdp_string(&answer).context("アンサーが不正です")?)?;

    let started = Instant::now();
    let mut last_media: Option<Instant> = None;
    let mut connected = false;
    let mut buf = vec![0u8; 2000];
    let r: Result<()> = async {
        loop {
            let timeout = loop {
                match rtc.poll_output()? {
                    Output::Timeout(t) => break t,
                    Output::Transmit(t) => {
                        let _ = socket.send_to(&t.contents, t.destination).await;
                    }
                    Output::Event(Event::Connected) => {
                        connected = true;
                        live.store(true, Ordering::Relaxed);
                        *status.lock() = "受信しています".into();
                        tracing::info!("WHEP: 受信を始めました({})", crate::redact_url(endpoint));
                        sink(Media::Connected);
                    }
                    Output::Event(Event::IceConnectionStateChange(IceConnectionState::Disconnected)) => {
                        bail!("接続が切れました");
                    }
                    Output::Event(Event::MediaData(d)) => {
                        last_media = Some(Instant::now());
                        if d.mid == audio {
                            sink(Media::Audio { rtp: d.time.numer(), data: d.data });
                        } else if d.mid == video {
                            sink(Media::Video { data: d.data, contiguous: d.contiguous });
                        }
                    }
                    Output::Event(_) => {}
                }
            };
            let now = Instant::now();
            if !connected && now.duration_since(started) > CONNECT_TIMEOUT {
                bail!("WebRTC でつながりません");
            }
            if connected && now.duration_since(last_media.unwrap_or(started)) > MEDIA_TIMEOUT {
                bail!("映像も音声も届きません");
            }
            if keyframe.swap(false, Ordering::Relaxed)
                && let Some(mut w) = rtc.writer(video)
            {
                let _ = w.request_keyframe(None, KeyframeRequestKind::Pli);
            }
            // キーフレームの要求・届かないことに気づけるように、長くても 100ms で見直す
            let wait = timeout.saturating_duration_since(now).min(Duration::from_millis(100));
            tokio::select! {
                r = tsumami_transport::udp::recv_from(&socket, &mut buf) => {
                    let (n, source) = r?;
                    let Ok(contents) = buf[..n].try_into() else { continue };
                    rtc.handle_input(Input::Receive(Instant::now(), Receive { proto: Protocol::Udp, source, destination, contents }))?;
                }
                _ = tokio::time::sleep(wait) => {
                    rtc.handle_input(Input::Timeout(Instant::now()))?;
                }
                _ = stop.changed() => return Ok(()),
            }
        }
    }
    .await;
    crate::signal::delete(location, token.map(str::to_string)).await;
    r
}

/// 貼られたもの(と、別の欄のトークン)から (WHEP の URL, 視聴トークン) を作る. 受け付けるもの:
/// - `https://host/whep/<name>?token=<視聴トークン>`(視聴ページ `/watch/<name>` の URL なら WHEP に直す)
/// - JSON: `{"whep": URL, "token": トークン}`、視聴トークンの API の応答(`{"token", "urls": {"whep"}}`)
///
/// `token` が空でなければ、貼られたものの中のトークンよりそちらを使う. URL は http か https だけ
pub fn parse_target(input: &str, token: &str) -> Result<(String, Option<String>)> {
    let input = input.trim();
    let (url, inline) = if input.starts_with('{') {
        let v: serde_json::Value = serde_json::from_str(input).context("JSON が読めません")?;
        let s = |p: &str| v.pointer(p).and_then(|x| x.as_str()).map(str::to_string);
        let url = s("/whep").or_else(|| s("/urls/whep"));
        (url.context("JSON に whep の URL がありません")?, s("/token"))
    } else {
        (input.to_string(), None)
    };
    let mut u = url::Url::parse(url.trim()).map_err(|_| anyhow::anyhow!("WHEP の URL が不正です"))?;
    if !matches!(u.scheme(), "http" | "https") || u.host_str().is_none_or(str::is_empty) {
        bail!("WHEP の URL は http:// か https:// で始めてください");
    }
    // クエリのトークンは取り出して URL からは外す(ログ・画面に出さない)
    let mut query_token = None;
    let rest: Vec<(String, String)> = u
        .query_pairs()
        .filter_map(|(k, v)| {
            if k == "token" {
                query_token = Some(v.to_string());
                None
            } else {
                Some((k.to_string(), v.to_string()))
            }
        })
        .collect();
    u.set_query(None);
    if !rest.is_empty() {
        u.query_pairs_mut().extend_pairs(rest);
    }
    u.set_fragment(None);
    if let Some(name) = u.path().strip_prefix("/watch/").map(str::to_string) {
        u.set_path(&format!("/whep/{name}"));
    }
    let token = Some(token.trim().to_string()).filter(|t| !t.is_empty()).or(inline).or(query_token);
    Ok((u.to_string(), token.filter(|t| !t.is_empty())))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 貼られたものを読む() {
        let p = |s: &str, t: &str| parse_target(s, t).unwrap();
        assert_eq!(
            p("https://live.example.jp/whep/guest-a?token=abc.def", ""),
            ("https://live.example.jp/whep/guest-a".into(), Some("abc.def".into()))
        );
        // 視聴ページの URL は WHEP に直す. 別の欄のトークンが優先
        assert_eq!(
            p(" https://h:8443/watch/main?token=x&rendition=auto#a ", "y"),
            ("https://h:8443/whep/main?rendition=auto".into(), Some("y".into()))
        );
        assert_eq!(p("http://192.168.0.2:7700/whep/main", ""), ("http://192.168.0.2:7700/whep/main".into(), None));
        assert_eq!(
            p(r#"{"whep": "https://h/whep/g", "token": "t"}"#, ""),
            ("https://h/whep/g".into(), Some("t".into()))
        );
        assert_eq!(
            p(r#"{"token": "t", "expires_at": 1, "urls": {"whep": "https://h/whep/g", "watch": "x"}}"#, ""),
            ("https://h/whep/g".into(), Some("t".into()))
        );
        for bad in ["file:///etc/passwd", "rtmp://h/live", "whep/main", "{}", "{"] {
            assert!(parse_target(bad, "").is_err(), "{bad}");
        }
    }

    #[test]
    fn 誤りの文() {
        assert_eq!(describe("http status: 404").1, RETRY);
        assert_eq!(describe("http status: 403").1, RETRY_AUTH);
        assert!(describe("connection refused").0.contains("つながりません"));
    }
}
