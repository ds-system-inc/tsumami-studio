//! TURN クライアント(RFC 5766 / 8656 の relay(UDP)を取る最小限. TURN サーバーとの間は UDP・TCP・TLS).
//!
//! str0m は TURN クライアントを持たないので、ここで relay のアドレスを取り(Allocate)、
//! str0m には relay の候補として渡す. str0m が relay の候補から送るパケットは Send indication で包んで
//! TURN サーバーに送り、TURN サーバーから届く Data indication は中身を取り出して str0m に渡す.
//!
//! - 認証は長期認証(USERNAME・REALM・NONCE・MESSAGE-INTEGRITY. 鍵は MD5(ユーザー名:realm:パスワード)).
//!   共有の秘密(TURN の REST API. coturn の `use-auth-secret`)なら、期限付きのユーザー名とパスワードを作って使う
//! - 相手の IP ごとに CreatePermission をする(4 分ごとに更新). 割り当ては寿命の半分で Refresh する
//! - ChannelBind は使わない(Send / Data indication だけ)
//! - TURN サーバーとの間: `turn:`(UDP. P2P と同じソケット)、`turn:...?transport=tcp`(TCP)、`turns:`(TLS over TCP).
//!   TCP・TLS では、メッセージの区切りを STUN のヘッダー(ChannelData は 4 バイトのヘッダー)の長さで決める(RFC 8656 の 11.5)
//!
//! メッセージの組み立て・読み取りと認証の計算は、補助サーバーの TURN サーバーと共有する(`tsumami-turn` の `proto`).
//!
//! [`TurnClient`] は送受信をしない(sans-IO). 送るものは [`TurnClient::poll_transmit`] で取り出し、
//! [`TurnClient::flush`] で TURN サーバーに送る.

use std::collections::{HashMap, HashSet};
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpStream, UdpSocket};
use tokio::sync::mpsc;
pub use tsumami_turn::proto::*;

/// TURN サーバーの設定(`profile.json` の `turn`)
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TurnConfig {
    /// `turn:ホスト:ポート`(UDP. ポートを省くと 3478)・`turn:ホスト:ポート?transport=tcp`(TCP)・`turns:ホスト:ポート`(TLS. 省くと 5349)
    pub url: String,
    pub username: String,
    pub credential: String,
    /// 共有の秘密(TURN の REST API. coturn の `static-auth-secret`). あれば `username`・`credential` の代わりに、
    /// 期限付きの認証情報をその都度作る
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub secret: String,
    /// TURN だけを使う(相手に自分の IP アドレスを見せない. 遅延は増える)
    #[serde(default)]
    pub relay_only: bool,
    /// ホストのとき、参加者にこの TURN サーバーを使わせる(認証できた参加者に、ランデブーの経路で渡す)
    #[serde(default)]
    pub share: bool,
}

/// 共有の秘密から作る認証情報の期限
pub const REST_TTL: Duration = Duration::from_secs(24 * 60 * 60);

impl TurnConfig {
    /// URL を読んで、TURN サーバーのアドレスを調べる
    pub async fn resolve(&self) -> Result<SocketAddr> {
        let u = parse_url(&self.url)?;
        tokio::net::lookup_host((u.host.as_str(), u.port))
            .await
            .with_context(|| format!("TURN サーバー {} のアドレスを調べられません", u.host))?
            .find(|a| a.is_ipv4())
            .with_context(|| format!("TURN サーバー {} の IPv4 アドレスがありません", u.host))
    }

    /// 認証に使うユーザー名とパスワード. 共有の秘密があれば `name` の期限付きの認証情報を作る
    pub fn credentials(&self, name: &str) -> (String, String) {
        if self.secret.is_empty() {
            (self.username.clone(), self.credential.clone())
        } else {
            rest_credentials(&self.secret, name, SystemTime::now() + REST_TTL)
        }
    }

    /// 参加者 `user` に渡す設定(共有の秘密は渡さず、期限付きの認証情報にする)
    pub fn grant(&self, user: &str) -> tsumami_protocol::TurnServer {
        let (username, credential) = self.credentials(user);
        tsumami_protocol::TurnServer { url: self.url.clone(), username, credential }
    }

    /// ホストから渡された設定
    pub fn from_host(t: tsumami_protocol::TurnServer) -> TurnConfig {
        TurnConfig { url: t.url, username: t.username, credential: t.credential, ..Default::default() }
    }
}

/// TURN サーバーとの間のトランスポート
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Transport {
    Udp,
    Tcp,
    Tls,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TurnUrl {
    pub host: String,
    pub port: u16,
    pub transport: Transport,
}

/// `turn:host:port[?transport=udp|tcp]`・`turns:host:port` を読む
pub fn parse_url(url: &str) -> Result<TurnUrl> {
    let url = url.trim();
    let (rest, tls) = if let Some(r) = url.strip_prefix("turn:") {
        (r, false)
    } else if let Some(r) = url.strip_prefix("turns:") {
        (r, true)
    } else {
        bail!("TURN の URL は turn: か turns: で始めてください: {url}");
    };
    let (hostport, query) = rest.split_once('?').unwrap_or((rest, ""));
    let mut transport = if tls { Transport::Tls } else { Transport::Udp };
    for q in query.split('&').filter(|q| !q.is_empty()) {
        match q.to_ascii_lowercase().as_str() {
            "transport=udp" if !tls => {}
            "transport=tcp" if !tls => transport = Transport::Tcp,
            "transport=tcp" => {}
            _ => bail!("TURN の URL の指定に対応していません: {q}(turns: は TCP の上の TLS だけ)"),
        }
    }
    let hostport = hostport.trim_start_matches("//");
    // [IPv6]:port / host:port / host
    let (host, port) = if let Some(r) = hostport.strip_prefix('[') {
        let (h, p) = r.split_once(']').context("TURN の URL が不正です")?;
        (h.to_string(), p.strip_prefix(':'))
    } else {
        match hostport.rsplit_once(':') {
            Some((h, p)) => (h.to_string(), Some(p)),
            None => (hostport.to_string(), None),
        }
    };
    if host.is_empty() {
        bail!("TURN の URL にホストがありません");
    }
    let port = match port {
        Some(p) => p.parse().context("TURN の URL のポートが不正です")?,
        None if tls => 5349,
        None => 3478,
    };
    Ok(TurnUrl { host, port, transport })
}

/// REQUESTED-TRANSPORT: UDP
fn udp_transport() -> Vec<u8> {
    vec![17, 0, 0, 0]
}

// --- クライアント ---------------------------------------------------------------

/// 許可(CreatePermission)の更新の間隔. 許可の寿命は 5 分
const PERMISSION_REFRESH: Duration = Duration::from_secs(240);
/// 割り当ての寿命として求める長さ
const LIFETIME: u32 = 600;

#[derive(Debug, Clone)]
enum Pending {
    Refresh(u32),
    Permission(IpAddr),
}

/// TURN サーバーから届いたものの扱い
#[derive(Debug, PartialEq, Eq)]
pub enum TurnInput {
    /// 相手から relay 経由で届いたデータ
    Data { peer: SocketAddr, data: Vec<u8> },
    /// TURN の応答など(処理済み)
    Consumed,
}

pub struct TurnClient {
    pub server: SocketAddr,
    pub transport: Transport,
    /// relay のアドレス(相手に伝える候補)
    pub relayed: SocketAddr,
    /// TURN サーバーから見た自分のアドレス(UDP のときだけ. TCP・TLS では P2P の UDP とは別のアドレスになる)
    pub mapped: Option<SocketAddr>,
    username: String,
    realm: String,
    nonce: String,
    key: Vec<u8>,
    refresh_at: Instant,
    /// 相手の IP → 次に許可を更新する時刻
    permissions: HashMap<IpAddr, Instant>,
    /// サーバーが許可を断った(403)相手の IP. 公開のサーバーはプライベートな IP への中継を断るので、
    /// 相手のホストの候補に送るたびに許可を求め直さない
    denied: HashSet<IpAddr>,
    pending: HashMap<[u8; 12], Pending>,
    outbox: Vec<Vec<u8>>,
    /// TCP・TLS の接続(送るもの)
    stream_tx: Option<mpsc::UnboundedSender<Vec<u8>>>,
    /// TCP・TLS の接続(届いたもの). [`TurnClient::take_receiver`] で受信ループに渡す
    stream_rx: Option<mpsc::UnboundedReceiver<Vec<u8>>>,
}

/// TURN サーバーとの経路(割り当ての途中)
enum Link<'a> {
    Udp(&'a UdpSocket),
    Stream { tx: mpsc::UnboundedSender<Vec<u8>>, rx: mpsc::UnboundedReceiver<Vec<u8>> },
}

impl TurnClient {
    /// relay のアドレスを割り当ててもらう. socket は P2P と同じもの(UDP のとき. まだ受信ループを回していないこと)
    pub async fn allocate(socket: &UdpSocket, cfg: &TurnConfig) -> Result<TurnClient> {
        let url = parse_url(&cfg.url)?;
        let server = cfg.resolve().await?;
        let (username, password) = cfg.credentials("tsumami-studio");
        let mut link = match url.transport {
            Transport::Udp => Link::Udp(socket),
            Transport::Tcp | Transport::Tls => {
                let (tx, rx) = connect_stream(server, &url).await?;
                Link::Stream { tx, rx }
            }
        };
        let mut realm = String::new();
        let mut nonce = String::new();
        let mut key: Option<Vec<u8>> = None;
        // 1 回目は認証なしで送り、401 で realm と nonce を受け取る. 438(nonce の期限切れ)ならやり直す
        for _ in 0..4 {
            let tid: [u8; 12] = rand::random();
            let mut req = Msg::new(ALLOCATE, REQUEST, tid).with(ATTR_REQUESTED_TRANSPORT, udp_transport());
            if key.is_some() {
                req = req
                    .with(ATTR_USERNAME, username.as_bytes())
                    .with(ATTR_REALM, realm.as_bytes())
                    .with(ATTR_NONCE, nonce.as_bytes());
            }
            let raw = req.encode(key.as_deref());
            let (resp, resp_raw) = transact(&mut link, server, &raw, &tid)
                .await
                .with_context(|| format!("TURN サーバー {server} から応答がありません"))?;
            match resp.class {
                SUCCESS => {
                    let key = key.context("TURN サーバーが認証なしで割り当てました")?;
                    if !check_integrity(&resp_raw, &key) {
                        bail!("TURN サーバーの応答の MESSAGE-INTEGRITY が一致しません");
                    }
                    let relayed = resp.addr(ATTR_XOR_RELAYED_ADDRESS).context("relay のアドレスがありません")?;
                    let lifetime = resp.lifetime().unwrap_or(Duration::from_secs(LIFETIME as u64));
                    let (stream_tx, stream_rx) = match link {
                        Link::Udp(_) => (None, None),
                        Link::Stream { tx, rx } => (Some(tx), Some(rx)),
                    };
                    return Ok(TurnClient {
                        server,
                        transport: url.transport,
                        relayed,
                        mapped: resp.addr(ATTR_XOR_MAPPED_ADDRESS).filter(|_| url.transport == Transport::Udp),
                        username,
                        realm,
                        nonce,
                        key,
                        refresh_at: Instant::now() + lifetime / 2,
                        permissions: HashMap::new(),
                        denied: HashSet::new(),
                        pending: HashMap::new(),
                        outbox: vec![],
                        stream_tx,
                        stream_rx,
                    });
                }
                ERROR => match resp.error_code() {
                    Some(401) | Some(438) => {
                        if resp.error_code() == Some(401) && key.is_some() {
                            bail!("TURN の認証に失敗しました(ユーザー名かパスワードが違います)");
                        }
                        realm = resp.text(ATTR_REALM).unwrap_or(realm);
                        nonce = resp.text(ATTR_NONCE).context("TURN サーバーが nonce を返しません")?;
                        key = Some(long_term_key(&username, &realm, &password));
                    }
                    code => bail!("TURN の割り当てに失敗しました(エラー {code:?})"),
                },
                _ => bail!("TURN サーバーの応答が不正です"),
            }
        }
        bail!("TURN の割り当てに失敗しました(認証をやり直しすぎました)")
    }

    /// UDP の TURN サーバーから届いたパケットか(TCP・TLS のときは [`TurnClient::take_receiver`] から届く)
    pub fn is_udp_from(&self, source: SocketAddr) -> bool {
        self.transport == Transport::Udp && source == self.server
    }

    /// TCP・TLS の接続から届いたメッセージ(1 つずつ). 受信ループで待つ. UDP のときは None
    pub fn take_receiver(&mut self) -> Option<mpsc::UnboundedReceiver<Vec<u8>>> {
        self.stream_rx.take()
    }

    /// 送るものを TURN サーバーに送る(UDP は P2P と同じソケット、TCP・TLS はその接続)
    pub async fn flush(&mut self, socket: &UdpSocket) {
        while let Some(p) = self.poll_transmit() {
            match &self.stream_tx {
                Some(tx) => {
                    let _ = tx.send(p);
                }
                None => {
                    let _ = socket.send_to(&p, self.server).await;
                }
            }
        }
    }
    /// 認証付きの要求を送る. `attrs` は tid から属性を作る(XOR したアドレスは tid で変わるため)
    fn request(&mut self, method: u16, attrs: impl FnOnce(&[u8; 12]) -> Vec<(u16, Vec<u8>)>, pending: Pending) {
        let tid: [u8; 12] = rand::random();
        let mut m = Msg::new(method, REQUEST, tid);
        m.attrs = attrs(&tid);
        let m = m
            .with(ATTR_USERNAME, self.username.as_bytes())
            .with(ATTR_REALM, self.realm.as_bytes())
            .with(ATTR_NONCE, self.nonce.as_bytes());
        self.outbox.push(m.encode(Some(&self.key)));
        self.pending.insert(tid, pending);
    }

    fn request_permission(&mut self, ip: IpAddr) {
        let peer = SocketAddr::new(ip, 0);
        self.request(
            CREATE_PERMISSION,
            |tid| vec![(ATTR_XOR_PEER_ADDRESS, encode_xor_addr(peer, tid))],
            Pending::Permission(ip),
        );
        self.permissions.insert(ip, Instant::now() + PERMISSION_REFRESH);
    }

    fn request_refresh(&mut self, lifetime: u32) {
        self.request(REFRESH, |_| vec![(ATTR_LIFETIME, lifetime.to_be_bytes().to_vec())], Pending::Refresh(lifetime));
    }

    /// relay から相手に送る(Send indication). 初めての相手なら先に許可を求める
    pub fn send_to(&mut self, peer: SocketAddr, data: &[u8]) {
        if self.denied.contains(&peer.ip()) {
            return;
        }
        if !self.permissions.contains_key(&peer.ip()) {
            self.request_permission(peer.ip());
        }
        let m = Msg::new(SEND, INDICATION, rand::random()).with_addr(ATTR_XOR_PEER_ADDRESS, peer).with(ATTR_DATA, data);
        self.outbox.push(m.encode(None));
    }

    /// TURN サーバーから届いたパケットを処理する
    pub fn handle_input(&mut self, raw: &[u8]) -> Option<TurnInput> {
        let mut m = Msg::decode(raw)?;
        if m.method == DATA && m.class == INDICATION {
            let peer = m.addr(ATTR_XOR_PEER_ADDRESS)?;
            // 読んだ属性をそのまま取り出す(もう一度複製しない)
            let i = m.attrs.iter().position(|(t, _)| *t == ATTR_DATA)?;
            let data = m.attrs.swap_remove(i).1;
            return Some(TurnInput::Data { peer, data });
        }
        let pending = self.pending.remove(&m.tid)?;
        match m.class {
            SUCCESS => {
                if let Pending::Refresh(_) = pending {
                    let lifetime = m.lifetime().unwrap_or(Duration::from_secs(LIFETIME as u64));
                    self.refresh_at = Instant::now() + lifetime / 2;
                }
            }
            ERROR if m.error_code() == Some(438) => {
                // nonce の期限切れ: 新しい nonce でやり直す
                if let Some(n) = m.text(ATTR_NONCE) {
                    self.nonce = n;
                }
                match pending {
                    Pending::Refresh(l) => self.request_refresh(l),
                    Pending::Permission(ip) => self.request_permission(ip),
                }
            }
            ERROR => {
                if let Pending::Permission(ip) = pending {
                    self.permissions.remove(&ip);
                    if m.error_code() == Some(403) {
                        // 中継を許されない相手(公開のサーバーとプライベートな IP など). この相手には relay から送らない
                        tracing::info!(
                            "TURN: {ip} への中継はサーバーに断られました(403). この相手には relay から送りません"
                        );
                        self.denied.insert(ip);
                        return Some(TurnInput::Consumed);
                    }
                }
                tracing::warn!("TURN: {:?} に失敗しました(エラー {:?})", pending, m.error_code());
            }
            _ => {}
        }
        Some(TurnInput::Consumed)
    }

    /// 次に [`TurnClient::handle_timeout`] を呼ぶ時刻
    pub fn next_timeout(&self) -> Instant {
        self.permissions.values().copied().fold(self.refresh_at, Instant::min)
    }

    /// 割り当てと許可の更新
    pub fn handle_timeout(&mut self, now: Instant) {
        if now >= self.refresh_at {
            // 応答が来るまでの間に何度も送らないよう、次の時刻を先に進める
            self.refresh_at = now + Duration::from_secs(30);
            self.request_refresh(LIFETIME);
        }
        let due: Vec<IpAddr> = self.permissions.iter().filter(|(_, t)| **t <= now).map(|(ip, _)| *ip).collect();
        for ip in due {
            self.request_permission(ip);
        }
    }

    /// 割り当てを解放する(寿命 0 の Refresh)
    pub fn close(&mut self) {
        self.request_refresh(0);
    }

    /// TURN サーバーに送るパケット
    pub fn poll_transmit(&mut self) -> Option<Vec<u8>> {
        if self.outbox.is_empty() { None } else { Some(self.outbox.remove(0)) }
    }
}

/// 要求を送って、同じ tid の応答を待つ(UDP は 3 回まで送り直す. TCP・TLS は送り直さない)
async fn transact(link: &mut Link<'_>, server: SocketAddr, raw: &[u8], tid: &[u8; 12]) -> Option<(Msg, Vec<u8>)> {
    match link {
        Link::Udp(socket) => {
            let mut buf = vec![0u8; 1500];
            for _ in 0..3 {
                socket.send_to(raw, server).await.ok()?;
                let deadline = tokio::time::Instant::now() + Duration::from_millis(500);
                while let Ok(Ok((n, from))) =
                    tokio::time::timeout_at(deadline, tsumami_rendezvous::udp::recv_from(socket, &mut buf)).await
                {
                    if from != server {
                        continue;
                    }
                    if let Some(m) = Msg::decode(&buf[..n]).filter(|m| &m.tid == tid) {
                        return Some((m, buf[..n].to_vec()));
                    }
                }
            }
            None
        }
        Link::Stream { tx, rx } => {
            tx.send(raw.to_vec()).ok()?;
            let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
            while let Ok(Some(b)) = tokio::time::timeout_at(deadline, rx.recv()).await {
                if let Some(m) = Msg::decode(&b).filter(|m| &m.tid == tid) {
                    return Some((m, b));
                }
            }
            None
        }
    }
}

/// 追加で信頼する証明書(DER). 自分で立てた TURN サーバーの証明書を試すとき(テストなど)
static EXTRA_ROOTS: std::sync::Mutex<Vec<Vec<u8>>> = std::sync::Mutex::new(Vec::new());

/// TLS の TURN サーバーの証明書として、追加で信頼する証明書(DER)を登録する
pub fn add_root_certificate(der: Vec<u8>) {
    EXTRA_ROOTS.lock().unwrap_or_else(|e| e.into_inner()).push(der);
}

fn tls_config() -> Result<Arc<rustls::ClientConfig>> {
    let mut roots = rustls::RootCertStore { roots: webpki_roots::TLS_SERVER_ROOTS.to_vec() };
    for der in EXTRA_ROOTS.lock().unwrap_or_else(|e| e.into_inner()).iter() {
        roots.add(rustls::pki_types::CertificateDer::from(der.clone())).context("追加の証明書が不正です")?;
    }
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let cfg = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()?
        .with_root_certificates(roots)
        .with_no_client_auth();
    Ok(Arc::new(cfg))
}

/// TCP(と TLS)で TURN サーバーにつなぎ、読み書きのタスクを立てる. 戻り値は (送るもの, 届いたメッセージ)
async fn connect_stream(
    server: SocketAddr,
    url: &TurnUrl,
) -> Result<(mpsc::UnboundedSender<Vec<u8>>, mpsc::UnboundedReceiver<Vec<u8>>)> {
    let tcp = tokio::time::timeout(Duration::from_secs(5), TcpStream::connect(server))
        .await
        .with_context(|| format!("TURN サーバー {server} への接続がタイムアウトしました"))?
        .with_context(|| format!("TURN サーバー {server} に TCP で接続できません"))?;
    let _ = tcp.set_nodelay(true);
    if url.transport == Transport::Tls {
        let name =
            rustls::pki_types::ServerName::try_from(url.host.clone()).context("TURN サーバーの名前が不正です")?;
        let tls = tokio::time::timeout(
            Duration::from_secs(5),
            tokio_rustls::TlsConnector::from(tls_config()?).connect(name, tcp),
        )
        .await
        .context("TURN サーバーとの TLS の接続がタイムアウトしました")?
        .context("TURN サーバーと TLS で接続できません(証明書を確かめられないなど)")?;
        Ok(spawn_stream(tls))
    } else {
        Ok(spawn_stream(tcp))
    }
}

/// 接続の読み書きのタスク. 届いたものはメッセージごとに区切って渡す. どちらかが閉じたら終わる
fn spawn_stream<S>(stream: S) -> (mpsc::UnboundedSender<Vec<u8>>, mpsc::UnboundedReceiver<Vec<u8>>)
where
    S: AsyncRead + AsyncWrite + Send + 'static,
{
    let (out_tx, mut out_rx) = mpsc::unbounded_channel::<Vec<u8>>();
    let (in_tx, in_rx) = mpsc::unbounded_channel::<Vec<u8>>();
    let (mut rd, mut wr) = tokio::io::split(stream);
    tokio::spawn(async move {
        while let Some(b) = out_rx.recv().await {
            if wr.write_all(&b).await.is_err() {
                break;
            }
        }
        let _ = wr.shutdown().await;
    });
    tokio::spawn(async move {
        let mut buf: Vec<u8> = Vec::with_capacity(4096);
        let mut chunk = vec![0u8; 4096];
        loop {
            while let Some(r) = frame_len(&buf) {
                match r {
                    Ok(n) => {
                        let rest = buf.split_off(n);
                        if in_tx.send(std::mem::replace(&mut buf, rest)).is_err() {
                            return;
                        }
                    }
                    Err(e) => {
                        tracing::warn!("TURN: {e}");
                        return;
                    }
                }
            }
            match rd.read(&mut chunk).await {
                Ok(0) | Err(_) => {
                    tracing::debug!("TURN: サーバーとの接続が閉じました");
                    return;
                }
                Ok(n) => buf.extend_from_slice(&chunk[..n]),
            }
        }
    });
    (out_tx, in_rx)
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::Engine;
    use std::time::UNIX_EPOCH;

    #[test]
    fn url() {
        let u = |h: &str, port, transport| TurnUrl { host: h.into(), port, transport };
        assert_eq!(parse_url("turn:example.com").unwrap(), u("example.com", 3478, Transport::Udp));
        assert_eq!(parse_url("turn:203.0.113.1:3479?transport=udp").unwrap(), u("203.0.113.1", 3479, Transport::Udp));
        assert_eq!(parse_url("turn:[2001:db8::1]:5000").unwrap(), u("2001:db8::1", 5000, Transport::Udp));
        assert_eq!(parse_url("turn:example.com?transport=tcp").unwrap(), u("example.com", 3478, Transport::Tcp));
        assert_eq!(parse_url("turns:example.com").unwrap(), u("example.com", 5349, Transport::Tls));
        assert_eq!(parse_url("turns:example.com:443?transport=tcp").unwrap(), u("example.com", 443, Transport::Tls));
        assert!(parse_url("turns:example.com?transport=udp").is_err());
        assert!(parse_url("turn:example.com?transport=sctp").is_err());
        assert!(parse_url("stun:example.com").is_err());
    }

    #[test]
    fn rest_api_credentials() {
        // coturn の use-auth-secret と同じ: ユーザー名 "<期限>:<名前>"、パスワード base64(HMAC-SHA1(秘密, ユーザー名))
        let t = UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        let (u, p) = rest_credentials("north", "tsm_abc", t);
        assert_eq!(u, "1700000000:tsm_abc");
        let mac = hmac_sha1(b"north", b"1700000000:tsm_abc");
        assert_eq!(p, base64::engine::general_purpose::STANDARD.encode(mac));
        assert_eq!(p.len(), 28);
        // 共有の秘密があれば、参加者には秘密でなく期限付きの認証情報を渡す
        let cfg =
            TurnConfig { url: "turns:t.example".into(), secret: "north".into(), share: true, ..Default::default() };
        let g = cfg.grant("tsm_guest");
        assert!(g.username.ends_with(":tsm_guest") && !g.credential.contains("north"));
        let exp: u64 = g.username.split(':').next().unwrap().parse().unwrap();
        let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs();
        assert!(exp > now + REST_TTL.as_secs() - 60 && exp <= now + REST_TTL.as_secs());
        // 共有の秘密がなければ、そのままのユーザー名とパスワード
        let plain = TurnConfig {
            url: "turn:t.example".into(),
            username: "u".into(),
            credential: "p".into(),
            ..Default::default()
        };
        assert_eq!(
            plain.grant("x"),
            tsumami_protocol::TurnServer { url: "turn:t.example".into(), username: "u".into(), credential: "p".into() }
        );
    }

    #[test]
    fn error_code_and_data_indication() {
        let mut c = TurnClient {
            server: "127.0.0.1:3478".parse().unwrap(),
            transport: Transport::Udp,
            stream_tx: None,
            stream_rx: None,
            relayed: "127.0.0.1:50000".parse().unwrap(),
            mapped: None,
            username: "u".into(),
            realm: "r".into(),
            nonce: "n1".into(),
            key: long_term_key("u", "r", "p"),
            refresh_at: Instant::now() + Duration::from_secs(300),
            permissions: HashMap::new(),
            denied: HashSet::new(),
            pending: HashMap::new(),
            outbox: vec![],
        };
        let peer: SocketAddr = "192.0.2.1:9999".parse().unwrap();
        // 初めての相手には CreatePermission と Send indication
        c.send_to(peer, b"hi");
        let perm = Msg::decode(&c.poll_transmit().unwrap()).unwrap();
        assert_eq!((perm.method, perm.class), (CREATE_PERMISSION, REQUEST));
        assert_eq!(perm.addr(ATTR_XOR_PEER_ADDRESS).unwrap().ip(), peer.ip());
        let send = Msg::decode(&c.poll_transmit().unwrap()).unwrap();
        assert_eq!(send.addr(ATTR_XOR_PEER_ADDRESS), Some(peer));
        assert!(c.poll_transmit().is_none());
        // 438 なら新しい nonce で送り直す
        let stale = Msg::new(CREATE_PERMISSION, ERROR, perm.tid)
            .with(ATTR_ERROR_CODE, vec![0, 0, 4, 38])
            .with(ATTR_NONCE, b"n2".to_vec());
        assert_eq!(stale.error_code(), Some(438));
        assert_eq!(c.handle_input(&stale.encode(None)), Some(TurnInput::Consumed));
        let again = Msg::decode(&c.poll_transmit().unwrap()).unwrap();
        assert_eq!(again.text(ATTR_NONCE).as_deref(), Some("n2"));
        // 403 で断られた相手には、もう許可を求めず送らない
        let denied: SocketAddr = "10.0.0.2:5000".parse().unwrap();
        c.send_to(denied, b"x");
        let perm = Msg::decode(&c.poll_transmit().unwrap()).unwrap();
        let _ = c.poll_transmit();
        let forbidden = Msg::new(CREATE_PERMISSION, ERROR, perm.tid).with(ATTR_ERROR_CODE, vec![0, 0, 4, 3]);
        assert_eq!(c.handle_input(&forbidden.encode(None)), Some(TurnInput::Consumed));
        c.send_to(denied, b"x");
        assert!(c.poll_transmit().is_none());
        // Data indication は中身を取り出す
        let data =
            Msg::new(DATA, INDICATION, [3; 12]).with_addr(ATTR_XOR_PEER_ADDRESS, peer).with(ATTR_DATA, b"yo".to_vec());
        assert_eq!(c.handle_input(&data.encode(None)), Some(TurnInput::Data { peer, data: b"yo".to_vec() }));
        // STUN でないもの(DTLS など)は扱わない
        assert_eq!(c.handle_input(&[22, 254, 253, 0, 0]), None);
    }
}
