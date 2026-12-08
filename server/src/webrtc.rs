//! WebRTC のセッション(str0m)を 1 つの UDP ポートで動かす. WHIP(受け取り)と WHEP(視聴)で共有する.
//!
//! - サーバーは公開のアドレスを持つので ICE-lite. 候補は `[webrtc] public_ip` とポートのホスト候補だけ
//! - 届いたパケットの振り分け: 相手のアドレスで探し、知らないアドレスなら STUN の USERNAME(`<サーバーの ufrag>:<相手の ufrag>`)で
//!   セッションを探して、そのアドレスを覚える
//! - セッションごとに 1 つのタスクで [`Session`] を回す. 使い方:
//!
//! ```ignore
//! let Some(mut s) = webrtc.session(rtc, Role::Publish) else { /* いっぱい */ };
//! loop {
//!     let deadline = loop {
//!         match s.poll()? {
//!             Polled::Event(e) => { /* できごと */ }
//!             Polled::Timeout(t) => break t,
//!         }
//!     };
//!     tokio::select! {
//!         r = s.input(deadline) => if !r? { break },
//!         // ほかの合図(送るフレームなど. s.rtc() で書く)
//!     }
//! }
//! ```

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use parking_lot::Mutex;
use str0m::net::{Protocol, Receive};
use str0m::{Candidate, Event, Input, Output, Rtc, RtcConfig};
use tokio::net::UdpSocket;
use tokio::sync::mpsc;
use tsumami_transport::shaper::Shaper;
use tsumami_turn::proto::{ATTR_USERNAME, Msg};

/// WHIP・WHEP のセッションがつながるまで待つ時間
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
/// セッションに溜めてよい、届いたパケットの数
const QUEUE: usize = 512;
/// セッションごとに覚える相手のアドレスの数(ICE の候補の分. ufrag を知っている相手が送り元を変えて送り続けても増え続けないように)
const MAX_ADDRS: usize = 16;

/// セッションの役割. 視聴(WHEP)は認証の前でも作れるので、受け取り(WHIP)の分を残して上限を低くする
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    Publish,
    Play,
}

struct Packet {
    source: SocketAddr,
    at: Instant,
    data: Vec<u8>,
}

/// 振り分け先のセッション
struct Route {
    tx: mpsc::Sender<Packet>,
    /// 覚えた相手のアドレスの数
    addrs: usize,
}

#[derive(Default)]
struct Routes {
    /// サーバー側の ufrag → セッション
    by_ufrag: HashMap<String, Route>,
    /// 相手のアドレス → サーバー側の ufrag
    by_addr: HashMap<SocketAddr, String>,
    /// 視聴のセッションの数
    viewers: usize,
}

pub struct WebRtc {
    socket: Arc<UdpSocket>,
    local: SocketAddr,
    /// 候補に載せるアドレス
    public: SocketAddr,
    routes: Mutex<Routes>,
    /// セッションの数の上限
    max_sessions: usize,
    /// 視聴のセッションの数の上限(受け取りの分を残す)
    max_viewers: usize,
}

impl WebRtc {
    pub async fn bind(listen: SocketAddr, public_ip: std::net::IpAddr, max_sessions: usize) -> Result<Arc<WebRtc>> {
        let socket = UdpSocket::bind(listen).await.with_context(|| format!("WebRTC の UDP {listen} を開けません"))?;
        let local = socket.local_addr()?;
        Ok(Arc::new(WebRtc {
            socket: Arc::new(socket),
            local,
            public: SocketAddr::new(public_ip, local.port()),
            routes: Mutex::default(),
            max_sessions,
            max_viewers: max_sessions - Self::publish_reserve(max_sessions),
        }))
    }

    pub fn local_addr(&self) -> SocketAddr {
        self.local
    }

    pub fn public_addr(&self) -> SocketAddr {
        self.public
    }

    /// 受け取りのために残す数(1 割. 2 以上なら少なくとも 1). 視聴で埋められても配信を始められるように
    fn publish_reserve(max_sessions: usize) -> usize {
        if max_sessions >= 2 { (max_sessions / 10).max(1) } else { 0 }
    }

    /// セッションの数が上限に達しているか(WHIP・WHEP は、これなら 503 で断る). 登録のときにも確かめ直す([`WebRtc::session`])
    pub fn is_full(&self, role: Role) -> bool {
        self.full(&self.routes.lock(), role)
    }

    fn full(&self, r: &Routes, role: Role) -> bool {
        r.by_ufrag.len() >= self.max_sessions || (role == Role::Play && r.viewers >= self.max_viewers)
    }

    /// サーバー用の設定(ICE-lite、Opus と H.264)
    pub fn rtc_config() -> RtcConfig {
        RtcConfig::new().set_ice_lite(true).clear_codecs().enable_opus(true, false).enable_h264(true)
    }

    /// 候補を足した Rtc を作る. SDP の交換は呼ぶ側で
    pub fn new_rtc(&self, cfg: RtcConfig) -> Result<Rtc> {
        let mut rtc = cfg.build(Instant::now());
        rtc.add_local_candidate(Candidate::host(self.public, "udp")?);
        Ok(rtc)
    }

    /// SDP の交換を済ませた Rtc をセッションにして、パケットを受け取れるようにする. 上限に達していれば None
    pub fn session(self: &Arc<Self>, mut rtc: Rtc, role: Role) -> Option<Session> {
        let ufrag = rtc.direct_api().local_ice_credentials().ufrag;
        let (tx, rx) = mpsc::channel(QUEUE);
        let mut r = self.routes.lock();
        if self.full(&r, role) {
            return None;
        }
        r.by_ufrag.insert(ufrag.clone(), Route { tx, addrs: 0 });
        r.viewers += usize::from(role == Role::Play);
        drop(r);
        Some(Session { rtc, rx, net: self.clone(), ufrag, role, shaper: None })
    }

    /// 届いたパケットをセッションに振り分ける(終了の合図まで)
    pub async fn serve(self: Arc<Self>) -> std::io::Result<()> {
        let mut buf = vec![0u8; 2048];
        loop {
            let (n, source) = match self.socket.recv_from(&mut buf).await {
                Ok(v) => v,
                // Windows で、前に送った相手が閉じていると ICMP のせいで失敗することがある
                Err(e) if e.kind() == std::io::ErrorKind::ConnectionReset => continue,
                Err(e) => return Err(e),
            };
            let data = &buf[..n];
            let tx = {
                let mut r = self.routes.lock();
                let known = r.by_addr.get(&source).and_then(|u| r.by_ufrag.get(u)).map(|x| x.tx.clone());
                match known {
                    Some(tx) => Some(tx),
                    None => stun_ufrag(data).and_then(|u| {
                        let route = r.by_ufrag.get_mut(&u).filter(|x| x.addrs < MAX_ADDRS)?;
                        route.addrs += 1;
                        let tx = route.tx.clone();
                        r.by_addr.insert(source, u);
                        Some(tx)
                    }),
                }
            };
            if let Some(tx) = tx {
                // 溜まりすぎたら捨てる(そのセッションが遅れている)
                let _ = tx.try_send(Packet { source, at: Instant::now(), data: data.to_vec() });
            }
        }
    }
}

/// STUN の Binding 要求の USERNAME から、サーバー側の ufrag を取り出す
fn stun_ufrag(b: &[u8]) -> Option<String> {
    if b.len() < 20 || b[0] > 1 || b[4..8] != [0x21, 0x12, 0xa4, 0x42] {
        return None;
    }
    let m = Msg::decode(b)?;
    let u = m.text(ATTR_USERNAME)?;
    Some(u.split(':').next()?.to_string())
}

/// できごとか、次に [`Session::input`] を呼ぶ期限
#[allow(clippy::large_enum_variant)] // str0m の Event をそのまま渡す(できごとごとに箱に入れない)
pub enum Polled {
    Event(Event),
    Timeout(Instant),
}

/// 1 つの WebRTC のセッション. 落とすと振り分けから外れる
pub struct Session {
    rtc: Rtc,
    rx: mpsc::Receiver<Packet>,
    net: Arc<WebRtc>,
    ufrag: String,
    role: Role,
    /// 確認用に送信を絞る(`[webrtc] send_limit`)
    shaper: Option<Shaper>,
}

impl Session {
    pub fn rtc(&mut self) -> &mut Rtc {
        &mut self.rtc
    }

    /// 確認用: このセッションの送信を絞る(書き方は `[webrtc] send_limit`. 時刻はこれを呼んだときから)
    pub fn limit_send(&mut self, spec: &str) {
        self.shaper = Shaper::new(self.net.socket.clone(), spec);
    }

    /// 出力を処理する(送るものは送る). できごとか、次の期限を返す
    pub fn poll(&mut self) -> Result<Polled> {
        loop {
            match self.rtc.poll_output()? {
                Output::Timeout(t) => return Ok(Polled::Timeout(t)),
                Output::Transmit(t) => match &mut self.shaper {
                    Some(s) => s.send(&t.contents, t.destination),
                    // UDP の送信はふつう待たない. 詰まっていれば捨てる(再送・帯域推定に任せる)
                    None => {
                        let _ = self.net.socket.try_send_to(&t.contents, t.destination);
                    }
                },
                Output::Event(e) => return Ok(Polled::Event(e)),
            }
        }
    }

    /// パケットが届くか期限まで待って Rtc に渡す. セッションが終わっていれば false
    pub async fn input(&mut self, deadline: Instant) -> Result<bool> {
        if !self.rtc.is_alive() {
            return Ok(false);
        }
        let input = tokio::select! {
            p = self.rx.recv() => {
                let Some(p) = p else { return Ok(false) };
                let Ok(contents) = p.data.as_slice().try_into() else { return Ok(true) };
                // 宛先は候補のアドレス(str0m は候補と照らし合わせる. 0.0.0.0 で待ち受けていても、NAT の内側でも)
                let r = Receive { proto: Protocol::Udp, source: p.source, destination: self.net.public, contents };
                self.rtc.handle_input(Input::Receive(p.at, r))?;
                return Ok(self.rtc.is_alive());
            }
            _ = tokio::time::sleep_until(deadline.into()) => Input::Timeout(Instant::now()),
        };
        self.rtc.handle_input(input)?;
        Ok(self.rtc.is_alive())
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        let mut r = self.net.routes.lock();
        r.by_ufrag.remove(&self.ufrag);
        if self.role == Role::Play {
            r.viewers -= 1;
        }
        let u = &self.ufrag;
        r.by_addr.retain(|_, v| v != u);
    }
}
