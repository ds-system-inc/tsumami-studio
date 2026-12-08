//! WHIP / RTMP 配信(docs/06-broadcast.md).
//!
//! 配信ミックス(音声: 配信バス、映像: 配信コンポジター)をアプリ側で作り、ここで外に送る.
//! - [`whip::Whip`]: WebRTC(str0m). 音声 Opus・映像 H.264
//! - [`rtmp::Rtmp`]: FFmpeg に H.264 と PCM を渡し、AAC + FLV で RTMP に送る
//! - [`receiver`]: 動作確認用の WHIP の受け手
//! - [`whep::Whep`]: サーバーの配信を WHEP で受ける(アプリの入力チャネル「サーバーの配信」)
//! - [`status`]: 配信先の tsumami-server から、自分の配信の状態を読む

pub mod receiver;
pub mod rtmp;
mod signal;
pub mod status;
pub mod whep;
pub mod whip;

/// ログ・エラー・画面に出す送り先の URL. パスとクエリには秘密(ストリームキー・トークン)が入りうるので、
/// `スキーム://ホスト:ポート/…` だけにする
pub fn redact_url(url: &str) -> String {
    match url::Url::parse(url) {
        Ok(u) if u.host_str().is_some() => {
            let port = u.port().map(|p| format!(":{p}")).unwrap_or_default();
            let rest = if u.path().len() > 1 || u.query().is_some() { "/…" } else { "" };
            format!("{}://{}{port}{rest}", u.scheme(), u.host_str().unwrap_or_default())
        }
        // URL でないもの(大きさなど)はそのまま. ただしクエリらしい部分は伏せる
        _ => match url.split_once('?') {
            Some((base, _)) => format!("{base}?…"),
            None => url.to_string(),
        },
    }
}

/// HTTP の通信の共通の設定: 転送(リダイレクト)には従わない(秘密を別の場所に送らない・思わぬ宛先に行かない)、
/// 全体のタイムアウトを付ける. 応答の本文は ureq の既定の上限(10MB)まで.
/// `status_as_error` が true なら 4xx・5xx を `ureq::Error::StatusCode` にする
pub fn http_agent(timeout: std::time::Duration, status_as_error: bool) -> ureq::Agent {
    ureq::Agent::config_builder()
        .max_redirects(0)
        .timeout_global(Some(timeout))
        .http_status_as_error(status_as_error)
        .build()
        .into()
}

/// 平文の http で秘密(トークン・鍵)を送ってよい宛先か: ループバック(`localhost` を含む). `lan` なら LAN の中のアドレスも
pub fn plain_http_ok(u: &url::Url, lan: bool) -> bool {
    let ok = |ip: std::net::IpAddr| ip.is_loopback() || (lan && tsumami_transport::net::is_lan(ip));
    match u.host() {
        Some(url::Host::Domain(d)) => d.eq_ignore_ascii_case("localhost"),
        Some(url::Host::Ipv4(ip)) => ok(ip.into()),
        Some(url::Host::Ipv6(ip)) => ok(ip.into()),
        None => false,
    }
}

/// 平文の http でループバックの外へ秘密を送ることを許す環境変数. `1` で許す(LAN・公開 IP での試験用. 許したときはログに警告を出す)
pub const ALLOW_PLAIN_HTTP_ENV: &str = "TSUMAMI_ALLOW_PLAIN_HTTP";

fn plain_http_allowed() -> bool {
    static ALLOWED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ALLOWED.get_or_init(|| std::env::var(ALLOW_PLAIN_HTTP_ENV).is_ok_and(|v| v == "1"))
}

/// 秘密(トークン・鍵)を `url` へ送ってよいか確かめる. 平文の http はループバックだけ.
/// ほかは [`ALLOW_PLAIN_HTTP_ENV`] で許したときだけ通し、ログに警告を出す
pub fn check_plain_http(url: &str, what: &str) -> anyhow::Result<()> {
    check_plain_http_with(url, what, plain_http_allowed())
}

fn check_plain_http_with(url: &str, what: &str, allowed: bool) -> anyhow::Result<()> {
    let Ok(u) = url::Url::parse(url) else { return Ok(()) };
    if u.scheme() != "http" || plain_http_ok(&u, false) {
        return Ok(());
    }
    if !allowed {
        anyhow::bail!(
            "{what}を平文の http で {} に送れません. https にしてください(試験で使うなら環境変数 {ALLOW_PLAIN_HTTP_ENV}=1)",
            redact_url(url)
        );
    }
    tracing::warn!("{what}を平文の http で {} に送っています(https にしてください)", redact_url(url));
    Ok(())
}

/// 送り先の URL のスキームを確かめる. FFmpeg の `file:` などで手元のファイルを書き換えたり、
/// `-` で始まる値を FFmpeg のオプションとして読ませたりしないように、配信に使うものだけを受け付ける
pub fn check_url(url: &str, schemes: &[&str]) -> anyhow::Result<()> {
    let u = url::Url::parse(url).map_err(|_| anyhow::anyhow!("送り先の URL が不正です"))?;
    if !schemes.contains(&u.scheme()) || u.host_str().is_none_or(str::is_empty) {
        anyhow::bail!(
            "送り先の URL は {} で始めてください",
            schemes.iter().map(|s| format!("{s}://")).collect::<Vec<_>>().join(" か ")
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 秘密を伏せる() {
        assert_eq!(redact_url("rtmp://example.com/live/abcdef?key=abc"), "rtmp://example.com/…");
        assert_eq!(redact_url("https://example.com:8443/whip/secret-key"), "https://example.com:8443/…");
        assert_eq!(redact_url("http://example.com"), "http://example.com");
        assert_eq!(redact_url("1280x720"), "1280x720");
    }

    #[test]
    fn 平文の_http_で秘密を送ってよい宛先() {
        let ok = |s: &str, lan: bool| plain_http_ok(&url::Url::parse(s).unwrap(), lan);
        assert!(ok("http://localhost:7700/x", false) && ok("http://LOCALHOST/x", false));
        assert!(ok("http://127.0.0.1:7700/x", false) && ok("http://[::1]:7700/x", false));
        assert!(!ok("http://192.168.0.2:7700/x", false) && ok("http://192.168.0.2:7700/x", true));
        assert!(ok("http://[fd00::2]:7700/x", true));
        assert!(!ok("http://live.example.jp/x", true) && !ok("http://203.0.113.5/x", true));
        assert!(!ok("http://localhost.example.jp/x", true));
    }

    #[test]
    fn 平文の_http_はループバックか許したときだけ() {
        let ok = |s: &str, allowed: bool| check_plain_http_with(s, "トークン", allowed).is_ok();
        assert!(ok("https://live.example.jp/whip/x", false) && ok("http://127.0.0.1:7700/x", false));
        assert!(ok("http://localhost:7700/x", false) && ok("http://[::1]:7700/x", false));
        assert!(!ok("http://192.168.0.2:7700/x", false) && !ok("http://203.0.113.5/x", false));
        assert!(ok("http://192.168.0.2:7700/x", true) && ok("http://203.0.113.5/x", true));
    }

    #[test]
    fn スキームを確かめる() {
        assert!(check_url("rtmp://a.example/live", &["rtmp", "rtmps"]).is_ok());
        assert!(check_url("rtmps://a.example/live", &["rtmp", "rtmps"]).is_ok());
        for bad in ["file:///tmp/x.flv", "-f", "rtmp:/x", "https://a.example/whip"] {
            assert!(check_url(bad, &["rtmp", "rtmps"]).is_err(), "{bad}");
        }
    }
}
