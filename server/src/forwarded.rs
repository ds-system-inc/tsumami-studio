//! リバースプロキシの後ろでの相手のアドレス.
//!
//! `[http] trusted_proxies`(IP か CIDR)から来た要求だけ `Forwarded`(RFC 7239 の `for=`. あればこちら)か `X-Forwarded-For` を読み、
//! 右から見て最初の「信頼するプロキシでない」アドレスを相手とする(左の方は相手が自由に書けるので使わない). 相手のアドレスは `ConnectInfo<SocketAddr>` に入れ直すので、
//! ランデブー・WHIP・WHEP・LL-HLS(トークンなしの視聴の許可を IP ごとに覚える)・Webhook の `remote_addr` はそのまま使える.
//! ポートは分からないので 0 にする.

use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::{Context, Result, bail};
use axum::extract::{ConnectInfo, Request, State};
use axum::http::HeaderMap;
use axum::middleware::Next;
use axum::response::Response;

/// IP の範囲(CIDR)
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Net {
    ip: IpAddr,
    prefix: u8,
}

impl Net {
    /// `192.168.0.1`・`10.0.0.0/8`・`::1`・`fd00::/8`
    pub fn parse(s: &str) -> Result<Net> {
        let (ip, prefix) = match s.split_once('/') {
            Some((ip, p)) => (ip, Some(p.parse::<u8>().with_context(|| format!("CIDR の長さが不正です: {s}"))?)),
            None => (s, None),
        };
        let ip: IpAddr = ip.trim().parse().with_context(|| format!("IP が不正です: {s}"))?;
        let ip = ip.to_canonical();
        let max = if ip.is_ipv4() { 32 } else { 128 };
        let prefix = prefix.unwrap_or(max);
        if prefix > max {
            bail!("CIDR の長さが不正です: {s}");
        }
        Ok(Net { ip, prefix })
    }

    pub fn contains(&self, ip: IpAddr) -> bool {
        let ip = ip.to_canonical();
        let bits = |a: IpAddr| -> u128 {
            match a {
                IpAddr::V4(v) => u32::from(v) as u128,
                IpAddr::V6(v) => u128::from(v),
            }
        };
        if ip.is_ipv4() != self.ip.is_ipv4() {
            return false;
        }
        let width = if ip.is_ipv4() { 32 } else { 128 };
        if self.prefix == 0 {
            return true;
        }
        let shift = width - self.prefix as u32;
        bits(ip) >> shift == bits(self.ip) >> shift
    }
}

/// 信頼するプロキシ
#[derive(Debug, Clone, Default)]
pub struct TrustedProxies(Vec<Net>);

impl TrustedProxies {
    pub fn parse(list: &[String]) -> Result<TrustedProxies> {
        Ok(TrustedProxies(list.iter().map(|s| Net::parse(s)).collect::<Result<_>>()?))
    }

    fn trusted(&self, ip: IpAddr) -> bool {
        self.0.iter().any(|n| n.contains(ip))
    }

    /// 相手のアドレス. 直接の相手が信頼するプロキシでなければ、そのまま
    pub fn client(&self, peer: SocketAddr, headers: &HeaderMap) -> SocketAddr {
        if !self.trusted(peer.ip()) {
            return peer;
        }
        // ヘッダーが複数あれば順につなげたもの(RFC 7230)
        let all = |name: &'static str| {
            headers
                .get_all(name)
                .iter()
                .filter_map(|v| v.to_str().ok())
                .flat_map(|v| v.split(','))
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .collect::<Vec<&str>>()
        };
        let forwarded = all("forwarded");
        let hops: Vec<&str> = if forwarded.is_empty() {
            all("x-forwarded-for")
        } else {
            // `for=192.0.2.60;proto=https`・`for="[2001:db8::1]:4711"`. `for=` のない要素は読めないものとして扱う
            forwarded
                .iter()
                .map(|e| {
                    e.split(';')
                        .filter_map(|p| p.trim().split_once('='))
                        .find(|(k, _)| k.trim().eq_ignore_ascii_case("for"))
                        .map(|(_, v)| v.trim().trim_matches('"'))
                        .unwrap_or("")
                })
                .collect()
        };
        let mut client = peer;
        for hop in hops.iter().rev() {
            let Some(ip) = parse_hop(hop) else { break };
            client = SocketAddr::new(ip, 0);
            if !self.trusted(ip) {
                break;
            }
        }
        client
    }
}

/// `X-Forwarded-For` の 1 つ(`1.2.3.4`・`1.2.3.4:5678`・`[::1]:5678`・`::1`)
fn parse_hop(s: &str) -> Option<IpAddr> {
    if let Ok(ip) = s.parse::<IpAddr>() {
        return Some(ip.to_canonical());
    }
    s.parse::<SocketAddr>().ok().map(|a| a.ip().to_canonical())
}

/// 信頼するプロキシと、設定の漏れの見張り
#[derive(Debug, Default)]
pub struct Forwarding {
    pub proxies: TrustedProxies,
    /// 転送のヘッダー付きの要求が、信頼しない LAN のアドレスから来た(`trusted_proxies` の書き忘れか、プロキシの IP の違い)
    unconfigured: AtomicBool,
}

/// [`Forwarding::unconfigured`] のときの自己診断の文
pub const UNCONFIGURED: &str = "X-Forwarded-For・Forwarded の付いた要求が、[http] trusted_proxies にない LAN のアドレスから来ました(リバースプロキシの後ろ?). 相手のアドレスがすべてプロキシになり、鍵の誤りによる 429 が全員にまとめてかかります. プロキシの IP を trusted_proxies に書いてください";

impl Forwarding {
    pub fn new(proxies: TrustedProxies) -> Forwarding {
        Forwarding { proxies, unconfigured: AtomicBool::new(false) }
    }

    /// 設定の漏れらしい要求が来たか
    pub fn unconfigured(&self) -> bool {
        self.unconfigured.load(Ordering::Relaxed)
    }

    /// 相手のアドレス. 信頼しない LAN のアドレスから転送のヘッダーが来たら覚え、最初の 1 回だけ警告する
    /// (公開のアドレスからのものは、相手が自由に付けられるので見ない)
    pub fn client(&self, peer: SocketAddr, headers: &HeaderMap) -> SocketAddr {
        if !self.proxies.trusted(peer.ip())
            && crate::diag::is_local(peer.ip())
            && (headers.contains_key("forwarded") || headers.contains_key("x-forwarded-for"))
            && !self.unconfigured.swap(true, Ordering::Relaxed)
        {
            tracing::warn!("{UNCONFIGURED}(直接の相手 {})", peer.ip());
        }
        self.proxies.client(peer, headers)
    }
}

/// 要求の `ConnectInfo` を相手のアドレスに入れ直す(`http::router` が最後に付ける)
pub async fn layer(State(f): State<Arc<Forwarding>>, mut req: Request, next: Next) -> Response {
    if let Some(ConnectInfo(peer)) = req.extensions().get::<ConnectInfo<SocketAddr>>().copied() {
        let client = f.client(peer, req.headers());
        if client != peer {
            req.extensions_mut().insert(ConnectInfo(client));
        }
    }
    next.run(req).await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn headers(v: &[&str]) -> HeaderMap {
        named("x-forwarded-for", v)
    }

    fn named(name: &'static str, v: &[&str]) -> HeaderMap {
        let mut h = HeaderMap::new();
        for s in v {
            h.append(name, s.parse().unwrap());
        }
        h
    }

    #[test]
    fn nets() {
        let n = Net::parse("10.0.0.0/8").unwrap();
        assert!(n.contains("10.1.2.3".parse().unwrap()) && !n.contains("11.0.0.1".parse().unwrap()));
        // IPv4 を IPv6 で待ち受けたときの形(::ffff:a.b.c.d)
        assert!(n.contains("::ffff:10.0.0.1".parse().unwrap()));
        assert!(Net::parse("127.0.0.1").unwrap().contains("127.0.0.1".parse().unwrap()));
        assert!(!Net::parse("127.0.0.1").unwrap().contains("127.0.0.2".parse().unwrap()));
        assert!(Net::parse("fd00::/8").unwrap().contains("fd12::1".parse().unwrap()));
        assert!(!Net::parse("fd00::/8").unwrap().contains("10.0.0.1".parse().unwrap()));
        assert!(Net::parse("0.0.0.0/0").unwrap().contains("8.8.8.8".parse().unwrap()));
        assert!(Net::parse("10.0.0.0/33").is_err() && Net::parse("x").is_err() && Net::parse("1.2.3.4/a").is_err());
    }

    #[test]
    fn client_address() {
        let t = TrustedProxies::parse(&["127.0.0.1".into(), "10.0.0.0/8".into()]).unwrap();
        let proxy: SocketAddr = "127.0.0.1:5000".parse().unwrap();
        let other: SocketAddr = "203.0.113.9:5000".parse().unwrap();
        let ip = |a: SocketAddr| a.ip().to_string();
        // 信頼しない相手のヘッダーは無視する
        assert_eq!(t.client(other, &headers(&["198.51.100.1"])), other);
        // プロキシからなら、右から見て最初の信頼しないアドレス(左は相手が書き換えられる)
        assert_eq!(ip(t.client(proxy, &headers(&["198.51.100.1"]))), "198.51.100.1");
        assert_eq!(ip(t.client(proxy, &headers(&["1.1.1.1, 198.51.100.1, 10.0.0.5"]))), "198.51.100.1");
        assert_eq!(ip(t.client(proxy, &headers(&["1.1.1.1", "198.51.100.1:4444"]))), "198.51.100.1");
        assert_eq!(ip(t.client(proxy, &headers(&["[2001:db8::1]:80"]))), "2001:db8::1");
        // すべて信頼するプロキシなら、いちばん左
        assert_eq!(ip(t.client(proxy, &headers(&["10.0.0.7, 10.0.0.5"]))), "10.0.0.7");
        // ヘッダーがない・読めない
        assert_eq!(t.client(proxy, &HeaderMap::new()), proxy);
        assert_eq!(t.client(proxy, &headers(&["unknown"])), proxy);
        assert_eq!(ip(t.client(proxy, &headers(&["garbage, 198.51.100.1"]))), "198.51.100.1");
    }

    #[test]
    fn forwarded_header() {
        let t = TrustedProxies::parse(&["127.0.0.1".into(), "10.0.0.0/8".into()]).unwrap();
        let proxy: SocketAddr = "127.0.0.1:5000".parse().unwrap();
        let ip = |a: SocketAddr| a.ip().to_string();
        let f = |v: &[&str]| named("forwarded", v);
        assert_eq!(ip(t.client(proxy, &f(&["for=198.51.100.1;proto=https"]))), "198.51.100.1");
        assert_eq!(ip(t.client(proxy, &f(&["For=\"[2001:db8:cafe::17]:4711\""]))), "2001:db8:cafe::17");
        assert_eq!(
            ip(t.client(proxy, &f(&["for=1.1.1.1, for=198.51.100.1;by=10.0.0.1", "for=10.0.0.5"]))),
            "198.51.100.1"
        );
        // 隠した名前(`_hidden`・`unknown`)の左は信じない
        assert_eq!(t.client(proxy, &f(&["for=198.51.100.1, for=_hidden"])), proxy);
        // Forwarded があれば X-Forwarded-For より先
        let mut h = f(&["for=198.51.100.1"]);
        h.append("x-forwarded-for", "203.0.113.1".parse().unwrap());
        assert_eq!(ip(t.client(proxy, &h)), "198.51.100.1");
    }

    #[test]
    fn unconfigured_proxy() {
        let f = Forwarding::new(TrustedProxies::parse(&["127.0.0.1".into()]).unwrap());
        let xff = headers(&["198.51.100.1"]);
        // 公開のアドレスからのヘッダー・ヘッダーなし・信頼するプロキシからは見ない
        f.client("203.0.113.9:5000".parse().unwrap(), &xff);
        f.client("172.17.0.1:5000".parse().unwrap(), &HeaderMap::new());
        f.client("127.0.0.1:5000".parse().unwrap(), &xff);
        assert!(!f.unconfigured());
        // 信頼しない LAN のアドレス(Docker のブリッジなど)からのヘッダー
        let peer: SocketAddr = "172.17.0.1:5000".parse().unwrap();
        assert_eq!(f.client(peer, &xff), peer);
        assert!(f.unconfigured());
    }
}
