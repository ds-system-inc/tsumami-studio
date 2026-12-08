//! WHIP・WHEP に共通の部分: SDP の offer を POST して answer を受け取る、終わりを DELETE で知らせる、受け口のソケットを開く.

use std::net::{IpAddr, SocketAddr};
use std::time::Duration;

use anyhow::Result;
use str0m::{Candidate, Rtc};
use tokio::net::UdpSocket;

/// UDP のソケットを開き、この PC の IP をホスト候補に足す. 戻り値は (ソケット, 受け取りに使う宛先)
pub(crate) async fn bind(rtc: &mut Rtc) -> Result<(UdpSocket, SocketAddr)> {
    let socket = UdpSocket::bind("0.0.0.0:0").await?;
    let port = socket.local_addr()?.port();
    let ips = tsumami_transport::net::local_ipv4();
    for ip in &ips {
        if let Ok(c) = Candidate::host(SocketAddr::new(*ip, port), "udp") {
            rtc.add_local_candidate(c);
        }
    }
    let local: IpAddr = ips.first().copied().unwrap_or([127, 0, 0, 1].into());
    Ok((socket, SocketAddr::new(local, port)))
}

/// offer の POST・終わりの DELETE のタイムアウト
const HTTP_TIMEOUT: Duration = Duration::from_secs(10);

/// offer を POST する. 戻り値は (answer, 終わりを知らせる URL). token は Bearer トークン.
/// 終わりの DELETE にもトークンを送るので、Location はエンドポイントと同じオリジンのときだけ使う
pub(crate) async fn post_offer(endpoint: &str, token: Option<&str>, sdp: String) -> Result<(String, Option<String>)> {
    let url = endpoint.to_string();
    let tk = token.map(str::to_string);
    if tk.is_some() {
        crate::check_plain_http(&url, "トークン")?;
    }
    tokio::task::spawn_blocking(move || -> Result<(String, Option<String>)> {
        let mut req = crate::http_agent(HTTP_TIMEOUT, true).post(&url).header("Content-Type", "application/sdp");
        if let Some(t) = &tk {
            req = req.header("Authorization", &format!("Bearer {t}"));
        }
        // 誤りの文に URL(パスのストリーム名・クエリ)を入れない
        let mut resp = req.send(&sdp).map_err(|e| match e {
            ureq::Error::StatusCode(c) => anyhow::anyhow!("{} に送れません: HTTP {c}", crate::redact_url(&url)),
            e => anyhow::anyhow!("{} に送れません: {e}", crate::redact_url(&url)),
        })?;
        let base = url::Url::parse(&url)?;
        let location = resp
            .headers()
            .get("location")
            .and_then(|v| v.to_str().ok())
            .and_then(|loc| base.join(loc).ok())
            .filter(|u| {
                let same = u.origin() == base.origin();
                if !same {
                    tracing::warn!("Location が別のオリジンを指しているので、終わりを知らせません");
                }
                same
            })
            .map(|u| u.to_string());
        let body = resp.body_mut().read_to_string()?;
        Ok((body, location))
    })
    .await?
}

/// 終わったことをサーバーに知らせる(Location に DELETE)
pub(crate) async fn delete(location: Option<String>, token: Option<String>) {
    let Some(loc) = location else { return };
    let _ = tokio::task::spawn_blocking(move || {
        let mut req = crate::http_agent(HTTP_TIMEOUT, true).delete(&loc);
        if let Some(t) = &token {
            req = req.header("Authorization", &format!("Bearer {t}"));
        }
        req.call()
    })
    .await;
}
