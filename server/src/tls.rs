//! TLS: 証明書(PEM)を読み(置き換えたら読み直す)、HTTPS と TURN の TLS の設定を作る. HTTPS の待ち受け.

use std::io;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use anyhow::{Context, Result};
use parking_lot::{Mutex, RwLock};
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use rustls::server::{ClientHello, ResolvesServerCert};
use rustls::sign::CertifiedKey;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;
use tokio_rustls::TlsAcceptor;
use tokio_rustls::server::TlsStream;

/// TLS の握手の時間の上限
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
/// 証明書のファイルの更新を確かめる間隔
const RELOAD_CHECK: Duration = Duration::from_secs(60);
/// 証明書の期限がこれより近ければ警告する
pub const EXPIRY_WARN: Duration = Duration::from_secs(14 * 24 * 3600);
/// 期限の警告を出す間隔
const EXPIRY_LOG: Duration = Duration::from_secs(24 * 3600);

/// 証明書と秘密鍵(HTTPS と TURN の TLS で共有). 置き換えたファイルを [`Certs::reload_if_changed`] で読み直す
/// (SIGHUP か、ファイルの更新時刻が変わったとき. `Server::run` が動かす). 読み直しに失敗したら前のものを使い続ける
pub struct Certs {
    cert: PathBuf,
    key: PathBuf,
    current: RwLock<Arc<CertifiedKey>>,
    /// 読んだときのファイルの更新時刻
    stamp: Mutex<Option<(SystemTime, SystemTime)>>,
    /// 先頭の証明書の期限(読めなければ None)
    not_after: Mutex<Option<SystemTime>>,
}

impl std::fmt::Debug for Certs {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Certs").field("cert", &self.cert).field("key", &self.key).finish()
    }
}

fn provider() -> Arc<rustls::crypto::CryptoProvider> {
    Arc::new(rustls::crypto::ring::default_provider())
}

fn stamp(cert: &Path, key: &Path) -> Option<(SystemTime, SystemTime)> {
    let m = |p: &Path| std::fs::metadata(p).and_then(|m| m.modified()).ok();
    Some((m(cert)?, m(key)?))
}

/// 証明書(チェーン)と秘密鍵の PEM のファイルを読む
fn read(cert: &Path, key: &Path) -> Result<CertifiedKey> {
    let certs: Vec<CertificateDer<'static>> = CertificateDer::pem_file_iter(cert)
        .with_context(|| format!("証明書 {} を読めません", cert.display()))?
        .collect::<Result<_, _>>()
        .with_context(|| format!("証明書 {} が不正です", cert.display()))?;
    let key = PrivateKeyDer::from_pem_file(key).with_context(|| format!("秘密鍵 {} を読めません", key.display()))?;
    CertifiedKey::from_der(certs, key, &provider()).context("証明書と秘密鍵が合いません")
}

impl Certs {
    pub fn load(cert: &Path, key: &Path) -> Result<Arc<Certs>> {
        let stamp = stamp(cert, key);
        let ck = read(cert, key)?;
        let c = Arc::new(Certs {
            cert: cert.to_path_buf(),
            key: key.to_path_buf(),
            not_after: Mutex::new(ck.cert.first().and_then(|c| not_after(c))),
            current: RwLock::new(Arc::new(ck)),
            stamp: Mutex::new(stamp),
        });
        c.log_expiry();
        Ok(c)
    }

    /// 証明書の期限
    pub fn not_after(&self) -> Option<SystemTime> {
        *self.not_after.lock()
    }

    /// 期限までの残り(過ぎていれば None)と、警告の文. 期限が近く(14 日以内)なければ文は None
    pub fn expiry_warning(&self) -> Option<String> {
        let t = self.not_after()?;
        match t.duration_since(SystemTime::now()) {
            Err(_) => Some(format!("証明書 {} の期限が切れています", self.cert.display())),
            Ok(left) if left < EXPIRY_WARN => Some(format!(
                "証明書 {} の期限まであと {:.1} 日です. 更新してください(置き換えると読み直します)",
                self.cert.display(),
                left.as_secs_f64() / 86_400.0
            )),
            Ok(_) => None,
        }
    }

    fn log_expiry(&self) {
        match (self.expiry_warning(), self.not_after()) {
            (Some(w), _) => tracing::warn!("{w}"),
            (None, Some(t)) => tracing::info!(
                "証明書 {} の期限まであと {} 日です",
                self.cert.display(),
                t.duration_since(SystemTime::now()).unwrap_or_default().as_secs() / 86_400
            ),
            (None, None) => tracing::debug!("証明書 {} の期限を読めません", self.cert.display()),
        }
    }

    /// 読み直す. `force` でなければ、ファイルの更新時刻が変わったときだけ. 読み直したら true
    pub fn reload_if_changed(&self, force: bool) -> Result<bool> {
        let now = stamp(&self.cert, &self.key);
        if !force && (now.is_none() || now == *self.stamp.lock()) {
            return Ok(false);
        }
        let ck = read(&self.cert, &self.key)?;
        *self.not_after.lock() = ck.cert.first().and_then(|c| not_after(c));
        *self.current.write() = Arc::new(ck);
        *self.stamp.lock() = now;
        self.log_expiry();
        Ok(true)
    }

    /// サーバーの TLS の設定. `alpn` は HTTPS なら `h2`・`http/1.1`(LL-HLS を Safari で低遅延にするには HTTP/2 が要る)
    pub fn server_config(self: &Arc<Self>, alpn: &[&[u8]]) -> Result<Arc<rustls::ServerConfig>> {
        let mut cfg = rustls::ServerConfig::builder_with_provider(provider())
            .with_safe_default_protocol_versions()?
            .with_no_client_auth()
            .with_cert_resolver(self.clone());
        cfg.alpn_protocols = alpn.iter().map(|p| p.to_vec()).collect();
        Ok(Arc::new(cfg))
    }

    /// SIGHUP か、ファイルの更新時刻が変わったら(1 分ごとに確かめる)読み直す. 終了の合図まで
    pub async fn watch(self: Arc<Self>, shutdown: crate::Shutdown) {
        #[cfg(unix)]
        let mut hup = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::hangup()).ok();
        let mut tick = tokio::time::interval(RELOAD_CHECK);
        tick.tick().await;
        let mut last_warn = std::time::Instant::now();
        loop {
            #[cfg(unix)]
            let hangup = async {
                match hup.as_mut() {
                    Some(h) => {
                        h.recv().await;
                    }
                    None => std::future::pending().await,
                }
            };
            #[cfg(not(unix))]
            let hangup = std::future::pending::<()>();
            let force = tokio::select! {
                _ = tick.tick() => false,
                _ = hangup => true,
                _ = shutdown.wait() => return,
            };
            match self.reload_if_changed(force) {
                Ok(true) => tracing::info!("証明書を読み直しました: {}", self.cert.display()),
                Ok(false) => {
                    // 期限が近いあいだは 1 日に 1 回警告する
                    if last_warn.elapsed() >= EXPIRY_LOG
                        && let Some(w) = self.expiry_warning()
                    {
                        tracing::warn!("{w}");
                        last_warn = std::time::Instant::now();
                    }
                }
                Err(e) => tracing::warn!("証明書を読み直せません(前のものを使い続けます): {e:#}"),
            }
        }
    }
}

/// 証明書の PEM のファイルの、先頭の証明書の期限
pub fn file_not_after(path: &Path) -> Option<SystemTime> {
    let first = CertificateDer::pem_file_iter(path).ok()?.next()?.ok()?;
    not_after(&first)
}

/// DER の 1 つの要素(タグ, 中身, 残り)
fn der(b: &[u8]) -> Option<(u8, &[u8], &[u8])> {
    let (&tag, rest) = b.split_first()?;
    let (&l0, rest) = rest.split_first()?;
    let (len, rest) = if l0 < 0x80 {
        (l0 as usize, rest)
    } else {
        let n = (l0 & 0x7f) as usize;
        if n == 0 || n > 4 || rest.len() < n {
            return None;
        }
        (rest[..n].iter().fold(0usize, |a, &x| a << 8 | x as usize), &rest[n..])
    };
    (rest.len() >= len).then(|| (tag, &rest[..len], &rest[len..]))
}

/// X.509 の証明書の notAfter(`Certificate → tbsCertificate → validity`)
pub fn not_after(cert: &[u8]) -> Option<SystemTime> {
    let (_, body, _) = der(cert).filter(|t| t.0 == 0x30)?;
    let (_, tbs, _) = der(body).filter(|t| t.0 == 0x30)?;
    let mut rest = tbs;
    // [0] version(なくてもよい)
    if rest.first() == Some(&0xa0) {
        rest = der(rest)?.2;
    }
    // serialNumber・signature・issuer を飛ばす
    for _ in 0..3 {
        rest = der(rest)?.2;
    }
    let (_, validity, _) = der(rest).filter(|t| t.0 == 0x30)?;
    let after = der(der(validity)?.2)?;
    der_time(after.0, after.1)
}

/// UTCTime(`YYMMDDHHMMSSZ`)・GeneralizedTime(`YYYYMMDDHHMMSSZ`)
fn der_time(tag: u8, v: &[u8]) -> Option<SystemTime> {
    let s = std::str::from_utf8(v).ok()?.strip_suffix('Z')?;
    let (year, rest) = match tag {
        0x17 if s.len() == 12 => {
            let y: i64 = s[..2].parse().ok()?;
            (if y >= 50 { 1900 + y } else { 2000 + y }, &s[2..])
        }
        0x18 if s.len() == 14 => (s[..4].parse().ok()?, &s[4..]),
        _ => return None,
    };
    let n = |i: usize| rest.get(i..i + 2)?.parse::<i64>().ok();
    let (m, d, hh, mm, ss) = (n(0)?, n(2)?, n(4)?, n(6)?, n(8)?);
    // 年月日から日数(Howard Hinnant の days_from_civil)
    let y = if m <= 2 { year - 1 } else { year };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    let secs = days * 86_400 + hh * 3600 + mm * 60 + ss;
    Some(SystemTime::UNIX_EPOCH + Duration::from_secs(u64::try_from(secs).ok()?))
}

impl ResolvesServerCert for Certs {
    fn resolve(&self, _hello: ClientHello<'_>) -> Option<Arc<CertifiedKey>> {
        Some(self.current.read().clone())
    }
}

/// HTTPS の待ち受け(axum に渡す). 握手は接続ごとに並行して行い、終わったものから渡す
pub struct TlsListener {
    rx: mpsc::Receiver<(TlsStream<TcpStream>, SocketAddr)>,
    local: SocketAddr,
}

impl TlsListener {
    pub fn new(listener: TcpListener, acceptor: TlsAcceptor) -> io::Result<TlsListener> {
        let local = listener.local_addr()?;
        let (tx, rx) = mpsc::channel(64);
        tokio::spawn(async move {
            loop {
                let (s, from) = match listener.accept().await {
                    Ok(v) => v,
                    Err(e) => {
                        tracing::warn!("HTTPS: 受け付けに失敗しました: {e}");
                        tokio::time::sleep(Duration::from_millis(100)).await;
                        continue;
                    }
                };
                if tx.is_closed() {
                    break;
                }
                let (acc, tx) = (acceptor.clone(), tx.clone());
                tokio::spawn(async move {
                    match tokio::time::timeout(HANDSHAKE_TIMEOUT, acc.accept(s)).await {
                        Ok(Ok(t)) => {
                            let _ = tx.send((t, from)).await;
                        }
                        _ => tracing::debug!("HTTPS: {from} との TLS の握手に失敗しました"),
                    }
                });
            }
        });
        Ok(TlsListener { rx, local })
    }
}

impl axum::serve::Listener for TlsListener {
    type Io = TlsStream<TcpStream>;
    type Addr = SocketAddr;

    async fn accept(&mut self) -> (Self::Io, Self::Addr) {
        match self.rx.recv().await {
            Some(v) => v,
            None => std::future::pending().await,
        }
    }

    fn local_addr(&self) -> io::Result<SocketAddr> {
        Ok(self.local)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn der_times() {
        let t = |tag, s: &str| {
            der_time(tag, s.as_bytes()).map(|t| t.duration_since(SystemTime::UNIX_EPOCH).unwrap().as_secs())
        };
        assert_eq!(t(0x17, "700101000000Z"), Some(0));
        assert_eq!(t(0x18, "20261126093000Z"), Some(1_795_685_400));
        assert_eq!(t(0x17, "491231235959Z"), Some(2_524_607_999));
        assert_eq!(t(0x17, "2612"), None);
    }
}
