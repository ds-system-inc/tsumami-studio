//! 起動時の自己診断: 公開に向かない設定・足りないもの(FFmpeg・録画の保存先)をログに出し、API の `GET /api/v1/server` の `diagnostics` でも返す.
//! 動かせない設定(矛盾など)は `Config::validate` が起動を断る. ここで見るのは、動くが意図と違いそうなもの.

use std::net::IpAddr;
use std::path::Path;

use serde::Serialize;

use crate::config::Config;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Level {
    /// 直した方がよい
    Warn,
    /// 知らせるだけ
    Info,
}

#[derive(Debug, Clone, Serialize)]
pub struct Diag {
    pub level: Level,
    pub message: String,
}

/// 秘密の値として短すぎる長さ(32 バイトの乱数の base64 は 43 文字)
const MIN_SECRET: usize = 32;

/// LAN の中だけで届くアドレスか(プライベート・ループバック・リンクローカル・CGNAT・ULA)
pub fn is_local(ip: IpAddr) -> bool {
    match ip.to_canonical() {
        IpAddr::V4(v) => {
            v.is_private()
                || v.is_loopback()
                || v.is_link_local()
                || (v.octets()[0] == 100 && v.octets()[1] & 0xc0 == 64)
        }
        IpAddr::V6(v) => {
            v.is_loopback() || (v.segments()[0] & 0xfe00) == 0xfc00 || (v.segments()[0] & 0xffc0) == 0xfe80
        }
    }
}

/// 設定から、候補・relay の IP と FFmpeg を調べて確かめる(起動時と `--check`)
pub fn run(cfg: &Config) -> Vec<Diag> {
    let webrtc_ip = cfg.webrtc.enabled.then(|| cfg.webrtc_public_ip().ok()).flatten();
    let turn_ip = match cfg.turn.enabled {
        true => cfg.external_ip().ok().flatten().or_else(|| cfg.relay_ip().ok()),
        false => None,
    };
    // ダウンロードするなら、起動後に hls::serve が用意する
    let ffmpeg = crate::hls::aac::find_ffmpeg(&cfg.hls.ffmpeg).is_some() || !cfg.hls.ffmpeg_download_dir.is_empty();
    check(cfg, webrtc_ip, turn_ip, ffmpeg)
}

/// 設定と環境を確かめる. `webrtc_ip` は WebRTC の候補に載せる IP、`turn_ip` は TURN の relay として伝える IP、`ffmpeg` は見つかったか
pub fn check(cfg: &Config, webrtc_ip: Option<IpAddr>, turn_ip: Option<IpAddr>, ffmpeg: bool) -> Vec<Diag> {
    let mut out = vec![];
    // public_url が LAN の IP なら、LAN 向けの設定として LAN のアドレスは知らせるだけにする
    let lan = url_ip(&cfg.http.public_url).is_some_and(is_local);
    let local_level = if lan { Level::Info } else { Level::Warn };
    let mut warn = |m: String| out.push(Diag { level: Level::Warn, message: m });
    let mut local = Vec::new();
    let mut info: Vec<String> = Vec::new();
    if let (true, Some(cert)) = (cfg.http.tls || !cfg.turn.tls_listen.is_empty(), &cfg.tls.cert) {
        match crate::tls::file_not_after(cert).map(|t| t.duration_since(std::time::SystemTime::now())) {
            Some(Err(_)) => warn(format!("証明書 {} の期限が切れています", cert.display())),
            Some(Ok(left)) if left < crate::tls::EXPIRY_WARN => {
                warn(format!("証明書 {} の期限まであと {:.1} 日です", cert.display(), left.as_secs_f64() / 86_400.0))
            }
            Some(Ok(left)) => {
                info.push(format!("証明書 {} の期限まであと {} 日です", cert.display(), left.as_secs() / 86_400))
            }
            None => {}
        }
    }
    let public_https = cfg.http.public_url.starts_with("https://");

    if let Some(ip) = webrtc_ip
        && is_local(ip)
    {
        local.push(format!(
            "WebRTC(WHIP・WHEP)の候補の IP {ip} は LAN の中のアドレスです. LAN の外からはつながりません(公開するなら [webrtc] public_ip に公開の IP を書く)"
        ));
    }
    if let Some(ip) = turn_ip {
        if is_local(ip) {
            local.push(format!(
                "TURN の relay の IP {ip} は LAN の中のアドレスです. LAN の外からは使えません(NAT の内側なら [turn] external_ip に公開の IP を書く)"
            ));
            if !cfg.turn.allow_private_peers {
                info.push("TURN は LAN の中のアドレス(プライベートの IP)へは中継しません. LAN の中の相手と使うなら [turn] allow_private_peers = true にします".into());
            }
        } else if cfg.turn.allow_private_peers {
            warn("公開の TURN で [turn] allow_private_peers = true です. サーバーの内側のネットワークへ中継できてしまうので false にしてください".into());
        }
        let ports = (cfg.turn.port_max as usize).saturating_sub(cfg.turn.port_min as usize) + 1;
        if ports < cfg.turn.max_allocations {
            warn(format!(
                "TURN の relay のポートの範囲({}〜{}、{ports} 個)が割り当ての上限 {} より少ないです",
                cfg.turn.port_min, cfg.turn.port_max, cfg.turn.max_allocations
            ));
        }
    }
    if cfg.hls_enabled() && cfg.webrtc.enabled && !ffmpeg {
        warn(
            "FFmpeg が見つからないので、WHIP の配信の LL-HLS は音声なしになります([hls] ffmpeg か ffmpeg_download_dir を設定する)"
                .into(),
        );
    }
    if cfg.recording_enabled() {
        match writable(&cfg.recording.dir) {
            Ok(true) => {}
            Ok(false) => info.push(format!(
                "録画の保存先 {} はまだありません. 起動時に作ります(systemd の StateDirectory なら systemd が作ります)",
                cfg.recording.dir.display()
            )),
            Err(e) => warn(format!("録画の保存先 {} に書けません: {e}", cfg.recording.dir.display())),
        }
        if cfg.recording.min_free_mb > 0
            && let Some(free) = crate::record::free_bytes(&existing_ancestor(&cfg.recording.dir))
            && free < cfg.recording.min_free_mb * 1024 * 1024
        {
            warn(format!(
                "録画の保存先のディスクの空き({} MB)が [recording] min_free_mb({} MB)より少ないので、録画できません",
                free / 1024 / 1024,
                cfg.recording.min_free_mb
            ));
        }
        if cfg.recording.max_total_mb == 0 {
            warn(
                "録画の容量の上限([recording] max_total_mb)がありません. ディスクがいっぱいになるおそれがあります"
                    .into(),
            );
        }
    }
    // 公開に向かない設定
    let exposed = webrtc_ip.or(turn_ip).is_some_and(|ip| !is_local(ip));
    if exposed && !cfg.http.tls && !public_https {
        warn("公開のアドレスで HTTP(TLS なし)です. ストリームキー・トークンが平文で流れます([http] tls か、TLS で終端するリバースプロキシ)".into());
    }
    // リバースプロキシの後ろらしい(public_url が https なのに HTTP・ループバックだけで待ち受け)のに trusted_proxies がない
    let behind_proxy = public_https || cfg.http.listen.ip().is_loopback();
    if !cfg.http.tls && behind_proxy && cfg.http.trusted_proxies.is_empty() {
        warn("リバースプロキシの後ろのようですが [http] trusted_proxies がありません. 相手のアドレスがすべてプロキシになり、鍵の誤りによる 429 が全員にまとめてかかります".into());
    }
    if cfg.guest.enabled {
        let g = &cfg.guest;
        if !cfg.webrtc.enabled {
            warn("[guest] enabled ですが WHIP([webrtc] enabled)が無効なので、ゲストは配信できません".into());
        }
        if !cfg.api.enabled || cfg.api.admin_tokens.is_empty() {
            warn(
                "[guest] enabled ですが管理用の API(管理トークン)がないので、ゲストの配信用トークンを発行できません"
                    .into(),
            );
        }
        info.push(format!(
            "ゲストの配信: {}* のストリームを配信用トークンで受け付けます(同時に {} 本まで、トークンの既定の期限 {} 秒)",
            g.prefix, g.max_streams, g.token_ttl_sec
        ));
    }
    out.extend(local.into_iter().map(|message| Diag { level: local_level, message }));
    out.extend(info.into_iter().map(|message| Diag { level: Level::Info, message }));
    if cfg.http.public_url.is_empty() && (cfg.api.enabled || cfg.turn.enabled) && cfg.ingest_enabled() {
        out.push(Diag {
            level: Level::Info,
            message: "[http] public_url がないので、視聴 URL は要求の Host から作ります".into(),
        });
    }
    let mut short = |what: &str, v: &str| {
        if !v.is_empty() && v.len() < MIN_SECRET {
            out.push(Diag {
                level: Level::Warn,
                message: format!("{what} が短すぎます({MIN_SECRET} 文字以上の乱数にしてください)"),
            });
        }
    };
    for t in &cfg.api.admin_tokens {
        short("管理トークン([api] admin_tokens)", t);
    }
    for t in &cfg.turn.secrets {
        short("TURN の共有の秘密([turn] secrets)", t);
    }
    short("視聴トークンの鍵([viewer] token_secret)", &cfg.viewer.token_secret);
    short("Webhook の署名の鍵([webhook] secret)", &cfg.webhook.secret);
    for s in &cfg.streams {
        short(&format!("ストリーム {} のキー", s.name), &s.key);
    }
    out
}

/// URL のホストが IP ならその IP(`http://192.168.0.2:7700`・`http://[fd00::1]:7700`)
fn url_ip(url: &str) -> Option<IpAddr> {
    let rest = url.split_once("://")?.1;
    let host = rest.split(['/', '?']).next()?;
    if let Some(v6) = host.strip_prefix('[') {
        return v6.split(']').next()?.parse().ok();
    }
    host.split(':').next()?.parse().ok()
}

/// フォルダに書けるか(あれば試しにファイルを作って消す). まだなければ作らずに false(途中にファイルがあれば誤り).
/// `--check` を別のユーザーで動かしても、フォルダを作らない
fn writable(dir: &Path) -> std::io::Result<bool> {
    if !dir.exists() {
        let base = existing_ancestor(dir);
        if !base.is_dir() {
            return Err(std::io::Error::other(format!("{} がフォルダではありません", base.display())));
        }
        return Ok(false);
    }
    let p = dir.join(format!(".write-test-{}", std::process::id()));
    std::fs::write(&p, b"")?;
    std::fs::remove_file(&p)?;
    Ok(true)
}

/// あるいちばん近い親(自分を含む)
fn existing_ancestor(dir: &Path) -> std::path::PathBuf {
    let abs = if dir.is_absolute() { dir.to_path_buf() } else { std::env::current_dir().unwrap_or_default().join(dir) };
    abs.ancestors().find(|p| p.exists()).unwrap_or(Path::new("/")).to_path_buf()
}

/// ログに出す
pub fn log(diags: &[Diag]) {
    for d in diags {
        match d.level {
            Level::Warn => tracing::warn!("自己診断: {}", d.message),
            Level::Info => tracing::info!("自己診断: {}", d.message),
        }
    }
    if diags.iter().all(|d| d.level != Level::Warn) {
        tracing::info!("自己診断: 問題はありません");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn msgs(cfg: &str, webrtc: Option<&str>, turn: Option<&str>, ffmpeg: bool) -> Vec<String> {
        let c = Config::parse(cfg, &[]).unwrap();
        check(&c, webrtc.map(|s| s.parse().unwrap()), turn.map(|s| s.parse().unwrap()), ffmpeg)
            .into_iter()
            .filter(|d| d.level == Level::Warn)
            .map(|d| d.message)
            .collect()
    }

    #[test]
    fn local_addresses() {
        for ip in ["10.0.0.1", "192.168.1.10", "127.0.0.1", "100.64.1.1", "169.254.0.1", "fd00::1", "fe80::1", "::1"] {
            assert!(is_local(ip.parse().unwrap()), "{ip}");
        }
        for ip in ["203.0.113.5", "8.8.8.8", "2001:db8::1", "100.128.0.1"] {
            assert!(!is_local(ip.parse().unwrap()), "{ip}");
        }
    }

    #[test]
    fn warnings() {
        let long = "x".repeat(40);
        let lan = format!("[webrtc]\nenabled = true\n[[streams]]\nname = \"main\"\nkey = \"{long}\"");
        let w = msgs(&lan, Some("192.168.1.10"), None, true);
        assert_eq!(w.len(), 1, "{w:?}");
        assert!(w[0].contains("LAN の中"));
        // public_url が LAN の IP なら LAN 向けの設定(知らせるだけ)
        let w = msgs(
            &format!("[http]\npublic_url = \"http://192.168.1.10:7700\"\n{lan}"),
            Some("192.168.1.10"),
            None,
            true,
        );
        assert!(w.is_empty(), "{w:?}");
        assert_eq!(url_ip("http://[fd00::1]:7700/x"), Some("fd00::1".parse().unwrap()));
        assert_eq!(url_ip("https://live.example.com"), None);
        // 公開の IP で HTTP、FFmpeg がない、短いキー
        let w = msgs(
            "[webrtc]\nenabled = true\n[[streams]]\nname = \"main\"\nkey = \"k\"",
            Some("203.0.113.5"),
            None,
            false,
        );
        assert!(w.iter().any(|m| m.contains("平文")), "{w:?}");
        assert!(w.iter().any(|m| m.contains("FFmpeg")), "{w:?}");
        assert!(w.iter().any(|m| m.contains("キー が短すぎ")), "{w:?}");
        // 公開の TURN で allow_private_peers = true
        let turn = format!(
            "[turn]\nenabled = true\nsecrets = [\"{long}\"]\nport_min = 50000\nport_max = 50099\nallow_private_peers = true"
        );
        let w = msgs(&turn, None, Some("203.0.113.5"), true);
        assert!(w.iter().any(|m| m.contains("allow_private_peers")), "{w:?}");
        assert!(w.iter().any(|m| m.contains("ポートの範囲")), "{w:?}");
        // リバースプロキシの後ろで trusted_proxies がない
        let w = msgs("[http]\npublic_url = \"https://live.example.com\"", None, None, true);
        assert!(w.iter().any(|m| m.contains("trusted_proxies")), "{w:?}");
        let w = msgs("[http]\nlisten = \"127.0.0.1:7700\"", None, None, true);
        assert!(w.iter().any(|m| m.contains("trusted_proxies")), "ループバックだけで待ち受け: {w:?}");
        let w = msgs(
            "[http]\npublic_url = \"https://live.example.com\"\ntrusted_proxies = [\"127.0.0.1\"]",
            None,
            None,
            true,
        );
        assert!(w.is_empty(), "{w:?}");
    }

    #[test]
    fn guest_diagnostics() {
        let base = "[viewer]\ntoken_secret = \"0123456789abcdef0123456789abcdef\"\n[guest]\nenabled = true\n";
        let w = msgs(base, None, None, true);
        assert!(w.iter().any(|m| m.contains("WHIP")) && w.iter().any(|m| m.contains("管理トークン")), "{w:?}");
        let c = Config::parse(
            &format!("{base}[webrtc]\nenabled = true\n[api]\nadmin_tokens = [\"0123456789abcdef0123456789abcdef\"]"),
            &[],
        )
        .unwrap();
        let d = check(&c, None, None, true);
        assert!(!d.iter().any(|d| d.message.contains("[guest]")), "{d:?}");
        assert!(d.iter().any(|d| d.level == Level::Info && d.message.contains("guest-*")), "{d:?}");
    }

    #[test]
    fn recording_dir_not_writable() {
        let dir = std::env::temp_dir().join(format!("tsumami-diag-{}", std::process::id()));
        std::fs::write(&dir, b"file").unwrap();
        // ファイルの下には作れない
        let cfg = format!(
            "[rtmp]\nenabled = true\n[recording]\nenabled = true\nmax_total_mb = 100\ndir = {:?}",
            dir.join("rec").display().to_string()
        );
        let w = msgs(&cfg, None, None, true);
        std::fs::remove_file(&dir).unwrap();
        assert!(w.iter().any(|m| m.contains("書けません")), "{w:?}");

        // まだないフォルダは作らずに知らせるだけ
        let dir = std::env::temp_dir().join(format!("tsumami-diag-new-{}", std::process::id())).join("rec");
        let cfg = format!(
            "[rtmp]\nenabled = true\n[recording]\nenabled = true\nmax_total_mb = 100\nmin_free_mb = 0\ndir = {:?}",
            dir.display().to_string()
        );
        let c = Config::parse(&cfg, &[]).unwrap();
        let d = check(&c, None, None, true);
        assert!(d.iter().any(|d| d.level == Level::Info && d.message.contains("まだありません")), "{d:?}");
        assert!(!d.iter().any(|d| d.level == Level::Warn), "{d:?}");
        assert!(!dir.exists());
    }
}
