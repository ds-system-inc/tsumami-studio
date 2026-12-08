//! TURN 経由の接続: 2 人とも relay の候補だけを使い(`relay_only`)、TURN サーバーを通してつながる.
//!
//! TURN サーバーは補助サーバーと同じもの(`tsumami-turn` の `server`)をテストの中に立てる.
//! TURN サーバーとの間は UDP・TCP・TLS(テスト用の自己署名証明書)の 3 通り. 認証はユーザー名とパスワード、
//! または共有の秘密(TURN の REST API).
//! 環境変数 `TSUMAMI_TEST_TURN="turn:127.0.0.1:3478,ユーザー名,パスワード"` があれば、UDP の試験は代わりにその TURN サーバー
//! (coturn など)を使う.

mod common;

use std::sync::Arc;
use std::time::Duration;

use tokio::net::{TcpListener, UdpSocket};
use tokio::sync::mpsc;
use tsumami_identity::Identity;
use tsumami_protocol::PeerMsg;
use tsumami_transport::turn::*;
use tsumami_transport::{PeerCmd, PeerEvent, Signaling};
use tsumami_turn::server::{TurnServer, TurnServerConfig};

/// TURN サーバーの認証の方式
enum Auth {
    Static(&'static str, &'static str),
    /// 共有の秘密(REST API)
    Secret(&'static str),
}

/// TURN サーバーを立てる. 戻り値は (URL, サーバー)
async fn turn_server(auth: Auth, transport: Transport) -> (String, Arc<TurnServer>) {
    let mut cfg = TurnServerConfig { allow_loopback_peers: true, port_min: 0, port_max: 0, ..Default::default() };
    match auth {
        Auth::Static(u, p) => {
            cfg.users.insert(u.into(), p.into());
        }
        Auth::Secret(s) => cfg.secrets.push(s.into()),
    }
    let server = TurnServer::new(cfg);
    let url = match transport {
        Transport::Udp => {
            let sock = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
            let addr = sock.local_addr().unwrap();
            tokio::spawn(server.clone().serve_udp(sock));
            format!("turn:{addr}")
        }
        Transport::Tcp => {
            let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = l.local_addr().unwrap();
            tokio::spawn(server.clone().serve_tcp(l, None));
            format!("turn:{addr}?transport=tcp")
        }
        Transport::Tls => {
            // テスト用の自己署名証明書(localhost). クライアントには追加で信頼させる
            let cert = rcgen::generate_simple_self_signed(vec!["localhost".to_string()]).unwrap();
            add_root_certificate(cert.cert.der().to_vec());
            let key = rustls::pki_types::PrivateKeyDer::Pkcs8(cert.signing_key.serialize_der().into());
            let cfg = rustls::ServerConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
                .with_safe_default_protocol_versions()
                .unwrap()
                .with_no_client_auth()
                .with_single_cert(vec![cert.cert.der().clone()], key)
                .unwrap();
            let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = l.local_addr().unwrap().port();
            tokio::spawn(server.clone().serve_tcp(l, Some(tokio_rustls::TlsAcceptor::from(Arc::new(cfg)))));
            format!("turns:localhost:{port}")
        }
    };
    (url, server)
}

/// 2 人を TURN だけでつなぎ、メッセージが届くことと、TURN サーバーを通ったことを確かめる
async fn exchange_through(cfg_a: TurnConfig, cfg_b: TurnConfig, server: Option<Arc<TurnServer>>) {
    let _ = tracing_subscriber::fmt().with_env_filter("info,str0m=warn").try_init();
    let common::Pair { pa, pb, mut a_rx, mut b_rx } = common::connect_pair(Some(cfg_a), Some(cfg_b)).await;
    pa.send(PeerCmd::Send(PeerMsg::Chat { text: "A から".into() }));
    pb.send(PeerCmd::Send(PeerMsg::Chat { text: "B から".into() }));
    let (mut got_a, mut got_b) = (false, false);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while !(got_a && got_b) {
        tokio::select! {
            Some((_, e)) = a_rx.recv() => if let PeerEvent::Message(PeerMsg::Chat { text }) = e { assert_eq!(text, "B から"); got_a = true; },
            Some((_, e)) = b_rx.recv() => if let PeerEvent::Message(PeerMsg::Chat { text }) = e { assert_eq!(text, "A から"); got_b = true; },
            _ = tokio::time::sleep_until(deadline) => panic!("TURN 経由でメッセージが届きませんでした"),
        }
    }
    if let Some(s) = server {
        assert!(s.snapshot().relayed_packets > 10, "TURN サーバーを通っていません");
    }
    pa.send(PeerCmd::Close);
    pb.send(PeerCmd::Close);
}

fn relay_only(url: &str, user: &str, pass: &str) -> TurnConfig {
    TurnConfig {
        url: url.into(),
        username: user.into(),
        credential: pass.into(),
        relay_only: true,
        ..Default::default()
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn connect_through_turn_only() {
    match std::env::var("TSUMAMI_TEST_TURN") {
        Ok(v) => {
            let p: Vec<&str> = v.split(',').collect();
            let cfg = relay_only(p[0], p[1], p[2]);
            exchange_through(cfg.clone(), cfg, None).await;
        }
        Err(_) => {
            let (url, server) = turn_server(Auth::Static("alice", "secret"), Transport::Udp).await;
            let cfg = relay_only(&url, "alice", "secret");
            exchange_through(cfg.clone(), cfg, Some(server)).await;
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn connect_through_tcp_turn() {
    let (url, server) = turn_server(Auth::Static("alice", "secret"), Transport::Tcp).await;
    let cfg = relay_only(&url, "alice", "secret");
    exchange_through(cfg.clone(), cfg, Some(server)).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn connect_through_tls_turn() {
    let (url, server) = turn_server(Auth::Static("alice", "secret"), Transport::Tls).await;
    let cfg = relay_only(&url, "alice", "secret");
    exchange_through(cfg.clone(), cfg, Some(server)).await;
}

/// 共有の秘密(REST API): A は秘密から認証情報を作り、B は A(ホスト)が作った期限付きの認証情報を使う
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn rest_api_secret_and_granted_credentials() {
    let (url, server) = turn_server(Auth::Secret("north-wind"), Transport::Tcp).await;
    let host = TurnConfig { url, secret: "north-wind".into(), relay_only: true, share: true, ..Default::default() };
    let guest = TurnConfig { relay_only: true, ..TurnConfig::from_host(host.grant("tsm_guest")) };
    assert!(guest.secret.is_empty() && guest.username.ends_with(":tsm_guest"));
    exchange_through(host, guest, Some(server)).await;
}

#[tokio::test]
async fn wrong_password_is_rejected() {
    let (url, _) = turn_server(Auth::Static("alice", "secret"), Transport::Udp).await;
    let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let cfg = relay_only(&url, "alice", "wrong");
    let e = TurnClient::allocate(&socket, &cfg).await.err().expect("認証に失敗するはず");
    assert!(format!("{e:#}").contains("認証に失敗"), "{e:#}");
    let ok = TurnConfig { credential: "secret".into(), ..cfg };
    let c = TurnClient::allocate(&socket, &ok).await.unwrap();
    assert_eq!(c.server.to_string(), url.trim_start_matches("turn:"));
    assert_eq!(c.mapped, Some(socket.local_addr().unwrap()));
    // 期限の切れた REST の認証情報は断られる
    let (url, _) = turn_server(Auth::Secret("s"), Transport::Tcp).await;
    let (user, pass) = rest_credentials("s", "x", std::time::SystemTime::now() - Duration::from_secs(60));
    let old = TurnConfig { url, username: user, credential: pass, ..Default::default() };
    assert!(TurnClient::allocate(&socket, &old).await.is_err());
}

/// ホストモードのランデブーは、認証できた参加者にだけ、ホストの TURN サーバーの設定を渡す
#[tokio::test]
async fn host_shares_turn_with_authenticated_guests() {
    let host = Arc::new(Identity::generate());
    let h = host.clone();
    let turn_cfg =
        TurnConfig { url: "turns:turn.example:5349".into(), secret: "s3".into(), share: true, ..Default::default() };
    let grant: tsumami_rendezvous::TurnGrant = Arc::new(move |user: &str| Some(turn_cfg.grant(user)));
    let host_key = tsumami_rendezvous::HostKey {
        public_key: host.public_key_b64(),
        sign: Arc::new(move |m: &[u8]| h.sign(m)),
        turn: Some(grant),
        admit: None,
    };
    let ws = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("ws://{}/ws", ws.local_addr().unwrap());
    tokio::spawn(tsumami_rendezvous::serve_with(ws, None, Some(host_key)));

    let guest = Arc::new(Identity::generate());
    let g = guest.clone();
    let (tx, _rx) = mpsc::unbounded_channel();
    let (_sig, info) = Signaling::connect(
        &url,
        guest.public_key_b64(),
        "ゲスト".into(),
        Arc::new(move |m: &[u8]| g.sign(m)),
        Some(&host.public_key_b64()),
        tx,
    )
    .await
    .unwrap();
    let t = info.turn.expect("ホストの TURN が届くはず");
    assert_eq!(t.url, "turns:turn.example:5349");
    assert!(t.username.ends_with(&format!(":{}", guest.user_id())));
    assert!(!t.credential.contains("s3"));

    // 補助サーバー(ホストでない)は渡さない
    let ws = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("ws://{}/ws", ws.local_addr().unwrap());
    tokio::spawn(tsumami_rendezvous::serve(ws, None));
    let g = guest.clone();
    let (tx, _rx) = mpsc::unbounded_channel();
    let (_sig, info) = Signaling::connect(
        &url,
        guest.public_key_b64(),
        "ゲスト".into(),
        Arc::new(move |m: &[u8]| g.sign(m)),
        None,
        tx,
    )
    .await
    .unwrap();
    assert!(info.turn.is_none());
}
