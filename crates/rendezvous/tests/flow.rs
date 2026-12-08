//! 2 人のクライアントが認証し、ルームに入り、接続情報を中継し合う.

use futures_util::{SinkExt, StreamExt};
use tokio::net::TcpListener;
use tokio_tungstenite::tungstenite::Message;
use tsumami_identity::Identity;
use tsumami_protocol::{ClientMsg, ServerMsg, SignalPayload};

type Ws = tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

async fn send(ws: &mut Ws, m: ClientMsg) {
    ws.send(Message::Text(m.to_json().into())).await.unwrap();
}

async fn recv(ws: &mut Ws) -> ServerMsg {
    loop {
        if let Message::Text(t) = ws.next().await.unwrap().unwrap() {
            return serde_json::from_str(&t).unwrap();
        }
    }
}

async fn login(url: &str, id: &Identity, nick: &str) -> Ws {
    let (mut ws, _) = tokio_tungstenite::connect_async(url).await.unwrap();
    send(&mut ws, ClientMsg::Hello { public_key: id.public_key_b64(), nickname: nick.into(), host_challenge: None })
        .await;
    let ServerMsg::Challenge { nonce, .. } = recv(&mut ws).await else { panic!("challenge") };
    send(&mut ws, ClientMsg::Auth { signature: id.sign(nonce.as_bytes()) }).await;
    let ServerMsg::Welcome { user_id, .. } = recv(&mut ws).await else { panic!("welcome") };
    assert_eq!(user_id, id.user_id());
    ws
}

#[tokio::test]
async fn join_signal_presence_invite() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(tsumami_rendezvous::serve(listener, None));
    let url = format!("ws://{addr}/ws");
    let (a, b) = (Identity::generate(), Identity::generate());
    let mut wa = login(&url, &a, "A").await;
    let mut wb = login(&url, &b, "B").await;

    // ルーム
    send(&mut wa, ClientMsg::Join { room: "r1".into() }).await;
    assert_eq!(recv(&mut wa).await, ServerMsg::RoomPeers { room: "r1".into(), peers: vec![] });
    send(&mut wb, ClientMsg::Join { room: "r1".into() }).await;
    let ServerMsg::RoomPeers { peers, .. } = recv(&mut wb).await else { panic!() };
    assert_eq!(peers[0].user_id, a.user_id());
    let ServerMsg::PeerJoined { peer, .. } = recv(&mut wa).await else { panic!() };
    assert_eq!(peer.nickname, "B");

    // 接続情報の中継
    let payload = SignalPayload::Offer { sdp: "v=0".into(), fingerprint_sig: "x".into() };
    send(&mut wa, ClientMsg::Signal { to: b.user_id(), payload: payload.clone() }).await;
    assert_eq!(recv(&mut wb).await, ServerMsg::Signal { from: a.user_id(), payload });

    // お互いに登録したときだけオンライン状態を知らせる
    send(&mut wa, ClientMsg::Watch { users: vec![b.user_id()] }).await;
    send(&mut wb, ClientMsg::Watch { users: vec![a.user_id()] }).await;
    assert_eq!(recv(&mut wa).await, ServerMsg::Presence { user_id: b.user_id(), online: true });
    assert_eq!(recv(&mut wb).await, ServerMsg::Presence { user_id: a.user_id(), online: true });

    // 招待コード → 友達申請 → 承認
    send(&mut wa, ClientMsg::CreateInvite).await;
    let ServerMsg::Invite { code, .. } = recv(&mut wa).await else { panic!() };
    send(&mut wb, ClientMsg::UseInvite { code: code.to_lowercase() }).await;
    let ServerMsg::FriendRequest { from } = recv(&mut wa).await else { panic!() };
    assert_eq!(from.user_id, b.user_id());
    send(&mut wa, ClientMsg::FriendResponse { to: b.user_id(), accept: true }).await;
    let ServerMsg::FriendResponse { from, accept } = recv(&mut wb).await else { panic!() };
    assert!(accept && from.user_id == a.user_id());

    // 切断すると、ルームと友達に知らせる
    drop(wb);
    let m1 = recv(&mut wa).await;
    let m2 = recv(&mut wa).await;
    assert!([&m1, &m2].contains(&&ServerMsg::PeerLeft { room: "r1".into(), user_id: b.user_id() }));
    assert!([&m1, &m2].contains(&&ServerMsg::Presence { user_id: b.user_id(), online: false }));
}

#[tokio::test]
async fn rejects_bad_signature() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(tsumami_rendezvous::serve(listener, None));
    let (mut ws, _) = tokio_tungstenite::connect_async(format!("ws://{addr}/ws")).await.unwrap();
    let (a, other) = (Identity::generate(), Identity::generate());
    send(&mut ws, ClientMsg::Hello { public_key: a.public_key_b64(), nickname: "A".into(), host_challenge: None })
        .await;
    let ServerMsg::Challenge { nonce, .. } = recv(&mut ws).await else { panic!() };
    send(&mut ws, ClientMsg::Auth { signature: other.sign(nonce.as_bytes()) }).await;
    assert!(matches!(recv(&mut ws).await, ServerMsg::Error { .. }));
}

/// 1 人が入れるルームの数・ルーム名の長さには上限がある
#[tokio::test]
async fn room_limits() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(tsumami_rendezvous::serve(listener, None));
    let url = format!("ws://{addr}/ws");
    let a = Identity::generate();
    let mut wa = login(&url, &a, "A").await;
    for i in 0..16 {
        send(&mut wa, ClientMsg::Join { room: format!("r{i}") }).await;
        assert!(matches!(recv(&mut wa).await, ServerMsg::RoomPeers { .. }), "{i}");
    }
    send(&mut wa, ClientMsg::Join { room: "r16".into() }).await;
    assert!(matches!(recv(&mut wa).await, ServerMsg::Error { .. }));
    // 出ればまた入れる. 入っているルームに入り直すのはよい
    send(&mut wa, ClientMsg::Leave { room: "r0".into() }).await;
    send(&mut wa, ClientMsg::Join { room: "r1".into() }).await;
    assert!(matches!(recv(&mut wa).await, ServerMsg::RoomPeers { .. }));
    send(&mut wa, ClientMsg::Join { room: "r16".into() }).await;
    assert!(matches!(recv(&mut wa).await, ServerMsg::RoomPeers { .. }));
    send(&mut wa, ClientMsg::Join { room: "x".repeat(200) }).await;
    assert!(matches!(recv(&mut wa).await, ServerMsg::Error { .. }));
}

/// 認証しないままの接続は切る(10 秒)
#[tokio::test]
async fn auth_timeout() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(tsumami_rendezvous::serve(listener, None));
    let (mut ws, _) = tokio_tungstenite::connect_async(format!("ws://{addr}/ws")).await.unwrap();
    let r = tokio::time::timeout(std::time::Duration::from_secs(30), ws.next()).await.expect("切られる");
    assert!(!matches!(r, Some(Ok(Message::Text(_)))));
}

/// ホストモードの待合室: 承認されるまでルームに入れず、接続情報も中継しない. 友達は自動で入れる
#[tokio::test]
async fn lobby() {
    use std::sync::Arc;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let h = Arc::new(Identity::generate());
    let (p, q, f) = (Identity::generate(), Identity::generate(), Identity::generate());
    let (hk, fid) = (h.clone(), f.user_id());
    let host = tsumami_rendezvous::HostKey {
        public_key: h.public_key_b64(),
        sign: Arc::new(move |m: &[u8]| hk.sign(m)),
        turn: Some(Arc::new(|u: &str| {
            Some(tsumami_protocol::TurnServer { url: "turn:x:3478".into(), username: u.into(), credential: "c".into() })
        })),
        admit: Some(Arc::new(move |p: &tsumami_protocol::PeerInfo| p.user_id == fid)),
    };
    tokio::spawn(tsumami_rendezvous::serve_with(listener, None, Some(host)));
    let url = format!("ws://{addr}/ws");
    let mut wh = login(&url, &h, "H").await;
    send(&mut wh, ClientMsg::Join { room: "r".into() }).await;
    assert!(matches!(recv(&mut wh).await, ServerMsg::RoomPeers { .. }));

    // 承認前: 待合室に入り、ホストに知らされる. TURN の設定はまだ渡さない
    let (mut wp, turn) = login_turn(&url, &p, "P").await;
    assert!(turn.is_none());
    send(&mut wp, ClientMsg::Join { room: "r".into() }).await;
    assert_eq!(recv(&mut wp).await, ServerMsg::LobbyWait { room: "r".into() });
    let ServerMsg::Lobby { waiting } = recv(&mut wh).await else { panic!() };
    assert_eq!(waiting.iter().map(|w| w.nickname.as_str()).collect::<Vec<_>>(), ["P"]);
    // 承認前は接続情報をやり取りできない(どちら向きも)
    let payload = SignalPayload::Offer { sdp: "v=0 c=IN IP4 192.0.2.1".into(), fingerprint_sig: "x".into() };
    send(&mut wp, ClientMsg::Signal { to: h.user_id(), payload: payload.clone() }).await;
    assert!(matches!(recv(&mut wp).await, ServerMsg::Error { .. }));
    send(&mut wh, ClientMsg::Signal { to: p.user_id(), payload: payload.clone() }).await;
    assert!(matches!(recv(&mut wh).await, ServerMsg::Error { .. }));
    // ホスト以外は承認できない
    send(&mut wp, ClientMsg::LobbyAdmit { user_id: p.user_id(), accept: true }).await;
    assert!(matches!(recv(&mut wp).await, ServerMsg::Error { .. }));

    // 承認: TURN の設定を受け取り、ルームに入る
    send(&mut wh, ClientMsg::LobbyAdmit { user_id: p.user_id(), accept: true }).await;
    let ServerMsg::LobbyAdmitted { turn } = recv(&mut wp).await else { panic!() };
    assert_eq!(turn.unwrap().username, p.user_id());
    let ServerMsg::RoomPeers { peers, .. } = recv(&mut wp).await else { panic!() };
    assert_eq!(peers[0].user_id, h.user_id());
    assert!(matches!(recv(&mut wh).await, ServerMsg::PeerJoined { .. }));
    assert_eq!(recv(&mut wh).await, ServerMsg::Lobby { waiting: vec![] });
    send(&mut wh, ClientMsg::Signal { to: p.user_id(), payload: payload.clone() }).await;
    assert_eq!(recv(&mut wp).await, ServerMsg::Signal { from: h.user_id(), payload });

    // 断る: 知らせ、しばらくはもう一度求めてもすぐ断る
    let mut wq = login(&url, &q, "Q").await;
    send(&mut wq, ClientMsg::Join { room: "r".into() }).await;
    assert!(matches!(recv(&mut wq).await, ServerMsg::LobbyWait { .. }));
    assert!(matches!(recv(&mut wh).await, ServerMsg::Lobby { .. }));
    send(&mut wh, ClientMsg::LobbyAdmit { user_id: q.user_id(), accept: false }).await;
    assert_eq!(recv(&mut wq).await, ServerMsg::LobbyDenied { room: "r".into() });
    assert_eq!(recv(&mut wh).await, ServerMsg::Lobby { waiting: vec![] });
    send(&mut wq, ClientMsg::Join { room: "r".into() }).await;
    assert_eq!(recv(&mut wq).await, ServerMsg::LobbyDenied { room: "r".into() });

    // 友達(ホストの決まりで自動で入れる人)は待たない
    let (mut wf, turn) = login_turn(&url, &f, "F").await;
    assert!(turn.is_some());
    send(&mut wf, ClientMsg::Join { room: "r".into() }).await;
    let ServerMsg::RoomPeers { peers, .. } = recv(&mut wf).await else { panic!() };
    assert_eq!(peers.len(), 2);

    // 待っている人が切断したら、ホストの一覧から消える
    let r = Identity::generate();
    let mut wr = login(&url, &r, "R").await;
    send(&mut wr, ClientMsg::Join { room: "r".into() }).await;
    assert!(matches!(recv(&mut wr).await, ServerMsg::LobbyWait { .. }));
    loop {
        if let ServerMsg::Lobby { waiting } = recv(&mut wh).await {
            assert_eq!(waiting.len(), 1);
            break;
        }
    }
    drop(wr);
    assert_eq!(recv(&mut wh).await, ServerMsg::Lobby { waiting: vec![] });
}

async fn login_turn(url: &str, id: &Identity, nick: &str) -> (Ws, Option<tsumami_protocol::TurnServer>) {
    let (mut ws, _) = tokio_tungstenite::connect_async(url).await.unwrap();
    send(&mut ws, ClientMsg::Hello { public_key: id.public_key_b64(), nickname: nick.into(), host_challenge: None })
        .await;
    let ServerMsg::Challenge { nonce, .. } = recv(&mut ws).await else { panic!("challenge") };
    send(&mut ws, ClientMsg::Auth { signature: id.sign(nonce.as_bytes()) }).await;
    let ServerMsg::Welcome { turn, .. } = recv(&mut ws).await else { panic!("welcome") };
    (ws, turn)
}

#[tokio::test]
async fn long_nickname_and_room_are_limited() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(tsumami_rendezvous::serve(listener, None));
    let url = format!("ws://{addr}/ws");
    let (a, b) = (Identity::generate(), Identity::generate());
    let long = "あ".repeat(1000);
    let mut wa = login(&url, &a, &long).await;
    let mut wb = login(&url, &b, "B").await;
    // 中継するニックネームは上限の長さに切る(名乗ったとき・変えたとき)
    send(&mut wa, ClientMsg::Join { room: "r".into() }).await;
    recv(&mut wa).await;
    send(&mut wb, ClientMsg::Join { room: "r".into() }).await;
    let ServerMsg::RoomPeers { peers, .. } = recv(&mut wb).await else { panic!() };
    assert_eq!(peers[0].nickname.chars().count(), tsumami_protocol::MAX_NICKNAME);
    recv(&mut wa).await;
    send(&mut wa, ClientMsg::SetNickname { nickname: long.clone() }).await;
    send(&mut wa, ClientMsg::Call { to: b.user_id(), room: "r".into() }).await;
    let ServerMsg::Call { from, .. } = recv(&mut wb).await else { panic!() };
    assert_eq!(from.nickname.chars().count(), tsumami_protocol::MAX_NICKNAME);
    // 長すぎるルーム名の呼び出しは中継しない
    send(&mut wa, ClientMsg::Call { to: b.user_id(), room: "x".repeat(1000) }).await;
    assert!(matches!(recv(&mut wa).await, ServerMsg::Error { .. }));
}
