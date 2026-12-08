//! 動作確認用: 送信を人工的に絞る(帯域の調整を確かめるため).
//!
//!   TSUMAMI_NET_LIMIT="<kbps>[,loss=<%>][,from=<秒>][,to=<秒>][,peer=<相手>]"
//!
//! 相手ごとの接続の UDP の送信を、`kbps` の回線(待ち行列 250ms、あふれたら捨てる)に通したように遅らせる・捨てる.
//! `loss` は、さらにその割合をランダムに捨てる. `from`〜`to` は接続を始めてからの秒(その間だけ絞る).
//! `peer` を付けると、その相手(ニックネームが同じか、ユーザー ID がその文字列で始まる)への送信だけを絞る
//! (サイマルキャストの確認用: 1 人への回線だけが細い).
//! TURN サーバー経由の送信は絞らない.

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::net::UdpSocket;
use tokio::sync::mpsc;

/// 待ち行列の長さの上限(これを超えるパケットは捨てる)
const MAX_QUEUE: Duration = Duration::from_millis(250);

#[derive(Debug, Clone, PartialEq)]
struct Limit {
    bps: f64,
    loss: f64,
    from: Duration,
    to: Option<Duration>,
    /// 絞る相手(ニックネームか、ユーザー ID の先頭). None なら全員
    peer: Option<String>,
}

fn parse(s: &str) -> Option<Limit> {
    let mut it = s.split(',').map(str::trim);
    let kbps: f64 = it.next()?.parse().ok()?;
    let mut l = Limit { bps: kbps * 1000.0, loss: 0.0, from: Duration::ZERO, to: None, peer: None };
    for kv in it {
        let (k, v) = kv.split_once('=')?;
        if k.trim() == "peer" {
            l.peer = Some(v.trim().to_string()).filter(|p| !p.is_empty());
            continue;
        }
        let v: f64 = v.trim().parse().ok()?;
        match k.trim() {
            "loss" => l.loss = (v / 100.0).clamp(0.0, 1.0),
            "from" => l.from = Duration::from_secs_f64(v.max(0.0)),
            "to" => l.to = Some(Duration::from_secs_f64(v.max(0.0))),
            _ => return None,
        }
    }
    (l.bps > 0.0).then_some(l)
}

/// 書き方が正しいか(設定を確かめる用)
pub fn valid_spec(spec: &str) -> bool {
    parse(spec).is_some()
}

pub struct Shaper {
    limit: Limit,
    start: Instant,
    /// 回線が空く時刻(待ち行列の最後のパケットが出終わる時刻)
    free_at: Instant,
    tx: mpsc::UnboundedSender<(Instant, Vec<u8>, SocketAddr)>,
    active: bool,
}

impl Shaper {
    /// 環境変数があれば、送信を絞る仕組みを用意する
    /// 環境変数があれば、相手 `remote` への送信を絞る仕組みを用意する(`peer` の指定がほかの相手なら絞らない)
    pub fn from_env(socket: Arc<UdpSocket>, remote: &tsumami_protocol::PeerInfo) -> Option<Shaper> {
        let spec = std::env::var("TSUMAMI_NET_LIMIT").ok()?;
        if let Some(p) = parse(&spec).and_then(|l| l.peer)
            && remote.nickname != p
            && !remote.user_id.starts_with(&p)
        {
            return None;
        }
        Shaper::new(socket, &spec)
    }

    /// `<kbps>[,loss=<%>][,from=<秒>][,to=<秒>]` の通りに送信を絞る仕組みを用意する(補助サーバーの確認用の制限も使う)
    pub fn new(socket: Arc<UdpSocket>, spec: &str) -> Option<Shaper> {
        let Some(limit) = parse(spec) else {
            tracing::warn!("送信の制限(確認用)の形式が違います: {spec}");
            return None;
        };
        tracing::info!("送信を絞ります(確認用): {limit:?}");
        let (tx, mut rx) = mpsc::unbounded_channel::<(Instant, Vec<u8>, SocketAddr)>();
        // 送る時刻の順に並んでいるので、1 つずつ待って送る
        tokio::spawn(async move {
            while let Some((at, data, dest)) = rx.recv().await {
                tokio::time::sleep_until(at.into()).await;
                let _ = socket.send_to(&data, dest).await;
            }
        });
        let now = Instant::now();
        Some(Shaper { limit, start: now, free_at: now, tx, active: false })
    }

    /// 送る(絞っていないときもこの順番で送る)
    pub fn send(&mut self, data: &[u8], dest: SocketAddr) {
        let now = Instant::now();
        let t = now.duration_since(self.start);
        let active = t >= self.limit.from && self.limit.to.is_none_or(|to| t < to);
        if active != self.active {
            self.active = active;
            tracing::info!("送信の制限(確認用)を{}", if active { "始めました" } else { "解除しました" });
        }
        let at = if active {
            if self.limit.loss > 0.0 && rand::random::<f64>() < self.limit.loss {
                return;
            }
            let start = self.free_at.max(now);
            if start.duration_since(now) > MAX_QUEUE {
                return;
            }
            self.free_at = start + Duration::from_secs_f64(data.len() as f64 * 8.0 / self.limit.bps);
            self.free_at
        } else {
            now.max(self.free_at)
        };
        let _ = self.tx.send((at, data.to_vec(), dest));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_limit() {
        assert_eq!(
            parse("300,loss=5,from=20,to=50"),
            Some(Limit {
                bps: 300_000.0,
                loss: 0.05,
                from: Duration::from_secs(20),
                to: Some(Duration::from_secs(50)),
                peer: None
            })
        );
        assert_eq!(parse("400,peer=Net-C").and_then(|l| l.peer).as_deref(), Some("Net-C"));
        assert_eq!(parse("500").map(|l| l.bps), Some(500_000.0));
        assert_eq!(parse("abc"), None);
        assert_eq!(parse("500,x=1"), None);
    }
}
