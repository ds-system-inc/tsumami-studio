//! ルーターのポート開放(ホストモード用): PCP(RFC 6887)、NAT-PMP(RFC 6886)、UPnP IGD の順に試す.
//!
//! - PCP・NAT-PMP は既定のゲートウェイの UDP 5351 に送る. PCP に対応していないルーターは NAT-PMP の形で
//!   「バージョン非対応」を返すので、そのときは NAT-PMP でやり直す
//! - UPnP IGD は SSDP(239.255.255.250:1900)でルーターを探し、説明の XML から WANIPConnection(または
//!   WANPPPConnection)の制御 URL を読み、SOAP で AddPortMapping・GetExternalIPAddress を呼ぶ
//! - 開放には寿命があるので、[`Mapping::renew_interval`] ごとに [`Mapping::renew`] で延ばす.
//!   やめるときは [`Mapping::remove`] で取り消す
//! - 開放したものは [`Journal`] でデータフォルダに記録し、アプリが落ちて取り消せなかった分を次の起動時に取り消す
//!   (UPnP の無期限の開放が残らないように)

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, anyhow, bail};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpStream, UdpSocket};

/// NAT-PMP・PCP のポート
pub const PCP_PORT: u16 = 5351;
/// PCP・NAT-PMP で求める寿命(秒)
const LIFETIME: u32 = 7200;
/// UPnP で求める寿命(秒). 0(無期限)しか受け付けないルーターもある
const UPNP_LEASE: u32 = 3600;
const DESCRIPTION: &str = "Tsumami Studio";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Proto {
    Tcp,
    Udp,
}

impl Proto {
    fn upnp(self) -> &'static str {
        match self {
            Proto::Tcp => "TCP",
            Proto::Udp => "UDP",
        }
    }
    fn ip_number(self) -> u8 {
        match self {
            Proto::Tcp => 6,
            Proto::Udp => 17,
        }
    }
    fn natpmp_op(self) -> u8 {
        match self {
            Proto::Tcp => 2,
            Proto::Udp => 1,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Method {
    Pcp,
    NatPmp,
    Upnp,
}

impl Method {
    pub fn label(self) -> &'static str {
        match self {
            Method::Pcp => "PCP",
            Method::NatPmp => "NAT-PMP",
            Method::Upnp => "UPnP",
        }
    }
}

/// 開放できたポート
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Port {
    pub proto: Proto,
    pub internal: u16,
    pub external: u16,
    /// PCP の nonce(取り消し・延長に使う)
    nonce: [u8; 12],
}

/// 開放の結果. 延長・取り消しに必要な情報も持つ
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Mapping {
    pub method: Method,
    /// ルーターの外側のアドレス(分かれば)
    pub external_ip: Option<IpAddr>,
    pub ports: Vec<Port>,
    local_ip: Ipv4Addr,
    target: Target,
    lease: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
enum Target {
    /// PCP・NAT-PMP のサーバー(ゲートウェイ:5351)
    Gateway(SocketAddr),
    Upnp(UpnpService),
}

impl Mapping {
    /// 外部のポート(proto の最初のもの)
    pub fn external_port(&self, proto: Proto) -> Option<u16> {
        self.ports.iter().find(|p| p.proto == proto).map(|p| p.external)
    }

    /// 延長する間隔. None なら延長しなくてよい(無期限)
    pub fn renew_interval(&self) -> Option<Duration> {
        (self.lease > 0).then(|| Duration::from_secs(self.lease as u64 / 2))
    }

    /// 寿命を延ばす(同じ内容でもう一度開放する)
    pub async fn renew(&mut self) -> Result<()> {
        let wanted: Vec<(Proto, u16)> = self.ports.iter().map(|p| (p.proto, p.internal)).collect();
        let m = match &self.target {
            Target::Gateway(gw) => match self.method {
                Method::Pcp => map_pcp(*gw, self.local_ip, &wanted, Some(&self.ports)).await?,
                _ => map_natpmp(*gw, &wanted).await?,
            },
            Target::Upnp(s) => map_upnp(s.clone(), self.local_ip, &wanted).await?,
        };
        *self = m;
        Ok(())
    }

    /// 開放を取り消す. 全部取り消せたら true
    pub async fn remove(&self) -> bool {
        self.remove_checked(false).await
    }

    /// 開放を取り消す. `check_owner` なら、UPnP では今もこの PC への開放(説明が同じ)のときだけ消す
    /// (前回の起動の後始末で、その後に別の機器が同じポートを開放していたら消さないため).
    /// 全部取り消せた(もう残っていない)なら true
    async fn remove_checked(&self, check_owner: bool) -> bool {
        let mut all = true;
        for p in &self.ports {
            let r = match &self.target {
                Target::Gateway(gw) => match self.method {
                    Method::Pcp => {
                        let req = pcp_map_request(self.local_ip, p.proto, p.internal, p.external, 0, p.nonce);
                        udp_request(*gw, &req).await.map(|_| ())
                    }
                    _ => {
                        let req = natpmp_map_request(p.proto, p.internal, 0, 0);
                        udp_request(*gw, &req).await.map(|_| ())
                    }
                },
                Target::Upnp(s) => remove_upnp(s, p, check_owner.then_some(self.local_ip)).await,
            };
            match r {
                Ok(()) => tracing::info!("ポート開放を取り消しました: {:?} {}", p.proto, p.external),
                Err(e) => {
                    all = false;
                    tracing::warn!("ポート開放を取り消せません: {:?} {}: {e:#}", p.proto, p.external)
                }
            }
        }
        all
    }
}

/// UPnP の開放を消す. `owner` を渡すと、その IP・この説明の開放のときだけ消す(なければ消えているとみる)
async fn remove_upnp(s: &UpnpService, p: &Port, owner: Option<Ipv4Addr>) -> Result<()> {
    if let Some(ip) = owner {
        match soap(s, "GetSpecificPortMappingEntry", &delete_args(p.proto, p.external)).await {
            Ok(x) => {
                let client = xml_value(&x, "NewInternalClient").unwrap_or("");
                let desc = xml_value(&x, "NewPortMappingDescription").unwrap_or("");
                if client != ip.to_string() || desc != DESCRIPTION {
                    tracing::info!(
                        "ポート {:?} {} は別の開放になっているので消しません({client} {desc})",
                        p.proto,
                        p.external
                    );
                    return Ok(());
                }
            }
            // 714 NoSuchEntryInArray: もうない
            Err(e) if e.downcast_ref::<UpnpError>().is_some_and(|u| u.0 == 714) => return Ok(()),
            Err(e) => return Err(e),
        }
    }
    soap(s, "DeletePortMapping", &delete_args(p.proto, p.external)).await.map(|_| ())
}

/// 開放したポートの記録(データフォルダの `portmap.json`). アプリが落ちて取り消せなかった分を、次の起動時に取り消す
#[derive(Debug, Clone)]
pub struct Journal {
    path: PathBuf,
}

/// 記録の中身
#[derive(Debug, Clone, Serialize, Deserialize)]
struct JournalEntry {
    mapping: Mapping,
    /// 記録した時刻(UNIX 時刻の秒)
    saved_at: u64,
}

/// 後始末を 1 つずつ行う(起動時の後始末と、ホストを始めるときの開放が重ならないように)
static CLEANUP: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// 取り消せない記録(ルーターに届かないなど)を諦めるまでの期間
const JOURNAL_KEEP: Duration = Duration::from_secs(7 * 24 * 60 * 60);

fn unix_now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs()
}

impl Journal {
    pub fn new(dir: &Path) -> Journal {
        Journal { path: dir.join("portmap.json") }
    }

    fn load(&self) -> Vec<JournalEntry> {
        std::fs::read(&self.path).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default()
    }

    fn store(&self, entries: &[JournalEntry]) {
        let r = if entries.is_empty() {
            match std::fs::remove_file(&self.path) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
                _ => Ok(()),
            }
        } else {
            serde_json::to_vec_pretty(entries)
                .map_err(std::io::Error::other)
                .and_then(|b| std::fs::write(&self.path, b))
        };
        if let Err(e) = r {
            tracing::warn!("ポート開放の記録を書けません({}): {e}", self.path.display());
        }
    }

    fn same(a: &Mapping, b: &Mapping) -> bool {
        a.method == b.method
            && a.ports.iter().map(|p| (p.proto, p.internal)).eq(b.ports.iter().map(|p| (p.proto, p.internal)))
    }

    /// 開放した(延長した)ものを記録する
    pub fn record(&self, m: &Mapping) {
        let mut v = self.load();
        v.retain(|e| !Self::same(&e.mapping, m));
        v.push(JournalEntry { mapping: m.clone(), saved_at: unix_now() });
        self.store(&v);
    }

    /// 取り消したので記録から消す
    pub fn forget(&self, m: &Mapping) {
        let mut v = self.load();
        v.retain(|e| !Self::same(&e.mapping, m));
        self.store(&v);
    }

    /// 前回の起動で取り消せなかった開放を取り消す. 取り消せなかったものは、古すぎなければ次の起動でもう一度試す.
    /// 新しく開放する前にも呼ぶ(起動時の後始末が、これから開放するポートを後から消さないように)
    pub async fn cleanup(&self) {
        let _one = CLEANUP.lock().await;
        let v = self.load();
        if v.is_empty() {
            return;
        }
        tracing::info!("前回の起動で残ったポート開放を取り消します({} 件)", v.len());
        let mut keep = vec![];
        for e in v {
            if !e.mapping.remove_checked(true).await && unix_now().saturating_sub(e.saved_at) < JOURNAL_KEEP.as_secs() {
                keep.push(e);
            }
        }
        self.store(&keep);
    }
}

/// ポートの開放を試す(PCP → NAT-PMP → UPnP). すべて失敗したら、それぞれの理由をまとめたエラー
pub async fn map_ports(ports: &[(Proto, u16)]) -> Result<Mapping> {
    let mut errors = vec![];
    match default_gateway() {
        Some(gw) => {
            let gw = SocketAddr::new(IpAddr::V4(gw), PCP_PORT);
            let local = local_ip_toward(gw).await.unwrap_or(Ipv4Addr::UNSPECIFIED);
            match map_pcp(gw, local, ports, None).await {
                Ok(m) => return Ok(m),
                Err(e) => errors.push(format!("PCP: {e:#}")),
            }
            match map_natpmp(gw, ports).await {
                Ok(m) => return Ok(m),
                Err(e) => errors.push(format!("NAT-PMP: {e:#}")),
            }
        }
        None => errors.push("既定のゲートウェイが分かりません".into()),
    }
    let upnp = async {
        let svc = discover_upnp().await?;
        let local = local_ip_toward(svc.addr).await.context("自分の IP アドレスが分かりません")?;
        map_upnp(svc, local, ports).await
    };
    match upnp.await {
        Ok(m) => return Ok(m),
        Err(e) => errors.push(format!("UPnP: {e:#}")),
    }
    Err(anyhow!(errors.join(" / ")))
}

/// その相手に向かうときに使う、自分の IPv4 アドレス(パケットは送らない)
async fn local_ip_toward(to: SocketAddr) -> Option<Ipv4Addr> {
    let s = UdpSocket::bind("0.0.0.0:0").await.ok()?;
    s.connect(to).await.ok()?;
    match s.local_addr().ok()?.ip() {
        IpAddr::V4(ip) if !ip.is_unspecified() => Some(ip),
        _ => None,
    }
}

/// 要求を送って応答を 1 つ待つ(0.5 秒・1 秒で 2 回)
async fn udp_request(to: SocketAddr, req: &[u8]) -> Result<Vec<u8>> {
    let s = UdpSocket::bind("0.0.0.0:0").await?;
    let mut buf = [0u8; 1100];
    for wait in [500, 1000] {
        s.send_to(req, to).await?;
        let deadline = tokio::time::Instant::now() + Duration::from_millis(wait);
        while let Ok(r) = tokio::time::timeout_at(deadline, crate::udp::recv_from(&s, &mut buf)).await {
            let (n, from) = r?;
            if from.ip() == to.ip() {
                return Ok(buf[..n].to_vec());
            }
        }
    }
    bail!("{to} から応答がありません")
}

// --- 既定のゲートウェイ ----------------------------------------------------------

/// 既定のゲートウェイ(IPv4)
pub fn default_gateway() -> Option<Ipv4Addr> {
    #[cfg(target_os = "linux")]
    {
        parse_proc_net_route(&std::fs::read_to_string("/proc/net/route").ok()?)
    }
    #[cfg(any(target_os = "macos", target_os = "freebsd", target_os = "openbsd"))]
    {
        let out = std::process::Command::new("route").args(["-n", "get", "default"]).output().ok()?;
        parse_bsd_route(&String::from_utf8_lossy(&out.stdout))
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let out = std::process::Command::new("route")
            .args(["print", "-4", "0.0.0.0"])
            .creation_flags(CREATE_NO_WINDOW)
            .output()
            .ok()?;
        parse_windows_route(&String::from_utf8_lossy(&out.stdout))
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "freebsd", target_os = "openbsd", windows)))]
    {
        None
    }
}

/// Linux の /proc/net/route: 宛先が 00000000 の行のゲートウェイ(16 進、リトルエンディアン)
#[allow(dead_code)]
fn parse_proc_net_route(s: &str) -> Option<Ipv4Addr> {
    s.lines().skip(1).find_map(|l| {
        let f: Vec<&str> = l.split_whitespace().collect();
        if f.len() < 3 || f[1] != "00000000" {
            return None;
        }
        let g = u32::from_str_radix(f[2], 16).ok()?;
        (g != 0).then(|| Ipv4Addr::from(g.swap_bytes()))
    })
}

/// macOS・BSD の `route -n get default`: `gateway: 192.168.1.1`
#[allow(dead_code)]
fn parse_bsd_route(s: &str) -> Option<Ipv4Addr> {
    s.lines().find_map(|l| l.trim().strip_prefix("gateway:")?.trim().parse().ok())
}

/// Windows の `route print -4 0.0.0.0`: `0.0.0.0  0.0.0.0  <ゲートウェイ>  <インターフェイス>  <メトリック>`
/// (メトリックが最も小さい行)
#[allow(dead_code)]
fn parse_windows_route(s: &str) -> Option<Ipv4Addr> {
    s.lines()
        .filter_map(|l| {
            let f: Vec<&str> = l.split_whitespace().collect();
            if f.len() == 5 && f[0] == "0.0.0.0" && f[1] == "0.0.0.0" {
                Some((f[4].parse::<u32>().ok()?, f[2].parse::<Ipv4Addr>().ok()?))
            } else {
                None
            }
        })
        .min_by_key(|(m, _)| *m)
        .map(|(_, g)| g)
}

// --- NAT-PMP ---------------------------------------------------------------------

fn natpmp_map_request(proto: Proto, internal: u16, external: u16, lifetime: u32) -> Vec<u8> {
    let mut r = vec![0, proto.natpmp_op(), 0, 0];
    r.extend_from_slice(&internal.to_be_bytes());
    r.extend_from_slice(&external.to_be_bytes());
    r.extend_from_slice(&lifetime.to_be_bytes());
    r
}

fn natpmp_result(resp: &[u8], op: u8) -> Result<()> {
    if resp.len() < 8 || resp[0] != 0 || resp[1] != 128 + op {
        bail!("NAT-PMP の応答が不正です");
    }
    match u16::from_be_bytes([resp[2], resp[3]]) {
        0 => Ok(()),
        1 => bail!("バージョン非対応"),
        2 => bail!("ルーターで無効になっています"),
        3 => bail!("ネットワークの障害"),
        4 => bail!("ルーターの資源が足りません"),
        5 => bail!("非対応の操作"),
        c => bail!("エラー {c}"),
    }
}

/// 外部アドレスの応答: (外部の IP)
fn parse_natpmp_external(resp: &[u8]) -> Result<Ipv4Addr> {
    natpmp_result(resp, 0)?;
    let b: [u8; 4] = resp.get(8..12).context("NAT-PMP の応答が短すぎます")?.try_into()?;
    Ok(Ipv4Addr::from(b))
}

/// ポートの開放の応答: (外部のポート, 寿命)
fn parse_natpmp_map(resp: &[u8], proto: Proto) -> Result<(u16, u32)> {
    natpmp_result(resp, proto.natpmp_op())?;
    if resp.len() < 16 {
        bail!("NAT-PMP の応答が短すぎます");
    }
    Ok((u16::from_be_bytes([resp[10], resp[11]]), u32::from_be_bytes([resp[12], resp[13], resp[14], resp[15]])))
}

async fn map_natpmp(gw: SocketAddr, ports: &[(Proto, u16)]) -> Result<Mapping> {
    let external_ip = parse_natpmp_external(&udp_request(gw, &[0, 0]).await?)?;
    let mut done = vec![];
    let mut lease = LIFETIME;
    for &(proto, internal) in ports {
        let resp = udp_request(gw, &natpmp_map_request(proto, internal, internal, LIFETIME)).await?;
        let (external, life) = parse_natpmp_map(&resp, proto)?;
        lease = lease.min(life);
        done.push(Port { proto, internal, external, nonce: [0; 12] });
    }
    Ok(Mapping {
        method: Method::NatPmp,
        external_ip: Some(IpAddr::V4(external_ip)),
        ports: done,
        local_ip: Ipv4Addr::UNSPECIFIED,
        target: Target::Gateway(gw),
        lease,
    })
}

// --- PCP -------------------------------------------------------------------------

fn ipv4_mapped(ip: Ipv4Addr) -> [u8; 16] {
    ip.to_ipv6_mapped().octets()
}

/// PCP の MAP 要求(60 バイト)
fn pcp_map_request(
    client: Ipv4Addr,
    proto: Proto,
    internal: u16,
    external: u16,
    lifetime: u32,
    nonce: [u8; 12],
) -> Vec<u8> {
    let mut r = vec![2, 1, 0, 0];
    r.extend_from_slice(&lifetime.to_be_bytes());
    r.extend_from_slice(&ipv4_mapped(client));
    r.extend_from_slice(&nonce);
    r.extend_from_slice(&[proto.ip_number(), 0, 0, 0]);
    r.extend_from_slice(&internal.to_be_bytes());
    r.extend_from_slice(&external.to_be_bytes());
    r.extend_from_slice(&ipv4_mapped(Ipv4Addr::UNSPECIFIED));
    r
}

/// PCP の MAP 応答: (外部のポート, 外部の IP, 寿命)
fn parse_pcp_map(resp: &[u8], nonce: &[u8; 12]) -> Result<(u16, IpAddr, u32)> {
    if resp.first() == Some(&0) {
        bail!("バージョン非対応(NAT-PMP だけのルーター)");
    }
    if resp.len() < 60 || resp[0] != 2 || resp[1] != 0x81 {
        bail!("PCP の応答が不正です");
    }
    match resp[3] {
        0 => {}
        1 => bail!("バージョン非対応"),
        2 => bail!("許可されていません"),
        8 => bail!("ルーターの資源が足りません"),
        11 => bail!("外部のポートを割り当てられません"),
        c => bail!("エラー {c}"),
    }
    if &resp[24..36] != nonce {
        bail!("PCP の応答の nonce が違います");
    }
    let lifetime = u32::from_be_bytes([resp[4], resp[5], resp[6], resp[7]]);
    let port = u16::from_be_bytes([resp[42], resp[43]]);
    let o: [u8; 16] = resp[44..60].try_into()?;
    let v6 = Ipv6Addr::from(o);
    let ip = v6.to_ipv4_mapped().map(IpAddr::V4).unwrap_or(IpAddr::V6(v6));
    Ok((port, ip, lifetime))
}

/// `prev` を渡すと、同じ nonce・外部ポートで延長する
async fn map_pcp(gw: SocketAddr, local: Ipv4Addr, ports: &[(Proto, u16)], prev: Option<&[Port]>) -> Result<Mapping> {
    if local.is_unspecified() {
        bail!("自分の IP アドレスが分かりません");
    }
    let mut done = vec![];
    let mut external_ip = None;
    let mut lease = LIFETIME;
    for &(proto, internal) in ports {
        let old = prev.and_then(|p| p.iter().find(|x| x.proto == proto && x.internal == internal));
        let nonce = old.map(|o| o.nonce).unwrap_or_else(rand::random);
        let want = old.map(|o| o.external).unwrap_or(internal);
        let resp = udp_request(gw, &pcp_map_request(local, proto, internal, want, LIFETIME, nonce)).await?;
        let (external, ip, life) = parse_pcp_map(&resp, &nonce)?;
        external_ip = Some(ip);
        lease = lease.min(life);
        done.push(Port { proto, internal, external, nonce });
    }
    Ok(Mapping { method: Method::Pcp, external_ip, ports: done, local_ip: local, target: Target::Gateway(gw), lease })
}

// --- UPnP IGD --------------------------------------------------------------------

/// UPnP の WANIPConnection(または WANPPPConnection)サービス
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpnpService {
    pub service_type: String,
    /// 制御 URL(http://...)
    pub control_url: String,
    /// ルーターの HTTP のアドレス
    addr: SocketAddr,
}

const SSDP_ADDR: &str = "239.255.255.250:1900";

fn ssdp_search(st: &str) -> String {
    format!("M-SEARCH * HTTP/1.1\r\nHOST: {SSDP_ADDR}\r\nMAN: \"ssdp:discover\"\r\nMX: 2\r\nST: {st}\r\n\r\n")
}

/// SSDP の応答から LOCATION を読む
fn parse_ssdp_location(resp: &str) -> Option<String> {
    if !resp.starts_with("HTTP/1.1 200") && !resp.starts_with("HTTP/1.0 200") {
        return None;
    }
    resp.lines().find_map(|l| {
        let (k, v) = l.split_once(':')?;
        k.trim().eq_ignore_ascii_case("location").then(|| v.trim().to_string())
    })
}

/// `<tag>値</tag>` の値(名前空間の接頭辞は無視する)
fn xml_value<'a>(xml: &'a str, tag: &str) -> Option<&'a str> {
    let mut rest = xml;
    loop {
        let start = rest.find('<')?;
        rest = &rest[start + 1..];
        let end = rest.find('>')?;
        let name = &rest[..end];
        let local = name.rsplit(':').next().unwrap_or(name);
        if local == tag {
            let body = &rest[end + 1..];
            let close = body.find("</")?;
            return Some(body[..close].trim());
        }
    }
}

/// 説明の XML から、ポート開放に使うサービスを探す
fn parse_description(xml: &str, location: &str) -> Option<UpnpService> {
    let base = xml_value(xml, "URLBase").filter(|b| !b.is_empty()).unwrap_or(location);
    let base = url::Url::parse(base).ok()?;
    let location = url::Url::parse(location).ok()?;
    let mut found: Option<(u8, UpnpService)> = None;
    for part in xml.split("<service>").skip(1) {
        let part = part.split("</service>").next()?;
        let Some(st) = xml_value(part, "serviceType") else { continue };
        let rank = if st.contains(":WANIPConnection:2") {
            0
        } else if st.contains(":WANIPConnection:1") {
            1
        } else if st.contains(":WANPPPConnection:1") {
            2
        } else {
            continue;
        };
        let Some(ctl) = xml_value(part, "controlURL") else { continue };
        let Ok(url) = base.join(ctl) else { continue };
        // 操作の送り先も、説明を返した機器だけ
        if url.host() != location.host() {
            continue;
        }
        let Some(addr) = url.socket_addrs(|| Some(80)).ok().and_then(|a| a.into_iter().next()) else { continue };
        if found.as_ref().is_none_or(|(r, _)| rank < *r) {
            found = Some((rank, UpnpService { service_type: st.to_string(), control_url: url.to_string(), addr }));
        }
    }
    found.map(|(_, s)| s)
}

/// SSDP の LOCATION が、応答してきた機器の IP アドレスを指しているか
fn location_is_from(loc: &str, from: SocketAddr) -> bool {
    url::Url::parse(loc).ok().and_then(|u| u.host_str()?.trim_matches(['[', ']']).parse::<std::net::IpAddr>().ok())
        == Some(from.ip())
}

/// SSDP でルーターを探し、ポート開放のサービスを返す
async fn discover_upnp() -> Result<UpnpService> {
    let s = UdpSocket::bind("0.0.0.0:0").await?;
    for st in
        ["urn:schemas-upnp-org:device:InternetGatewayDevice:1", "urn:schemas-upnp-org:device:InternetGatewayDevice:2"]
    {
        s.send_to(ssdp_search(st).as_bytes(), SSDP_ADDR).await?;
    }
    let mut buf = [0u8; 2048];
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    let mut tried = vec![];
    while let Ok(r) = tokio::time::timeout_at(deadline, crate::udp::recv_from(&s, &mut buf)).await {
        let (n, from) = r?;
        let Some(loc) = parse_ssdp_location(&String::from_utf8_lossy(&buf[..n])) else { continue };
        // 説明の場所は、応答してきた機器そのものだけ(LAN の機器に、外のサーバーや別の機器へ HTTP を送らせない)
        if !location_is_from(&loc, from) {
            tracing::debug!("UPnP: {from} の応答の LOCATION が別のアドレスを指しているので使いません: {loc}");
            continue;
        }
        if tried.contains(&loc) {
            continue;
        }
        tried.push(loc.clone());
        match http("GET", &loc, &[], "").await {
            Ok((200, body)) => {
                if let Some(svc) = parse_description(&body, &loc) {
                    return Ok(svc);
                }
            }
            Ok((code, _)) => tracing::debug!("UPnP: {loc}: HTTP {code}"),
            Err(e) => tracing::debug!("UPnP: {loc}: {e:#}"),
        }
    }
    bail!("UPnP に対応したルーターが見つかりません")
}

/// SOAP の本文
fn soap_body(service_type: &str, action: &str, args: &[(&str, String)]) -> String {
    let args: String = args.iter().map(|(k, v)| format!("<{k}>{v}</{k}>")).collect();
    format!(
        "<?xml version=\"1.0\"?>\r\n<s:Envelope xmlns:s=\"http://schemas.xmlsoap.org/soap/envelope/\" \
         s:encodingStyle=\"http://schemas.xmlsoap.org/soap/encoding/\"><s:Body><u:{action} xmlns:u=\"{service_type}\">\
         {args}</u:{action}></s:Body></s:Envelope>"
    )
}

fn add_args(proto: Proto, internal: u16, external: u16, client: Ipv4Addr, lease: u32) -> Vec<(&'static str, String)> {
    vec![
        ("NewRemoteHost", String::new()),
        ("NewExternalPort", external.to_string()),
        ("NewProtocol", proto.upnp().into()),
        ("NewInternalPort", internal.to_string()),
        ("NewInternalClient", client.to_string()),
        ("NewEnabled", "1".into()),
        ("NewPortMappingDescription", DESCRIPTION.into()),
        ("NewLeaseDuration", lease.to_string()),
    ]
}

fn delete_args(proto: Proto, external: u16) -> Vec<(&'static str, String)> {
    vec![
        ("NewRemoteHost", String::new()),
        ("NewExternalPort", external.to_string()),
        ("NewProtocol", proto.upnp().into()),
    ]
}

/// SOAP の呼び出し. 失敗(HTTP 500)なら UPnP のエラー番号をエラーにする
async fn soap(svc: &UpnpService, action: &str, args: &[(&str, String)]) -> Result<String> {
    let body = soap_body(&svc.service_type, action, args);
    let action_hdr = format!("\"{}#{action}\"", svc.service_type);
    let (code, resp) = http(
        "POST",
        &svc.control_url,
        &[("Content-Type", "text/xml; charset=\"utf-8\""), ("SOAPAction", &action_hdr)],
        &body,
    )
    .await?;
    if code == 200 {
        return Ok(resp);
    }
    match soap_error(&resp) {
        Some((n, desc)) => Err(UpnpError(n, desc).into()),
        None => bail!("HTTP {code}"),
    }
}

#[derive(Debug)]
struct UpnpError(u32, String);

impl std::fmt::Display for UpnpError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "UPnP のエラー {} {}", self.0, self.1)
    }
}

impl std::error::Error for UpnpError {}

/// SOAP の Fault から (errorCode, errorDescription)
fn soap_error(xml: &str) -> Option<(u32, String)> {
    let code = xml_value(xml, "errorCode")?.parse().ok()?;
    Some((code, xml_value(xml, "errorDescription").unwrap_or("").to_string()))
}

async fn map_upnp(svc: UpnpService, local: Ipv4Addr, ports: &[(Proto, u16)]) -> Result<Mapping> {
    let mut done = vec![];
    let mut lease = UPNP_LEASE;
    for &(proto, internal) in ports {
        let r = soap(&svc, "AddPortMapping", &add_args(proto, internal, internal, local, lease)).await;
        match r {
            Ok(_) => {}
            // 725 OnlyPermanentLeasesSupported: 無期限でやり直す
            Err(e) if e.downcast_ref::<UpnpError>().is_some_and(|u| u.0 == 725) => {
                lease = 0;
                soap(&svc, "AddPortMapping", &add_args(proto, internal, internal, local, 0)).await?;
            }
            Err(e) => return Err(e),
        }
        done.push(Port { proto, internal, external: internal, nonce: [0; 12] });
    }
    let external_ip = soap(&svc, "GetExternalIPAddress", &[])
        .await
        .ok()
        .and_then(|x| xml_value(&x, "NewExternalIPAddress")?.parse().ok());
    Ok(Mapping { method: Method::Upnp, external_ip, ports: done, local_ip: local, target: Target::Upnp(svc), lease })
}

// --- 最小の HTTP/1.1 クライアント ---------------------------------------------------

/// ルーターの HTTP の応答の大きさの上限(説明の XML は数 KB〜数十 KB)
const MAX_HTTP_RESPONSE: u64 = 1 << 20;

async fn http(method: &str, url: &str, headers: &[(&str, &str)], body: &str) -> Result<(u16, String)> {
    let u = url::Url::parse(url).with_context(|| format!("URL が不正です: {url}"))?;
    if u.scheme() != "http" {
        bail!("http 以外には対応していません: {url}");
    }
    let addr = u.socket_addrs(|| Some(80))?.into_iter().next().context("アドレスがありません")?;
    let path = match u.query() {
        Some(q) => format!("{}?{q}", u.path()),
        None => u.path().to_string(),
    };
    let mut req = format!("{method} {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n");
    for (k, v) in headers {
        req.push_str(&format!("{k}: {v}\r\n"));
    }
    req.push_str(&format!("Content-Length: {}\r\n\r\n{body}", body.len()));
    let io = async {
        let mut s = TcpStream::connect(addr).await?;
        s.write_all(req.as_bytes()).await?;
        let mut resp = vec![];
        (&mut s).take(MAX_HTTP_RESPONSE).read_to_end(&mut resp).await?;
        anyhow::Ok(resp)
    };
    let resp = tokio::time::timeout(Duration::from_secs(3), io).await.context("HTTP がタイムアウトしました")??;
    parse_http_response(&resp)
}

/// HTTP の応答: (状態コード, 本文). chunked にも対応する
fn parse_http_response(resp: &[u8]) -> Result<(u16, String)> {
    let split = resp.windows(4).position(|w| w == b"\r\n\r\n").context("HTTP の応答が不正です")?;
    let head = String::from_utf8_lossy(&resp[..split]);
    let mut body = &resp[split + 4..];
    let code: u16 = head.split_whitespace().nth(1).and_then(|c| c.parse().ok()).context("HTTP の状態が不正です")?;
    let chunked = head.lines().any(|l| {
        l.split_once(':').is_some_and(|(k, v)| {
            k.trim().eq_ignore_ascii_case("transfer-encoding") && v.to_ascii_lowercase().contains("chunked")
        })
    });
    if !chunked {
        return Ok((code, String::from_utf8_lossy(body).into_owned()));
    }
    let mut out = vec![];
    loop {
        let eol = body.windows(2).position(|w| w == b"\r\n").context("chunked の形が不正です")?;
        let size_str = String::from_utf8_lossy(&body[..eol]);
        let size = usize::from_str_radix(size_str.split(';').next().unwrap_or("").trim(), 16)?;
        if size == 0 {
            break;
        }
        let end = (eol + 2).checked_add(size).context("chunked の長さが不正です")?;
        let data = body.get(eol + 2..end).context("chunked の長さが不正です")?;
        out.extend_from_slice(data);
        body = body.get(end + 2..).unwrap_or(&[]);
    }
    Ok((code, String::from_utf8_lossy(&out).into_owned()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ssdp_location_must_be_responder() {
        let from: SocketAddr = "192.168.1.1:1900".parse().unwrap();
        assert!(location_is_from("http://192.168.1.1:5000/rootDesc.xml", from));
        assert!(!location_is_from("http://203.0.113.9/rootDesc.xml", from));
        assert!(!location_is_from("http://router.example/rootDesc.xml", from));
        assert!(
            parse_http_response(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\nffffffffffffffff\r\nx").is_err()
        );
    }

    #[test]
    fn gateway_parsers() {
        let linux = "Iface\tDestination\tGateway \tFlags\tRefCnt\tUse\tMetric\tMask\n\
                     eth0\t0000A8C0\t00000000\t0001\t0\t0\t0\t00FFFFFF\n\
                     eth0\t00000000\t0101A8C0\t0003\t0\t0\t0\t00000000\n";
        assert_eq!(parse_proc_net_route(linux), Some(Ipv4Addr::new(192, 168, 1, 1)));
        let mac = "   route to: default\ndestination: default\n       mask: default\n    gateway: 192.168.1.254\n  interface: en0\n";
        assert_eq!(parse_bsd_route(mac), Some(Ipv4Addr::new(192, 168, 1, 254)));
        let win = "IPv4 Route Table\n===\nActive Routes:\nNetwork Destination        Netmask          Gateway       Interface  Metric\n\
                   \x20         0.0.0.0          0.0.0.0     10.0.2.2      10.0.2.15     35\n\
                   \x20         0.0.0.0          0.0.0.0  192.168.0.1    192.168.0.20     25\n";
        assert_eq!(parse_windows_route(win), Some(Ipv4Addr::new(192, 168, 0, 1)));
        assert_eq!(parse_bsd_route("route: writing to routing socket: not in table"), None);
    }

    #[test]
    fn natpmp_messages() {
        assert_eq!(
            natpmp_map_request(Proto::Tcp, 7700, 7700, 7200),
            vec![0, 2, 0, 0, 0x1E, 0x14, 0x1E, 0x14, 0, 0, 0x1C, 0x20]
        );
        assert_eq!(natpmp_map_request(Proto::Udp, 7700, 0, 0)[1], 1);
        let ext = [0, 128, 0, 0, 0, 0, 1, 0, 203, 0, 113, 5];
        assert_eq!(parse_natpmp_external(&ext).unwrap(), Ipv4Addr::new(203, 0, 113, 5));
        let map = [0, 130, 0, 0, 0, 0, 1, 0, 0x1E, 0x14, 0x1E, 0x15, 0, 0, 0x0E, 0x10];
        assert_eq!(parse_natpmp_map(&map, Proto::Tcp).unwrap(), (7701, 3600));
        // 操作の種類が違う応答・エラーの応答
        assert!(parse_natpmp_map(&map, Proto::Udp).is_err());
        let refused = [0, 130, 0, 2, 0, 0, 1, 0, 0x1E, 0x14, 0, 0, 0, 0, 0, 0];
        assert!(format!("{:#}", parse_natpmp_map(&refused, Proto::Tcp).unwrap_err()).contains("無効"));
    }

    #[test]
    fn pcp_messages() {
        let nonce = [7u8; 12];
        let req = pcp_map_request(Ipv4Addr::new(192, 168, 1, 20), Proto::Udp, 7700, 7700, 7200, nonce);
        assert_eq!(req.len(), 60);
        assert_eq!(&req[..4], &[2, 1, 0, 0]);
        assert_eq!(&req[4..8], &7200u32.to_be_bytes());
        assert_eq!(&req[8..24], &[0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0xff, 0xff, 192, 168, 1, 20]);
        assert_eq!(&req[24..36], &nonce);
        assert_eq!(req[36], 17);
        assert_eq!(&req[40..44], &[0x1E, 0x14, 0x1E, 0x14]);

        // 成功の応答
        let mut resp = vec![0u8; 60];
        resp[..4].copy_from_slice(&[2, 0x81, 0, 0]);
        resp[4..8].copy_from_slice(&3600u32.to_be_bytes());
        resp[24..36].copy_from_slice(&nonce);
        resp[36] = 17;
        resp[40..42].copy_from_slice(&7700u16.to_be_bytes());
        resp[42..44].copy_from_slice(&40000u16.to_be_bytes());
        resp[44..60].copy_from_slice(&ipv4_mapped(Ipv4Addr::new(203, 0, 113, 9)));
        assert_eq!(parse_pcp_map(&resp, &nonce).unwrap(), (40000, IpAddr::V4(Ipv4Addr::new(203, 0, 113, 9)), 3600));
        // nonce が違う・エラー・NAT-PMP だけのルーター
        assert!(parse_pcp_map(&resp, &[0; 12]).is_err());
        resp[3] = 2;
        assert!(format!("{:#}", parse_pcp_map(&resp, &nonce).unwrap_err()).contains("許可"));
        assert!(format!("{:#}", parse_pcp_map(&[0, 129, 0, 1, 0, 0, 0, 0], &nonce).unwrap_err()).contains("NAT-PMP"));
    }

    const DESC: &str = r#"<?xml version="1.0"?>
<root xmlns="urn:schemas-upnp-org:device-1-0"><device>
<deviceType>urn:schemas-upnp-org:device:InternetGatewayDevice:1</deviceType>
<serviceList><service><serviceType>urn:schemas-upnp-org:service:Layer3Forwarding:1</serviceType>
<controlURL>/ctl/L3F</controlURL></service></serviceList>
<deviceList><device><deviceList><device><serviceList>
<service><serviceType>urn:schemas-upnp-org:service:WANPPPConnection:1</serviceType><controlURL>/ctl/PPP</controlURL></service>
<service>
  <serviceType>urn:schemas-upnp-org:service:WANIPConnection:1</serviceType>
  <serviceId>urn:upnp-org:serviceId:WANIPConn1</serviceId>
  <controlURL>/ctl/IPConn</controlURL>
</service></serviceList></device></deviceList></device></deviceList></device></root>"#;

    #[test]
    fn upnp_messages() {
        let ssdp = "HTTP/1.1 200 OK\r\nCACHE-CONTROL: max-age=120\r\nST: urn:schemas-upnp-org:device:InternetGatewayDevice:1\r\nLocation: http://192.168.1.1:5000/rootDesc.xml\r\n\r\n";
        assert_eq!(parse_ssdp_location(ssdp).as_deref(), Some("http://192.168.1.1:5000/rootDesc.xml"));
        assert_eq!(parse_ssdp_location("NOTIFY * HTTP/1.1\r\nLOCATION: http://x/\r\n\r\n"), None);
        assert!(ssdp_search("urn:x").starts_with("M-SEARCH * HTTP/1.1\r\nHOST: 239.255.255.250:1900\r\n"));

        let svc = parse_description(DESC, "http://192.168.1.1:5000/rootDesc.xml").unwrap();
        assert_eq!(svc.service_type, "urn:schemas-upnp-org:service:WANIPConnection:1");
        assert_eq!(svc.control_url, "http://192.168.1.1:5000/ctl/IPConn");
        assert_eq!(svc.addr, "192.168.1.1:5000".parse().unwrap());

        let body = soap_body(
            &svc.service_type,
            "AddPortMapping",
            &add_args(Proto::Tcp, 7700, 7700, Ipv4Addr::new(192, 168, 1, 20), 3600),
        );
        assert!(body.contains("<u:AddPortMapping xmlns:u=\"urn:schemas-upnp-org:service:WANIPConnection:1\">"));
        assert!(body.contains("<NewExternalPort>7700</NewExternalPort><NewProtocol>TCP</NewProtocol>"));
        assert!(body.contains("<NewInternalClient>192.168.1.20</NewInternalClient>"));
        assert!(body.contains("<NewLeaseDuration>3600</NewLeaseDuration>"));

        let fault = r#"<s:Envelope><s:Body><s:Fault><faultcode>s:Client</faultcode><detail><UPnPError xmlns="urn:schemas-upnp-org:control-1-0"><errorCode>725</errorCode><errorDescription>OnlyPermanentLeasesSupported</errorDescription></UPnPError></detail></s:Fault></s:Body></s:Envelope>"#;
        assert_eq!(soap_error(fault), Some((725, "OnlyPermanentLeasesSupported".into())));
        let ip = r#"<s:Envelope><s:Body><u:GetExternalIPAddressResponse xmlns:u="x"><NewExternalIPAddress>203.0.113.5</NewExternalIPAddress></u:GetExternalIPAddressResponse></s:Body></s:Envelope>"#;
        assert_eq!(xml_value(ip, "NewExternalIPAddress"), Some("203.0.113.5"));
    }

    #[test]
    fn http_responses() {
        let plain = b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\n\r\nhello";
        assert_eq!(parse_http_response(plain).unwrap(), (200, "hello".into()));
        let chunked = b"HTTP/1.1 500 Internal Server Error\r\nTransfer-Encoding: chunked\r\n\r\n4\r\nWiki\r\n5;x=1\r\npedia\r\n0\r\n\r\n";
        assert_eq!(parse_http_response(chunked).unwrap(), (500, "Wikipedia".into()));
    }

    /// NAT-PMP のルーターの代わりをローカルに立てて、開放・延長・取り消しを通す
    #[tokio::test]
    async fn natpmp_against_mock_router() {
        let router = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let gw = router.local_addr().unwrap();
        let log = std::sync::Arc::new(reqlog::Log::default());
        let l = log.clone();
        tokio::spawn(async move {
            let mut b = [0u8; 64];
            loop {
                let (n, from) = router.recv_from(&mut b).await.unwrap();
                let req = b[..n].to_vec();
                l.push(req.clone());
                let resp = match req[1] {
                    0 => vec![0, 128, 0, 0, 0, 0, 0, 1, 198, 51, 100, 7],
                    op => {
                        let mut r = vec![0, 128 + op, 0, 0, 0, 0, 0, 1];
                        r.extend_from_slice(&req[4..6]);
                        // 外部のポートは内部 + 1000 を割り当てる(取り消しは 0)
                        let ext = if req[8..12] == [0; 4] { 0 } else { u16::from_be_bytes([req[4], req[5]]) + 1000 };
                        r.extend_from_slice(&ext.to_be_bytes());
                        r.extend_from_slice(&req[8..12]);
                        r
                    }
                };
                router.send_to(&resp, from).await.unwrap();
            }
        });
        let mut m = map_natpmp(gw, &[(Proto::Tcp, 7700), (Proto::Udp, 7700)]).await.unwrap();
        assert_eq!(m.method, Method::NatPmp);
        assert_eq!(m.external_ip, Some(IpAddr::V4(Ipv4Addr::new(198, 51, 100, 7))));
        assert_eq!(m.external_port(Proto::Tcp), Some(8700));
        assert_eq!(m.renew_interval(), Some(Duration::from_secs(3600)));
        m.renew().await.unwrap();
        m.remove().await;
        let reqs = log.take();
        // 外部アドレス, TCP, UDP, (延長) 外部アドレス, TCP, UDP, (取り消し) TCP, UDP
        assert_eq!(reqs.len(), 8);
        assert_eq!(reqs[6], natpmp_map_request(Proto::Tcp, 7700, 0, 0));
        assert_eq!(reqs[7], natpmp_map_request(Proto::Udp, 7700, 0, 0));

        // 開放を記録したまま落ちた: 次の起動で記録から取り消し、記録を消す
        let dir = temp_dir();
        let m = map_natpmp(gw, &[(Proto::Tcp, 7701), (Proto::Udp, 7701)]).await.unwrap();
        Journal::new(&dir).record(&m);
        assert!(dir.join("portmap.json").exists());
        log.take();
        Journal::new(&dir).cleanup().await;
        assert_eq!(
            log.take(),
            vec![natpmp_map_request(Proto::Tcp, 7701, 0, 0), natpmp_map_request(Proto::Udp, 7701, 0, 0)]
        );
        assert!(!dir.join("portmap.json").exists());
        // 取り消したものは記録から消える
        Journal::new(&dir).record(&m);
        Journal::new(&dir).forget(&m);
        assert!(!dir.join("portmap.json").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn temp_dir() -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("tsumami-portmap-{:016x}", rand::random::<u64>()));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    /// UPnP のルーターの代わり(HTTP)をローカルに立てて、無期限でしか開放できないルーターでの開放と取り消しを通す
    #[tokio::test]
    async fn upnp_against_mock_router() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let log = std::sync::Arc::new(reqlog::Log::default());
        let l = log.clone();
        tokio::spawn(async move {
            loop {
                let (mut s, _) = listener.accept().await.unwrap();
                let mut buf = vec![0u8; 8192];
                let mut n = 0;
                // 本文まで読み切る(Content-Length まで)
                loop {
                    n += s.read(&mut buf[n..]).await.unwrap();
                    let text = String::from_utf8_lossy(&buf[..n]).to_string();
                    if let Some(p) = text.find("\r\n\r\n") {
                        let len: usize = text
                            .lines()
                            .find_map(|x| x.strip_prefix("Content-Length: "))
                            .and_then(|v| v.trim().parse().ok())
                            .unwrap_or(0);
                        if n >= p + 4 + len {
                            break;
                        }
                    }
                }
                let req = String::from_utf8_lossy(&buf[..n]).to_string();
                l.push(req.clone().into_bytes());
                let fault = |code: u32, desc: &str| {
                    (
                        500,
                        format!(
                            "<s:Envelope><s:Body><s:Fault><detail><UPnPError><errorCode>{code}</errorCode><errorDescription>{desc}</errorDescription></UPnPError></detail></s:Fault></s:Body></s:Envelope>"
                        ),
                    )
                };
                let (code, body) = if req.contains("<NewLeaseDuration>3600</NewLeaseDuration>") {
                    fault(725, "OnlyPermanentLeasesSupported")
                } else if req.contains("#GetSpecificPortMappingEntry") {
                    // 7700/TCP はこの PC の開放のまま、7700/UDP は別の機器が開放し直した、7800 はもうない
                    let entry = |client: &str, desc: &str| {
                        (
                            200,
                            format!(
                                "<s:Envelope><s:Body><u:GetSpecificPortMappingEntryResponse><NewInternalPort>7700</NewInternalPort><NewInternalClient>{client}</NewInternalClient><NewEnabled>1</NewEnabled><NewPortMappingDescription>{desc}</NewPortMappingDescription><NewLeaseDuration>0</NewLeaseDuration></u:GetSpecificPortMappingEntryResponse></s:Body></s:Envelope>"
                            ),
                        )
                    };
                    if req.contains("<NewExternalPort>7800</NewExternalPort>") {
                        fault(714, "NoSuchEntryInArray")
                    } else if req.contains("<NewProtocol>TCP</NewProtocol>") {
                        entry("192.168.1.20", DESCRIPTION)
                    } else {
                        entry("192.168.1.33", "other app")
                    }
                } else if req.contains("#GetExternalIPAddress") {
                    (200, "<s:Envelope><s:Body><u:GetExternalIPAddressResponse><NewExternalIPAddress>203.0.113.77</NewExternalIPAddress></u:GetExternalIPAddressResponse></s:Body></s:Envelope>".to_string())
                } else {
                    (200, "<s:Envelope><s:Body/></s:Envelope>".to_string())
                };
                let resp = format!("HTTP/1.1 {code} X\r\nContent-Length: {}\r\n\r\n{body}", body.len());
                s.write_all(resp.as_bytes()).await.unwrap();
            }
        });
        let svc = parse_description(DESC, &format!("http://{addr}/rootDesc.xml")).unwrap();
        let m = map_upnp(svc, Ipv4Addr::new(192, 168, 1, 20), &[(Proto::Tcp, 7700), (Proto::Udp, 7700)]).await.unwrap();
        assert_eq!(m.external_ip, Some(IpAddr::V4(Ipv4Addr::new(203, 0, 113, 77))));
        assert_eq!(m.renew_interval(), None);
        m.remove().await;
        let reqs: Vec<String> = log.take().into_iter().map(|b| String::from_utf8(b).unwrap()).collect();
        let actions: Vec<&str> = reqs.iter().map(|r| r.split("#").nth(1).unwrap().split('"').next().unwrap()).collect();
        assert_eq!(
            actions,
            [
                "AddPortMapping",
                "AddPortMapping",
                "AddPortMapping",
                "GetExternalIPAddress",
                "DeletePortMapping",
                "DeletePortMapping"
            ]
        );
        assert!(reqs[0].starts_with("POST /ctl/IPConn HTTP/1.1\r\n"));
        assert!(
            reqs[2].contains("<NewProtocol>UDP</NewProtocol>")
                && reqs[2].contains("<NewLeaseDuration>0</NewLeaseDuration>")
        );

        // 無期限の開放を記録したまま落ちた: 次の起動で、今もこの PC の開放のもの(TCP)だけを消す.
        // 別の機器が開放し直したもの(UDP)は消さない. もうないもの(7800)は消えたとみる
        let dir = temp_dir();
        let journal = Journal::new(&dir);
        journal.record(&m);
        let mut gone = m.clone();
        gone.ports = vec![Port { proto: Proto::Tcp, internal: 7800, external: 7800, nonce: [0; 12] }];
        journal.record(&gone);
        Journal::new(&dir).cleanup().await;
        let reqs: Vec<String> = log.take().into_iter().map(|b| String::from_utf8(b).unwrap()).collect();
        let actions: Vec<&str> = reqs.iter().map(|r| r.split("#").nth(1).unwrap().split('"').next().unwrap()).collect();
        assert_eq!(
            actions,
            [
                "GetSpecificPortMappingEntry",
                "DeletePortMapping",
                "GetSpecificPortMappingEntry",
                "GetSpecificPortMappingEntry"
            ]
        );
        assert!(reqs[1].contains("<NewExternalPort>7700</NewExternalPort><NewProtocol>TCP</NewProtocol>"));
        assert!(!dir.join("portmap.json").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// テスト用: 届いた要求の記録
    mod reqlog {
        #[derive(Default)]
        pub struct Log(std::sync::Mutex<Vec<Vec<u8>>>);
        impl Log {
            pub fn push(&self, b: Vec<u8>) {
                self.0.lock().unwrap().push(b);
            }
            pub fn take(&self) -> Vec<Vec<u8>> {
                std::mem::take(&mut self.0.lock().unwrap())
            }
        }
    }
}
