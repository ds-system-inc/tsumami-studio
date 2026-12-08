//! 参加前の回線の確認: STUN での往復時間と NAT の種類、上りの帯域の目安、ランデブーへの TCP の往復時間.
//!
//! - 1 つの UDP ソケットから、知っている STUN サーバー(ランデブー・TURN)それぞれに Binding 要求を数回送る.
//!   相手ごとに見えた自分のアドレス(XOR-MAPPED-ADDRESS)を比べて、NAT の割り当て方を推し量る([`classify_nat`])
//! - 上りの帯域は、詰め物をした Binding 要求を続けて送り、応答が届く間隔から求める(パケット列の広がり.
//!   応答は小さいので、間隔は上りの細いところで決まる). サーバーが近い(LAN の中)と大きめに出る

use std::collections::HashSet;
use std::net::{IpAddr, SocketAddr};
use std::time::{Duration, Instant};

use serde::Serialize;
use tokio::net::UdpSocket;
use tsumami_rendezvous::stun;

/// 往復時間を測る回数(サーバーごと)
const PINGS: usize = 5;
/// 応答を待つ時間
const REPLY_WAIT: Duration = Duration::from_millis(600);
/// 上りの帯域を測るパケットの大きさと数
const TRAIN_SIZE: usize = 1200;
const TRAIN_LEN: usize = 40;

/// STUN サーバー 1 つの結果
#[derive(Debug, Clone, Serialize)]
pub struct StunResult {
    pub server: SocketAddr,
    /// サーバーから見えた自分のアドレス(答えがなければ None)
    pub mapped: Option<SocketAddr>,
    /// 往復時間(ミリ秒. 答えのあったもの)
    pub rtts_ms: Vec<f64>,
    /// 送った要求の数
    pub sent: usize,
}

/// 回線の確認の結果(測ったものだけ. 判定はアプリ側)
#[derive(Debug, Clone, Serialize)]
pub struct ProbeReport {
    /// このマシンのアドレス
    pub local_ips: Vec<IpAddr>,
    /// 使った UDP ソケットのポート
    pub local_port: u16,
    pub stun: Vec<StunResult>,
    /// 上りの帯域の目安(bps)
    pub uplink_bps: Option<u64>,
    /// ランデブーへの TCP の接続にかかった時間(ミリ秒. 1 往復)
    pub tcp_rtt_ms: Option<f64>,
    pub nat: NatKind,
}

/// NAT の種類の見立て
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum NatKind {
    /// どのサーバーからも答えがない(UDP が通らない)
    Blocked,
    /// NAT がない(見えたアドレスがこのマシンのアドレス)
    Open,
    /// サーバーが同じ LAN の中にいる(NAT を通っていない. インターネット側のことは分からない)
    Lan,
    /// 宛先によらず同じ割り当て(直接つながりやすい)
    Cone,
    /// 宛先ごとに割り当てが変わる(対称 NAT. 直接はつながりにくい)
    Symmetric,
    /// サーバーが 1 つしか答えず、割り当てのポートも変わっている(どちらとも言えない)
    Unknown,
}

/// 見えたアドレスから NAT の種類を推し量る. `mapped` はサーバーごとの見えたアドレス(答えがなければ None)
pub fn classify_nat(local_ips: &[IpAddr], local_port: u16, mapped: &[Option<SocketAddr>]) -> NatKind {
    let seen: Vec<SocketAddr> = mapped.iter().flatten().copied().collect();
    let Some(first) = seen.first() else { return NatKind::Blocked };
    let distinct: HashSet<SocketAddr> = seen.iter().copied().collect();
    if distinct.len() > 1 {
        return NatKind::Symmetric;
    }
    if local_ips.contains(&first.ip()) {
        return if crate::net::is_lan(first.ip()) { NatKind::Lan } else { NatKind::Open };
    }
    // 2 つ以上のサーバーで同じ割り当て、またはポートをそのまま使う NAT
    if seen.len() > 1 || first.port() == local_port { NatKind::Cone } else { NatKind::Unknown }
}

/// 回線を確かめる. `stun_servers` は STUN を話すかもしれない相手(答えないものは無視する)、`tcp` はランデブーのアドレス
pub async fn run(stun_servers: &[SocketAddr], tcp: Option<SocketAddr>) -> ProbeReport {
    let local_ips = crate::net::local_ipv4();
    let socket = match UdpSocket::bind(("0.0.0.0", 0)).await {
        Ok(s) => Some(s),
        Err(e) => {
            tracing::warn!("回線の確認: UDP のソケットを開けません: {e}");
            None
        }
    };
    let local_port = socket.as_ref().and_then(|s| s.local_addr().ok()).map_or(0, |a| a.port());
    let mut results = vec![];
    if let Some(sock) = &socket {
        for server in stun_servers.iter().filter(|a| a.is_ipv4()) {
            results.push(ping(sock, *server).await);
        }
    }
    let uplink_bps = match (&socket, results.iter().find(|r| r.mapped.is_some())) {
        (Some(sock), Some(r)) => {
            let a = uplink(sock, r.server).await;
            let b = uplink(sock, r.server).await;
            a.max(b)
        }
        _ => None,
    };
    let tcp_rtt_ms = match tcp {
        Some(addr) => {
            let t = Instant::now();
            match tokio::time::timeout(Duration::from_secs(3), tokio::net::TcpStream::connect(addr)).await {
                Ok(Ok(_)) => Some(t.elapsed().as_secs_f64() * 1000.0),
                _ => None,
            }
        }
        None => None,
    };
    let mapped: Vec<Option<SocketAddr>> = results.iter().map(|r| r.mapped).collect();
    let nat = classify_nat(&local_ips, local_port, &mapped);
    ProbeReport { local_ips, local_port, stun: results, uplink_bps, tcp_rtt_ms, nat }
}

/// Binding 要求を何回か送り、往復時間と見えたアドレスを調べる
async fn ping(sock: &UdpSocket, server: SocketAddr) -> StunResult {
    let mut rtts = vec![];
    let mut mapped = None;
    let mut buf = [0u8; 1500];
    let mut sent = 0;
    for _ in 0..PINGS {
        let tid: [u8; 12] = rand::random();
        let t = Instant::now();
        if sock.send_to(&stun::binding_request(tid), server).await.is_err() {
            break;
        }
        sent += 1;
        let deadline = t + REPLY_WAIT;
        while let Ok(Ok((n, from))) =
            tokio::time::timeout_at(deadline.into(), crate::udp::recv_from(sock, &mut buf)).await
        {
            if from == server && stun::transaction_id(&buf[..n]) == Some(tid) {
                rtts.push(t.elapsed().as_secs_f64() * 1000.0);
                mapped = stun::parse_mapped_address(&buf[..n]).or(mapped);
                break;
            }
        }
        // 1 回も答えがなければ、続けて待たない
        if rtts.is_empty() && mapped.is_none() && t.elapsed() >= REPLY_WAIT {
            break;
        }
    }
    StunResult { server, mapped, rtts_ms: rtts, sent }
}

/// 詰め物をした Binding 要求を続けて送り、応答の届く間隔から上りの帯域を求める
async fn uplink(sock: &UdpSocket, server: SocketAddr) -> Option<u64> {
    let base: [u8; 12] = rand::random();
    for i in 0..TRAIN_LEN {
        let mut tid = base;
        tid[11] = i as u8;
        sock.send_to(&stun::binding_request_padded(tid, TRAIN_SIZE), server).await.ok()?;
    }
    let mut times = vec![];
    let mut buf = [0u8; 1500];
    let deadline = Instant::now() + Duration::from_millis(1500);
    while times.len() < TRAIN_LEN {
        match tokio::time::timeout_at(deadline.into(), crate::udp::recv_from(sock, &mut buf)).await {
            Ok(Ok((n, from))) => {
                if from == server && stun::transaction_id(&buf[..n]).is_some_and(|t| t[..11] == base[..11]) {
                    times.push(Instant::now());
                }
            }
            _ => break,
        }
    }
    train_rate(&times, TRAIN_SIZE)
}

/// 応答の届いた時刻から帯域(bps)を求める. 少なすぎる・間隔が測れないときは None
pub fn train_rate(times: &[Instant], size: usize) -> Option<u64> {
    if times.len() < TRAIN_LEN / 4 {
        return None;
    }
    let span = times.last()?.duration_since(*times.first()?).as_secs_f64();
    // IP・UDP のヘッダー(28 バイト)も数える
    let bits = ((times.len() - 1) * (size + 28) * 8) as f64;
    (span > 0.000_5).then(|| (bits / span) as u64)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn a(s: &str) -> SocketAddr {
        s.parse().unwrap()
    }

    #[test]
    fn nat_kinds() {
        let local: Vec<IpAddr> = vec!["192.168.1.5".parse().unwrap()];
        assert_eq!(classify_nat(&local, 5000, &[None, None]), NatKind::Blocked);
        // 宛先ごとに違う割り当て
        assert_eq!(
            classify_nat(&local, 5000, &[Some(a("203.0.113.1:40000")), Some(a("203.0.113.1:40001"))]),
            NatKind::Symmetric
        );
        // 2 つのサーバーで同じ割り当て
        assert_eq!(
            classify_nat(&local, 5000, &[Some(a("203.0.113.1:40000")), Some(a("203.0.113.1:40000"))]),
            NatKind::Cone
        );
        // 1 つだけでも、ポートをそのまま使う NAT
        assert_eq!(classify_nat(&local, 5000, &[Some(a("203.0.113.1:5000")), None]), NatKind::Cone);
        assert_eq!(classify_nat(&local, 5000, &[Some(a("203.0.113.1:40000"))]), NatKind::Unknown);
        // 見えたのが自分のアドレス
        assert_eq!(classify_nat(&local, 5000, &[Some(a("192.168.1.5:5000"))]), NatKind::Lan);
        let public: Vec<IpAddr> = vec!["198.51.100.7".parse().unwrap()];
        assert_eq!(classify_nat(&public, 5000, &[Some(a("198.51.100.7:5000"))]), NatKind::Open);
    }

    #[test]
    fn train_rate_from_spacing() {
        let t0 = Instant::now();
        // 1228 バイトを 1ms おきに 20 個 → 約 9.8 Mbps
        let times: Vec<Instant> = (0..20).map(|i| t0 + Duration::from_millis(i)).collect();
        let r = train_rate(&times, 1200).unwrap();
        assert!((9_700_000..9_900_000).contains(&r), "{r}");
        // 少なすぎる
        assert_eq!(train_rate(&times[..3], 1200), None);
    }

    #[tokio::test]
    async fn probe_local_stun() {
        let server = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let addr = server.local_addr().unwrap();
        tokio::spawn(tsumami_rendezvous::stun::serve(server));
        // 答えないサーバーも混ぜる
        let silent = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let r = run(&[addr, silent.local_addr().unwrap()], None).await;
        assert_eq!(r.stun.len(), 2);
        assert!(r.stun[0].mapped.is_some());
        assert_eq!(r.stun[0].rtts_ms.len(), PINGS);
        assert!(r.stun[1].mapped.is_none());
        // ループバックは速すぎて間隔を測れないことがある(測れたら大きな値)
        assert!(r.uplink_bps.is_none_or(|b| b > 1_000_000), "{:?}", r.uplink_bps);
    }
}
