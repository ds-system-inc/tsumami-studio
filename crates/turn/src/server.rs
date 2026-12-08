//! TURN サーバー(RFC 8656 の UDP の relay. クライアントとの間は UDP・TCP・TLS).
//!
//! - 認証は長期認証. 固定のユーザー名とパスワードと、共有の秘密(TURN の REST API. coturn の `use-auth-secret`)の
//!   期限付きの認証情報. nonce はサーバーの鍵で署名した時刻で、期限を過ぎたら 438 で新しいものを渡す(状態を持たない)
//! - Allocate・Refresh・CreatePermission・ChannelBind・Send / Data indication・ChannelData. STUN の Binding にも答える
//! - 上限: 割り当ての数(全体・ユーザーごと)、割り当てごとの帯域(トークンバケット)、寿命・許可・チャネルの期限
//! - 中継先の制限: ループバック・プライベートのアドレスへの中継は設定で禁止できる(サーバーの内側のネットワークを守る)
//! - 相手がこのサーバーの別の割り当て(relay どうし)なら、ソケットを通さずに直接渡す(NAT の折り返しが要らない)

use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use base64::Engine;
use parking_lot::Mutex;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpListener, UdpSocket};
use tokio::sync::mpsc;
use tokio::task::AbortHandle;
use tokio_rustls::TlsAcceptor;

use crate::proto::*;

/// 許可(CreatePermission)の寿命(RFC 8656 で固定)
const PERMISSION_LIFETIME: Duration = Duration::from_secs(300);
/// 割り当てごとの許可(相手の IP)の数の上限(会議の相手の数より十分に大きく. 認証できた人でもメモリを使い切れないように)
const MAX_PERMISSIONS: usize = 256;
/// チャネル(ChannelBind)の寿命(RFC 8656 で固定)
const CHANNEL_LIFETIME: Duration = Duration::from_secs(600);
/// 期限切れの掃除の間隔
const SWEEP_INTERVAL: Duration = Duration::from_secs(5);
/// TLS の握手の時間の上限
const TLS_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
/// TCP・TLS の接続ごとの送信待ちの数(超えたら捨てる. 遅い相手で詰まらないように)
const STREAM_QUEUE: usize = 1024;
/// TCP・TLS で割り当てのない接続が、何も送らずにいてよい時間(過ぎたら切る. 接続を開けたままにして溜める攻撃を防ぐ)
const STREAM_IDLE: Duration = Duration::from_secs(30);
const SOFTWARE: &str = "tsumami-server";

/// TURN サーバーの設定
#[derive(Debug, Clone)]
pub struct TurnServerConfig {
    pub realm: String,
    /// 固定のユーザー名 → パスワード
    pub users: HashMap<String, String>,
    /// 共有の秘密(REST API). 複数あれば、どれかで確かめられればよい(秘密を入れ替える途中のため)
    pub secrets: Vec<String>,
    /// relay のソケットを開く IP
    pub relay_ip: IpAddr,
    /// 相手に伝える relay の IP(NAT の内側で動かすとき. なければ `relay_ip`)
    pub external_ip: Option<IpAddr>,
    /// relay に使うポートの範囲
    pub port_min: u16,
    pub port_max: u16,
    /// 割り当ての数の上限(全体)
    pub max_allocations: usize,
    /// 割り当ての数の上限(ユーザー名ごと. REST の認証情報では `期限:名前` の全体で数える)
    pub max_allocations_per_user: usize,
    /// 割り当てごとの帯域の上限(ビット/秒、両方向の合計. 0 なら無制限)
    pub max_bps: u64,
    /// 割り当ての寿命の既定と上限
    pub default_lifetime: Duration,
    pub max_lifetime: Duration,
    /// nonce の期限
    pub nonce_ttl: Duration,
    /// ループバック(127.0.0.0/8・::1)への中継を許す(テスト用)
    pub allow_loopback_peers: bool,
    /// プライベートのアドレス([`PeerClass::Private`])への中継を許す(LAN で使うとき. 既定は不可. リンクローカルはいつでも不可)
    pub allow_private_peers: bool,
}

impl Default for TurnServerConfig {
    fn default() -> Self {
        TurnServerConfig {
            realm: "tsumami".into(),
            users: HashMap::new(),
            secrets: vec![],
            relay_ip: IpAddr::from([127, 0, 0, 1]),
            external_ip: None,
            port_min: 49152,
            port_max: 65535,
            max_allocations: 1000,
            max_allocations_per_user: 10,
            max_bps: 0,
            default_lifetime: Duration::from_secs(600),
            max_lifetime: Duration::from_secs(3600),
            nonce_ttl: Duration::from_secs(600),
            allow_loopback_peers: false,
            allow_private_peers: false,
        }
    }
}

/// クライアントの区別(UDP は送り元のアドレス、TCP・TLS は接続)
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct ClientKey {
    stream: bool,
    addr: SocketAddr,
}

/// クライアントへの返事の送り先
#[derive(Clone)]
enum Sink {
    Udp(Arc<UdpSocket>, SocketAddr),
    Stream(mpsc::Sender<Vec<u8>>),
}

impl Sink {
    /// 送る(待たない. 詰まっていれば捨てる)
    fn send(&self, b: Vec<u8>) {
        match self {
            Sink::Udp(s, to) => {
                let _ = s.try_send_to(&b, *to);
            }
            Sink::Stream(tx) => {
                let _ = tx.try_send(b);
            }
        }
    }

    fn is_stream(&self) -> bool {
        matches!(self, Sink::Stream(_))
    }
}

/// 帯域の上限(トークンバケット. 0.5 秒分までためられる)
struct Bucket {
    rate: f64,
    tokens: f64,
    at: Instant,
}

impl Bucket {
    fn new(bps: u64) -> Bucket {
        let rate = bps as f64 / 8.0;
        Bucket { rate, tokens: rate / 2.0, at: Instant::now() }
    }

    fn take(&mut self, n: usize) -> bool {
        if self.rate <= 0.0 {
            return true;
        }
        let now = Instant::now();
        self.tokens = (self.tokens + now.duration_since(self.at).as_secs_f64() * self.rate).min(self.rate / 2.0);
        self.at = now;
        if self.tokens >= n as f64 {
            self.tokens -= n as f64;
            true
        } else {
            false
        }
    }
}

struct AllocState {
    expires: Instant,
    perms: HashMap<IpAddr, Instant>,
    /// チャネル番号 → (相手, 期限)
    channels: HashMap<u16, (SocketAddr, Instant)>,
    bucket: Bucket,
}

impl AllocState {
    /// 相手の許可を足せるか([`MAX_PERMISSIONS`] まで. いっぱいなら期限の切れたものを消してから数える)
    fn room_for_perms(&mut self, peers: &[SocketAddr], now: Instant) -> bool {
        let new = |perms: &HashMap<IpAddr, Instant>| peers.iter().filter(|p| !perms.contains_key(&p.ip())).count();
        if self.perms.len() + new(&self.perms) <= MAX_PERMISSIONS {
            return true;
        }
        self.perms.retain(|_, t| *t > now);
        self.perms.len() + new(&self.perms) <= MAX_PERMISSIONS
    }
}

struct Allocation {
    key: ClientKey,
    user: String,
    /// この割り当てを作った Allocate の tid(送り直しに同じ返事をするため)
    tid: [u8; 12],
    relay: Arc<UdpSocket>,
    /// 相手に伝える relay のアドレス
    relayed: SocketAddr,
    sink: Sink,
    state: Mutex<AllocState>,
    task: AbortHandle,
}

impl Drop for Allocation {
    fn drop(&mut self) {
        self.task.abort();
    }
}

#[derive(Default)]
struct State {
    allocs: HashMap<ClientKey, Arc<Allocation>>,
    /// 相手に伝えた relay のアドレス → クライアント
    by_relay: HashMap<SocketAddr, ClientKey>,
}

/// 数(API の状態で見せる)
#[derive(Debug, Default)]
pub struct TurnStats {
    pub relayed_packets: AtomicU64,
    pub relayed_bytes: AtomicU64,
    /// 帯域の上限で捨てたパケット
    pub dropped_packets: AtomicU64,
}

/// 数の写し
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TurnSnapshot {
    pub allocations: usize,
    pub relayed_packets: u64,
    pub relayed_bytes: u64,
    pub dropped_packets: u64,
}

pub struct TurnServer {
    cfg: TurnServerConfig,
    nonce_key: [u8; 32],
    state: Mutex<State>,
    stats: TurnStats,
    /// 開いている TCP・TLS の接続の数
    streams: AtomicUsize,
}

/// 要求への返事の誤り(番号と理由)
type Reject = (u16, &'static str);

impl TurnServer {
    /// サーバーを作り、期限切れの掃除を始める. 受け口は [`TurnServer::serve_udp`]・[`TurnServer::serve_tcp`]
    pub fn new(cfg: TurnServerConfig) -> Arc<TurnServer> {
        let s = Arc::new(TurnServer {
            cfg,
            nonce_key: rand::random(),
            state: Mutex::default(),
            stats: TurnStats::default(),
            streams: AtomicUsize::new(0),
        });
        let weak = Arc::downgrade(&s);
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(SWEEP_INTERVAL).await;
                let Some(s) = weak.upgrade() else { break };
                s.sweep();
            }
        });
        s
    }

    pub fn config(&self) -> &TurnServerConfig {
        &self.cfg
    }

    pub fn snapshot(&self) -> TurnSnapshot {
        TurnSnapshot {
            allocations: self.state.lock().allocs.len(),
            relayed_packets: self.stats.relayed_packets.load(Ordering::Relaxed),
            relayed_bytes: self.stats.relayed_bytes.load(Ordering::Relaxed),
            dropped_packets: self.stats.dropped_packets.load(Ordering::Relaxed),
        }
    }

    /// UDP の受け口(TURN と STUN の Binding). 受信に失敗するまで戻らない
    pub async fn serve_udp(self: Arc<Self>, socket: Arc<UdpSocket>) -> std::io::Result<()> {
        let mut buf = vec![0u8; 65536];
        loop {
            let (n, from) = tsumami_rendezvous::udp::recv_from(&socket, &mut buf).await?;
            let key = ClientKey { stream: false, addr: from };
            self.handle(&buf[..n], key, &Sink::Udp(socket.clone(), from));
        }
    }

    /// TCP(`tls` があれば TLS)の受け口. 受け付けに失敗するまで戻らない
    pub async fn serve_tcp(self: Arc<Self>, listener: TcpListener, tls: Option<TlsAcceptor>) -> std::io::Result<()> {
        loop {
            let (s, from) = listener.accept().await?;
            // 接続の数の上限(割り当ての上限の 2 倍. 割り当てのない接続で溜められないように)
            if self.streams.load(Ordering::Relaxed) >= self.cfg.max_allocations.max(16) * 2 {
                tracing::debug!("TURN: 接続が多すぎるので {from} を断ります");
                continue;
            }
            let _ = s.set_nodelay(true);
            let (me, tls) = (self.clone(), tls.clone());
            tokio::spawn(async move {
                match tls {
                    Some(acc) => match tokio::time::timeout(TLS_HANDSHAKE_TIMEOUT, acc.accept(s)).await {
                        Ok(Ok(t)) => me.serve_stream(t, from).await,
                        _ => tracing::debug!("TURN: {from} との TLS の握手に失敗しました"),
                    },
                    None => me.serve_stream(s, from).await,
                }
            });
        }
    }

    /// TCP・TLS の接続 1 つ. 閉じたら割り当ても消す
    async fn serve_stream<S: AsyncRead + AsyncWrite + Send + 'static>(self: Arc<Self>, stream: S, from: SocketAddr) {
        let (mut rd, mut wr) = tokio::io::split(stream);
        let (tx, mut rx) = mpsc::channel::<Vec<u8>>(STREAM_QUEUE);
        let writer = tokio::spawn(async move {
            while let Some(b) = rx.recv().await {
                if wr.write_all(&b).await.is_err() {
                    break;
                }
            }
        });
        let key = ClientKey { stream: true, addr: from };
        let sink = Sink::Stream(tx);
        self.streams.fetch_add(1, Ordering::Relaxed);
        let mut buf: Vec<u8> = Vec::with_capacity(4096);
        let mut chunk = vec![0u8; 16384];
        'outer: loop {
            let mut start = 0;
            while let Some(r) = frame_len(&buf[start..]) {
                let Ok(n) = r else { break 'outer };
                self.handle(&buf[start..start + n], key, &sink);
                start += n;
            }
            buf.drain(..start);
            match tokio::time::timeout(STREAM_IDLE, rd.read(&mut chunk)).await {
                Ok(Ok(0) | Err(_)) => break,
                Ok(Ok(n)) => buf.extend_from_slice(&chunk[..n]),
                // 割り当てがあれば、期限まで待つ(期限切れの掃除で消えたら切る)
                Err(_) if self.alloc(&key).is_some() => {}
                Err(_) => break,
            }
        }
        self.streams.fetch_sub(1, Ordering::Relaxed);
        self.remove(&key);
        writer.abort();
    }

    /// クライアントから届いたもの 1 つを処理する
    fn handle(self: &Arc<Self>, raw: &[u8], key: ClientKey, sink: &Sink) {
        if let Some((ch, data)) = parse_channel_data(raw) {
            let Some(a) = self.alloc(&key) else { return };
            let peer = a.state.lock().channels.get(&ch).filter(|(_, t)| *t > Instant::now()).map(|(p, _)| *p);
            if let Some(peer) = peer {
                self.relay_out(&a, peer, data);
            }
            return;
        }
        let Some(m) = Msg::decode(raw) else { return };
        match (m.method, m.class) {
            (BINDING, REQUEST) => {
                if let Some(r) = tsumami_rendezvous::stun::binding_response(raw, key.addr) {
                    sink.send(r);
                }
            }
            (SEND, INDICATION) => {
                let (Some(a), Some(peer), Some(data)) =
                    (self.alloc(&key), m.addr(ATTR_XOR_PEER_ADDRESS), m.get(ATTR_DATA))
                else {
                    return;
                };
                self.relay_out(&a, peer, data);
            }
            (ALLOCATE | REFRESH | CREATE_PERMISSION | CHANNEL_BIND, REQUEST) => {
                let (user, hkey) = match self.authenticate(&m, raw, key.addr) {
                    Ok(v) => v,
                    Err(e) => return sink.send(e.encode(None)),
                };
                let reply = match m.method {
                    ALLOCATE => self.allocate(&m, &user, key, sink),
                    REFRESH => self.refresh(&m, &user, key),
                    CREATE_PERMISSION => self.create_permission(&m, &user, key),
                    _ => self.channel_bind(&m, &user, key),
                };
                let reply = reply.unwrap_or_else(|(code, reason)| {
                    Msg::new(m.method, ERROR, m.tid).with(ATTR_ERROR_CODE, error_value(code, reason))
                });
                sink.send(reply.with(ATTR_SOFTWARE, SOFTWARE).encode(Some(&hkey)));
            }
            (_, REQUEST) => {
                let e = Msg::new(m.method, ERROR, m.tid).with(ATTR_ERROR_CODE, error_value(400, "Bad Request"));
                sink.send(e.encode(None));
            }
            _ => {}
        }
    }

    // --- 認証 -------------------------------------------------------------------

    fn nonce_mac(&self, ts: u64, from: SocketAddr) -> String {
        let mac = hmac_sha1(&self.nonce_key, format!("{ts}|{}", from.ip()).as_bytes());
        mac[..8].iter().map(|b| format!("{b:02x}")).collect()
    }

    fn new_nonce(&self, from: SocketAddr) -> String {
        let ts = unix_now();
        format!("{ts:x}-{}", self.nonce_mac(ts, from))
    }

    fn nonce_ok(&self, nonce: &str, from: SocketAddr) -> bool {
        let Some((ts, mac)) = nonce.split_once('-') else { return false };
        let Ok(ts) = u64::from_str_radix(ts, 16) else { return false };
        ct_eq(self.nonce_mac(ts, from).as_bytes(), mac.as_bytes())
            && unix_now().saturating_sub(ts) < self.cfg.nonce_ttl.as_secs()
    }

    /// 長期認証の鍵の候補(固定のユーザー、または期限内の REST の認証情報)
    fn keys_for(&self, user: &str) -> Vec<Vec<u8>> {
        let realm = &self.cfg.realm;
        if let Some(p) = self.cfg.users.get(user) {
            return vec![long_term_key(user, realm, p)];
        }
        let expires = user.split(':').next().and_then(|t| t.parse::<u64>().ok());
        match expires {
            Some(t) if t >= unix_now() => self
                .cfg
                .secrets
                .iter()
                .map(|s| {
                    let pass =
                        base64::engine::general_purpose::STANDARD.encode(hmac_sha1(s.as_bytes(), user.as_bytes()));
                    long_term_key(user, realm, &pass)
                })
                .collect(),
            _ => vec![],
        }
    }

    /// 認証できたら (ユーザー名, 鍵). できなければ返す誤り(認証の付かない返事)
    fn authenticate(&self, m: &Msg, raw: &[u8], from: SocketAddr) -> Result<(String, Vec<u8>), Msg> {
        let challenge = |code: u16, reason: &str| {
            Msg::new(m.method, ERROR, m.tid)
                .with(ATTR_ERROR_CODE, error_value(code, reason))
                .with(ATTR_REALM, self.cfg.realm.as_bytes())
                .with(ATTR_NONCE, self.new_nonce(from).into_bytes())
                .with(ATTR_SOFTWARE, SOFTWARE)
        };
        if m.get(ATTR_MESSAGE_INTEGRITY).is_none() {
            return Err(challenge(401, "Unauthorized"));
        }
        let (Some(user), Some(nonce)) = (m.text(ATTR_USERNAME), m.text(ATTR_NONCE)) else {
            return Err(Msg::new(m.method, ERROR, m.tid).with(ATTR_ERROR_CODE, error_value(400, "Bad Request")));
        };
        if !self.nonce_ok(&nonce, from) {
            return Err(challenge(438, "Stale Nonce"));
        }
        if m.text(ATTR_REALM).as_deref() != Some(self.cfg.realm.as_str()) {
            return Err(challenge(401, "Unauthorized"));
        }
        match self.keys_for(&user).into_iter().find(|k| check_integrity(raw, k)) {
            Some(k) => Ok((user, k)),
            None => {
                tracing::debug!("TURN: {from} の認証に失敗しました(ユーザー名 {user})");
                Err(challenge(401, "Unauthorized"))
            }
        }
    }

    // --- 要求 -------------------------------------------------------------------

    fn alloc(&self, key: &ClientKey) -> Option<Arc<Allocation>> {
        self.state.lock().allocs.get(key).cloned()
    }

    /// この要求の割り当て(なければ 437、ユーザーが違えば 441)
    fn own_alloc(&self, key: &ClientKey, user: &str) -> Result<Arc<Allocation>, Reject> {
        let a = self.alloc(key).ok_or((437, "Allocation Mismatch"))?;
        if a.user != user {
            return Err((441, "Wrong Credentials"));
        }
        Ok(a)
    }

    fn lifetime(&self, m: &Msg) -> Duration {
        m.lifetime()
            .unwrap_or(self.cfg.default_lifetime)
            .clamp(self.cfg.default_lifetime.min(self.cfg.max_lifetime), self.cfg.max_lifetime)
    }

    fn allocate(self: &Arc<Self>, m: &Msg, user: &str, key: ClientKey, sink: &Sink) -> Result<Msg, Reject> {
        let success = |a: &Allocation, lifetime: Duration| {
            Msg::new(ALLOCATE, SUCCESS, m.tid)
                .with_addr(ATTR_XOR_RELAYED_ADDRESS, a.relayed)
                .with_addr(ATTR_XOR_MAPPED_ADDRESS, key.addr)
                .with(ATTR_LIFETIME, (lifetime.as_secs() as u32).to_be_bytes().to_vec())
        };
        if let Some(a) = self.alloc(&key) {
            // 同じ要求の送り直しなら同じ返事
            if a.tid == m.tid && a.user == user {
                let left = a.state.lock().expires.saturating_duration_since(Instant::now());
                return Ok(success(&a, left));
            }
            return Err((437, "Allocation Mismatch"));
        }
        match m.get(ATTR_REQUESTED_TRANSPORT) {
            None => return Err((400, "Bad Request")),
            Some(v) if v.first() != Some(&17) => return Err((442, "Unsupported Transport Protocol")),
            _ => {}
        }
        {
            let g = self.state.lock();
            if g.allocs.len() >= self.cfg.max_allocations {
                return Err((508, "Insufficient Capacity"));
            }
            if g.allocs.values().filter(|a| a.user == user).count() >= self.cfg.max_allocations_per_user {
                return Err((486, "Allocation Quota Reached"));
            }
        }
        let relay = Arc::new(self.bind_relay().ok_or((508, "Insufficient Capacity"))?);
        let port = relay.local_addr().map_err(|_| (508, "Insufficient Capacity"))?.port();
        let relayed = SocketAddr::new(self.cfg.external_ip.unwrap_or(self.cfg.relay_ip), port);
        let lifetime = self.lifetime(m);
        let a = Arc::new_cyclic(|weak: &Weak<Allocation>| {
            let task = tokio::spawn(relay_loop(self.clone(), weak.clone(), relay.clone())).abort_handle();
            Allocation {
                key,
                user: user.to_string(),
                tid: m.tid,
                relay,
                relayed,
                sink: sink.clone(),
                state: Mutex::new(AllocState {
                    expires: Instant::now() + lifetime,
                    perms: HashMap::new(),
                    channels: HashMap::new(),
                    bucket: Bucket::new(self.cfg.max_bps),
                }),
                task,
            }
        });
        {
            let mut g = self.state.lock();
            g.by_relay.insert(relayed, key);
            g.allocs.insert(key, a.clone());
        }
        tracing::info!("TURN: {} ({user}) に relay {relayed} を割り当てました", key.addr);
        Ok(success(&a, lifetime))
    }

    fn bind_relay(&self) -> Option<UdpSocket> {
        let (lo, hi) = (self.cfg.port_min.min(self.cfg.port_max), self.cfg.port_max.max(self.cfg.port_min));
        for _ in 0..64 {
            let port = if lo == 0 { 0 } else { rand::Rng::gen_range(&mut rand::thread_rng(), lo..=hi) };
            if let Ok(s) = std::net::UdpSocket::bind(SocketAddr::new(self.cfg.relay_ip, port)) {
                s.set_nonblocking(true).ok()?;
                return UdpSocket::from_std(s).ok();
            }
        }
        tracing::warn!("TURN: relay のポートを開けません({}:{lo}-{hi})", self.cfg.relay_ip);
        None
    }

    fn refresh(&self, m: &Msg, user: &str, key: ClientKey) -> Result<Msg, Reject> {
        let a = self.own_alloc(&key, user)?;
        let lifetime = if m.lifetime() == Some(Duration::ZERO) {
            self.remove(&key);
            Duration::ZERO
        } else {
            let l = self.lifetime(m);
            a.state.lock().expires = Instant::now() + l;
            l
        };
        Ok(Msg::new(REFRESH, SUCCESS, m.tid).with(ATTR_LIFETIME, (lifetime.as_secs() as u32).to_be_bytes().to_vec()))
    }

    fn create_permission(&self, m: &Msg, user: &str, key: ClientKey) -> Result<Msg, Reject> {
        let a = self.own_alloc(&key, user)?;
        let peers: Vec<SocketAddr> = m
            .attrs
            .iter()
            .filter(|(t, _)| *t == ATTR_XOR_PEER_ADDRESS)
            .filter_map(|(_, v)| decode_xor_addr(v, &m.tid))
            .collect();
        if peers.is_empty() {
            return Err((400, "Bad Request"));
        }
        if !peers.iter().all(|p| self.peer_allowed(p.ip())) {
            return Err((403, "Forbidden"));
        }
        let now = Instant::now();
        let until = now + PERMISSION_LIFETIME;
        let mut st = a.state.lock();
        if !st.room_for_perms(&peers, now) {
            return Err((508, "Insufficient Capacity"));
        }
        for p in peers {
            st.perms.insert(p.ip(), until);
        }
        Ok(Msg::new(CREATE_PERMISSION, SUCCESS, m.tid))
    }

    fn channel_bind(&self, m: &Msg, user: &str, key: ClientKey) -> Result<Msg, Reject> {
        let a = self.own_alloc(&key, user)?;
        let ch = m.get(ATTR_CHANNEL_NUMBER).filter(|v| v.len() >= 2).map(|v| u16::from_be_bytes([v[0], v[1]]));
        let (Some(ch), Some(peer)) = (ch, m.addr(ATTR_XOR_PEER_ADDRESS)) else { return Err((400, "Bad Request")) };
        if !(0x4000..=0x4FFF).contains(&ch) {
            return Err((400, "Bad Request"));
        }
        if !self.peer_allowed(peer.ip()) {
            return Err((403, "Forbidden"));
        }
        let now = Instant::now();
        let mut st = a.state.lock();
        // 同じ番号を別の相手に、同じ相手を別の番号に結び付けることはできない
        let conflict = st.channels.iter().any(|(c, (p, t))| *t > now && ((*c == ch) != (*p == peer)));
        if conflict {
            return Err((400, "Bad Request"));
        }
        if !st.room_for_perms(&[peer], now) {
            return Err((508, "Insufficient Capacity"));
        }
        st.channels.insert(ch, (peer, now + CHANNEL_LIFETIME));
        st.perms.insert(peer.ip(), now + PERMISSION_LIFETIME);
        Ok(Msg::new(CHANNEL_BIND, SUCCESS, m.tid))
    }

    /// このサーバーの relay の IP か(relay どうしの中継)
    fn is_own_ip(&self, ip: IpAddr) -> bool {
        let ip = ip.to_canonical();
        ip == self.cfg.external_ip.unwrap_or(self.cfg.relay_ip).to_canonical() || ip == self.cfg.relay_ip.to_canonical()
    }

    /// 中継してよい相手か(許可・チャネルを作るとき). このサーバーの IP は、relay のポートにだけ送る([`Self::relay_out`])
    fn peer_allowed(&self, ip: IpAddr) -> bool {
        if self.is_own_ip(ip) {
            return true;
        }
        match peer_class(ip) {
            PeerClass::Public => true,
            PeerClass::Private => self.cfg.allow_private_peers,
            PeerClass::Loopback => self.cfg.allow_loopback_peers,
            PeerClass::Forbidden => false,
        }
    }

    // --- 中継 -------------------------------------------------------------------

    /// クライアント → 相手
    fn relay_out(self: &Arc<Self>, a: &Arc<Allocation>, peer: SocketAddr, data: &[u8]) {
        {
            // 許可と帯域を 1 回のロックで確かめる
            let mut st = a.state.lock();
            if st.perms.get(&peer.ip()).is_none_or(|t| *t <= Instant::now()) {
                return;
            }
            if !st.bucket.take(data.len()) {
                self.stats.dropped_packets.fetch_add(1, Ordering::Relaxed);
                return;
            }
        }
        // 相手がこのサーバーの別の割り当てなら、直接渡す
        let target = {
            let g = self.state.lock();
            g.by_relay.get(&peer).and_then(|k| g.allocs.get(k)).cloned()
        };
        match target {
            Some(t) => self.deliver(&t, a.relayed, data),
            // このサーバーの IP の relay でないポート(STUN・WebRTC・DNS など、このサーバーで動いているもの)には送らない
            None if self.is_own_ip(peer.ip()) && !(peer.ip().is_loopback() && self.cfg.allow_loopback_peers) => {}
            None => {
                let _ = a.relay.try_send_to(data, peer);
                self.count(data.len());
            }
        }
    }

    /// 相手 → クライアント(Data indication か、チャネルがあれば ChannelData)
    fn deliver(&self, a: &Allocation, peer: SocketAddr, data: &[u8]) {
        let ch = {
            let mut st = a.state.lock();
            let now = Instant::now();
            if st.perms.get(&peer.ip()).is_none_or(|t| *t <= now) {
                return;
            }
            if !st.bucket.take(data.len()) {
                self.stats.dropped_packets.fetch_add(1, Ordering::Relaxed);
                return;
            }
            st.channels.iter().find(|(_, (p, t))| *p == peer && *t > now).map(|(c, _)| *c)
        };
        let msg = match ch {
            Some(c) => channel_data(c, data, a.sink.is_stream()),
            None => Msg::new(DATA, INDICATION, rand::random())
                .with_addr(ATTR_XOR_PEER_ADDRESS, peer)
                .with(ATTR_DATA, data)
                .encode(None),
        };
        a.sink.send(msg);
        self.count(data.len());
    }

    fn count(&self, n: usize) {
        self.stats.relayed_packets.fetch_add(1, Ordering::Relaxed);
        self.stats.relayed_bytes.fetch_add(n as u64, Ordering::Relaxed);
    }

    // --- 後始末 -----------------------------------------------------------------

    fn remove(&self, key: &ClientKey) {
        let mut g = self.state.lock();
        if let Some(a) = g.allocs.remove(key) {
            g.by_relay.remove(&a.relayed);
            tracing::info!("TURN: {} の relay {} を解放しました", a.key.addr, a.relayed);
        }
    }

    /// 期限の切れた割り当て・許可・チャネルを消す
    fn sweep(&self) {
        let now = Instant::now();
        let expired: Vec<ClientKey> = {
            let g = self.state.lock();
            for a in g.allocs.values() {
                let mut st = a.state.lock();
                st.perms.retain(|_, t| *t > now);
                st.channels.retain(|_, (_, t)| *t > now);
            }
            g.allocs.iter().filter(|(_, a)| a.state.lock().expires <= now).map(|(k, _)| *k).collect()
        };
        for k in expired {
            self.remove(&k);
        }
    }
}

/// relay のソケットに相手から届いたものを、クライアントに渡す
async fn relay_loop(server: Arc<TurnServer>, alloc: Weak<Allocation>, relay: Arc<UdpSocket>) {
    let mut buf = vec![0u8; 65536];
    while let Ok((n, peer)) = tsumami_rendezvous::udp::recv_from(&relay, &mut buf).await {
        let Some(a) = alloc.upgrade() else { break };
        server.deliver(&a, peer, &buf[..n]);
    }
}

/// 中継先のアドレスの分類
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PeerClass {
    /// インターネット
    Public,
    /// プライベート(10/8・172.16/12・192.168/16・100.64/10(CGNAT)・192.0.0/24・198.18/15・fc00::/7). `allow_private_peers`
    Private,
    /// ループバック(127/8・::1). `allow_loopback_peers`
    Loopback,
    /// いつでも不可: 0.0.0.0/8・リンクローカル(169.254/16. クラウドのメタデータ 169.254.169.254 を含む)・fe80::/10・
    /// サイトローカル fec0::/10・マルチキャスト・ブロードキャスト・240/4(予約)
    Forbidden,
}

/// 中継先のアドレスを分類する. IPv6 に埋め込んだ IPv4(`::ffff:a.b.c.d`・`::a.b.c.d`・NAT64 `64:ff9b::/96`・6to4 `2002::/16`)は
/// 中の IPv4 で決める(`::ffff:169.254.169.254` などで制限をすり抜けられないように)
fn peer_class(ip: IpAddr) -> PeerClass {
    let v4 = match ip {
        IpAddr::V4(v) => v,
        IpAddr::V6(v) => {
            let s = v.segments();
            let o = v.octets();
            let embedded = if let Some(m) = v.to_ipv4_mapped() {
                Some(m)
            } else if s[..6] == [0; 6] && !v.is_unspecified() && !v.is_loopback() {
                // IPv4 互換(非推奨の ::a.b.c.d)
                Some(std::net::Ipv4Addr::new(o[12], o[13], o[14], o[15]))
            } else if s[..6] == [0x64, 0xff9b, 0, 0, 0, 0] {
                Some(std::net::Ipv4Addr::new(o[12], o[13], o[14], o[15]))
            } else if s[0] == 0x2002 {
                Some(std::net::Ipv4Addr::new(o[2], o[3], o[4], o[5]))
            } else {
                None
            };
            if let Some(e) = embedded {
                return peer_class(IpAddr::V4(e));
            }
            return if v.is_loopback() {
                PeerClass::Loopback
            } else if v.is_unspecified() || v.is_multicast() || (s[0] & 0xFFC0) == 0xFE80 || (s[0] & 0xFFC0) == 0xFEC0 {
                PeerClass::Forbidden
            } else if (s[0] & 0xFE00) == 0xFC00 {
                PeerClass::Private
            } else {
                PeerClass::Public
            };
        }
    };
    let o = v4.octets();
    if v4.is_loopback() {
        PeerClass::Loopback
    } else if o[0] == 0 || v4.is_link_local() || v4.is_multicast() || v4.is_broadcast() || o[0] >= 240 {
        PeerClass::Forbidden
    } else if v4.is_private()
        || (o[0] == 100 && o[1] & 0xC0 == 64)
        || (o[0] == 192 && o[1] == 0 && o[2] == 0)
        || (o[0] == 198 && o[1] & 0xFE == 18)
    {
        PeerClass::Private
    } else {
        PeerClass::Public
    }
}

fn unix_now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 認証を付けて要求を送り、返事を待つ(テスト用の最小のクライアント)
    struct Client {
        sock: UdpSocket,
        server: SocketAddr,
        user: String,
        key: Vec<u8>,
        nonce: String,
        realm: String,
    }

    impl Client {
        async fn new(server: SocketAddr, user: &str, pass: &str) -> Client {
            let sock = UdpSocket::bind("127.0.0.1:0").await.unwrap();
            let mut c =
                Client { sock, server, user: user.into(), key: vec![], nonce: String::new(), realm: String::new() };
            // 認証なしで送って realm と nonce をもらう
            let r = c.raw(Msg::new(ALLOCATE, REQUEST, rand::random()), None).await;
            assert_eq!(r.error_code(), Some(401));
            c.realm = r.text(ATTR_REALM).unwrap();
            c.nonce = r.text(ATTR_NONCE).unwrap();
            c.key = long_term_key(user, &c.realm, pass);
            c
        }

        async fn raw(&self, m: Msg, key: Option<&[u8]>) -> Msg {
            self.sock.send_to(&m.encode(key), self.server).await.unwrap();
            let mut b = vec![0u8; 2000];
            loop {
                let (n, _) =
                    tokio::time::timeout(Duration::from_secs(2), self.sock.recv_from(&mut b)).await.unwrap().unwrap();
                let r = Msg::decode(&b[..n]).unwrap();
                if r.tid == m.tid {
                    return r;
                }
            }
        }

        async fn req(&self, m: Msg) -> Msg {
            let m = m
                .with(ATTR_USERNAME, self.user.as_bytes())
                .with(ATTR_REALM, self.realm.as_bytes())
                .with(ATTR_NONCE, self.nonce.as_bytes());
            let key = self.key.clone();
            self.raw(m, Some(&key)).await
        }

        async fn allocate(&self) -> Msg {
            self.req(Msg::new(ALLOCATE, REQUEST, rand::random()).with(ATTR_REQUESTED_TRANSPORT, vec![17, 0, 0, 0]))
                .await
        }
    }

    async fn start(cfg: TurnServerConfig) -> (Arc<TurnServer>, SocketAddr) {
        let s = TurnServer::new(cfg);
        let sock = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
        let addr = sock.local_addr().unwrap();
        tokio::spawn(s.clone().serve_udp(sock));
        (s, addr)
    }

    fn cfg() -> TurnServerConfig {
        TurnServerConfig {
            users: [("alice".to_string(), "pw".to_string())].into(),
            secrets: vec!["old".into(), "new".into()],
            allow_loopback_peers: true,
            port_min: 0,
            port_max: 0,
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn allocate_relay_to_outside_peer_and_channel() {
        let (s, addr) = start(cfg()).await;
        let c = Client::new(addr, "alice", "pw").await;
        let r = c.allocate().await;
        assert_eq!(r.class, SUCCESS, "{:?}", r.error_code());
        let relayed = r.addr(ATTR_XOR_RELAYED_ADDRESS).unwrap();
        assert_eq!(r.addr(ATTR_XOR_MAPPED_ADDRESS), Some(c.sock.local_addr().unwrap()));
        // 外の相手(普通の UDP ソケット)
        let peer = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let peer_addr = peer.local_addr().unwrap();
        // 許可がないと届かない
        peer.send_to(b"early", relayed).await.unwrap();
        let p = c
            .req(Msg::new(CREATE_PERMISSION, REQUEST, rand::random()).with_addr(ATTR_XOR_PEER_ADDRESS, peer_addr))
            .await;
        assert_eq!(p.class, SUCCESS);
        // クライアント → 相手(Send indication)
        let send = Msg::new(SEND, INDICATION, rand::random())
            .with_addr(ATTR_XOR_PEER_ADDRESS, peer_addr)
            .with(ATTR_DATA, b"hello".to_vec());
        c.sock.send_to(&send.encode(None), addr).await.unwrap();
        let mut b = vec![0u8; 2000];
        let (n, from) = tokio::time::timeout(Duration::from_secs(2), peer.recv_from(&mut b)).await.unwrap().unwrap();
        assert_eq!((&b[..n], from), (&b"hello"[..], relayed));
        // 相手 → クライアント(Data indication). 許可の前に送った "early" は届かない
        peer.send_to(b"back", relayed).await.unwrap();
        let (n, _) = tokio::time::timeout(Duration::from_secs(2), c.sock.recv_from(&mut b)).await.unwrap().unwrap();
        let d = Msg::decode(&b[..n]).unwrap();
        assert_eq!((d.method, d.class), (DATA, INDICATION));
        assert_eq!(d.get(ATTR_DATA), Some(&b"back"[..]));
        // ChannelBind の後は ChannelData
        let cb = c
            .req(
                Msg::new(CHANNEL_BIND, REQUEST, rand::random())
                    .with(ATTR_CHANNEL_NUMBER, vec![0x40, 0x01, 0, 0])
                    .with_addr(ATTR_XOR_PEER_ADDRESS, peer_addr),
            )
            .await;
        assert_eq!(cb.class, SUCCESS);
        c.sock.send_to(&channel_data(0x4001, b"via-channel", false), addr).await.unwrap();
        let (n, _) = tokio::time::timeout(Duration::from_secs(2), peer.recv_from(&mut b)).await.unwrap().unwrap();
        assert_eq!(&b[..n], b"via-channel");
        peer.send_to(b"ch-back", relayed).await.unwrap();
        let (n, _) = tokio::time::timeout(Duration::from_secs(2), c.sock.recv_from(&mut b)).await.unwrap().unwrap();
        assert_eq!(parse_channel_data(&b[..n]), Some((0x4001, &b"ch-back"[..])));
        // 別の相手に同じ番号は使えない
        let other: SocketAddr = "127.0.0.1:9".parse().unwrap();
        let bad = c
            .req(
                Msg::new(CHANNEL_BIND, REQUEST, rand::random())
                    .with(ATTR_CHANNEL_NUMBER, vec![0x40, 0x01, 0, 0])
                    .with_addr(ATTR_XOR_PEER_ADDRESS, other),
            )
            .await;
        assert_eq!(bad.error_code(), Some(400));
        assert_eq!(s.snapshot().allocations, 1);
        assert!(s.snapshot().relayed_packets >= 4);
        // 寿命 0 の Refresh で解放
        let r =
            c.req(Msg::new(REFRESH, REQUEST, rand::random()).with(ATTR_LIFETIME, 0u32.to_be_bytes().to_vec())).await;
        assert_eq!(r.class, SUCCESS);
        assert_eq!(s.snapshot().allocations, 0);
    }

    #[tokio::test]
    async fn auth_quota_and_policy() {
        let (_, addr) =
            start(TurnServerConfig { max_allocations_per_user: 1, allow_loopback_peers: false, ..cfg() }).await;
        // パスワード違い
        let c = Client::new(addr, "alice", "wrong").await;
        assert_eq!(c.allocate().await.error_code(), Some(401));
        // nonce が違えば 438
        let mut c = Client::new(addr, "alice", "pw").await;
        let good = std::mem::replace(&mut c.nonce, "0-0000".into());
        assert_eq!(c.allocate().await.error_code(), Some(438));
        c.nonce = good;
        let r = c.allocate().await;
        assert_eq!(r.class, SUCCESS);
        // ループバックへの中継は禁止(このサーバーの relay は別)
        let p = c
            .req(
                Msg::new(CREATE_PERMISSION, REQUEST, rand::random())
                    .with_addr(ATTR_XOR_PEER_ADDRESS, "127.0.0.2:5000".parse().unwrap()),
            )
            .await;
        assert_eq!(p.error_code(), Some(403));
        let own = r.addr(ATTR_XOR_RELAYED_ADDRESS).unwrap();
        let p = c.req(Msg::new(CREATE_PERMISSION, REQUEST, rand::random()).with_addr(ATTR_XOR_PEER_ADDRESS, own)).await;
        assert_eq!(p.class, SUCCESS);
        // 同じユーザーの 2 つ目は上限
        let c2 = Client::new(addr, "alice", "pw").await;
        assert_eq!(c2.allocate().await.error_code(), Some(486));
        // REST の認証情報(秘密を入れ替え中: 古い秘密でも新しい秘密でもよい). 期限切れは断る
        for secret in ["old", "new"] {
            let (u, p) = rest_credentials(secret, secret, SystemTime::now() + Duration::from_secs(60));
            let c = Client::new(addr, &u, &p).await;
            assert_eq!(c.allocate().await.class, SUCCESS, "{secret}");
        }
        let (u, p) = rest_credentials("new", "y", SystemTime::now() - Duration::from_secs(1));
        assert_eq!(Client::new(addr, &u, &p).await.allocate().await.error_code(), Some(401));
        let (u, p) = rest_credentials("other", "z", SystemTime::now() + Duration::from_secs(60));
        assert_eq!(Client::new(addr, &u, &p).await.allocate().await.error_code(), Some(401));
        // 既定ではプライベート・リンクローカル(クラウドのメタデータ)・IPv6 に埋め込んだものも不可
        for peer in
            ["10.0.0.1:53", "169.254.169.254:80", "[::ffff:169.254.169.254]:80", "[::ffff:10.0.0.1]:53", "0.1.2.3:9"]
        {
            let p = c
                .req(
                    Msg::new(CREATE_PERMISSION, REQUEST, rand::random())
                        .with_addr(ATTR_XOR_PEER_ADDRESS, peer.parse().unwrap()),
                )
                .await;
            assert_eq!(p.error_code(), Some(403), "{peer}");
        }
    }

    /// このサーバーの IP へは relay のポートにだけ送れる(このサーバーのほかの UDP のサービスには送らない)
    #[tokio::test]
    async fn own_ip_only_to_relays() {
        let (_, addr) = start(TurnServerConfig { allow_loopback_peers: false, ..cfg() }).await;
        let c = Client::new(addr, "alice", "pw").await;
        assert_eq!(c.allocate().await.class, SUCCESS);
        // このサーバーの別のサービスのつもりの UDP(relay ではない)
        let svc = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let svc_addr = svc.local_addr().unwrap();
        let p = c
            .req(Msg::new(CREATE_PERMISSION, REQUEST, rand::random()).with_addr(ATTR_XOR_PEER_ADDRESS, svc_addr))
            .await;
        assert_eq!(p.class, SUCCESS);
        let send = Msg::new(SEND, INDICATION, rand::random())
            .with_addr(ATTR_XOR_PEER_ADDRESS, svc_addr)
            .with(ATTR_DATA, b"probe".to_vec());
        c.sock.send_to(&send.encode(None), addr).await.unwrap();
        let mut b = [0u8; 64];
        assert!(tokio::time::timeout(Duration::from_millis(300), svc.recv_from(&mut b)).await.is_err());
    }

    #[test]
    fn peer_classes() {
        let c = |s: &str| peer_class(s.parse().unwrap());
        for s in ["8.8.8.8", "2001:4860::8888", "[::ffff:8.8.8.8]", "64:ff9b::808:808", "2002:808:808::1"] {
            assert_eq!(c(s.trim_matches(['[', ']'])), PeerClass::Public, "{s}");
        }
        for s in [
            "10.1.2.3",
            "172.16.0.1",
            "192.168.1.1",
            "100.64.0.1",
            "192.0.0.10",
            "198.18.0.1",
            "fd00:ec2::254",
            "::ffff:192.168.0.1",
            "2002:c0a8:101::1",
            "64:ff9b::a00:1",
        ] {
            assert_eq!(c(s), PeerClass::Private, "{s}");
        }
        for s in ["127.0.0.1", "::1", "::ffff:127.0.0.1"] {
            assert_eq!(c(s), PeerClass::Loopback, "{s}");
        }
        for s in [
            "0.0.0.0",
            "0.1.2.3",
            "169.254.169.254",
            "::ffff:169.254.169.254",
            "::a9fe:a9fe",
            "224.0.0.1",
            "255.255.255.255",
            "240.0.0.1",
            "fe80::1",
            "fec0::1",
            "ff02::1",
            "::",
        ] {
            assert_eq!(c(s), PeerClass::Forbidden, "{s}");
        }
    }

    #[test]
    fn permissions_are_capped() {
        let now = Instant::now();
        let mut st =
            AllocState { expires: now, perms: HashMap::new(), channels: HashMap::new(), bucket: Bucket::new(0) };
        let addr = |i: usize| SocketAddr::from(([203, 0, (i >> 8) as u8, i as u8], 9));
        for i in 0..MAX_PERMISSIONS {
            assert!(st.room_for_perms(&[addr(i)], now));
            st.perms.insert(addr(i).ip(), now + PERMISSION_LIFETIME);
        }
        assert!(!st.room_for_perms(&[addr(MAX_PERMISSIONS)], now));
        // すでにある相手の更新はできる. 期限が切れた分は空く
        assert!(st.room_for_perms(&[addr(0)], now));
        st.perms.insert(addr(1).ip(), now);
        assert!(st.room_for_perms(&[addr(MAX_PERMISSIONS)], now));
    }

    #[test]
    fn bucket_limits_rate() {
        let mut b = Bucket::new(80_000); // 10KB/秒、ためられるのは 5KB
        assert!(b.take(4000));
        assert!(!b.take(2000));
        assert!(Bucket::new(0).take(1_000_000));
    }
}
