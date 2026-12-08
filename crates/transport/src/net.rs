//! 接続候補: このマシンのアドレスと、STUN で調べたグローバルなアドレス.

use std::net::{IpAddr, SocketAddr};
use std::time::Duration;

use tokio::net::UdpSocket;

/// ループバック以外の IPv4 アドレス
pub fn local_ipv4() -> Vec<IpAddr> {
    let mut v: Vec<IpAddr> = if_addrs::get_if_addrs()
        .unwrap_or_default()
        .into_iter()
        .filter(|i| !i.is_loopback())
        .map(|i| i.ip())
        .filter(|ip| ip.is_ipv4())
        .collect();
    v.sort();
    v.dedup();
    v
}

/// socket から STUN の Binding 要求を送り、相手から見た自分のアドレスを返す
pub async fn stun_query(socket: &UdpSocket, server: SocketAddr) -> Option<SocketAddr> {
    let tid: [u8; 12] = rand::random();
    let req = tsumami_rendezvous::stun::binding_request(tid);
    let mut buf = [0u8; 512];
    for _ in 0..3 {
        socket.send_to(&req, server).await.ok()?;
        if let Ok(Ok((n, from))) =
            tokio::time::timeout(Duration::from_millis(300), tsumami_rendezvous::udp::recv_from(socket, &mut buf)).await
            && from == server
            && let Some(a) = tsumami_rendezvous::stun::parse_mapped_address(&buf[..n])
        {
            return Some(a);
        }
    }
    None
}

/// 相手との経路の種類
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Route {
    /// 同じ LAN の中(相手のホストの候補. プライベートなアドレス)
    Lan,
    /// インターネット越しに直接(NAT 越え)
    Direct,
    /// TURN サーバーの中継
    Relay,
}

/// LAN の中のアドレスか(プライベート・リンクローカル・ループバック・CGNAT は除く)
pub fn is_lan(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v) => v.is_private() || v.is_link_local() || v.is_loopback(),
        // ユニークローカル(fc00::/7)・リンクローカル(fe80::/10)
        IpAddr::V6(v) => {
            v.is_loopback() || (v.segments()[0] & 0xfe00) == 0xfc00 || (v.segments()[0] & 0xffc0) == 0xfe80
        }
    }
}

/// 選ばれた候補の組から経路の種類を決める.
/// `relayed` は自分の側が relay の候補か、`remote_kind` は相手の候補の種類(SDP の `typ`. SDP になければ None)
pub fn classify_route(relayed: bool, remote_kind: Option<&str>, remote: IpAddr) -> Route {
    match remote_kind {
        _ if relayed => Route::Relay,
        Some("relay") => Route::Relay,
        Some("host") if is_lan(remote) => Route::Lan,
        // 確認の途中で見つけた相手のアドレス(prflx)でも、LAN の中のアドレスなら LAN
        None if is_lan(remote) => Route::Lan,
        _ => Route::Direct,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn route_kinds() {
        let lan: IpAddr = "192.168.1.20".parse().unwrap();
        let wan: IpAddr = "203.0.113.9".parse().unwrap();
        assert_eq!(classify_route(true, Some("host"), lan), Route::Relay);
        assert_eq!(classify_route(false, Some("relay"), wan), Route::Relay);
        assert_eq!(classify_route(false, Some("host"), lan), Route::Lan);
        assert_eq!(classify_route(false, None, lan), Route::Lan);
        assert_eq!(classify_route(false, Some("srflx"), wan), Route::Direct);
        // 公開アドレスを持つ相手のホストの候補は、直接
        assert_eq!(classify_route(false, Some("host"), wan), Route::Direct);
        // CGNAT(100.64/10)は LAN ではない
        assert!(!is_lan("100.64.1.1".parse().unwrap()));
        assert!(is_lan("fd00::1".parse().unwrap()) && is_lan("fe80::1".parse().unwrap()));
        assert!(!is_lan("2001:db8::1".parse().unwrap()));
    }
}
