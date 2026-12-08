//! 依存の配布物のマニフェストを作って署名するツール(docs/08-decisions.md の D12).
//!
//!   tsumami-deps keygen <秘密鍵のファイル>          署名用の鍵を作り、公開鍵(base64)を表示する
//!   tsumami-deps pubkey <秘密鍵のファイル>          公開鍵を表示する
//!   tsumami-deps manifest <配布物のフォルダ> <秘密鍵のファイル>
//!                                                   フォルダのファイルからマニフェストを作って署名する
//!   tsumami-deps verify <配布物のフォルダ> [公開鍵]   署名とハッシュを確かめる(公開鍵の既定はアプリに埋め込んだもの)
//!
//! 秘密鍵はリポジトリに入れない(tools/deps/local/ は git の管理外).

use std::path::Path;

use anyhow::{Context, Result, bail};
use tsumami_deps::{MANIFEST, SIGNATURE};
use tsumami_identity::Identity;

fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let arg = |i: usize| args.get(i).map(String::as_str).context("引数が足りません(使い方はソースの先頭)");
    match arg(0)? {
        "keygen" => {
            let path = Path::new(arg(1)?);
            if path.exists() {
                bail!("{} はもうあります", path.display());
            }
            let id = Identity::load_or_create(path)?;
            println!("{}", id.public_key_b64());
        }
        "pubkey" => println!("{}", Identity::load_file(Path::new(arg(1)?))?.public_key_b64()),
        "manifest" => {
            let dir = Path::new(arg(1)?);
            let id = Identity::load_file(Path::new(arg(2)?))?;
            let m = tsumami_deps::scan_dist(dir)?;
            if m.entries.is_empty() {
                bail!("{} に配布物がありません", dir.display());
            }
            let json = serde_json::to_string_pretty(&m)?;
            std::fs::write(dir.join(MANIFEST), &json)?;
            std::fs::write(dir.join(SIGNATURE), id.sign(json.as_bytes()))?;
            for e in &m.entries {
                println!("{} {} {} {}", e.platform, e.url, e.file, e.sha256);
            }
            println!("{} と {} を書きました(公開鍵 {})", MANIFEST, SIGNATURE, id.public_key_b64());
        }
        "verify" => {
            let dir = Path::new(arg(1)?);
            let key = args.get(2).cloned().unwrap_or_else(tsumami_deps::public_key);
            let json = std::fs::read_to_string(dir.join(MANIFEST))?;
            let sig = std::fs::read_to_string(dir.join(SIGNATURE))?;
            let m = tsumami_deps::verify_manifest(&json, &sig, &key)?;
            let now = tsumami_deps::scan_dist(dir)?;
            if now.entries != m.entries {
                bail!("フォルダのファイルとマニフェストが一致しません");
            }
            println!("署名とハッシュが一致しました({} 項目)", m.entries.len());
        }
        other => bail!("不明なコマンド: {other}"),
    }
    Ok(())
}
