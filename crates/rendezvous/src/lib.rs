//! ランデブー: 参加者同士が P2P でつながるための待ち合わせ場所.
//!
//! - WebSocket(`/ws`)で、公開鍵の署名による認証・ルーム・接続情報(SDP)の中継を行う
//! - 友達のオンライン状態(メモリ上だけ)、招待コード、友達申請・呼び出しの中継
//! - UDP で STUN の Binding 要求に答える(自分のグローバルなアドレスを知るため)
//!
//! 補助サーバー(`server/`)と、アプリのホストモードの両方がこの crate を使う.

pub mod stun;
pub mod udp;

use std::collections::{HashMap, HashSet};
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::Result;
use axum::Router;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{ConnectInfo, State};
use axum::response::IntoResponse;
use axum::routing::get;
use base64::Engine;
use futures_util::{SinkExt, StreamExt};
use parking_lot::Mutex;
use rand::RngCore;
use tokio::net::{TcpListener, UdpSocket};
use tokio::sync::mpsc;
use tsumami_protocol::{ClientMsg, PeerInfo, ServerMsg, UserId};

/// 招待コードの有効期限
const INVITE_TTL: Duration = Duration::from_secs(24 * 60 * 60);
/// 招待コードの数の上限(1 人あたり. 超えたら古いものから消す)
const MAX_INVITES_PER_USER: usize = 16;
/// 招待コードの数の上限(全体)
const MAX_INVITES: usize = 100_000;
/// 1 人が同時に入れるルームの数
const MAX_ROOMS_PER_USER: usize = 16;
/// ルーム名の長さの上限(バイト)
const MAX_ROOM_NAME: usize = 128;
/// オンライン状態を見る相手の数の上限
const MAX_WATCH: usize = 1024;
/// WebSocket のメッセージの大きさの上限(SDP の中継に足りる大きさ)
const MAX_MESSAGE: usize = 256 * 1024;
/// 送信待ちの数(読まない相手で溜まらないように. 超えたら捨てる)
const SEND_QUEUE: usize = 256;
/// 認証(Hello・Auth)を待つ時間
const AUTH_TIMEOUT: Duration = Duration::from_secs(10);
/// 待合室で待てる人数
const MAX_WAITING: usize = 32;
/// 断られた人が、もう一度参加を求められるようになるまでの時間(ホストに求めを送り続けられないように)
const DENIED_COOLDOWN: Duration = Duration::from_secs(30);
/// 同時の接続の数の上限(全体)
const MAX_CONNECTIONS: usize = 4096;
/// 同時の接続の数の上限(相手の IP ごと. IPv6 は /64 ごと)
const MAX_CONNECTIONS_PER_IP: usize = 32;
/// 認証の後、何も届かなければ切る時間(アプリは 25 秒ごとに Ping を送る)
const IDLE_TIMEOUT: Duration = Duration::from_secs(60);
/// 招待コードを作る・使う数の上限(相手の IP ごと、[`INVITE_RATE_WINDOW`] ごと). 40 ビットのコードを総当たりさせない
const INVITE_RATE_LIMIT: u32 = 10;
const INVITE_RATE_WINDOW: Duration = Duration::from_secs(60);
/// 招待コードの数えに覚える IP の数の上限(あふれたら、いちばん古いものを消す)
const MAX_INVITE_RATE_ENTRIES: usize = 10_000;

struct Client {
    info: PeerInfo,
    tx: mpsc::Sender<ServerMsg>,
    /// オンライン状態を知らせてよい相手
    watch: HashSet<UserId>,
    /// 入っているルーム
    rooms: HashSet<String>,
    /// 接続ごとの番号(同じユーザーがつなぎ直したときに、古い接続の後始末と区別する)
    conn: u64,
}

#[derive(Default)]
struct Inner {
    clients: HashMap<UserId, Client>,
    rooms: HashMap<String, HashSet<UserId>>,
    invites: HashMap<String, (UserId, Instant)>,
    /// 人ごとの招待コード(作った順). 作るたびに全体を見ないように
    user_invites: HashMap<UserId, Vec<String>>,
    /// 招待コードを作った・使った数(相手の IP ごと. 区切りの始まりと数)
    invite_rate: HashMap<IpAddr, (Instant, u32)>,
    next_conn: u64,
    /// 待合室: ホストが承認した(または自動で入れた)参加者
    admitted: HashSet<UserId>,
    /// 待合室: 承認を待っている人と、入りたいルーム(来た順)
    waiting: Vec<(PeerInfo, String)>,
    /// 待合室: 断った人と断った時刻
    denied: HashMap<UserId, Instant>,
}

/// 署名をする関数(秘密鍵は呼ぶ側にある). 戻り値は base64
pub type Signer = Arc<dyn Fn(&[u8]) -> String + Send + Sync>;

/// 認証できた参加者に渡す TURN サーバーの設定を作る関数(引数は参加者のユーザー ID). None なら渡さない
pub type TurnGrant = Arc<dyn Fn(&str) -> Option<tsumami_protocol::TurnServer> + Send + Sync>;

/// 待合室で、認証できた参加者をすぐ入れるか(true)、ホストの承認を待たせるか(false)を決める関数
pub type AdmitPolicy = Arc<dyn Fn(&PeerInfo) -> bool + Send + Sync>;

/// ホストモードの鍵. 参加者が求めたら、ホストの秘密鍵で署名して本人であることを示す
#[derive(Clone)]
pub struct HostKey {
    /// ホストの公開鍵(base64)
    pub public_key: String,
    pub sign: Signer,
    /// ホストの TURN サーバーを参加者に配る(入れた参加者にだけ、`Welcome` か `LobbyAdmitted` で渡す)
    pub turn: Option<TurnGrant>,
    /// 待合室. None なら使わない(認証できた人はすぐルームに入れる)
    pub admit: Option<AdmitPolicy>,
}

/// ランデブーの状態. 複製して共有する
#[derive(Clone, Default)]
pub struct Rendezvous {
    inner: Arc<Mutex<Inner>>,
    /// 接続の数(全体と相手の IP ごと)
    conns: Arc<Mutex<Conns>>,
    stun_port: Option<u16>,
    host: Option<HostKey>,
    /// ホストのユーザー ID(ホストモードのとき)
    host_id: Option<UserId>,
}

impl Rendezvous {
    pub fn new(stun_port: Option<u16>) -> Rendezvous {
        Rendezvous { inner: Arc::default(), conns: Arc::default(), stun_port, host: None, host_id: None }
    }

    /// ホストモード: 参加者の求めに応じてホストの鍵で署名する
    pub fn with_host(mut self, host: HostKey) -> Rendezvous {
        self.host_id = tsumami_identity::user_id_of_b64(&host.public_key).ok();
        self.host = Some(host);
        self
    }

    /// 待合室を使っているときに、まだ承認されていない人か
    fn is_waiting_user(&self, g: &Inner, user: &str) -> bool {
        self.host.as_ref().is_some_and(|h| h.admit.is_some())
            && self.host_id.as_deref() != Some(user)
            && !g.admitted.contains(user)
    }

    /// 入れた参加者に渡すホストの TURN サーバー
    fn turn_for(&self, user: &str) -> Option<tsumami_protocol::TurnServer> {
        self.host.as_ref().and_then(|h| h.turn.as_ref()).and_then(|g| g(user))
    }

    pub fn router(self) -> Router {
        Router::new().route("/ws", get(ws_handler)).route("/health", get(|| async { "ok" })).with_state(self)
    }

    /// 接続中のユーザー数
    pub fn online_count(&self) -> usize {
        self.inner.lock().clients.len()
    }
}

/// WebSocket と STUN を起動する. どちらかが終わるまで戻らない
pub async fn serve(ws: TcpListener, stun: Option<UdpSocket>) -> Result<()> {
    serve_with(ws, stun, None).await
}

/// [`serve`] と同じ. `host` を渡すとホストモード(参加者にホストの鍵で署名を返す)
pub async fn serve_with(ws: TcpListener, stun: Option<UdpSocket>, host: Option<HostKey>) -> Result<()> {
    let stun_port = stun.as_ref().and_then(|s| s.local_addr().ok()).map(|a| a.port());
    let mut rv = Rendezvous::new(stun_port);
    if let Some(h) = host {
        rv = rv.with_host(h);
    }
    tracing::info!("rendezvous: ws={:?} stun={:?}", ws.local_addr().ok(), stun_port);
    let app = rv.router().into_make_service_with_connect_info::<SocketAddr>();
    match stun {
        Some(s) => {
            tokio::select! {
                r = axum::serve(ws, app) => r?,
                r = stun::serve(s) => r?,
            }
        }
        None => axum::serve(ws, app).await?,
    }
    Ok(())
}

/// 相手を数える単位(IPv6 は /64)
fn ip_key(ip: IpAddr) -> IpAddr {
    match ip.to_canonical() {
        IpAddr::V6(v6) => IpAddr::V6((u128::from(v6) & !((1u128 << 64) - 1)).into()),
        v4 => v4,
    }
}

#[derive(Default)]
struct Conns {
    total: usize,
    per_ip: HashMap<IpAddr, usize>,
}

/// 数えた接続. 落とすと数を戻す
struct ConnGuard {
    conns: Arc<Mutex<Conns>>,
    ip: IpAddr,
}

impl ConnGuard {
    /// 数える. 上限(全体・相手ごと)に達していれば None
    fn take(conns: &Arc<Mutex<Conns>>, ip: IpAddr) -> Option<ConnGuard> {
        let ip = ip_key(ip);
        let mut g = conns.lock();
        if g.total >= MAX_CONNECTIONS || g.per_ip.get(&ip).is_some_and(|n| *n >= MAX_CONNECTIONS_PER_IP) {
            return None;
        }
        g.total += 1;
        *g.per_ip.entry(ip).or_insert(0) += 1;
        Some(ConnGuard { conns: conns.clone(), ip })
    }
}

impl Drop for ConnGuard {
    fn drop(&mut self) {
        let mut g = self.conns.lock();
        g.total -= 1;
        if let Some(n) = g.per_ip.get_mut(&self.ip) {
            *n -= 1;
            if *n == 0 {
                g.per_ip.remove(&self.ip);
            }
        }
    }
}

async fn ws_handler(
    ws: WebSocketUpgrade,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    State(rv): State<Rendezvous>,
) -> axum::response::Response {
    let Some(guard) = ConnGuard::take(&rv.conns, addr.ip()) else {
        tracing::debug!("rendezvous: {addr}: 接続が多すぎるので断ります");
        return (axum::http::StatusCode::SERVICE_UNAVAILABLE, "接続が多すぎます").into_response();
    };
    ws.max_message_size(MAX_MESSAGE).max_frame_size(MAX_MESSAGE).on_upgrade(move |socket| async move {
        if let Err(e) = handle_socket(socket, addr, rv).await {
            tracing::debug!("rendezvous: {addr}: {e}");
        }
        drop(guard);
    })
}

fn random_b64(n: usize) -> String {
    let mut b = vec![0u8; n];
    rand::thread_rng().fill_bytes(&mut b);
    base64::engine::general_purpose::STANDARD.encode(b)
}

async fn recv_msg(socket: &mut WebSocket) -> Result<Option<ClientMsg>> {
    while let Some(m) = socket.next().await {
        match m? {
            Message::Text(t) => return Ok(Some(serde_json::from_str(&t)?)),
            Message::Close(_) => return Ok(None),
            _ => {}
        }
    }
    Ok(None)
}

async fn send_msg(socket: &mut WebSocket, m: &ServerMsg) -> Result<()> {
    socket.send(Message::Text(m.to_json().into())).await?;
    Ok(())
}

/// 認証の間のメッセージ 1 つ([`AUTH_TIMEOUT`] まで待つ)
async fn recv_auth_msg(socket: &mut WebSocket) -> Result<Option<ClientMsg>> {
    tokio::time::timeout(AUTH_TIMEOUT, recv_msg(socket)).await.map_err(|_| anyhow::anyhow!("認証が終わりません"))?
}

async fn handle_socket(mut socket: WebSocket, addr: SocketAddr, rv: Rendezvous) -> Result<()> {
    // 1. Hello → Challenge → Auth(公開鍵の署名で本人確認)
    let Some(ClientMsg::Hello { public_key, nickname, host_challenge }) = recv_auth_msg(&mut socket).await? else {
        anyhow::bail!("Hello がありません");
    };
    let nonce = random_b64(32);
    // ホストモードなら、参加者の乱数に署名してホスト本人であることを示す
    let (host_key, host_sig) = match (&rv.host, host_challenge) {
        (Some(h), Some(c)) => {
            (Some(h.public_key.clone()), Some((h.sign)(tsumami_protocol::host_proof_message(&c, &nonce).as_bytes())))
        }
        (Some(h), None) => (Some(h.public_key.clone()), None),
        _ => (None, None),
    };
    send_msg(&mut socket, &ServerMsg::Challenge { nonce: nonce.clone(), host_key, host_sig }).await?;
    let Some(ClientMsg::Auth { signature }) = recv_auth_msg(&mut socket).await? else {
        anyhow::bail!("Auth がありません");
    };
    if let Err(e) = tsumami_identity::verify(&public_key, nonce.as_bytes(), &signature) {
        send_msg(&mut socket, &error(format!("認証に失敗しました: {e}"))).await?;
        anyhow::bail!("認証失敗");
    }
    let user_id = tsumami_identity::user_id_of_b64(&public_key)?;
    // ニックネームはほかの参加者にそのまま中継するので、上限の長さにする
    let info = PeerInfo { user_id: user_id.clone(), public_key, nickname }.limited();
    // 待合室: ホストの決まり(友達は自動で入れる、など)ですぐ入れる人は、ここで承認済みにする
    let auto_admit = match rv.host.as_ref().and_then(|h| h.admit.as_ref()) {
        Some(policy) if rv.host_id.as_deref() != Some(user_id.as_str()) => policy(&info),
        _ => true,
    };

    let (tx, mut rx) = mpsc::channel::<ServerMsg>(SEND_QUEUE);
    let conn = {
        let mut g = rv.inner.lock();
        g.next_conn += 1;
        let conn = g.next_conn;
        // 同じユーザーの古い接続は置き換える
        // 入っているルームは引き継ぐ
        let rooms = g.clients.get(&user_id).map(|c| c.rooms.clone()).unwrap_or_default();
        g.clients
            .insert(user_id.clone(), Client { info: info.clone(), tx: tx.clone(), watch: HashSet::new(), rooms, conn });
        if auto_admit {
            g.admitted.insert(user_id.clone());
        }
        conn
    };
    // ホストの TURN サーバーは、署名で本人と確かめ、ルームに入れた参加者にだけ渡す(待合室の人には承認のときに渡す)
    let waiting = rv.is_waiting_user(&rv.inner.lock(), &user_id);
    let turn = if waiting { None } else { rv.turn_for(&user_id) };
    send_msg(
        &mut socket,
        &ServerMsg::Welcome {
            user_id: user_id.clone(),
            observed_addr: addr.to_string(),
            stun_port: rv.stun_port,
            turn,
        },
    )
    .await?;
    tracing::info!("rendezvous: {user_id} ({addr}) が接続しました{}", if waiting { "(待合室)" } else { "" });
    // ホストがつなぎ直したら、待っている人の一覧を送り直す
    if rv.host_id.as_deref() == Some(user_id.as_str()) {
        let g = rv.inner.lock();
        if !g.waiting.is_empty() {
            notify_lobby(&rv, &g);
        }
    }

    // 2. 送信は別タスク、受信はこのタスク
    let (mut sink, mut stream) = socket.split();
    let writer = tokio::spawn(async move {
        while let Some(m) = rx.recv().await {
            if sink.send(Message::Text(m.to_json().into())).await.is_err() {
                break;
            }
        }
    });
    let result = async {
        loop {
            // 何も届かなくなった接続(Ping も来ない)は切る
            let Ok(m) = tokio::time::timeout(IDLE_TIMEOUT, stream.next()).await else {
                anyhow::bail!("{} 秒何も届かないので切ります", IDLE_TIMEOUT.as_secs());
            };
            let Some(m) = m else { break };
            match m? {
                Message::Text(t) => match serde_json::from_str::<ClientMsg>(&t) {
                    Ok(msg) => handle_msg(&rv, &user_id, addr.ip(), msg),
                    Err(e) => {
                        let _ = tx.try_send(error(format!("不正なメッセージ: {e}")));
                    }
                },
                Message::Close(_) => break,
                _ => {}
            }
        }
        anyhow::Ok(())
    }
    .await;
    disconnect(&rv, &user_id, conn);
    writer.abort();
    tracing::info!("rendezvous: {user_id} が切断しました");
    result
}

/// 送る(待たない). 相手がいなければ false. 相手の送信待ちが溢れていれば捨てる(相手が読んでいない)
fn send_to(g: &Inner, to: &str, m: ServerMsg) -> bool {
    match g.clients.get(to) {
        Some(c) => !matches!(c.tx.try_send(m), Err(mpsc::error::TrySendError::Closed(_))),
        None => false,
    }
}

fn error(message: impl Into<String>) -> ServerMsg {
    ServerMsg::Error { message: message.into() }
}

/// 招待コードを作る・使ってよいか(相手の IP ごとに数える)
fn invite_allowed(g: &mut Inner, ip: IpAddr, now: Instant) -> bool {
    let ip = ip_key(ip);
    let rate = &mut g.invite_rate;
    if rate.len() >= MAX_INVITE_RATE_ENTRIES && !rate.contains_key(&ip) {
        rate.retain(|_, (start, _)| now.duration_since(*start) < INVITE_RATE_WINDOW);
        if rate.len() >= MAX_INVITE_RATE_ENTRIES
            && let Some(old) = rate.iter().min_by_key(|(_, (start, _))| *start).map(|(k, _)| *k)
        {
            rate.remove(&old);
        }
    }
    let e = rate.entry(ip).or_insert((now, 0));
    if now.duration_since(e.0) >= INVITE_RATE_WINDOW {
        *e = (now, 0);
    }
    e.1 = e.1.saturating_add(1);
    e.1 <= INVITE_RATE_LIMIT
}

/// 招待コードを作る. 1 人あたりの上限を超えたら、その人の古いものを消す
fn create_invite(g: &mut Inner, me: &UserId, now: Instant) -> Result<String, &'static str> {
    let Inner { invites, user_invites, .. } = g;
    let mine = user_invites.entry(me.clone()).or_default();
    // 期限切れ・使えなくなったものを外す
    mine.retain(|c| match invites.get(c) {
        Some((_, t)) if now.duration_since(*t) < INVITE_TTL => true,
        Some(_) => {
            invites.remove(c);
            false
        }
        None => false,
    });
    while mine.len() >= MAX_INVITES_PER_USER {
        invites.remove(&mine.remove(0));
    }
    if invites.len() >= MAX_INVITES {
        // いっぱいのときだけ全体の期限切れを消す
        invites.retain(|_, (_, t)| now.duration_since(*t) < INVITE_TTL);
        user_invites.retain(|_, v| {
            v.retain(|c| invites.contains_key(c));
            !v.is_empty()
        });
        if invites.len() >= MAX_INVITES {
            return Err("招待コードが多すぎます. 時間をおいてください");
        }
    }
    let mut b = [0u8; 5];
    rand::thread_rng().fill_bytes(&mut b);
    let code = data_encoding::BASE32_NOPAD.encode(&b);
    invites.insert(code.clone(), (me.clone(), now));
    user_invites.entry(me.clone()).or_default().push(code.clone());
    Ok(code)
}

fn handle_msg(rv: &Rendezvous, me: &UserId, ip: IpAddr, msg: ClientMsg) {
    let mut g = rv.inner.lock();
    let Some(my_info) = g.clients.get(me).map(|c| c.info.clone()) else { return };
    let reply = |g: &Inner, m: ServerMsg| {
        send_to(g, me, m);
    };
    // 待合室の人(承認前)は、ルームへの参加の求めのほかは何もできない. ほかの参加者の情報・接続情報(IP)は渡さない
    if rv.is_waiting_user(&g, me) {
        match msg {
            ClientMsg::Ping => reply(&g, ServerMsg::Pong),
            ClientMsg::SetNickname { nickname } => set_nickname(&mut g, me, nickname),
            ClientMsg::Join { room } => request_join(rv, &mut g, my_info, room),
            ClientMsg::Leave { .. } => {
                let before = g.waiting.len();
                g.waiting.retain(|(p, _)| &p.user_id != me);
                if g.waiting.len() != before {
                    notify_lobby(rv, &g);
                }
            }
            // 友達のオンライン状態は、入れてから(つなぎ直したとき)に知らせる
            ClientMsg::Watch { .. } | ClientMsg::Hello { .. } | ClientMsg::Auth { .. } => {}
            _ => reply(&g, error("ホストの承認を待っています")),
        }
        return;
    }
    match msg {
        ClientMsg::Hello { .. } | ClientMsg::Auth { .. } => {}
        ClientMsg::Ping => reply(&g, ServerMsg::Pong),
        ClientMsg::SetNickname { nickname } => set_nickname(&mut g, me, nickname),
        ClientMsg::Join { room } => join_room(&mut g, my_info, room),
        ClientMsg::Leave { room } => leave_room(&mut g, me, &room),
        ClientMsg::LobbyAdmit { user_id, accept } => {
            if rv.host_id.as_deref() == Some(me.as_str()) {
                admit(rv, &mut g, &user_id, accept);
            }
        }
        ClientMsg::Signal { to, payload } => {
            // 承認前の人とは接続情報(IP を含む)をやり取りさせない
            if rv.is_waiting_user(&g, &to) {
                return reply(&g, error(format!("{to} はまだルームに入っていません")));
            }
            if !send_to(&g, &to, ServerMsg::Signal { from: me.clone(), payload }) {
                reply(&g, error(format!("{to} はオンラインではありません")));
            }
        }
        ClientMsg::Watch { users } => {
            let users: HashSet<UserId> = users.into_iter().take(MAX_WATCH).collect();
            if let Some(c) = g.clients.get_mut(me) {
                c.watch = users.clone();
            }
            // お互いに登録している相手だけ、オンラインであることを知らせ合う
            for u in &users {
                let mutual = g.clients.get(u).is_some_and(|c| c.watch.contains(me));
                if mutual {
                    send_to(&g, u, ServerMsg::Presence { user_id: me.clone(), online: true });
                    reply(&g, ServerMsg::Presence { user_id: u.clone(), online: true });
                }
            }
        }
        ClientMsg::CreateInvite | ClientMsg::UseInvite { .. } if !invite_allowed(&mut g, ip, Instant::now()) => {
            reply(&g, error("招待コードの操作が多すぎます. 時間をおいてください"));
        }
        ClientMsg::CreateInvite => match create_invite(&mut g, me, Instant::now()) {
            Ok(code) => reply(&g, ServerMsg::Invite { code, expires_in_sec: INVITE_TTL.as_secs() }),
            Err(e) => reply(&g, error(e)),
        },
        ClientMsg::UseInvite { code } => {
            let code = code.trim().to_uppercase();
            match g.invites.get(&code).cloned() {
                Some((issuer, t)) if t.elapsed() < INVITE_TTL => {
                    if !send_to(&g, &issuer, ServerMsg::FriendRequest { from: my_info }) {
                        reply(&g, error("招待した人がオンラインではありません"));
                    }
                }
                _ => reply(&g, error("招待コードが見つからないか、期限切れです")),
            }
        }
        ClientMsg::FriendRequest { to } => {
            if !send_to(&g, &to, ServerMsg::FriendRequest { from: my_info }) {
                reply(&g, error(format!("{to} はオンラインではありません")));
            }
        }
        ClientMsg::FriendResponse { to, accept } => {
            send_to(&g, &to, ServerMsg::FriendResponse { from: my_info, accept });
        }
        ClientMsg::Call { to, room } => {
            if room.len() > MAX_ROOM_NAME {
                return reply(&g, error("ルーム名が長すぎます"));
            }
            if !send_to(&g, &to, ServerMsg::Call { from: my_info, room }) {
                reply(&g, error(format!("{to} はオンラインではありません")));
            }
        }
    }
}

/// ニックネームを変える(上限の長さにする)
fn set_nickname(g: &mut Inner, me: &str, mut nickname: String) {
    tsumami_protocol::clip(&mut nickname, tsumami_protocol::MAX_NICKNAME);
    if let Some(c) = g.clients.get_mut(me) {
        c.info.nickname = nickname;
    }
}

/// ルームに入る. 既にいる参加者を返し、その参加者に知らせる
fn join_room(g: &mut Inner, my_info: PeerInfo, room: String) {
    let me = &my_info.user_id;
    let rooms = g.clients.get(me).map(|c| c.rooms.len()).unwrap_or(0);
    let joined = g.clients.get(me).is_some_and(|c| c.rooms.contains(&room));
    if room.len() > MAX_ROOM_NAME {
        send_to(g, me, error("ルーム名が長すぎます"));
        return;
    }
    if !joined && rooms >= MAX_ROOMS_PER_USER {
        send_to(g, me, error("入っているルームが多すぎます"));
        return;
    }
    if let Some(c) = g.clients.get_mut(me) {
        c.rooms.insert(room.clone());
    }
    let members = g.rooms.entry(room.clone()).or_default();
    members.insert(me.clone());
    let others: Vec<UserId> = members.iter().filter(|u| *u != me).cloned().collect();
    let peers: Vec<PeerInfo> = others.iter().filter_map(|u| g.clients.get(u).map(|c| c.info.clone())).collect();
    for u in &others {
        send_to(g, u, ServerMsg::PeerJoined { room: room.clone(), peer: my_info.clone() });
    }
    send_to(g, me, ServerMsg::RoomPeers { room, peers });
}

/// 待合室の人がルームに入りたいと求めた: 待っている人の一覧に入れ、ホストに知らせる
fn request_join(rv: &Rendezvous, g: &mut Inner, info: PeerInfo, room: String) {
    let me = info.user_id.clone();
    if room.len() > MAX_ROOM_NAME {
        send_to(g, &me, error("ルーム名が長すぎます"));
        return;
    }
    g.denied.retain(|_, t| t.elapsed() < DENIED_COOLDOWN);
    if g.denied.contains_key(&me) {
        send_to(g, &me, ServerMsg::LobbyDenied { room });
        return;
    }
    g.waiting.retain(|(p, _)| p.user_id != me);
    if g.waiting.len() >= MAX_WAITING {
        send_to(g, &me, error("待合室がいっぱいです. 時間をおいてください"));
        return;
    }
    g.waiting.push((info, room.clone()));
    send_to(g, &me, ServerMsg::LobbyWait { room });
    notify_lobby(rv, g);
}

/// ホストが待っている人を入れる / 断る
fn admit(rv: &Rendezvous, g: &mut Inner, user: &str, accept: bool) {
    let Some(i) = g.waiting.iter().position(|(p, _)| p.user_id == user) else { return };
    let (_, room) = g.waiting.remove(i);
    // ニックネームは待っている間に変わっているかもしれないので、今の情報を使う
    let info = g.clients.get(user).map(|c| c.info.clone());
    if accept {
        g.admitted.insert(user.to_string());
        tracing::info!("rendezvous: {user} を待合室から入れました");
        send_to(g, user, ServerMsg::LobbyAdmitted { turn: rv.turn_for(user) });
        if let Some(info) = info {
            join_room(g, info, room);
        }
    } else {
        g.denied.insert(user.to_string(), Instant::now());
        tracing::info!("rendezvous: {user} の参加を断りました");
        send_to(g, user, ServerMsg::LobbyDenied { room });
    }
    notify_lobby(rv, g);
}

/// ホストに、待っている人の一覧を送る
fn notify_lobby(rv: &Rendezvous, g: &Inner) {
    if let Some(host) = &rv.host_id {
        let waiting = g.waiting.iter().map(|(p, _)| p.clone()).collect();
        send_to(g, host, ServerMsg::Lobby { waiting });
    }
}

fn leave_room(g: &mut Inner, me: &UserId, room: &str) {
    if let Some(c) = g.clients.get_mut(me) {
        c.rooms.remove(room);
    }
    let mut notify = vec![];
    if let Some(members) = g.rooms.get_mut(room) {
        members.remove(me);
        notify = members.iter().cloned().collect();
        if members.is_empty() {
            g.rooms.remove(room);
        }
    }
    for u in notify {
        send_to(g, &u, ServerMsg::PeerLeft { room: room.to_string(), user_id: me.clone() });
    }
}

fn disconnect(rv: &Rendezvous, me: &UserId, conn: u64) {
    let mut g = rv.inner.lock();
    // つなぎ直した新しい接続なら何もしない
    if g.clients.get(me).map(|c| c.conn) != Some(conn) {
        return;
    }
    for r in g.clients.get(me).map(|c| c.rooms.clone()).unwrap_or_default() {
        leave_room(&mut g, me, &r);
    }
    let client = g.clients.remove(me).unwrap();
    // 待合室で待っていた人なら、ホストの一覧から消す
    let before = g.waiting.len();
    g.waiting.retain(|(p, _)| &p.user_id != me);
    if g.waiting.len() != before {
        notify_lobby(rv, &g);
    }
    for u in &client.watch {
        if g.clients.get(u).is_some_and(|c| c.watch.contains(me)) {
            send_to(&g, u, ServerMsg::Presence { user_id: me.clone(), online: false });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn invite_rate_per_ip() {
        let mut g = Inner::default();
        let t0 = Instant::now();
        let a: IpAddr = "192.0.2.1".parse().unwrap();
        for _ in 0..INVITE_RATE_LIMIT {
            assert!(invite_allowed(&mut g, a, t0));
        }
        assert!(!invite_allowed(&mut g, a, t0));
        assert!(invite_allowed(&mut g, "192.0.2.2".parse().unwrap(), t0), "IP ごと");
        assert!(invite_allowed(&mut g, a, t0 + INVITE_RATE_WINDOW), "区切りが終われば数え直す");
    }

    #[test]
    fn invites_per_user() {
        let mut g = Inner::default();
        let (me, t0) = ("u1".to_string(), Instant::now());
        let codes: Vec<String> =
            (0..MAX_INVITES_PER_USER + 2).map(|_| create_invite(&mut g, &me, t0).unwrap()).collect();
        // 古いものから消える
        assert_eq!(g.invites.len(), MAX_INVITES_PER_USER);
        assert!(!g.invites.contains_key(&codes[0]) && g.invites.contains_key(codes.last().unwrap()));
        // 期限切れは作るときに外す
        create_invite(&mut g, &me, t0 + INVITE_TTL).unwrap();
        assert_eq!((g.invites.len(), g.user_invites[&me].len()), (1, 1));
    }

    #[test]
    fn connection_limits() {
        let conns = Arc::new(Mutex::new(Conns::default()));
        let a: IpAddr = "2001:db8::1".parse().unwrap();
        let held: Vec<_> = (0..MAX_CONNECTIONS_PER_IP).map(|_| ConnGuard::take(&conns, a).unwrap()).collect();
        assert!(ConnGuard::take(&conns, "2001:db8::2".parse().unwrap()).is_none(), "IPv6 は /64 ごと");
        assert!(ConnGuard::take(&conns, "192.0.2.1".parse().unwrap()).is_some());
        drop(held);
        assert!(ConnGuard::take(&conns, a).is_some());
        assert_eq!(conns.lock().total, 0);
    }
}
