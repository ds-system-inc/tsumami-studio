//! 設定: TOML のファイル(`--config`)に、環境変数 `TSUMAMI_SERVER_<節>__<項目>` を上書きする.
//!
//! 例: `TSUMAMI_SERVER_TURN__ENABLED=true`、`TSUMAMI_SERVER_API__ADMIN_TOKENS='["tok"]'`、`TSUMAMI_SERVER_TURN__SECRETS='["s1","s2"]'`.
//! 値は TOML の値として読み(数・真偽・配列)、読めないか型が合わなければ文字列として扱う.
//! 項目の一覧と既定値は docs/11-server.md の「設定」.

use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

/// 環境変数の接頭辞
pub const ENV_PREFIX: &str = "TSUMAMI_SERVER_";

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    pub log: LogConfig,
    pub http: HttpConfig,
    pub tls: TlsConfig,
    pub rendezvous: RendezvousConfig,
    pub stun: StunConfig,
    pub turn: TurnConfig,
    pub api: ApiConfig,
    pub webhook: WebhookConfig,
    pub viewer: ViewerConfig,
    pub webrtc: WebRtcConfig,
    pub rtmp: RtmpConfig,
    pub abr: AbrConfig,
    pub hls: HlsConfig,
    pub recording: RecordingConfig,
    pub guest: GuestConfig,
    /// 固定のストリームキー(`[[streams]]`). Webhook がなければ、ここにあるストリームだけ配信できる
    pub streams: Vec<StreamKey>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct LogConfig {
    /// ログの細かさ(tracing の EnvFilter の書き方). `RUST_LOG` があればそちらが優先
    pub level: String,
}

impl Default for LogConfig {
    fn default() -> Self {
        LogConfig { level: "info,str0m=warn".into() }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct HttpConfig {
    /// HTTP の待ち受け(ランデブーの WebSocket・API・WHIP・WHEP・LL-HLS・視聴ページを 1 つのポートで)
    pub listen: SocketAddr,
    /// `[tls]` の証明書で HTTPS にする
    pub tls: bool,
    /// 外から見た URL(例 `https://live.example.com`). 視聴 URL を組み立てるのに使う. 空なら要求の Host から作る
    pub public_url: String,
    /// 信頼するリバースプロキシ(IP か CIDR). ここから来た要求だけ `X-Forwarded-For` で相手のアドレスを決める
    pub trusted_proxies: Vec<String>,
}

impl Default for HttpConfig {
    fn default() -> Self {
        HttpConfig {
            listen: "0.0.0.0:7700".parse().unwrap(),
            tls: false,
            public_url: String::new(),
            trusted_proxies: vec![],
        }
    }
}

/// 証明書(HTTPS と TURN の TLS で共有). PEM のファイル
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct TlsConfig {
    pub cert: Option<PathBuf>,
    pub key: Option<PathBuf>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct RendezvousConfig {
    pub enabled: bool,
}

impl Default for RendezvousConfig {
    fn default() -> Self {
        RendezvousConfig { enabled: true }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct StunConfig {
    pub enabled: bool,
    /// STUN(と、TURN が有効なら TURN の UDP)の待ち受け
    pub listen: SocketAddr,
}

impl Default for StunConfig {
    fn default() -> Self {
        StunConfig { enabled: true, listen: "0.0.0.0:3478".parse().unwrap() }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct TurnConfig {
    pub enabled: bool,
    pub realm: String,
    /// TCP の待ち受け. 空なら TCP の TURN は使わない
    pub tcp_listen: String,
    /// TLS の待ち受け(`[tls]` の証明書を使う). 空なら TLS の TURN は使わない
    pub tls_listen: String,
    /// relay のソケットを開く IP. 空なら、待ち受けの IP(0.0.0.0 なら外への経路の IP)
    pub relay_ip: String,
    /// 相手に伝える relay の IP(NAT の内側で動かすとき. 例: クラウドの公開 IP). 空なら relay_ip
    pub external_ip: String,
    pub port_min: u16,
    pub port_max: u16,
    /// 固定のユーザー名 → パスワード
    pub users: HashMap<String, String>,
    /// 共有の秘密(TURN の REST API). 先頭のものを API の認証情報の発行に使う
    pub secrets: Vec<String>,
    pub max_allocations: usize,
    pub max_allocations_per_user: usize,
    /// 割り当てごとの帯域の上限(kbps、両方向の合計. 0 なら無制限)
    pub max_kbps: u64,
    /// 割り当ての寿命の上限(秒)
    pub max_lifetime_sec: u64,
    pub allow_private_peers: bool,
    pub allow_loopback_peers: bool,
    /// API で発行する認証情報の期限(秒)
    pub credential_ttl_sec: u64,
    /// 視聴トークンの発行(API)と、正しい視聴トークン付きの視聴ページで、ブラウザの WHEP 用の TURN の認証情報(`iceServers`)を渡す.
    /// 共有の秘密(`secrets`)があるときだけ. 期限は視聴トークンと同じ(1 分以上)
    pub for_viewers: bool,
}

impl Default for TurnConfig {
    fn default() -> Self {
        TurnConfig {
            enabled: false,
            realm: "tsumami".into(),
            tcp_listen: "0.0.0.0:3478".into(),
            tls_listen: String::new(),
            relay_ip: String::new(),
            external_ip: String::new(),
            port_min: 49152,
            port_max: 65535,
            users: HashMap::new(),
            secrets: vec![],
            max_allocations: 1000,
            max_allocations_per_user: 10,
            max_kbps: 0,
            max_lifetime_sec: 3600,
            allow_private_peers: false,
            allow_loopback_peers: false,
            credential_ttl_sec: 24 * 60 * 60,
            for_viewers: true,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ApiConfig {
    pub enabled: bool,
    /// 管理トークン(`Authorization: Bearer <トークン>`). 空なら管理用の API は使えない
    pub admin_tokens: Vec<String>,
    /// API・WHEP・LL-HLS を呼んでよいブラウザのオリジン. `*` ならどこからでも
    pub cors_origins: Vec<String>,
}

impl Default for ApiConfig {
    fn default() -> Self {
        ApiConfig { enabled: true, admin_tokens: vec![], cors_origins: vec!["*".into()] }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct WebhookConfig {
    /// 送り先. 空なら Webhook を使わない
    pub url: String,
    /// 署名の鍵(HMAC-SHA256)
    pub secret: String,
    pub timeout_ms: u64,
    /// 送り先に届かない・答えが読めないとき、配信・視聴を断る(false なら許す)
    pub deny_on_error: bool,
}

impl Default for WebhookConfig {
    fn default() -> Self {
        WebhookConfig { url: String::new(), secret: String::new(), timeout_ms: 3000, deny_on_error: true }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ViewerConfig {
    /// 視聴トークンの署名の鍵(HMAC-SHA256). 空なら視聴トークンを使わない
    pub token_secret: String,
    /// 視聴に視聴トークン(か Webhook の許可)を求める
    pub require_token: bool,
    /// API で発行する視聴トークンの既定の期限(秒)
    pub token_ttl_sec: u64,
}

impl Default for ViewerConfig {
    fn default() -> Self {
        ViewerConfig { token_secret: String::new(), require_token: false, token_ttl_sec: 3600 }
    }
}

/// WebRTC(WHIP の受け取りと WHEP の視聴)のメディア. 全セッションで 1 つの UDP ポートを使う
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct WebRtcConfig {
    pub enabled: bool,
    pub udp_listen: SocketAddr,
    /// 相手に伝える IP(ICE のホスト候補). 空なら、待ち受けの IP(0.0.0.0 なら外への経路の IP).
    /// NAT の内側(クラウドなど)では公開の IP を書く
    pub public_ip: String,
    /// 確認用: WHEP の視聴者ごとの送信を絞る(アプリの `TSUMAMI_NET_LIMIT` と同じ書き方 `<kbps>[,loss=<%>][,from=<秒>][,to=<秒>]`.
    /// 秒は視聴を始めてから). 空なら絞らない
    pub send_limit: String,
    /// WebRTC のセッション(WHIP と WHEP の合計)の数の上限. 超えたら 503
    pub max_sessions: usize,
}

impl Default for WebRtcConfig {
    fn default() -> Self {
        WebRtcConfig {
            enabled: false,
            udp_listen: "0.0.0.0:7701".parse().unwrap(),
            public_ip: String::new(),
            send_limit: String::new(),
            max_sessions: 1000,
        }
    }
}

/// 複数解像度への変換(ABR). source(受けたまま)の下の画質を作る
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct AbrConfig {
    pub enabled: bool,
    /// 作る画質の段(元の高さ以上の段は作らない)
    pub renditions: Vec<AbrRendition>,
}

impl Default for AbrConfig {
    fn default() -> Self {
        let r = |height, kbps| AbrRendition { height, kbps };
        AbrConfig { enabled: true, renditions: vec![r(720, 2500), r(480, 1200), r(360, 600)] }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AbrRendition {
    /// 高さ(偶数). 幅は元の縦横比から決める. 画質の ID は `<高さ>p`
    pub height: u32,
    /// 目標のビットレート
    pub kbps: u32,
}

/// LL-HLS(WHEP の予備の視聴)
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct HlsConfig {
    /// 受け取りが有効なときに LL-HLS を配る
    pub enabled: bool,
    /// 部分セグメントの長さ(ミリ秒. `PART-TARGET`)
    pub part_ms: u32,
    /// セグメントの長さの目安(秒). source のキーフレームのうち、前の境目からこの半分以上たったものを境目にする
    pub segment_sec: u32,
    /// Opus を AAC にする FFmpeg. 空なら crates/deps と同じ探し方(`TSUMAMI_FFMPEG`・Homebrew・PATH)
    pub ffmpeg: String,
    /// AAC のビットレート(kbps. Opus から作るとき)
    pub aac_kbps: u32,
    /// FFmpeg が見つからないとき、アプリと同じ配布物(crates/deps の署名付きのマニフェスト)を `<この場所>/deps/ffmpeg/` にダウンロードする.
    /// 空ならダウンロードしない
    pub ffmpeg_download_dir: String,
}

impl Default for HlsConfig {
    fn default() -> Self {
        HlsConfig {
            enabled: true,
            part_ms: 200,
            segment_sec: 2,
            ffmpeg: String::new(),
            aac_kbps: 128,
            ffmpeg_download_dir: String::new(),
        }
    }
}

/// 録画(受け取った配信だけ)
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct RecordingConfig {
    /// API で録画できる(受け取りが有効なとき)
    pub enabled: bool,
    /// 保存先(相対ならサーバーを起動したフォルダから)
    pub dir: PathBuf,
    /// 録画のファイルの合計の上限(MB. 0 なら無制限). 超えると新しい録画を断り、録画中のものは止める
    pub max_total_mb: u64,
    /// 録画の本数の上限(0 なら無制限). 超えると新しい録画を断る
    pub max_files: usize,
    /// 保存先のディスクに残す空き(MB. 0 なら見ない). 下回ると新しい録画を断り、録画中のものは止める
    pub min_free_mb: u64,
    /// 終わった録画を残す時間(時間. 0 なら消さない). 過ぎたものは自動で消す(API で取り込んで消し忘れたもの)
    pub keep_hours: u64,
}

impl Default for RecordingConfig {
    fn default() -> Self {
        RecordingConfig {
            enabled: false,
            dir: PathBuf::from("recordings"),
            max_total_mb: 0,
            max_files: 0,
            min_free_mb: 1024,
            keep_hours: 0,
        }
    }
}

/// ゲストの配信(ブラウザーの WHIP). API で発行した期限付きの配信用トークンで、接頭辞の付いたストリームにだけ送れる
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct GuestConfig {
    pub enabled: bool,
    /// ゲストのストリーム名の接頭辞. 有効なら、この名前のストリームは配信用トークンでだけ配信できる
    pub prefix: String,
    /// 同時に配信できるゲストのストリームの数
    pub max_streams: usize,
    /// API で発行する配信用トークンの既定の期限(秒. 確かめるのは配信を始めるときだけ)
    pub token_ttl_sec: u64,
}

impl Default for GuestConfig {
    fn default() -> Self {
        GuestConfig { enabled: false, prefix: "guest-".into(), max_streams: 4, token_ttl_sec: 600 }
    }
}

impl GuestConfig {
    /// ゲストのストリームか(有効なときだけ)
    pub fn is_guest(&self, stream: &str) -> bool {
        self.enabled && stream.starts_with(&self.prefix)
    }
}

/// RTMP の受け取り
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct RtmpConfig {
    pub enabled: bool,
    pub listen: SocketAddr,
}

impl Default for RtmpConfig {
    fn default() -> Self {
        RtmpConfig { enabled: false, listen: "0.0.0.0:1935".parse().unwrap() }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StreamKey {
    pub name: String,
    pub key: String,
}

impl Config {
    /// ファイル(なければ既定値)を読み、環境変数で上書きする
    pub fn load(path: Option<&Path>) -> Result<Config> {
        let text = match path {
            Some(p) => {
                std::fs::read_to_string(p).with_context(|| format!("設定ファイル {} を読めません", p.display()))?
            }
            None => String::new(),
        };
        let env: Vec<(String, String)> = std::env::vars().filter(|(k, _)| k.starts_with(ENV_PREFIX)).collect();
        Self::parse(&text, &env)
    }

    /// TOML の文字列に環境変数(名前, 値)を上書きして読む
    pub fn parse(text: &str, env: &[(String, String)]) -> Result<Config> {
        let mut table: toml::Table = toml::from_str(text).context("設定ファイルを読めません")?;
        for (name, value) in env {
            let Some(path) = name.strip_prefix(ENV_PREFIX) else { continue };
            let path: Vec<String> = path.split("__").map(|s| s.to_ascii_lowercase()).collect();
            if path.iter().any(|p| p.is_empty()) {
                bail!("環境変数の名前が不正です: {name}");
            }
            // TOML の値として読めて、型も合えばそれを使う. だめなら文字列
            let typed = toml::from_str::<toml::Table>(&format!("v = {value}")).ok().and_then(|mut t| t.remove("v"));
            let mut applied = false;
            if let Some(v) = typed {
                let mut t = table.clone();
                set_path(&mut t, &path, v)?;
                if toml::Value::Table(t.clone()).try_into::<Config>().is_ok() {
                    table = t;
                    applied = true;
                }
            }
            if !applied {
                set_path(&mut table, &path, toml::Value::String(value.clone()))?;
            }
        }
        let cfg: Config = toml::Value::Table(table).try_into().context("設定の値が不正です")?;
        cfg.validate()?;
        Ok(cfg)
    }

    fn validate(&self) -> Result<()> {
        if self.turn.enabled {
            if !self.stun.enabled {
                bail!(
                    "TURN の UDP は [stun] の listen を使うので、TURN を使うときは [stun] enabled = true にしてください"
                );
            }
            if self.turn.users.is_empty() && self.turn.secrets.is_empty() {
                bail!("TURN を使うには [turn] の users か secrets が必要です");
            }
            if !self.turn.tls_listen.is_empty() && !self.tls.is_set() {
                bail!("TLS の TURN には [tls] の cert と key が必要です");
            }
        }
        // 空の秘密は「何でも通る」ことになる(例: 空の管理トークンは `Authorization: Bearer ` で通る)ので断る
        if self.api.admin_tokens.iter().any(|t| t.trim().is_empty()) {
            bail!("[api] admin_tokens に空のトークンがあります");
        }
        if self.turn.secrets.iter().any(|s| s.is_empty())
            || self.turn.users.iter().any(|(u, p)| u.is_empty() || p.is_empty())
        {
            bail!("[turn] の secrets・users に空のものがあります");
        }
        if self.http.tls && !self.tls.is_set() {
            bail!("HTTPS には [tls] の cert と key が必要です");
        }
        crate::forwarded::TrustedProxies::parse(&self.http.trusted_proxies)
            .context("[http] trusted_proxies が不正です")?;
        if !self.webhook.url.is_empty() && self.webhook.secret.is_empty() {
            bail!("Webhook には署名の鍵([webhook] secret)が必要です");
        }
        if self.viewer.require_token && self.viewer.token_secret.is_empty() && self.webhook.url.is_empty() {
            bail!("視聴トークンを求めるには [viewer] token_secret か Webhook が必要です");
        }
        if !self.webrtc.send_limit.is_empty() && !tsumami_transport::shaper::valid_spec(&self.webrtc.send_limit) {
            bail!("[webrtc] send_limit の書き方が違います: {}", self.webrtc.send_limit);
        }
        if !self.webrtc.public_ip.is_empty() && self.webrtc.public_ip.parse::<IpAddr>().is_err() {
            bail!("[webrtc] public_ip が不正です: {}", self.webrtc.public_ip);
        }
        for (i, r) in self.abr.renditions.iter().enumerate() {
            if !(90..=4320).contains(&r.height) || r.height % 2 != 0 || r.kbps < 50 {
                bail!("[[abr.renditions]] が不正です(高さは 90〜4320 の偶数、kbps は 50 以上): {r:?}");
            }
            if self.abr.renditions[..i].iter().any(|o| o.height == r.height) {
                bail!("[[abr.renditions]] の高さ {} が重なっています", r.height);
            }
        }
        if !(50..=2000).contains(&self.hls.part_ms) {
            bail!("[hls] part_ms は 50〜2000 にしてください: {}", self.hls.part_ms);
        }
        if !(1..=10).contains(&self.hls.segment_sec) || self.hls.segment_sec * 1000 < self.hls.part_ms * 2 {
            bail!("[hls] segment_sec は 1〜10 で、部分セグメントの 2 倍以上にしてください: {}", self.hls.segment_sec);
        }
        if !(32..=512).contains(&self.hls.aac_kbps) {
            bail!("[hls] aac_kbps は 32〜512 にしてください: {}", self.hls.aac_kbps);
        }
        if self.recording.enabled && self.recording.dir.as_os_str().is_empty() {
            bail!("[recording] dir が空です");
        }
        for s in &self.streams {
            if s.name.is_empty() || s.key.is_empty() || !valid_stream_name(&s.name) {
                bail!("[[streams]] の name・key が不正です: {}", s.name);
            }
        }
        if self.guest.enabled {
            if self.viewer.token_secret.is_empty() {
                bail!("ゲストの配信には、トークンの鍵([viewer] token_secret)が必要です");
            }
            if !valid_stream_name(&self.guest.prefix) || self.guest.prefix.len() > 32 {
                bail!("[guest] prefix が不正です(英数字と - _ . で 1〜32 文字): {}", self.guest.prefix);
            }
            if self.guest.max_streams == 0 {
                bail!("[guest] max_streams は 1 以上にしてください");
            }
            if let Some(s) = self.streams.iter().find(|s| s.name.starts_with(&self.guest.prefix)) {
                bail!("[[streams]] の {} がゲストの接頭辞 {} と重なっています", s.name, self.guest.prefix);
            }
        }
        Ok(())
    }

    /// 動いている機能の一覧(ログと API 用)
    pub fn features(&self) -> Vec<&'static str> {
        let mut f = vec![];
        if self.rendezvous.enabled {
            f.push("rendezvous");
        }
        if self.stun.enabled {
            f.push("stun");
        }
        if self.turn.enabled {
            f.push("turn");
        }
        if self.api.enabled {
            f.push("api");
        }
        if !self.webhook.url.is_empty() {
            f.push("webhook");
        }
        if self.webrtc.enabled {
            f.push("whip");
            f.push("whep");
        }
        if self.rtmp.enabled {
            f.push("rtmp");
        }
        if self.abr.enabled && self.ingest_enabled() {
            f.push("abr");
        }
        if self.hls_enabled() {
            f.push("hls");
        }
        if self.recording_enabled() {
            f.push("recording");
        }
        if self.guest.enabled && self.webrtc.enabled {
            f.push("guest");
        }
        f
    }

    /// relay の IP(設定がなければ、待ち受けの IP か外への経路の IP)
    pub fn relay_ip(&self) -> Result<IpAddr> {
        if !self.turn.relay_ip.is_empty() {
            return self.turn.relay_ip.parse().context("[turn] relay_ip が不正です");
        }
        let ip = self.stun.listen.ip();
        if !ip.is_unspecified() {
            return Ok(ip);
        }
        outbound_ip().context("relay の IP を決められません. [turn] relay_ip を指定してください")
    }

    /// WebRTC の候補に載せる IP(設定がなければ、待ち受けの IP か外への経路の IP)
    pub fn webrtc_public_ip(&self) -> Result<IpAddr> {
        if !self.webrtc.public_ip.is_empty() {
            return self.webrtc.public_ip.parse().context("[webrtc] public_ip が不正です");
        }
        let ip = self.webrtc.udp_listen.ip();
        if !ip.is_unspecified() {
            return Ok(ip);
        }
        outbound_ip().context("WebRTC の IP を決められません. [webrtc] public_ip を指定してください")
    }

    /// 受け取り(WHIP・RTMP)のどれかが有効か
    pub fn ingest_enabled(&self) -> bool {
        self.webrtc.enabled || self.rtmp.enabled
    }

    /// LL-HLS を配るか(受け取りが有効なときだけ)
    pub fn hls_enabled(&self) -> bool {
        self.hls.enabled && self.ingest_enabled()
    }

    /// 録画できるか(受け取りが有効なときだけ)
    pub fn recording_enabled(&self) -> bool {
        self.recording.enabled && self.ingest_enabled()
    }

    pub fn external_ip(&self) -> Result<Option<IpAddr>> {
        if self.turn.external_ip.is_empty() {
            return Ok(None);
        }
        Ok(Some(self.turn.external_ip.parse().context("[turn] external_ip が不正です")?))
    }
}

impl TlsConfig {
    pub fn is_set(&self) -> bool {
        self.cert.is_some() && self.key.is_some()
    }
}

/// ストリーム名が不正なときの誤りのメッセージ
pub const BAD_STREAM_NAME: &str = "ストリーム名が不正です";

/// ストリーム名に使える文字(英数字と `-`・`_`・`.`、1〜64 文字. URL のパスにそのまま入れるため)
pub fn valid_stream_name(name: &str) -> bool {
    (1..=64).contains(&name.len())
        && !name.starts_with('.')
        && name.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

fn set_path(t: &mut toml::Table, path: &[String], v: toml::Value) -> Result<()> {
    let (last, parents) = path.split_last().expect("空でない");
    let mut cur = t;
    for p in parents {
        let e = cur.entry(p.clone()).or_insert_with(|| toml::Value::Table(Default::default()));
        cur = e.as_table_mut().with_context(|| format!("環境変数で {p} の中は書き換えられません"))?;
    }
    cur.insert(last.clone(), v);
    Ok(())
}

/// 外への経路に使う IP(実際には送らない. UDP の connect で経路を調べるだけ)
fn outbound_ip() -> Option<IpAddr> {
    let s = std::net::UdpSocket::bind("0.0.0.0:0").ok()?;
    // 文書用のアドレス(RFC 5737). パケットは出ない
    s.connect("192.0.2.1:9").ok()?;
    Some(s.local_addr().ok()?.ip()).filter(|ip| !ip.is_unspecified())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env(v: &[(&str, &str)]) -> Vec<(String, String)> {
        v.iter().map(|(a, b)| (a.to_string(), b.to_string())).collect()
    }

    #[test]
    fn defaults_keep_rendezvous_and_stun() {
        let c = Config::parse("", &[]).unwrap();
        assert_eq!(c.http.listen.port(), 7700);
        assert_eq!(c.stun.listen.port(), 3478);
        assert_eq!(c.features(), vec!["rendezvous", "stun", "api"]);
    }

    #[test]
    fn file_and_env_override() {
        let text = r#"
            [turn]
            enabled = true
            secrets = ["from-file"]
            [turn.users]
            alice = "pw"
            [[streams]]
            name = "main"
            key = "k1"
        "#;
        let c = Config::parse(
            text,
            &env(&[
                ("TSUMAMI_SERVER_TURN__MAX_KBPS", "4000"),
                ("TSUMAMI_SERVER_TURN__SECRETS", r#"["a","b"]"#),
                ("TSUMAMI_SERVER_API__ADMIN_TOKENS", r#"["t"]"#),
                // 数に見えても、文字列の項目なら文字列
                ("TSUMAMI_SERVER_WEBHOOK__SECRET", "12345"),
                ("TSUMAMI_SERVER_WEBHOOK__URL", "http://127.0.0.1:9/hook"),
                ("TSUMAMI_SERVER_HTTP__LISTEN", "127.0.0.1:8080"),
                ("OTHER", "x"),
            ]),
        )
        .unwrap();
        assert!(c.turn.enabled);
        assert_eq!(c.turn.max_kbps, 4000);
        assert_eq!(c.turn.secrets, vec!["a", "b"]);
        assert_eq!(c.turn.users["alice"], "pw");
        assert_eq!(c.api.admin_tokens, vec!["t"]);
        assert_eq!(c.webhook.secret, "12345");
        assert_eq!(c.http.listen, "127.0.0.1:8080".parse().unwrap());
        assert_eq!(c.streams[0].key, "k1");
    }

    #[test]
    fn invalid_settings_are_rejected() {
        assert!(Config::parse("[turn]\nenabled = true", &[]).is_err(), "認証の設定がない");
        assert!(Config::parse("[unknown]\nx = 1", &[]).is_err(), "知らない節");
        assert!(Config::parse("[http]\ntls = true", &[]).is_err(), "証明書がない");
        assert!(Config::parse("[webhook]\nurl = \"http://x\"", &[]).is_err(), "署名の鍵がない");
        assert!(Config::parse("[api]\nadmin_tokens = [\"\"]", &[]).is_err(), "空の管理トークン");
        assert!(Config::parse("[turn]\nenabled = true\nsecrets = [\"\"]", &[]).is_err(), "空の共有の秘密");
        assert!(Config::parse("[[streams]]\nname = \"a/b\"\nkey = \"k\"", &[]).is_err());
        assert!(Config::parse("[http]\ntrusted_proxies = [\"10.0.0.0/40\"]", &[]).is_err(), "不正な CIDR");
        let c = Config::parse("", &env(&[("TSUMAMI_SERVER_HTTP__TRUSTED_PROXIES", r#"["127.0.0.1","10.0.0.0/8"]"#)]))
            .unwrap();
        assert_eq!(c.http.trusted_proxies.len(), 2);
        assert!(Config::parse("", &env(&[("TSUMAMI_SERVER_TURN__MAX_KBPS", "many")])).is_err());
        assert!(Config::parse("[[abr.renditions]]\nheight = 481\nkbps = 900", &[]).is_err(), "奇数の高さ");
        let dup = "[[abr.renditions]]\nheight = 480\nkbps = 900\n[[abr.renditions]]\nheight = 480\nkbps = 800";
        assert!(Config::parse(dup, &[]).is_err(), "同じ高さ");
        let c = Config::parse("[abr]\nrenditions = [{ height = 540, kbps = 1500 }]", &[]).unwrap();
        assert_eq!(c.abr.renditions, vec![AbrRendition { height: 540, kbps: 1500 }]);
        assert_eq!(Config::parse("", &[]).unwrap().abr.renditions.len(), 3);
        assert!(Config::parse("[hls]\npart_ms = 10", &[]).is_err(), "短すぎる部分セグメント");
        assert!(
            Config::parse("[hls]\npart_ms = 1000\nsegment_sec = 1", &[]).is_err(),
            "部分セグメントの 2 倍より短いセグメント"
        );
        let c = Config::parse("[rtmp]\nenabled = true\n[recording]\nenabled = true\nmax_files = 3", &[]).unwrap();
        assert!(c.features().contains(&"hls") && c.features().contains(&"recording"));
        assert_eq!((c.recording.max_files, c.hls.part_ms), (3, 200));
    }

    #[test]
    fn guest_settings() {
        let c = Config::parse("", &[]).unwrap();
        assert!(!c.guest.enabled && !c.guest.is_guest("guest-a"), "既定は無効");
        assert!(Config::parse("[guest]\nenabled = true", &[]).is_err(), "トークンの鍵がない");
        let ok = "[viewer]\ntoken_secret = \"v\"\n[webrtc]\nenabled = true\n[guest]\nenabled = true\n";
        let c = Config::parse(ok, &[]).unwrap();
        assert!(c.guest.is_guest("guest-a") && !c.guest.is_guest("main"));
        assert!(c.features().contains(&"guest"));
        assert!(Config::parse(&format!("{ok}prefix = \"a/b\""), &[]).is_err(), "不正な接頭辞");
        assert!(Config::parse(&format!("{ok}max_streams = 0"), &[]).is_err());
        let clash = format!("{ok}[[streams]]\nname = \"guest-main\"\nkey = \"k\"");
        assert!(Config::parse(&clash, &[]).is_err(), "固定のキーのストリームと重なる");
    }

    #[test]
    fn stream_names() {
        assert!(valid_stream_name("main") && valid_stream_name("show-1_a.b"));
        assert!(
            !valid_stream_name("")
                && !valid_stream_name("../x")
                && !valid_stream_name("a b")
                && !valid_stream_name(".x")
        );
    }
}
