//! 相手 1 人との WebRTC 接続(str0m, sans-IO). 相手ごとに UDP ソケットと tokio のタスクを 1 つ持つ.
//!
//! str0m の約束: 状態を変える操作(パケットの受信・メディアの送信・SDP など)のあとは、
//! `poll_output` が `Timeout` を返すまで出力を処理しきってから次の操作をする.

use std::collections::{HashMap, VecDeque};
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use str0m::bwe::{Bitrate, BweKind};
use str0m::change::{SdpAnswer, SdpOffer, SdpPendingOffer};
use str0m::channel::ChannelId;
use str0m::format::Codec;
use str0m::media::{Direction, Frequency, MediaKind, MediaTime, Mid};
use str0m::net::{Protocol, Receive};
use str0m::{Candidate, Event, IceConnectionState, Input, Output, Rtc, RtcConfig};
use tokio::net::UdpSocket;
use tokio::sync::mpsc;
use tsumami_protocol::{PeerInfo, PeerMsg, SignalPayload};

use crate::pacer::{FilePacer, PacerChange, PacerReport};
use crate::shaper::Shaper;
use crate::turn::{TurnClient, TurnConfig, TurnInput};
use crate::{AUDIO_SLOTS, Signer, Slot, VIDEO_SLOTS, net};

pub struct PeerConfig {
    pub remote: PeerInfo,
    /// オファーを出す側か(ユーザー ID が小さい方が出す)
    pub offerer: bool,
    /// STUN サーバー(グローバルなアドレスを調べる)
    pub stun: Option<SocketAddr>,
    /// TURN サーバー(直接つながらないときの relay)
    pub turn: Option<TurnConfig>,
}

/// 接続からアプリへのイベント
#[derive(Debug)]
pub enum PeerEvent {
    /// 相手に送る接続情報(ランデブー経由で送る)
    Signal(SignalPayload),
    Connected,
    Disconnected,
    /// 受信したメディア(音声は Opus の 1 フレーム、映像は H.264 の 1 フレーム. str0m の受信のバッファをそのまま渡す)
    Media {
        slot: Slot,
        rtp_time: u64,
        data: Arc<[u8]>,
        contiguous: bool,
    },
    Message(PeerMsg),
    /// ファイル用の DataChannel で受け取ったデータ
    Binary(Vec<u8>),
    /// 相手が映像のキーフレームを求めている
    KeyframeRequest(Slot),
    /// 送信の状況(1 秒ごと)
    Network(NetStats),
    Error(String),
}

/// 相手 1 人への送信の状況
#[derive(Debug, Clone, Copy, Default)]
pub struct NetStats {
    /// 帯域推定(TWCC)
    pub estimate_bps: Option<u64>,
    /// 相手が報告したパケットロスの割合(0〜1)
    pub loss: Option<f32>,
    /// 往復時間(RTCP の受信レポートから)
    pub rtt: Option<Duration>,
    /// 実際に送った量(UDP のヘッダーを除く全部)
    pub send_bps: u64,
    /// 実際に受け取った量(UDP のヘッダーを除く全部)
    pub recv_bps: u64,
    /// そのうち音声の RTP
    pub audio_bps: u64,
    /// そのうちファイル用の DataChannel に書いた量(SCTP のヘッダーを除く)
    pub file_bps: u64,
    /// ファイルを書く速さの今の上限([`crate::pacer`])
    pub file_rate_bps: u64,
    /// 相手からのパケットが、ソケットに届いてから読むまでの遅れ(この間の平均・最大. OS が受信の時刻を記録しないときは None)
    pub rx_lag: Option<(Duration, Duration)>,
    /// 相手から届いたパケットのロスの割合(0〜1. 前の報告から)
    pub ingress_loss: Option<f32>,
    /// 相手から届く音声の揺らぎ(RTCP の interarrival jitter. 音声のトラックの最大)
    pub jitter: Option<Duration>,
    /// 今の経路の種類
    pub route: Option<net::Route>,
}

/// 帯域推定の初期値
const BWE_START_KBPS: u64 = 1000;
/// 送信の状況を報告する間隔
const STATS_INTERVAL: Duration = Duration::from_secs(1);
/// 制御用の DataChannel のメッセージの大きさの上限(収録の回収のファイルの一覧が入る大きさ. 超えたものは読まずに捨てる)
const MAX_CONTROL_MESSAGE: usize = 192 * 1024;
/// relay に届いた相手のアドレスを候補に足す数の上限(送り元を変えて送りつけられても増え続けないように)
const MAX_REMOTE_CANDIDATES: usize = 64;

/// アプリから接続への操作
#[derive(Debug)]
pub enum PeerCmd {
    /// 相手から届いた接続情報
    Signal(SignalPayload),
    /// メディアを送る. rtp_time は音声 48kHz、映像 90kHz の単位
    Write {
        slot: Slot,
        rtp_time: u64,
        data: Arc<[u8]>,
    },
    Send(PeerMsg),
    SendBinary(Vec<u8>),
    RequestKeyframe(Slot),
    /// 送りたい量の合計(帯域推定はここまで探る)
    SetDesiredBitrate(u64),
    Close,
}

#[derive(Clone)]
pub struct PeerHandle {
    pub user_id: String,
    tx: mpsc::UnboundedSender<PeerCmd>,
    /// ファイル用の DataChannel で、まだ送れていないバイト数
    backlog: Arc<AtomicUsize>,
}

impl PeerHandle {
    pub fn send(&self, c: PeerCmd) -> bool {
        if let PeerCmd::SendBinary(b) = &c {
            self.backlog.fetch_add(b.len(), Ordering::Relaxed);
        }
        self.tx.send(c).is_ok()
    }

    /// ファイル用の DataChannel で、まだ送れていないバイト数(送る側はこれが多いあいだ待つ)
    pub fn backlog(&self) -> usize {
        self.backlog.load(Ordering::Relaxed)
    }
}

/// 接続を始める. イベントは (相手のユーザー ID, イベント) で届く
pub fn spawn_peer(cfg: PeerConfig, sign: Signer, events: mpsc::UnboundedSender<(String, PeerEvent)>) -> PeerHandle {
    let (tx, rx) = mpsc::unbounded_channel();
    let user_id = cfg.remote.user_id.clone();
    let uid = user_id.clone();
    let backlog = Arc::new(AtomicUsize::new(0));
    let bl = backlog.clone();
    tokio::spawn(async move {
        let ev = events.clone();
        if let Err(e) = run(cfg, sign, rx, events, bl).await {
            tracing::warn!("peer {uid}: {e:#}");
            let _ = ev.send((uid.clone(), PeerEvent::Error(format!("{e:#}"))));
        }
        let _ = ev.send((uid, PeerEvent::Disconnected));
    });
    PeerHandle { user_id, tx, backlog }
}

/// "sha-256 AB:CD:..." の形(SDP の a=fingerprint と同じ)
fn fingerprint_string(hash_func: &str, bytes: &[u8]) -> String {
    let hex: Vec<String> = bytes.iter().map(|b| format!("{b:02X}")).collect();
    format!("{} {}", hash_func.to_lowercase(), hex.join(":"))
}

/// SDP の `a=candidate` から、アドレスと種類(host・srflx・relay・prflx)を読む
fn sdp_candidates(sdp: &str) -> HashMap<SocketAddr, String> {
    sdp.lines()
        .filter_map(|l| l.trim().strip_prefix("a=candidate:"))
        .filter_map(|c| {
            // foundation component transport priority address port typ <type> ...
            let f: Vec<&str> = c.split_whitespace().collect();
            let addr: SocketAddr = format!("{}:{}", f.get(4)?, f.get(5)?).parse().ok()?;
            let kind = f.get(7)?;
            (*f.get(6)? == "typ").then(|| (addr, kind.to_string()))
        })
        .collect()
}

/// 候補の一覧をログ用に並べる(`host 192.0.2.1:5000, srflx …`)
fn list_candidates(c: &HashMap<SocketAddr, String>) -> String {
    let mut v: Vec<String> = c.iter().map(|(a, t)| format!("{t} {a}")).collect();
    v.sort();
    if v.is_empty() { "なし".into() } else { v.join(", ") }
}

/// SDP から a=fingerprint を読む
fn remote_fingerprint(sdp: &str) -> Option<String> {
    sdp.lines().find_map(|l| l.trim().strip_prefix("a=fingerprint:")).map(|v| {
        let mut it = v.trim().splitn(2, ' ');
        let f = it.next().unwrap_or("").to_lowercase();
        let h = it.next().unwrap_or("").to_uppercase();
        format!("{f} {h}")
    })
}

struct State {
    events: mpsc::UnboundedSender<(String, PeerEvent)>,
    remote: PeerInfo,
    offerer: bool,
    mid_slot: HashMap<Mid, Slot>,
    slot_mid: HashMap<Slot, Mid>,
    audio_count: u8,
    video_count: u8,
    control: Option<ChannelId>,
    file: Option<ChannelId>,
    /// 制御用の DataChannel が開くまで待たせるメッセージ
    queued: VecDeque<PeerMsg>,
    /// ファイル用の DataChannel の送信待ち(SCTP の送信バッファが空くまで)
    file_queue: VecDeque<Vec<u8>>,
    backlog: Arc<AtomicUsize>,
    connected: bool,
    done: bool,
    /// 最新の帯域推定
    estimate: Option<u64>,
    /// ファイル用の DataChannel の送る速さ
    pacer: FilePacer,
    /// ファイル用の DataChannel に書いた量の合計
    file_bytes: u64,
    /// 送信バッファがいっぱいだったとき、次に書くのを試す時刻
    file_retry: Instant,
    /// 前回の報告の時点で送った量(全部・音声・ファイル. 送信の速さを求める)
    last_tx: Option<(u64, u64, u64, Instant)>,
    /// 音声のトラックごとの送った量の合計
    audio_bytes: HashMap<Mid, u64>,
    /// 前回の報告の時点で受け取った量
    last_rx: Option<(u64, Instant)>,
    /// 相手の候補の種類(SDP の `a=candidate` の `typ`)
    remote_cands: HashMap<SocketAddr, String>,
    /// 自分の relay の候補
    relayed: Option<SocketAddr>,
    /// 今の経路(自分のアドレス, 相手のアドレス. 変わったらログに出す)
    route: Option<(SocketAddr, SocketAddr)>,
    /// 今の経路の種類
    route_kind: Option<net::Route>,
    /// 音声のトラックごとの、届くパケットの揺らぎ(RTP の時刻の単位. 48kHz)
    audio_jitter: HashMap<Mid, u32>,
    /// 届いてから読むまでの遅れ(合計, 数, 最大. 報告ごとに戻す)
    rx_lag: (Duration, u32, Duration),
}

impl State {
    fn emit(&self, e: PeerEvent) {
        let _ = self.events.send((self.remote.user_id.clone(), e));
    }

    /// トラックを枠に割り当てる. 枠([`AUDIO_SLOTS`]・[`VIDEO_SLOTS`])を超えるトラック(相手のオファーにあるもの)は使わない
    fn add_mid(&mut self, mid: Mid, kind: MediaKind) {
        if self.mid_slot.contains_key(&mid) {
            return;
        }
        let slot = match kind {
            MediaKind::Audio if (self.audio_count as usize) < AUDIO_SLOTS => {
                self.audio_count += 1;
                Slot::Audio(self.audio_count - 1)
            }
            MediaKind::Video if (self.video_count as usize) < VIDEO_SLOTS => {
                self.video_count += 1;
                Slot::Video(self.video_count - 1)
            }
            _ => {
                tracing::warn!("peer {}: 枠を超える {kind:?} のトラックは使いません", self.remote.user_id);
                return;
            }
        };
        self.mid_slot.insert(mid, slot);
        self.slot_mid.insert(slot, mid);
    }

    /// 相手の SDP の候補を覚えてログに出す
    fn remote_candidates(&mut self, sdp: &str) {
        self.remote_cands = sdp_candidates(sdp);
        tracing::info!("ICE {}: 相手の候補 {}", self.remote.user_id, list_candidates(&self.remote_cands));
    }

    /// relay に届いた相手のアドレスが候補になければ、相手の候補として足す.
    ///
    /// 相手の NAT が、頼んでいない受信のあとに割り当てを変える(家庭のルーターに多い. 先に届いたこちらの確認で
    /// 割り当てが変わる)と、相手が SDP に載せた srflx には届かず、相手からの確認もこちらの NAT で捨てられる.
    /// relay に届いた送り元は、相手の NAT の今の割り当てなので、ホストの候補からもそこへ確認を送る
    /// (str0m は relay に届いた prflx を relay の候補とだけ組にする). 相手の NAT が対称なら、この確認は失敗するだけ
    fn learn_via_relay(&mut self, rtc: &mut Rtc, peer: SocketAddr) {
        // 相手の SDP を受け取る前(相手の確認が先に届いたとき)は足さない. SDP を受け取ると候補の一覧を作り直す
        if self.remote_cands.is_empty()
            || self.remote_cands.contains_key(&peer)
            || self.remote_cands.len() >= MAX_REMOTE_CANDIDATES
        {
            return;
        }
        if let Ok(c) = Candidate::server_reflexive(peer, peer, "udp") {
            tracing::info!("ICE {}: relay に届いた相手のアドレスを候補に足します: {peer}", self.remote.user_id);
            rtc.add_remote_candidate(c);
        }
        self.remote_cands.insert(peer, "srflx(relay で見えた)".into());
    }

    /// 選ばれた経路が変わったらログに出す(どの種類の候補どうしでつながったか)
    fn log_route(&mut self, local: SocketAddr, remote: SocketAddr, rtt: Option<Duration>) {
        if self.route == Some((local, remote)) {
            return;
        }
        self.route = Some((local, remote));
        let relayed = Some(local) == self.relayed;
        self.route_kind = Some(net::classify_route(
            relayed,
            self.remote_cands.get(&remote).map(|k| k.split('(').next().unwrap_or(k)),
            remote.ip(),
        ));
        // 自分の側は relay かどうかだけを出す(直接のときの自分のアドレスは、受け取ったパケットの宛先を
        // 1 つ目のホストの IP として str0m に渡しているので、実際に使った IP とは限らない)
        let mine = if Some(local) == self.relayed { format!("relay {local}") } else { "直接".into() };
        // SDP にない相手のアドレスは、接続の確認の途中で見つけたもの(prflx. 相手の NAT が割り当てた)
        let theirs = self.remote_cands.get(&remote).map_or("prflx", String::as_str);
        let via = if Some(local) == self.relayed || theirs == "relay" { "TURN の relay" } else { "直接(P2P)" };
        tracing::info!("ICE {}: 経路 {via}: 自分 {mine} → 相手 {theirs} {remote}(往復 {:?})", self.remote.user_id, rtt);
    }

    fn handle_event(&mut self, rtc: &mut Rtc, e: Event) {
        match e {
            Event::Connected => {
                self.connected = true;
                self.emit(PeerEvent::Connected);
            }
            Event::IceConnectionStateChange(s) => {
                tracing::debug!("peer {}: ICE {s:?}", self.remote.user_id);
                if s == IceConnectionState::Disconnected {
                    self.done = true;
                }
            }
            Event::MediaAdded(m) if !self.offerer => {
                self.add_mid(m.mid, m.kind);
            }
            Event::MediaData(d) => {
                if let Some(slot) = self.mid_slot.get(&d.mid) {
                    self.emit(PeerEvent::Media {
                        slot: *slot,
                        rtp_time: d.time.numer(),
                        data: d.data,
                        contiguous: d.contiguous,
                    });
                }
            }
            Event::KeyframeRequest(r) => {
                if let Some(slot) = self.mid_slot.get(&r.mid) {
                    self.emit(PeerEvent::KeyframeRequest(*slot));
                }
            }
            Event::ChannelOpen(id, label) => match label.as_str() {
                "control" => {
                    self.control = Some(id);
                    while let Some(m) = self.queued.pop_front() {
                        if !write_channel(rtc, id, false, m.to_json().as_bytes()) {
                            tracing::warn!("制御用のメッセージを送れませんでした(送信バッファがいっぱい)");
                        }
                    }
                }
                "file" => self.file = Some(id),
                _ => {}
            },
            Event::ChannelData(cd) => {
                if Some(cd.id) == self.control {
                    if cd.data.len() > MAX_CONTROL_MESSAGE {
                        tracing::warn!(
                            "peer {}: 大きすぎるメッセージ({} バイト)を捨てます",
                            self.remote.user_id,
                            cd.data.len()
                        );
                        return;
                    }
                    match serde_json::from_slice::<PeerMsg>(&cd.data) {
                        Ok(m) => self.emit(PeerEvent::Message(m.limited())),
                        Err(e) => tracing::warn!("peer: 不正なメッセージ: {e}"),
                    }
                } else if Some(cd.id) == self.file {
                    self.emit(PeerEvent::Binary(cd.data));
                }
            }
            Event::ChannelClose(_) => {}
            Event::EgressBitrateEstimate(BweKind::Twcc { estimate, .. }) => {
                self.estimate = Some(estimate.as_u64());
                // 推定が下がってきたら、ファイルを書く速さをすぐに下げる
                if self.pacer.on_estimate(Instant::now(), estimate.as_u64()) {
                    tracing::debug!(
                        "peer {}: ファイルの速さ {:.0} kbps(推定が {} kbps に下がった)",
                        self.remote.user_id,
                        self.pacer.rate() * 8.0 / 1000.0,
                        estimate.as_u64() / 1000
                    );
                }
            }
            Event::MediaEgressStats(m) => {
                if matches!(self.mid_slot.get(&m.mid), Some(Slot::Audio(_))) {
                    self.audio_bytes.insert(m.mid, m.bytes);
                }
            }
            Event::MediaIngressStats(m) => {
                if matches!(self.mid_slot.get(&m.mid), Some(Slot::Audio(_))) {
                    self.audio_jitter.insert(m.mid, m.jitter);
                }
            }
            Event::PeerStats(s) => {
                let audio: u64 = self.audio_bytes.values().sum();
                let rate = |now: u64, before: u64, dt: f64| (now.saturating_sub(before) as f64 * 8.0 / dt) as u64;
                let (send_bps, audio_bps, file_bps) = match self.last_tx {
                    Some((b, a, f, t)) if s.timestamp > t => {
                        let dt = (s.timestamp - t).as_secs_f64();
                        (rate(s.peer_bytes_tx, b, dt), rate(audio, a, dt), rate(self.file_bytes, f, dt))
                    }
                    _ => (0, 0, 0),
                };
                self.last_tx = Some((s.peer_bytes_tx, audio, self.file_bytes, s.timestamp));
                let recv_bps = match self.last_rx {
                    Some((b, t)) if s.timestamp > t => rate(s.peer_bytes_rx, b, (s.timestamp - t).as_secs_f64()),
                    _ => 0,
                };
                self.last_rx = Some((s.peer_bytes_rx, s.timestamp));
                if let Some(p) = &s.selected_candidate_pair {
                    self.log_route(p.local.addr, p.remote.addr, p.current_round_trip_time);
                }
                let estimate_bps = self.estimate.or(s.bwe_tx.map(|b| b.as_u64()));
                // ファイルを書く速さを、帯域推定・往復時間・ロスに合わせる
                let report = PacerReport { rtt: s.rtt, loss: s.egress_loss_fraction };
                let change = self.pacer.update(s.timestamp, &report);
                if change != PacerChange::Keep {
                    tracing::debug!(
                        "peer {}: ファイルの速さ {:.0} kbps({change:?}. 推定 {:?}、往復 {:?})",
                        self.remote.user_id,
                        self.pacer.rate() * 8.0 / 1000.0,
                        estimate_bps,
                        s.rtt
                    );
                }
                let (sum, n, max) = std::mem::take(&mut self.rx_lag);
                let rx_lag = (n > 0).then(|| (sum / n, max));
                if self.connected {
                    self.emit(PeerEvent::Network(NetStats {
                        estimate_bps,
                        loss: s.egress_loss_fraction,
                        rtt: s.rtt,
                        send_bps,
                        recv_bps,
                        audio_bps,
                        file_bps,
                        file_rate_bps: (self.pacer.rate() * 8.0) as u64,
                        rx_lag,
                        ingress_loss: s.ingress_loss_fraction,
                        // 音声は 48kHz
                        jitter: self.audio_jitter.values().max().map(|j| Duration::from_secs_f64(*j as f64 / 48_000.0)),
                        route: self.route_kind,
                    }));
                }
            }
            _ => {}
        }
    }
}

/// TURN サーバーから届いたものを処理する. relay 経由のデータなら取り出して str0m に渡す. TURN のものだったら true.
/// `at` は届いた時刻
fn turn_input(rtc: &mut Rtc, st: &mut State, c: &mut TurnClient, raw: &[u8], at: Instant) -> Result<bool> {
    match c.handle_input(raw) {
        Some(TurnInput::Data { peer, data }) => {
            if let Ok(contents) = data.as_slice().try_into() {
                let r = Receive { proto: Protocol::Udp, source: peer, destination: c.relayed, contents };
                receive(rtc, at, r)?;
            }
            st.learn_via_relay(rtc, peer);
            Ok(true)
        }
        Some(TurnInput::Consumed) => Ok(true),
        None => Ok(false),
    }
}

/// 届いたパケットを str0m に渡す. `at` は届いた時刻(読んだ時刻より前のことがある).
/// str0m は最後に渡された時刻を「今」として送信の時刻にも使うので、届いた時刻が古いときは今の時刻も渡す
fn receive(rtc: &mut Rtc, at: Instant, r: Receive) -> Result<()> {
    rtc.handle_input(Input::Receive(at, r))?;
    let now = Instant::now();
    if now.saturating_duration_since(at) > Duration::from_millis(1) {
        rtc.handle_input(Input::Timeout(now))?;
    }
    Ok(())
}

/// チャネルがあれば次のメッセージを待つ. なければずっと待つ(select! で使う)
async fn recv_or_pending(rx: &mut Option<mpsc::UnboundedReceiver<Vec<u8>>>) -> Option<Vec<u8>> {
    match rx {
        Some(r) => r.recv().await,
        None => std::future::pending().await,
    }
}

/// 書けたら true. 送信バッファがいっぱいなら false(呼ぶ側で後でやり直す)
fn write_channel(rtc: &mut Rtc, id: ChannelId, binary: bool, data: &[u8]) -> bool {
    match rtc.channel(id).map(|mut ch| ch.write(binary, data)) {
        Some(Ok(true)) => true,
        Some(Ok(false)) => false,
        Some(Err(e)) => {
            tracing::warn!("DataChannel に書けません: {e}");
            true
        }
        None => false,
    }
}

/// ファイル用の送信待ちの先頭を、送る速さ([`FilePacer`])と送信バッファが許せば書く. 書いたら true.
/// 1 回に書くのは 1 つ(書いたら出力を処理しきってから次へ)
fn flush_files(rtc: &mut Rtc, st: &mut State, now: Instant) -> bool {
    let (Some(id), Some(n)) = (st.file, st.file_queue.front().map(|f| f.len())) else { return false };
    if now < st.file_retry || !st.pacer.try_take(now, n) {
        return false;
    }
    let front = st.file_queue.front().expect("先頭はある");
    if !write_channel(rtc, id, true, front) {
        // 送信バッファがいっぱい: 使った分を戻して少し後でやり直す
        st.pacer.give_back(n);
        st.file_retry = now + Duration::from_millis(5);
        return false;
    }
    st.file_queue.pop_front();
    st.backlog.fetch_sub(n, Ordering::Relaxed);
    st.file_bytes += n as u64;
    true
}

/// ファイルの送る速さの上限(`TSUMAMI_FILE_RATE`. バイト/秒. 送信の途中で切って再開を確かめるときに小さくする)
fn file_rate_limit() -> Option<f64> {
    std::env::var("TSUMAMI_FILE_RATE").ok().and_then(|v| v.parse::<f64>().ok()).filter(|v| *v > 0.0)
}

async fn run(
    cfg: PeerConfig,
    sign: Signer,
    mut rx: mpsc::UnboundedReceiver<PeerCmd>,
    events: mpsc::UnboundedSender<(String, PeerEvent)>,
    backlog: Arc<AtomicUsize>,
) -> Result<()> {
    let socket = Arc::new(UdpSocket::bind("0.0.0.0:0").await?);
    // 帯域推定に渡す到着の時刻は、OS がソケットで受けた時刻にする(読むのが遅れても揺れない)
    tsumami_rendezvous::udp::enable_rx_timestamps(&socket);
    let port = socket.local_addr()?.port();
    let mut rtc: Rtc = RtcConfig::new()
        .clear_codecs()
        .enable_opus(true, false)
        .enable_h264(true)
        .enable_bwe(Some(Bitrate::kbps(BWE_START_KBPS)))
        .set_stats_interval(Some(STATS_INTERVAL))
        .build(Instant::now());
    // 確認用に送信を絞る(TSUMAMI_NET_LIMIT)
    let mut shaper = Shaper::from_env(socket.clone(), &cfg.remote);

    // 接続候補. TURN だけを使う設定なら、自分のアドレスは候補に入れない
    let ips = net::local_ipv4();
    let relay_only = cfg.turn.as_ref().is_some_and(|t| t.relay_only);
    // ログ用に、自分の候補を覚える
    let mut local_cands: HashMap<SocketAddr, String> = HashMap::new();
    let mut add = |rtc: &mut Rtc, c: Result<Candidate, _>, kind: &str| {
        if let Ok(c) = c {
            local_cands.insert(c.addr(), kind.to_string());
            rtc.add_local_candidate(c);
        }
    };
    if !relay_only {
        for ip in &ips {
            add(&mut rtc, Candidate::host(SocketAddr::new(*ip, port), "udp"), "host");
        }
    }
    if let (Some(stun), Some(base_ip), false) = (cfg.stun, ips.first(), relay_only) {
        match net::stun_query(&socket, stun).await {
            Some(mapped) if !ips.contains(&mapped.ip()) => {
                add(&mut rtc, Candidate::server_reflexive(mapped, SocketAddr::new(*base_ip, port), "udp"), "srflx");
            }
            Some(_) => {}
            None => tracing::debug!("STUN の応答がありません: {stun}"),
        }
    }
    let mut turn: Option<TurnClient> = None;
    if let Some(tc) = &cfg.turn {
        match TurnClient::allocate(&socket, tc).await {
            Ok(c) => {
                tracing::info!("TURN: relay のアドレス {} (サーバー {} {:?})", c.relayed, c.server, c.transport);
                let local = SocketAddr::new(ips.first().copied().unwrap_or(c.relayed.ip()), port);
                add(&mut rtc, Candidate::relayed(c.relayed, local, "udp"), "relay");
                // STUN がないときは、TURN サーバーから見た自分のアドレスを使う
                if let (Some(mapped), None, false) = (c.mapped, cfg.stun, relay_only)
                    && !ips.contains(&mapped.ip())
                {
                    add(&mut rtc, Candidate::server_reflexive(mapped, local, "udp"), "srflx");
                }
                turn = Some(c);
            }
            Err(e) if relay_only => return Err(e.context("TURN を使えません")),
            Err(e) => tracing::warn!("TURN を使えません: {e:#}"),
        }
    }

    tracing::info!("ICE {}: 自分の候補 {}", cfg.remote.user_id, list_candidates(&local_cands));

    let fp = rtc.direct_api().local_dtls_fingerprint().clone();
    let local_fp = fingerprint_string(&fp.hash_func, &fp.bytes);
    let fp_sig = sign(local_fp.as_bytes());

    let mut st = State {
        events,
        remote: cfg.remote.clone(),
        offerer: cfg.offerer,
        mid_slot: HashMap::new(),
        slot_mid: HashMap::new(),
        audio_count: 0,
        video_count: 0,
        control: None,
        file: None,
        queued: VecDeque::new(),
        file_queue: VecDeque::new(),
        backlog,
        connected: false,
        done: false,
        estimate: None,
        pacer: FilePacer::new(Instant::now(), file_rate_limit()),
        file_bytes: 0,
        file_retry: Instant::now(),
        last_tx: None,
        audio_bytes: HashMap::new(),
        last_rx: None,
        remote_cands: HashMap::new(),
        relayed: turn.as_ref().map(|c| c.relayed),
        route: None,
        route_kind: None,
        audio_jitter: HashMap::new(),
        rx_lag: Default::default(),
    };

    let mut pending: Option<SdpPendingOffer> = None;
    if cfg.offerer {
        let mut ch = rtc.sdp_api();
        let mut mids = vec![];
        for _ in 0..AUDIO_SLOTS {
            mids.push((ch.add_media(MediaKind::Audio, Direction::SendRecv, None, None, None), MediaKind::Audio));
        }
        for _ in 0..VIDEO_SLOTS {
            mids.push((ch.add_media(MediaKind::Video, Direction::SendRecv, None, None, None), MediaKind::Video));
        }
        ch.add_channel("control".into());
        ch.add_channel("file".into());
        let (offer, p) = ch.apply().context("オファーを作れません")?;
        for (mid, kind) in mids {
            st.add_mid(mid, kind);
        }
        pending = Some(p);
        st.emit(PeerEvent::Signal(SignalPayload::Offer {
            sdp: offer.to_sdp_string(),
            fingerprint_sig: fp_sig.clone(),
        }));
    }

    let verify = |sdp: &str, sig: &str| -> Result<()> {
        let fp = remote_fingerprint(sdp).ok_or_else(|| anyhow!("SDP にフィンガープリントがありません"))?;
        tsumami_identity::verify(&cfg.remote.public_key, fp.as_bytes(), sig)
            .context("相手のフィンガープリントの署名が一致しません(なりすましの可能性があります)")
    };

    let mut buf = vec![0u8; 2000];
    let local_addr = socket.local_addr()?;
    let mut turn_rx = turn.as_mut().and_then(|c| c.take_receiver());
    loop {
        // 出力を処理しきる
        let timeout = loop {
            match rtc.poll_output()? {
                Output::Timeout(t) => break t,
                Output::Transmit(t) => match turn.as_mut().filter(|c| c.relayed == t.source) {
                    // relay の候補から送るものは TURN サーバー経由
                    Some(c) => c.send_to(t.destination, &t.contents),
                    None => match shaper.as_mut() {
                        Some(sh) => sh.send(&t.contents, t.destination),
                        None => {
                            let _ = socket.send_to(&t.contents, t.destination).await;
                        }
                    },
                },
                Output::Event(e) => st.handle_event(&mut rtc, e),
            }
        };
        if let Some(c) = turn.as_mut() {
            c.flush(&socket).await;
        }
        if st.done || !rtc.is_alive() {
            break;
        }
        // ファイルの送信待ちを書けたら、その出力を処理しきってから次の入力へ
        let now = Instant::now();
        if flush_files(&mut rtc, &mut st, now) {
            continue;
        }
        let mut timeout = turn.as_ref().map_or(timeout, |c| timeout.min(c.next_timeout()));
        // 送る速さの都合で待っているファイルのデータは、書けるようになったら起きて書く
        if let (Some(_), Some(f)) = (st.file, st.file_queue.front()) {
            timeout = timeout.min(st.pacer.ready_at(now, f.len()).max(st.file_retry));
        }
        let wait = timeout.saturating_duration_since(Instant::now());
        // 次の入力を 1 つだけ受け取る
        tokio::select! {
            r = tsumami_rendezvous::udp::recv_from_at(&socket, &mut buf) => {
                let r = r?;
                let (n, source, at) = (r.len, r.from, r.at);
                if let Some(lag) = r.lag {
                    let l = &mut st.rx_lag;
                    *l = (l.0 + lag, l.1 + 1, l.2.max(lag));
                }
                // TURN サーバーから届いたもの: relay 経由のデータなら取り出して str0m に渡す
                if let Some(c) = turn.as_mut().filter(|c| c.is_udp_from(source))
                    && turn_input(&mut rtc, &mut st, c, &buf[..n], at)? {
                        continue;
                    }
                let Ok(contents) = buf[..n].try_into() else { continue };
                let destination = SocketAddr::new(
                    if local_addr.ip().is_unspecified() { ips.first().copied().unwrap_or(local_addr.ip()) } else { local_addr.ip() },
                    port,
                );
                receive(&mut rtc, at, Receive { proto: Protocol::Udp, source, destination, contents })?;
            }
            // TCP・TLS の TURN サーバーから届いたもの
            m = recv_or_pending(&mut turn_rx) => match (m, turn.as_mut()) {
                (Some(m), Some(c)) => {
                    turn_input(&mut rtc, &mut st, c, &m, Instant::now())?;
                }
                _ => {
                    turn_rx = None;
                    if relay_only {
                        bail!("TURN サーバーとの接続が切れました");
                    }
                    tracing::warn!("TURN サーバーとの接続が切れました");
                }
            },
            c = rx.recv() => {
                let Some(c) = c else { break };
                match c {
                    PeerCmd::Close => break,
                    PeerCmd::Signal(SignalPayload::Offer { sdp, fingerprint_sig }) if !cfg.offerer => {
                        verify(&sdp, &fingerprint_sig)?;
                        st.remote_candidates(&sdp);
                        let offer = SdpOffer::from_sdp_string(&sdp).context("オファーが不正です")?;
                        let answer = rtc.sdp_api().accept_offer(offer)?;
                        st.emit(PeerEvent::Signal(SignalPayload::Answer { sdp: answer.to_sdp_string(), fingerprint_sig: fp_sig.clone() }));
                    }
                    PeerCmd::Signal(SignalPayload::Answer { sdp, fingerprint_sig }) if cfg.offerer => {
                        verify(&sdp, &fingerprint_sig)?;
                        st.remote_candidates(&sdp);
                        let answer = SdpAnswer::from_sdp_string(&sdp).context("アンサーが不正です")?;
                        let p = pending.take().context("オファーを出していません")?;
                        rtc.sdp_api().accept_answer(p, answer)?;
                    }
                    PeerCmd::Signal(other) => tracing::warn!("想定外の接続情報: {other:?}"),
                    PeerCmd::Write { slot, rtp_time, data } => {
                        if !st.connected { continue }
                        let Some(mid) = st.slot_mid.get(&slot).copied() else { continue };
                        let (codec, freq) = match slot {
                            Slot::Audio(_) => (Codec::Opus, Frequency::FORTY_EIGHT_KHZ),
                            Slot::Video(_) => (Codec::H264, Frequency::NINETY_KHZ),
                        };
                        // str0m は最後の入力の時刻を送信の時刻として記録する(帯域推定に使う). 古いままだと
                        // 送信の間隔が揺れて見えるので、書く前に今の時刻を渡す
                        rtc.handle_input(Input::Timeout(Instant::now()))?;
                        let Some(w) = rtc.writer(mid) else { continue };
                        let Some(pt) = w.payload_params().find(|p| p.spec().codec == codec).map(|p| p.pt()) else { continue };
                        if let Err(e) = w.write(pt, Instant::now(), MediaTime::new(rtp_time, freq), data) {
                            tracing::debug!("送信できません: {e}");
                        }
                    }
                    PeerCmd::Send(m) => match st.control {
                        Some(id) => {
                            if !write_channel(&mut rtc, id, false, m.to_json().as_bytes()) {
                                tracing::warn!("制御用のメッセージを送れませんでした(送信バッファがいっぱい)");
                            }
                        }
                        None => st.queued.push_back(m),
                    },
                    // ファイルのデータは送信待ちに入れる(書くのは flush_files)
                    PeerCmd::SendBinary(b) => st.file_queue.push_back(b),
                    PeerCmd::SetDesiredBitrate(bps) => {
                        st.pacer.set_desired(bps);
                        rtc.bwe().set_bitrate(Bitrate::ZERO, Bitrate::bps(bps));
                    }
                    PeerCmd::RequestKeyframe(slot) => {
                        if let Some(mid) = st.slot_mid.get(&slot).copied()
                            && let Some(mut w) = rtc.writer(mid) {
                                let _ = w.request_keyframe(None, str0m::media::KeyframeRequestKind::Pli);
                            }
                    }
                }
            }
            _ = tokio::time::sleep(wait) => {
                let now = Instant::now();
                if let Some(c) = turn.as_mut() {
                    c.handle_timeout(now);
                }
                rtc.handle_input(Input::Timeout(now))?;
            }
        }
    }
    // relay の割り当てを解放する
    if let Some(c) = turn.as_mut() {
        c.close();
        c.flush(&socket).await;
    }
    if !st.connected {
        bail!("接続できませんでした");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fingerprint_format() {
        let s = fingerprint_string("SHA-256", &[0xab, 0x01]);
        assert_eq!(s, "sha-256 AB:01");
        let sdp = "v=0\r\na=fingerprint:sha-256 ab:01\r\n";
        assert_eq!(remote_fingerprint(sdp).unwrap(), s);
    }

    #[test]
    fn candidates_from_sdp() {
        let sdp = "a=candidate:1 1 udp 2130706175 192.168.1.2 5000 typ host\r\n\
                   a=candidate:2 1 udp 1694498559 203.0.113.5 40000 typ srflx raddr 192.168.1.2 rport 5000\r\n\
                   a=candidate:3 1 udp 16777215 198.51.100.7 50000 typ relay raddr 192.168.1.2 rport 5000\r\n";
        let c = sdp_candidates(sdp);
        assert_eq!(c.len(), 3);
        assert_eq!(c[&"203.0.113.5:40000".parse().unwrap()], "srflx");
        assert_eq!(list_candidates(&c).split(", ").next(), Some("host 192.168.1.2:5000"));
    }
}
