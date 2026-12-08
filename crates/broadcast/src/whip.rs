//! WHIP(WebRTC-HTTP Ingestion Protocol)のクライアント.
//!
//! SDP のオファーを POST し、201 Created のアンサーを受け取って WebRTC で送る. 止めるときは Location に DELETE.
//! 受け手(サーバー)からキーフレームを求められたら(PLI・FIR)、[`Whip::take_keyframe_request`] で符号化する側に知らせる.

use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use parking_lot::Mutex;
use str0m::change::SdpAnswer;
use str0m::format::Codec;
use str0m::media::{Direction, Frequency, MediaKind, MediaTime, Mid};
use str0m::net::{Protocol, Receive};
use str0m::{Event, IceConnectionState, Input, Output, Rtc, RtcConfig};
use tokio::net::UdpSocket;
use tokio::sync::mpsc;

enum Cmd {
    Audio { rtp: u64, data: Arc<[u8]> },
    Video { rtp: u64, data: Arc<[u8]> },
    Close,
}

/// 接続の様子(UI 用)
#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct WhipStats {
    /// ICE の状態: `new`・`checking`・`connected`・`completed`・`disconnected`
    pub ice: String,
    /// 受け手の受信レポートによる映像のパケットの損失率(0〜1)
    pub loss: Option<f32>,
    /// 往復の時間(ミリ秒. 受信レポートから)
    pub rtt_ms: Option<f32>,
    /// 再送を求められた回数・キーフレームを求められた回数(映像)
    pub nacks: u64,
    pub plis: u64,
}

/// WHIP の接続. drop で止める
pub struct Whip {
    tx: mpsc::UnboundedSender<Cmd>,
    /// 状態(UI 用): `connecting` / `live` / `closed` / エラーの文
    pub status: Arc<Mutex<String>>,
    /// 受け手がキーフレームを求めている
    keyframe: Arc<AtomicBool>,
    /// 送る順番を待っている音声と映像のフレームの数
    queued: Arc<AtomicUsize>,
    pub stats: Arc<Mutex<WhipStats>>,
}

impl Drop for Whip {
    fn drop(&mut self) {
        let _ = self.tx.send(Cmd::Close);
    }
}

impl Whip {
    /// 音声(Opus, 48kHz の RTP 時刻)
    pub fn send_audio(&self, rtp: u64, data: Arc<[u8]>) {
        self.queued.fetch_add(1, Ordering::Relaxed);
        let _ = self.tx.send(Cmd::Audio { rtp, data });
    }

    /// 映像(H.264 Annex B, 90kHz の RTP 時刻)
    pub fn send_video(&self, rtp: u64, data: Arc<[u8]>) {
        self.queued.fetch_add(1, Ordering::Relaxed);
        let _ = self.tx.send(Cmd::Video { rtp, data });
    }

    /// 送る順番を待っているフレームの数
    pub fn queued(&self) -> usize {
        self.queued.load(Ordering::Relaxed)
    }

    /// 受け手からキーフレームを求められていれば true(一度読むと消える). 符号化する側は次のフレームをキーフレームにする
    pub fn take_keyframe_request(&self) -> bool {
        self.keyframe.swap(false, Ordering::Relaxed)
    }

    /// WHIP のエンドポイントに接続する. token は Bearer トークン(なければ None)
    pub async fn connect(endpoint: &str, token: Option<String>) -> Result<Whip> {
        let mut rtc = RtcConfig::new()
            .clear_codecs()
            .enable_opus(true, false)
            .enable_h264(true)
            .set_stats_interval(Some(Duration::from_secs(2)))
            .build(Instant::now());
        let (socket, destination) = crate::signal::bind(&mut rtc).await?;
        let mut ch = rtc.sdp_api();
        let audio =
            ch.add_media(MediaKind::Audio, Direction::SendOnly, Some("tsumami".into()), Some("audio".into()), None);
        let video =
            ch.add_media(MediaKind::Video, Direction::SendOnly, Some("tsumami".into()), Some("video".into()), None);
        let (offer, pending) = ch.apply().context("オファーを作れません")?;
        let sdp = offer.to_sdp_string();

        let (answer, location) = crate::signal::post_offer(endpoint, token.as_deref(), sdp).await?;
        let answer = SdpAnswer::from_sdp_string(&answer).context("アンサーが不正です")?;
        rtc.sdp_api().accept_answer(pending, answer)?;

        let (tx, rx) = mpsc::unbounded_channel();
        let status = Arc::new(Mutex::new("connecting".to_string()));
        let st = status.clone();
        let keyframe = Arc::new(AtomicBool::new(false));
        let kf = keyframe.clone();
        let queued = Arc::new(AtomicUsize::new(0));
        let stats = Arc::new(Mutex::new(WhipStats { ice: "new".into(), ..Default::default() }));
        let shared = Shared { status: st.clone(), keyframe: kf, queued: queued.clone(), stats: stats.clone() };
        tokio::spawn(async move {
            let r = run(rtc, socket, destination, audio, video, rx, &shared).await;
            match r {
                Ok(()) => *st.lock() = "closed".into(),
                Err(e) => {
                    tracing::warn!("WHIP: {e:#}");
                    *st.lock() = format!("エラー: {e:#}");
                }
            }
            // 終わったことをサーバーに知らせる
            crate::signal::delete(location, token).await;
        });
        Ok(Whip { tx, status, keyframe, queued, stats })
    }
}

/// 送る側のタスクと [`Whip`] が共有するもの
struct Shared {
    status: Arc<Mutex<String>>,
    keyframe: Arc<AtomicBool>,
    queued: Arc<AtomicUsize>,
    stats: Arc<Mutex<WhipStats>>,
}

#[allow(clippy::too_many_arguments)]
async fn run(
    mut rtc: Rtc,
    socket: UdpSocket,
    destination: SocketAddr,
    audio: Mid,
    video: Mid,
    mut rx: mpsc::UnboundedReceiver<Cmd>,
    sh: &Shared,
) -> Result<()> {
    let Shared { status, keyframe, queued, stats } = sh;
    let mut buf = vec![0u8; 2000];
    let mut connected = false;
    loop {
        let timeout = loop {
            match rtc.poll_output()? {
                Output::Timeout(t) => break t,
                Output::Transmit(t) => {
                    let _ = socket.send_to(&t.contents, t.destination).await;
                }
                Output::Event(Event::Connected) => {
                    connected = true;
                    *status.lock() = "live".into();
                    tracing::info!("WHIP: 配信を始めました");
                }
                Output::Event(Event::IceConnectionStateChange(st)) => {
                    stats.lock().ice = format!("{st:?}").to_lowercase();
                    if st == IceConnectionState::Disconnected {
                        bail!("接続が切れました");
                    }
                }
                Output::Event(Event::MediaEgressStats(e)) if e.mid == video => {
                    let mut g = stats.lock();
                    g.loss = e.loss.or(g.loss);
                    g.rtt_ms = e.rtt.map(|d| d.as_secs_f32() * 1000.0).or(g.rtt_ms);
                    (g.nacks, g.plis) = (e.nacks, e.plis + e.firs);
                }
                Output::Event(Event::KeyframeRequest(r)) if r.mid == video => {
                    tracing::debug!("WHIP: キーフレームを求められました({:?})", r.kind);
                    keyframe.store(true, Ordering::Relaxed);
                }
                Output::Event(_) => {}
            }
        };
        let wait = timeout.saturating_duration_since(Instant::now());
        tokio::select! {
            r = tsumami_transport::udp::recv_from(&socket, &mut buf) => {
                let (n, source) = r?;
                let Ok(contents) = buf[..n].try_into() else { continue };
                rtc.handle_input(Input::Receive(Instant::now(), Receive { proto: Protocol::Udp, source, destination, contents }))?;
            }
            c = rx.recv() => {
                if matches!(c, Some(Cmd::Audio { .. } | Cmd::Video { .. })) {
                    queued.fetch_sub(1, Ordering::Relaxed);
                }
                let (mid, codec, freq, rtp, data) = match c {
                    None | Some(Cmd::Close) => return Ok(()),
                    Some(Cmd::Audio { rtp, data }) => (audio, Codec::Opus, Frequency::FORTY_EIGHT_KHZ, rtp, data),
                    Some(Cmd::Video { rtp, data }) => (video, Codec::H264, Frequency::NINETY_KHZ, rtp, data),
                };
                if !connected { continue }
                let Some(w) = rtc.writer(mid) else { continue };
                let Some(pt) = w.payload_params().find(|p| p.spec().codec == codec).map(|p| p.pt()) else { continue };
                let _ = w.write(pt, Instant::now(), MediaTime::new(rtp, freq), data);
            }
            _ = tokio::time::sleep(wait) => {
                rtc.handle_input(Input::Timeout(Instant::now()))?;
            }
        }
    }
}
