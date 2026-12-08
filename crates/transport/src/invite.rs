//! ホストの招待リンク: `tsumami://join?addr=203.0.113.5:7700&room=main&key=<ホストの公開鍵>`.
//!
//! - `addr`: ホストのランデブーのアドレスとポート(IPv6 は `[2001:db8::1]:7700`. ホスト名も可)
//! - `room`: 入るルーム
//! - `key`: ホストの Ed25519 公開鍵(base64url、パディングなし). 接続時にホストの署名で確かめる

use anyhow::{Context, Result, bail};
use base64::Engine;
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};

pub const SCHEME: &str = "tsumami";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Invite {
    /// `ホスト:ポート`
    pub addr: String,
    pub room: String,
    /// ホストの公開鍵(base64. `Identity::public_key_b64` と同じ形)
    pub host_key: String,
}

impl Invite {
    pub fn to_link(&self) -> String {
        let key = STANDARD
            .decode(&self.host_key)
            .map(|b| URL_SAFE_NO_PAD.encode(b))
            .unwrap_or_else(|_| self.host_key.clone());
        // アドレスは読みやすいようにそのまま入れる(使う文字は英数字と . : [ ] - だけ)
        let addr: String = self.addr.chars().filter(|c| c.is_ascii_alphanumeric() || ".:[]-".contains(*c)).collect();
        let q = url::form_urlencoded::Serializer::new(String::new())
            .append_pair("room", &self.room)
            .append_pair("key", &key)
            .finish();
        format!("{SCHEME}://join?addr={addr}&{q}")
    }

    /// リンクを読む(前後の空白や `<>` は無視する)
    pub fn parse(link: &str) -> Result<Invite> {
        let link = link.trim().trim_matches(|c| c == '<' || c == '>');
        let u = url::Url::parse(link).context("招待リンクの形が不正です")?;
        if u.scheme() != SCHEME || u.host_str() != Some("join") {
            bail!("tsumami://join で始まる招待リンクではありません");
        }
        let get = |k: &str| u.query_pairs().find(|(n, _)| n == k).map(|(_, v)| v.trim().to_string());
        let addr = get("addr").filter(|a| !a.is_empty()).context("招待リンクにアドレスがありません")?;
        check_addr(&addr)?;
        let room = get("room").filter(|r| !r.is_empty()).unwrap_or_else(|| "main".into());
        let key = get("key").context("招待リンクにホストの公開鍵がありません")?;
        // base64url(パディングなし)のほか、通常の base64 も受け付ける
        let bytes = URL_SAFE_NO_PAD
            .decode(key.trim_end_matches('='))
            .or_else(|_| STANDARD.decode(&key))
            .context("ホストの公開鍵の形が不正です")?;
        if bytes.len() != 32 {
            bail!("ホストの公開鍵の長さが不正です");
        }
        Ok(Invite { addr, room, host_key: STANDARD.encode(bytes) })
    }

    /// ランデブーの WebSocket の URL
    pub fn ws_url(&self) -> String {
        format!("ws://{}/ws", self.addr)
    }
}

/// `ホスト:ポート` の形か
fn check_addr(addr: &str) -> Result<()> {
    if addr.parse::<std::net::SocketAddr>().is_ok() {
        return Ok(());
    }
    let (host, port) = addr.rsplit_once(':').context("招待リンクのアドレスにポートがありません")?;
    port.parse::<u16>().context("招待リンクのポートが不正です")?;
    if host.is_empty() || host.contains(['/', '?', '#', '@', ' ', '[', ']']) {
        bail!("招待リンクのアドレスが不正です");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key() -> String {
        STANDARD.encode([0xfbu8; 32])
    }

    #[test]
    fn roundtrip() {
        for addr in ["203.0.113.5:7700", "[2001:db8::1]:7700", "example.com:7700"] {
            let i = Invite { addr: addr.into(), room: "収録 1".into(), host_key: key() };
            let link = i.to_link();
            assert!(link.starts_with("tsumami://join?addr="));
            // base64 の + / = がリンクにそのまま入らない
            assert!(!link.contains("%2B") && !link.contains("%2F") && !link.contains("%3D"));
            assert_eq!(Invite::parse(&format!("  {link}\n")).unwrap(), i);
        }
    }

    #[test]
    fn accepts_standard_base64() {
        let link = format!(
            "tsumami://join?addr=192.168.1.2:7700&key={}",
            url::form_urlencoded::byte_serialize(key().as_bytes()).collect::<String>()
        );
        let i = Invite::parse(&link).unwrap();
        assert_eq!(i.host_key, key());
        assert_eq!(i.room, "main");
        assert_eq!(i.ws_url(), "ws://192.168.1.2:7700/ws");
    }

    #[test]
    fn rejects_bad_links() {
        let k = URL_SAFE_NO_PAD.encode([1u8; 32]);
        for bad in [
            "https://join?addr=1.2.3.4:7700".to_string(),
            "tsumami://call?addr=1.2.3.4:7700".to_string(),
            format!("tsumami://join?key={k}"),
            format!("tsumami://join?addr=1.2.3.4&key={k}"),
            format!("tsumami://join?addr=a/b:1&key={k}"),
            "tsumami://join?addr=1.2.3.4:7700".to_string(),
            format!("tsumami://join?addr=1.2.3.4:7700&key={}", URL_SAFE_NO_PAD.encode([1u8; 16])),
        ] {
            assert!(Invite::parse(&bad).is_err(), "{bad}");
        }
    }
}
