//! 結合テストの共通部分: ランデブーを立て、2 人の P2P 接続をつなぐ.

use std::sync::Arc;
use std::time::Duration;

use tokio::net::{TcpListener, UdpSocket};
use tokio::sync::mpsc;
use tsumami_identity::Identity;
use tsumami_protocol::{ClientMsg, PeerInfo, ServerMsg};
use tsumami_transport::turn::TurnConfig;
use tsumami_transport::{PeerConfig, PeerEvent, PeerHandle, Signaling, Signer, spawn_peer};

pub type Events = mpsc::UnboundedReceiver<(String, PeerEvent)>;

struct Side {
    id: Arc<Identity>,
    sig: Signaling,
    server_rx: mpsc::UnboundedReceiver<ServerMsg>,
    stun: Option<std::net::SocketAddr>,
}

fn signer(id: &Arc<Identity>) -> Signer {
    let id = id.clone();
    Arc::new(move |m: &[u8]| id.sign(m))
}

async fn side(url: &str, nick: &str) -> Side {
    let id = Arc::new(Identity::generate());
    let (tx, rx) = mpsc::unbounded_channel();
    let (sig, info) = Signaling::connect(url, id.public_key_b64(), nick.into(), signer(&id), None, tx).await.unwrap();
    Side { id, sig, server_rx: rx, stun: info.stun }
}

fn info(s: &Side, nick: &str) -> PeerInfo {
    PeerInfo { user_id: s.id.user_id(), public_key: s.id.public_key_b64(), nickname: nick.into() }
}

/// 接続できた 2 人(A と B の接続と、それぞれのイベント)
pub struct Pair {
    pub pa: PeerHandle,
    pub pb: PeerHandle,
    pub a_rx: Events,
    pub b_rx: Events,
}

/// ランデブーを立て、A と B を P2P でつなぐ(接続情報はランデブー経由で渡す)
pub async fn connect_pair(turn_a: Option<TurnConfig>, turn_b: Option<TurnConfig>) -> Pair {
    let ws = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let stun = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let url = format!("ws://{}/ws", ws.local_addr().unwrap());
    tokio::spawn(tsumami_rendezvous::serve(ws, Some(stun)));

    let mut a = side(&url, "A").await;
    let mut b = side(&url, "B").await;
    assert!(a.stun.is_some());
    let (a_info, b_info) = (info(&a, "A"), info(&b, "B"));
    let a_offers = a_info.user_id < b_info.user_id;
    // 同じプロセスで両方を動かすので、イベントは接続ごとに分ける
    let (a_tx, mut a_rx) = mpsc::unbounded_channel();
    let (b_tx, mut b_rx) = mpsc::unbounded_channel();
    let pa = spawn_peer(
        PeerConfig { remote: b_info.clone(), offerer: a_offers, stun: a.stun, turn: turn_a },
        signer(&a.id),
        a_tx,
    );
    let pb = spawn_peer(
        PeerConfig { remote: a_info.clone(), offerer: !a_offers, stun: b.stun, turn: turn_b },
        signer(&b.id),
        b_tx,
    );

    let (mut a_ok, mut b_ok) = (false, false);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    while !(a_ok && b_ok) {
        tokio::select! {
            Some((_, e)) = a_rx.recv() => match e {
                PeerEvent::Signal(p) => a.sig.send(ClientMsg::Signal { to: b_info.user_id.clone(), payload: p }),
                PeerEvent::Connected => a_ok = true,
                PeerEvent::Error(e) => panic!("A: {e}"),
                _ => {}
            },
            Some((_, e)) = b_rx.recv() => match e {
                PeerEvent::Signal(p) => b.sig.send(ClientMsg::Signal { to: a_info.user_id.clone(), payload: p }),
                PeerEvent::Connected => b_ok = true,
                PeerEvent::Error(e) => panic!("B: {e}"),
                _ => {}
            },
            Some(m) = a.server_rx.recv() => if let ServerMsg::Signal { payload, .. } = m { pa.send(tsumami_transport::PeerCmd::Signal(payload)); },
            Some(m) = b.server_rx.recv() => if let ServerMsg::Signal { payload, .. } = m { pb.send(tsumami_transport::PeerCmd::Signal(payload)); },
            _ = tokio::time::sleep_until(deadline) => panic!("接続できませんでした"),
        }
    }
    Pair { pa, pb, a_rx, b_rx }
}
