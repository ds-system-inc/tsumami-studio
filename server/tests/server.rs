//! 補助サーバーの結合テスト: サーバーを立て、アプリのランデブーへの接続・TURN クライアント(UDP・TCP・TLS・REST)・API・HTTPS・終了を確かめる.

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use base64::Engine;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpStream, UdpSocket};
use tokio::sync::{mpsc, oneshot};
use tsumami_identity::Identity;
use tsumami_server::config::Config;
use tsumami_server::{Ctx, Server};
use tsumami_transport::Signaling;
use tsumami_transport::turn::{TurnClient, TurnConfig, add_root_certificate, rest_credentials};

const ADMIN: &str = "admin-token-1";

/// テスト用の自己署名証明書(localhost)を PEM で書き出す. 戻り値は (証明書, 秘密鍵, 証明書の DER)
fn write_cert() -> (PathBuf, PathBuf, Vec<u8>) {
    let c = rcgen::generate_simple_self_signed(vec!["localhost".to_string()]).unwrap();
    let pem = |label: &str, der: &[u8]| {
        let b = base64::engine::general_purpose::STANDARD.encode(der);
        let lines: Vec<&str> = b.as_bytes().chunks(64).map(|l| std::str::from_utf8(l).unwrap()).collect();
        format!("-----BEGIN {label}-----\n{}\n-----END {label}-----\n", lines.join("\n"))
    };
    let dir = std::env::temp_dir().join(format!("tsumami-server-test-{}", hex::encode(rand::random::<[u8; 6]>())));
    std::fs::create_dir_all(&dir).unwrap();
    let (cert, key) = (dir.join("cert.pem"), dir.join("key.pem"));
    std::fs::write(&cert, pem("CERTIFICATE", c.cert.der())).unwrap();
    std::fs::write(&key, pem("PRIVATE KEY", &c.signing_key.serialize_der())).unwrap();
    (cert, key, c.cert.der().to_vec())
}

fn config(cert: &Path, key: &Path, https: bool) -> Config {
    let text = format!(
        r#"
        [http]
        listen = "127.0.0.1:0"
        tls = {https}
        [tls]
        cert = "{}"
        key = "{}"
        [stun]
        listen = "127.0.0.1:0"
        [turn]
        enabled = true
        tcp_listen = "127.0.0.1:0"
        tls_listen = "127.0.0.1:0"
        relay_ip = "127.0.0.1"
        port_min = 0
        port_max = 0
        secrets = ["rest-secret"]
        allow_loopback_peers = true
        [turn.users]
        alice = "pw"
        [api]
        admin_tokens = ["{ADMIN}"]
        [viewer]
        token_secret = "viewer-secret"
        "#,
        cert.display(),
        key.display()
    );
    Config::parse(&text, &[]).unwrap()
}

/// サーバーを動かす. 戻り値の送り手で止める
async fn start(cfg: Config) -> (Arc<Ctx>, oneshot::Sender<()>, tokio::task::JoinHandle<anyhow::Result<()>>) {
    let server = Server::bind(cfg).await.unwrap();
    let ctx = server.ctx().clone();
    let (tx, rx) = oneshot::channel::<()>();
    let h = tokio::spawn(server.run(async move {
        let _ = rx.await;
    }));
    (ctx, tx, h)
}

/// HTTP/1.1 の要求を 1 つ送り、(状態, 本文) を返す
async fn http<S: AsyncRead + AsyncWrite + Unpin>(
    mut s: S,
    method: &str,
    path: &str,
    token: Option<&str>,
    body: &str,
) -> (u16, String) {
    let auth = token.map(|t| format!("Authorization: Bearer {t}\r\n")).unwrap_or_default();
    let req = format!(
        "{method} {path} HTTP/1.1\r\nHost: localhost\r\n{auth}Content-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    s.write_all(req.as_bytes()).await.unwrap();
    let mut out = vec![];
    let _ = s.read_to_end(&mut out).await;
    let text = String::from_utf8_lossy(&out).to_string();
    let status = text.split(' ').nth(1).unwrap().parse().unwrap();
    let body = text.split_once("\r\n\r\n").map(|(_, b)| b.to_string()).unwrap_or_default();
    (status, body)
}

async fn api(addr: SocketAddr, method: &str, path: &str, token: Option<&str>, body: &str) -> (u16, serde_json::Value) {
    let (s, b) = http(TcpStream::connect(addr).await.unwrap(), method, path, token, body).await;
    (s, serde_json::from_str(&b).unwrap_or(serde_json::Value::Null))
}

async fn allocate(url: String, user: &str, pass: &str) -> anyhow::Result<TurnClient> {
    let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let cfg = TurnConfig { url, username: user.into(), credential: pass.into(), ..Default::default() };
    TurnClient::allocate(&socket, &cfg).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn rendezvous_turn_and_api() {
    let _ = tracing_subscriber::fmt().with_env_filter("info").try_init();
    let (cert, key, der) = write_cert();
    add_root_certificate(der);
    let (ctx, stop, handle) = start(config(&cert, &key, false)).await;
    let p = ctx.ports;

    // ランデブー: アプリと同じ接続(STUN のポートも知らせる)
    let id = Arc::new(Identity::generate());
    let i = id.clone();
    let (tx, _rx) = mpsc::unbounded_channel();
    let (_sig, info) = Signaling::connect(
        &format!("ws://{}/ws", p.http),
        id.public_key_b64(),
        "A".into(),
        Arc::new(move |m: &[u8]| i.sign(m)),
        None,
        tx,
    )
    .await
    .unwrap();
    assert_eq!(info.stun.map(|a| a.port()), p.stun.map(|a| a.port()));

    // TURN: UDP・TCP・TLS、固定のユーザーと REST の認証情報
    let udp = format!("turn:{}", p.stun.unwrap());
    let tcp = format!("turn:{}?transport=tcp", p.turn_tcp.unwrap());
    let tls = format!("turns:localhost:{}", p.turn_tls.unwrap().port());
    let (ru, rp) = rest_credentials("rest-secret", "guest", SystemTime::now() + Duration::from_secs(600));
    let mut clients = vec![];
    for url in [&udp, &tcp, &tls] {
        clients.push(allocate(url.clone(), "alice", "pw").await.unwrap_or_else(|e| panic!("{url}: {e:#}")));
        clients.push(allocate(url.clone(), &ru, &rp).await.unwrap_or_else(|e| panic!("{url} REST: {e:#}")));
    }
    assert!(clients.iter().all(|c| c.relayed.ip().is_loopback()));
    let e = allocate(udp.clone(), "alice", "wrong").await.err().unwrap();
    assert!(format!("{e:#}").contains("認証に失敗"), "{e:#}");

    // API: 管理トークン
    assert_eq!(api(p.http, "GET", "/api/v1/streams", None, "").await.0, 401);
    assert_eq!(api(p.http, "GET", "/api/v1/streams", Some("wrong"), "").await.0, 401);
    let (s, v) = api(p.http, "GET", "/api/v1/streams", Some(ADMIN), "").await;
    assert_eq!((s, v), (200, serde_json::json!({ "streams": [] })));
    assert_eq!(api(p.http, "GET", "/api/v1/streams/main", Some(ADMIN), "").await.0, 404);
    let (s, v) = api(p.http, "GET", "/api/v1/server", Some(ADMIN), "").await;
    assert_eq!(s, 200);
    assert_eq!(v["turn"]["allocations"], 6);
    assert_eq!(v["rendezvous_online"], 1);
    // 視聴トークンの発行
    let (s, v) =
        api(p.http, "POST", "/api/v1/streams/main/viewer-tokens", Some(ADMIN), r#"{"ttl_sec":60,"sub":"v1"}"#).await;
    assert_eq!(s, 200, "{v}");
    let token = v["token"].as_str().unwrap();
    assert!(ctx.access.tokens.as_ref().unwrap().verify(token, "main").is_ok());
    assert_eq!(v["urls"]["whep"], "http://localhost/whep/main");
    // ブラウザの WHEP 用の TURN(期限は視聴トークンと同じ. 名前は sub)
    let ice = &v["ice_servers"][0];
    assert_eq!(ice["urls"].as_array().unwrap().len(), 3, "{v}");
    assert!(ice["username"].as_str().unwrap().ends_with(":v1"), "{v}");
    assert!(ice["expires_at"].as_u64().unwrap() <= v["expires_at"].as_u64().unwrap() + 1, "{v}");
    allocate(udp.clone(), ice["username"].as_str().unwrap(), ice["credential"].as_str().unwrap()).await.unwrap();
    // 視聴ページ: 正しい視聴トークンのときだけ iceServers を入れる
    let page =
        |t: Option<&str>| tsumami_server::web::page_config(&ctx, "main", t, "http://localhost")["iceServers"].clone();
    assert!(page(Some(token))[0]["username"].as_str().unwrap().ends_with(":v1"));
    assert_eq!(page(None), serde_json::json!([]));
    assert_eq!(page(Some("bad")), serde_json::json!([]));
    assert_eq!(api(p.http, "POST", "/api/v1/streams/a%2Fb/viewer-tokens", Some(ADMIN), "").await.0, 400);
    // TURN の認証情報の発行 → そのまま使える
    let (s, v) = api(p.http, "POST", "/api/v1/turn/credentials", Some(ADMIN), r#"{"name":"viewer-9"}"#).await;
    assert_eq!(s, 200, "{v}");
    assert_eq!(v["urls"].as_array().unwrap().len(), 3);
    let (u, c) = (v["username"].as_str().unwrap(), v["credential"].as_str().unwrap());
    assert!(u.ends_with(":viewer-9"));
    allocate(udp.clone(), u, c).await.unwrap();

    // 終了: 合図の後、すぐに終わる
    stop.send(()).unwrap();
    tokio::time::timeout(Duration::from_secs(8), handle).await.unwrap().unwrap().unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn https_and_disabled_features() {
    let (cert, key, der) = write_cert();
    let (ctx, stop, handle) = start(config(&cert, &key, true)).await;
    // 証明書の期限を読める(rcgen の既定は遠い先)
    let left = ctx.certs.as_ref().unwrap().not_after().unwrap().duration_since(SystemTime::now()).unwrap();
    assert!(left > tsumami_server::tls::EXPIRY_WARN && ctx.certs.as_ref().unwrap().expiry_warning().is_none());
    assert_eq!(tsumami_server::tls::file_not_after(&cert), ctx.certs.as_ref().unwrap().not_after());
    // `der` の証明書だけを信じて HTTPS でつなぐ
    let connect = |der: Vec<u8>| {
        let addr = ctx.ports.http;
        async move {
            let mut roots = rustls::RootCertStore::empty();
            roots.add(rustls::pki_types::CertificateDer::from(der)).unwrap();
            let cfg = rustls::ClientConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
                .with_safe_default_protocol_versions()
                .unwrap()
                .with_root_certificates(roots)
                .with_no_client_auth();
            let tcp = TcpStream::connect(addr).await.unwrap();
            let name = rustls::pki_types::ServerName::try_from("localhost").unwrap();
            tokio_rustls::TlsConnector::from(Arc::new(cfg)).connect(name, tcp).await
        }
    };
    let tls = connect(der.clone()).await.unwrap();
    assert_eq!(http(tls, "GET", "/health", None, "").await, (200, "ok".to_string()));
    // 証明書を置き換えて読み直すと、新しい接続は新しい証明書になる(SIGHUP・更新時刻の変化で呼ばれる)
    let (cert2, key2, der2) = write_cert();
    std::fs::copy(&cert2, &cert).unwrap();
    std::fs::copy(&key2, &key).unwrap();
    assert!(ctx.certs.as_ref().unwrap().reload_if_changed(true).unwrap());
    assert!(connect(der).await.is_err(), "古い証明書のまま");
    let tls = connect(der2.clone()).await.unwrap();
    assert_eq!(http(tls, "GET", "/health", None, "").await, (200, "ok".to_string()));
    // 壊れたファイルなら前のものを使い続ける
    std::fs::write(&key, "broken").unwrap();
    assert!(ctx.certs.as_ref().unwrap().reload_if_changed(true).is_err());
    let tls = connect(der2).await.unwrap();
    assert_eq!(http(tls, "GET", "/health", None, "").await, (200, "ok".to_string()));
    std::fs::copy(&key2, &key).unwrap();
    stop.send(()).unwrap();
    tokio::time::timeout(Duration::from_secs(8), handle).await.unwrap().unwrap().unwrap();

    // ランデブー・API・TURN を切ると、それぞれのパスもポートもない(/health は残る)
    let mut cfg = config(&cert, &key, false);
    cfg.rendezvous.enabled = false;
    cfg.api.enabled = false;
    cfg.turn.enabled = false;
    let (ctx, stop, _h) = start(cfg).await;
    assert!(ctx.ports.turn_tcp.is_none() && ctx.turn.is_none());
    let (s, b) = http(TcpStream::connect(ctx.ports.http).await.unwrap(), "GET", "/health", None, "").await;
    assert_eq!((s, b.as_str()), (200, "ok"));
    assert_eq!(api(ctx.ports.http, "GET", "/api/v1/streams", Some(ADMIN), "").await.0, 404);
    assert_eq!(api(ctx.ports.http, "GET", "/ws", None, "").await.0, 404);
    // STUN だけは答える
    let s = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    s.send_to(&tsumami_rendezvous::stun::binding_request([3; 12]), ctx.ports.stun.unwrap()).await.unwrap();
    let mut b = [0u8; 200];
    let (n, _) = tokio::time::timeout(Duration::from_secs(2), s.recv_from(&mut b)).await.unwrap().unwrap();
    assert_eq!(tsumami_rendezvous::stun::parse_mapped_address(&b[..n]), Some(s.local_addr().unwrap()));
    stop.send(()).unwrap();
}
