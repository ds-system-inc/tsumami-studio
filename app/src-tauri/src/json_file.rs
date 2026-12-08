//! データフォルダの設定・一覧の JSON ファイルの読み書き.

use std::path::Path;

use anyhow::Result;
use serde::Serialize;
use serde::de::DeserializeOwned;

/// 読む. ないか壊れていれば None
pub fn load<T: DeserializeOwned>(path: &Path) -> Option<T> {
    std::fs::read_to_string(path).ok().and_then(|s| serde_json::from_str(&s).ok())
}

/// 書く. 一時ファイルに書いてから置き換える(書いている途中で落ちても前の内容が残る)
pub fn save<T: Serialize + ?Sized>(path: &Path, value: &T) -> Result<()> {
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, serde_json::to_vec_pretty(value)?)?;
    std::fs::rename(&tmp, path)?;
    Ok(())
}

/// 書く. 失敗はログに出すだけ(what は何を保存しようとしたか)
pub fn save_or_warn<T: Serialize + ?Sized>(path: &Path, value: &T, what: &str) {
    if let Err(e) = save(path, value) {
        tracing::warn!("{what}を保存できません: {e:#}");
    }
}
