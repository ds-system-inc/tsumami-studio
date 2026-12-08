//! ランデブー(補助サーバー / ホスト)への接続.

use std::net::SocketAddr;

use anyhow::{Context, Result, bail};
use futures_util::{SinkExt, StreamExt};
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::Message;
use tsumami_protocol::{ClientMsg, ServerMsg};

use crate::Signer;

/// ランデブーから受け取る 1 つのメッセージの大きさの上限
const MAX_MESSAGE: usize = 1 << 20;

/// 接続できたときに分かったこと
#[derive(Debug, Clone)]
pub struct SignalingInfo {
    pub user_id: String,
    /// ランデブーから見た自分のアドレス
    pub observed_addr: String,
    /// ランデブーの STUN のアドレス(あれば)
    pub stun: Option<SocketAddr>,
    /// ホストが配った TURN サーバー(ホストモードで、ホストが設定しているとき)
    pub turn: Option<tsumami_protocol::TurnServer>,
}

/// ランデブーとの接続. 送信は `send`、受信は `connect` に渡したチャネルに届く
#[derive(Clone)]
pub struct Signaling {
    tx: mpsc::UnboundedSender<ClientMsg>,
}

impl Signaling {
    /// 接続して認証する. 受け取ったメッセージは `events` に送る. 切断されると `ServerMsg::Error` を送る.
    ///
    /// `expect_host` にホストの公開鍵(base64)を渡すと、相手がその鍵を持つホストかを署名で確かめ、
    /// 違えば接続をやめる(招待リンクで参加するとき).
    pub async fn connect(
        url: &str,
        public_key: String,
        nickname: String,
        sign: Signer,
        expect_host: Option<&str>,
        events: mpsc::UnboundedSender<ServerMsg>,
    ) -> Result<(Signaling, SignalingInfo)> {
        let parsed = url::Url::parse(url).with_context(|| format!("URL が不正です: {url}"))?;
        let host = parsed.host_str().context("URL にホストがありません")?.to_string();
        // ランデブーのメッセージは小さい(SDP でも数十 KB). 大きなものを送りつけられてもメモリを使い切らないように
        let config = tokio_tungstenite::tungstenite::protocol::WebSocketConfig::default()
            .max_message_size(Some(MAX_MESSAGE))
            .max_frame_size(Some(MAX_MESSAGE));
        let (mut ws, _) = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            tokio_tungstenite::connect_async_with_config(url, Some(config), false),
        )
        .await
        .context("接続がタイムアウトしました")?
        .with_context(|| format!("{url} に接続できません"))?;

        let send = |m: ClientMsg| Message::Text(m.to_json().into());
        let host_challenge = expect_host.map(|_| hex_random());
        ws.send(send(ClientMsg::Hello { public_key, nickname, host_challenge: host_challenge.clone() })).await?;
        let nonce = match next_msg(&mut ws).await? {
            ServerMsg::Challenge { nonce, host_key, host_sig } => {
                if let (Some(expect), Some(challenge)) = (expect_host, &host_challenge) {
                    verify_host(expect, challenge, &nonce, host_key.as_deref(), host_sig.as_deref())?;
                }
                nonce
            }
            other => bail!("想定外の応答: {other:?}"),
        };
        ws.send(send(ClientMsg::Auth { signature: sign(nonce.as_bytes()) })).await?;
        let info = match next_msg(&mut ws).await? {
            ServerMsg::Welcome { user_id, observed_addr, stun_port, turn } => {
                let stun = match stun_port {
                    Some(p) => tokio::net::lookup_host((host.as_str(), p))
                        .await
                        .ok()
                        .and_then(|mut it| it.find(|a| a.is_ipv4())),
                    None => None,
                };
                SignalingInfo { user_id, observed_addr, stun, turn }
            }
            ServerMsg::Error { message } => bail!("{message}"),
            other => bail!("想定外の応答: {other:?}"),
        };

        let (tx, mut rx) = mpsc::unbounded_channel::<ClientMsg>();
        let (mut sink, mut stream) = ws.split();
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    m = rx.recv() => match m {
                        Some(m) => if sink.send(send(m)).await.is_err() { break },
                        None => { let _ = sink.close().await; break }
                    },
                    m = stream.next() => match m {
                        Some(Ok(Message::Text(t))) => match serde_json::from_str::<ServerMsg>(&t) {
                            Ok(m) => { let _ = events.send(m); }
                            Err(e) => tracing::warn!("signaling: 不正なメッセージ: {e}"),
                        },
                        Some(Ok(Message::Close(_))) | None | Some(Err(_)) => {
                            let _ = events.send(ServerMsg::Error { message: "ランデブーとの接続が切れました".into() });
                            break;
                        }
                        _ => {}
                    },
                }
            }
        });
        // 接続を保つための ping. 弱い参照にして、`Signaling` を捨てたら(切断したら)接続を閉じられるようにする
        let ping = tx.downgrade();
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(std::time::Duration::from_secs(25)).await;
                let Some(ping) = ping.upgrade() else { break };
                if ping.send(ClientMsg::Ping).is_err() {
                    break;
                }
            }
        });
        Ok((Signaling { tx }, info))
    }

    pub fn send(&self, m: ClientMsg) {
        let _ = self.tx.send(m);
    }
}

fn hex_random() -> String {
    let b: [u8; 16] = rand::random();
    b.iter().map(|x| format!("{x:02x}")).collect()
}

/// ホストの公開鍵と署名を確かめる
fn verify_host(expect: &str, challenge: &str, nonce: &str, key: Option<&str>, sig: Option<&str>) -> Result<()> {
    let (Some(key), Some(sig)) = (key, sig) else {
        bail!("接続先がホストの署名を返しません(招待リンクのホストではありません)");
    };
    if key != expect {
        bail!("ホストの公開鍵が招待リンクと一致しません(なりすましの可能性があるため接続しません)");
    }
    tsumami_identity::verify(key, tsumami_protocol::host_proof_message(challenge, nonce).as_bytes(), sig)
        .context("ホストの署名が一致しません(なりすましの可能性があるため接続しません)")
}

async fn next_msg<S>(ws: &mut S) -> Result<ServerMsg>
where
    S: futures_util::Stream<Item = Result<Message, tokio_tungstenite::tungstenite::Error>> + Unpin,
{
    while let Some(m) = ws.next().await {
        if let Message::Text(t) = m? {
            return Ok(serde_json::from_str(&t)?);
        }
    }
    bail!("接続が切れました")
}
