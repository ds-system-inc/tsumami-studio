//! 外部の依存(FFmpeg など)の検出と自動ダウンロード(D12).
//!
//! 探す順番: 環境変数(`TSUMAMI_FFMPEG`)→ アプリのデータフォルダ(`deps/`)→ Homebrew の場所 → PATH.
//! どこにもなければ、起動時に自動でダウンロードする. アプリに埋め込んだ公開鍵で署名したマニフェスト
//! (版・URL・SHA-256)を `base_url()` から取ってきて、ハッシュが一致したものだけを `deps/` に置く.
//! マニフェストを作って署名するのは `tsumami-deps` コマンド(src/bin/tsumami-deps.rs).

use std::io::Read;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

static DATA_DIR: Mutex<Option<PathBuf>> = Mutex::new(None);

/// アプリのデータフォルダを設定する(起動時に 1 回)
pub fn init(data_dir: &Path) {
    *DATA_DIR.lock() = Some(data_dir.join("deps"));
}

fn deps_dir() -> Option<PathBuf> {
    DATA_DIR.lock().clone()
}

fn exe(name: &str) -> String {
    if cfg!(windows) { format!("{name}.exe") } else { name.to_string() }
}

/// PATH から実行ファイルを探す
fn which(name: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path).map(|d| d.join(exe(name))).find(|p| p.is_file())
}

/// FFmpeg の実行ファイル
pub fn ffmpeg() -> Option<PathBuf> {
    if let Some(p) = std::env::var_os("TSUMAMI_FFMPEG").map(PathBuf::from).filter(|p| p.is_file()) {
        return Some(p);
    }
    if let Some(p) = deps_dir().map(|d| d.join("ffmpeg").join(exe("ffmpeg"))).filter(|p| p.is_file()) {
        return Some(p);
    }
    // 自動ダウンロードを試すときなどに、システムの FFmpeg を使わない
    if std::env::var_os("TSUMAMI_NO_SYSTEM_FFMPEG").is_some() {
        return None;
    }
    // macOS の GUI アプリは PATH が短いので、Homebrew の場所も見る
    for p in ["/opt/homebrew/bin/ffmpeg", "/usr/local/bin/ffmpeg"] {
        if Path::new(p).is_file() {
            return Some(PathBuf::from(p));
        }
    }
    which("ffmpeg")
}

/// マニフェストの署名を確かめる公開鍵(base64). 秘密鍵はリポジトリの外で管理する(docs/08-decisions.md の D12)
pub const PUBLIC_KEY: &str = "ri4cfZ7jJqLAHFtMs7fV8nLrooZWMz5ZScNZUwyD1+A=";

/// マニフェストと配布物を置く場所の既定値. ビルド時か実行時の `TSUMAMI_DEPS_URL` で変えられる
pub const DEFAULT_URL: &str = "https://github.com/ds-system-inc/tsumami-studio/releases/download/deps/";

pub const MANIFEST: &str = "deps-manifest.json";
pub const SIGNATURE: &str = "deps-manifest.json.sig";

/// 配布物を作る OS・CPU の組み合わせ(`platform()` の値)
pub const PLATFORMS: &[&str] = &["macos-x86_64", "macos-aarch64", "windows-x86_64", "linux-x86_64", "linux-aarch64"];

/// マニフェストの 1 項目
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Entry {
    pub name: String,
    pub version: String,
    /// `macos-x86_64` / `windows-x86_64` / `linux-x86_64` など. どの OS でも置くもの(ライセンスなど)は `any`
    pub platform: String,
    /// 配布物の URL. `://` を含まなければ、マニフェストの場所からの相対
    pub url: String,
    pub sha256: String,
    /// `deps/<name>/` の下に置くファイル名
    pub file: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Manifest {
    pub entries: Vec<Entry>,
}

pub fn platform() -> String {
    format!("{}-{}", std::env::consts::OS, std::env::consts::ARCH)
}

/// マニフェストを置いた場所(末尾は `/`)
pub fn base_url() -> String {
    let url = std::env::var("TSUMAMI_DEPS_URL")
        .ok()
        .filter(|u| !u.is_empty())
        .or_else(|| option_env!("TSUMAMI_DEPS_URL").map(String::from))
        .unwrap_or_else(|| DEFAULT_URL.to_string());
    if url.ends_with('/') { url } else { format!("{url}/") }
}

/// 署名を確かめる公開鍵. 開発ビルドだけ `TSUMAMI_DEPS_PUBKEY` で開発用の鍵に替えられる
pub fn public_key() -> String {
    if cfg!(debug_assertions)
        && let Some(k) = std::env::var("TSUMAMI_DEPS_PUBKEY").ok().filter(|k| !k.is_empty())
    {
        return k;
    }
    PUBLIC_KEY.to_string()
}

/// 署名付きのマニフェストを読む. 署名は `public_key`(base64)の Ed25519
pub fn verify_manifest(json: &str, signature_b64: &str, public_key_b64: &str) -> Result<Manifest> {
    tsumami_identity::verify(public_key_b64, json.as_bytes(), signature_b64.trim())
        .context("マニフェストの署名が一致しません")?;
    let m: Manifest = serde_json::from_str(json)?;
    for e in &m.entries {
        // 署名済みでも、置き場所の外に書くような名前は受け付けない
        // (Windows の「C:」などのドライブも含む)
        if [&e.name, &e.file].iter().any(|v| v.is_empty() || v.contains(['/', '\\', ':']) || v.starts_with('.')) {
            bail!("マニフェストの名前が不正です: {} / {}", e.name, e.file);
        }
    }
    Ok(m)
}

/// マニフェスト・署名の大きさの上限
const MAX_MANIFEST: u64 = 1 << 20;
/// 配布物の大きさの上限(FFmpeg の実行ファイルは数十 MB)
const MAX_ARTIFACT: u64 = 512 << 20;

/// ダウンロードする. limit バイトを超えたら失敗にする(署名を確かめる前のデータでメモリを使い切らないように)
fn get(url: &str, limit: u64) -> Result<Vec<u8>> {
    let mut resp = ureq::get(url).call().with_context(|| format!("{url} をダウンロードできません"))?;
    let mut data = vec![];
    resp.body_mut().as_reader().take(limit + 1).read_to_end(&mut data)?;
    if data.len() as u64 > limit {
        bail!("{url} が大きすぎます");
    }
    Ok(data)
}

fn resolve(base: &str, url: &str) -> String {
    if url.contains("://") { url.to_string() } else { format!("{base}{url}") }
}

/// マニフェストを取ってきて、署名を確かめる
pub fn fetch_manifest(base: &str) -> Result<Manifest> {
    let json = String::from_utf8(get(&resolve(base, MANIFEST), MAX_MANIFEST)?)
        .context("マニフェストが UTF-8 ではありません")?;
    let sig =
        String::from_utf8(get(&resolve(base, SIGNATURE), MAX_MANIFEST)?).context("署名が UTF-8 ではありません")?;
    verify_manifest(&json, &sig, &public_key())
}

/// 項目をダウンロードし、SHA-256 を確かめてから置く. 置いた場所を返す
pub fn download(entry: &Entry, base: &str) -> Result<PathBuf> {
    let dir = deps_dir().context("データフォルダが設定されていません")?.join(&entry.name);
    std::fs::create_dir_all(&dir)?;
    let data = get(&resolve(base, &entry.url), MAX_ARTIFACT)?;
    let got = hex::encode(Sha256::digest(&data));
    if !got.eq_ignore_ascii_case(&entry.sha256) {
        bail!("{} のハッシュが一致しません", entry.url);
    }
    let path = dir.join(&entry.file);
    let tmp = dir.join(format!("{}.part", entry.file));
    std::fs::write(&tmp, &data)?;
    #[cfg(unix)]
    if entry.platform != "any" {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o755))?;
    }
    std::fs::rename(&tmp, &path)?;
    tracing::info!("{} {} を置きました: {}", entry.name, entry.version, path.display());
    Ok(path)
}

/// 自動ダウンロードをするか(`TSUMAMI_NO_DEPS_DOWNLOAD` があればしない)
pub fn auto_download_enabled() -> bool {
    std::env::var_os("TSUMAMI_NO_DEPS_DOWNLOAD").is_none()
}

/// マニフェストに従って FFmpeg をダウンロードし、データフォルダに置く. 実行ファイルの場所を返す
pub fn install_ffmpeg() -> Result<PathBuf> {
    let base = base_url();
    let m = fetch_manifest(&base)?;
    let plat = platform();
    let mut items: Vec<&Entry> =
        m.entries.iter().filter(|e| e.name == "ffmpeg" && (e.platform == plat || e.platform == "any")).collect();
    if !items.iter().any(|e| e.platform == plat) {
        bail!("{plat} 向けの FFmpeg がマニフェストにありません");
    }
    // 実行ファイルは最後に置く(置いた時点で使われ始めるので、ライセンスなどを先に)
    items.sort_by_key(|e| e.platform == plat);
    let mut exe_path = None;
    for e in items {
        let p = download(e, &base)?;
        if e.platform == plat {
            exe_path = Some(p);
        }
    }
    exe_path.context("FFmpeg の実行ファイルがありません")
}

/// 配布物のフォルダからマニフェストを作る. ファイル名は `<名前>-<版>-<プラットフォーム>[.exe]`
/// (実行ファイル)か `<名前>-<版>-<ファイル名>`(どの OS にも置くもの. ライセンスなど).
/// それ以外の名前(ソースの tar など)は入れない
pub fn scan_dist(dir: &Path) -> Result<Manifest> {
    let mut entries = vec![];
    let mut names: Vec<String> = std::fs::read_dir(dir)?
        .flatten()
        .filter(|e| e.path().is_file())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    for n in names {
        if n == MANIFEST || n == SIGNATURE || n.starts_with('.') {
            continue;
        }
        let mut parts = n.splitn(3, '-');
        let (Some(name), Some(version), Some(rest)) = (parts.next(), parts.next(), parts.next()) else { continue };
        let stem = rest.strip_suffix(".exe").unwrap_or(rest);
        let (platform, file) = if PLATFORMS.contains(&stem) {
            (stem.to_string(), if rest.ends_with(".exe") { format!("{name}.exe") } else { name.to_string() })
        } else {
            ("any".to_string(), rest.to_string())
        };
        let data = std::fs::read(dir.join(&n))?;
        entries.push(Entry {
            name: name.into(),
            version: version.into(),
            platform,
            url: n.clone(),
            sha256: hex::encode(Sha256::digest(&data)),
            file,
        });
    }
    Ok(Manifest { entries })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn manifest_signature() {
        let id = tsumami_identity::Identity::generate();
        let m = Manifest { entries: vec![] };
        let json = serde_json::to_string(&m).unwrap();
        let sig = id.sign(json.as_bytes());
        assert!(verify_manifest(&json, &sig, &id.public_key_b64()).is_ok());
        assert!(verify_manifest(&format!("{json} "), &sig, &id.public_key_b64()).is_err());
        // 署名が正しくても、置き場所の外を指す名前は拒否する
        let bad = Manifest {
            entries: vec![Entry {
                name: "ffmpeg".into(),
                version: "1".into(),
                platform: "any".into(),
                url: "x".into(),
                sha256: String::new(),
                file: "../x".into(),
            }],
        };
        let json = serde_json::to_string(&bad).unwrap();
        assert!(verify_manifest(&json, &id.sign(json.as_bytes()), &id.public_key_b64()).is_err());
    }

    #[test]
    fn scan() {
        let dir = std::env::temp_dir().join(format!("tsumami-deps-scan-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        for n in
            ["ffmpeg-9.1-macos-aarch64", "ffmpeg-9.1-windows-x86_64.exe", "ffmpeg-9.1-LICENSE.md", "ffmpeg-9.1.tar.xz"]
        {
            std::fs::write(dir.join(n), n).unwrap();
        }
        let m = scan_dist(&dir).unwrap();
        let got: Vec<(&str, &str, &str)> =
            m.entries.iter().map(|e| (e.platform.as_str(), e.file.as_str(), e.url.as_str())).collect();
        assert_eq!(
            got,
            [
                ("any", "LICENSE.md", "ffmpeg-9.1-LICENSE.md"),
                ("macos-aarch64", "ffmpeg", "ffmpeg-9.1-macos-aarch64"),
                ("windows-x86_64", "ffmpeg.exe", "ffmpeg-9.1-windows-x86_64.exe"),
            ]
        );
        assert_eq!(m.entries[1].sha256, hex::encode(Sha256::digest(b"ffmpeg-9.1-macos-aarch64")));
        std::fs::remove_dir_all(dir).unwrap();
    }
}
