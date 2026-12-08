//! 秘密鍵の保存先: OS のキーチェーン(macOS Keychain・Windows Credential Manager・Linux Secret Service).
//! キーチェーンを使えないとき(Linux で Secret Service がないなど)は、データフォルダのファイルに保存する.
//!
//! - キーチェーンの項目: サービス `tsumami-studio`、アカウント `identity-<データフォルダのパスの SHA-256 の先頭 16 桁>`.
//!   データフォルダを分けて複数起動しても(`TSUMAMI_DATA_DIR`)鍵が混ざらない
//! - キーチェーンに保存する設定でファイルの鍵(`identity.key`)があれば、キーチェーンへ移してファイルを消す
//! - キーチェーンに入れたら目印のファイル(`identity.keychain`. 秘密は入っていない)を置く. 目印があるのに
//!   キーチェーンを読めないときは、別の ID を作らずにエラーにする
//! - `TSUMAMI_KEY_STORE=auto`(キーチェーン、だめならファイル)/ `keychain` / `file` で保存先を決められる.
//!   `file` のときに前にキーチェーンへ入れた鍵があれば、ファイルに戻してキーチェーンから消す.
//!   既定はリリースビルドが `auto`、開発ビルドが `file`(macOS は署名のないビルドを作り直すたびに、
//!   キーチェーンの読み出しに許可を求めるダイアログを出して止まるため)

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use sha2::{Digest, Sha256};

use crate::Identity;

pub const SERVICE: &str = "tsumami-studio";
const FILE: &str = "identity.key";
const MARKER: &str = "identity.keychain";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Backend {
    Keychain,
    File,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    Auto,
    Keychain,
    File,
}

pub struct KeyStore {
    file: PathBuf,
    marker: PathBuf,
    account: String,
    mode: Mode,
    backend: Backend,
}

/// データフォルダを区別するキーチェーンのアカウント名
pub fn account_for(dir: &Path) -> String {
    let dir = dir.canonicalize().unwrap_or_else(|_| dir.to_path_buf());
    let hash = Sha256::digest(dir.to_string_lossy().as_bytes());
    format!("identity-{}", &data_encoding::HEXLOWER.encode(&hash)[..16])
}

impl KeyStore {
    pub fn new(dir: &Path) -> KeyStore {
        let mode = match std::env::var("TSUMAMI_KEY_STORE").as_deref() {
            Ok("file") => Mode::File,
            Ok("keychain") => Mode::Keychain,
            Ok("auto") => Mode::Auto,
            _ if cfg!(debug_assertions) => Mode::File,
            _ => Mode::Auto,
        };
        KeyStore {
            file: dir.join(FILE),
            marker: dir.join(MARKER),
            account: account_for(dir),
            mode,
            backend: Backend::File,
        }
    }

    pub fn backend(&self) -> Backend {
        self.backend
    }

    /// 保存先の説明(ログ用)
    pub fn describe(&self) -> String {
        match self.backend {
            Backend::Keychain => format!("OS のキーチェーン(サービス {SERVICE}、アカウント {})", self.account),
            Backend::File => format!("ファイル {}", self.file.display()),
        }
    }

    fn entry(&self) -> keyring::Result<keyring::Entry> {
        keyring::Entry::new(SERVICE, &self.account)
    }

    /// キーチェーンに書いて、読み返して確かめる
    fn put_keychain(&self, id: &Identity) -> Result<()> {
        let entry = self.entry()?;
        entry.set_secret(id.secret().as_slice())?;
        let back = zeroize::Zeroizing::new(entry.get_secret()?);
        if back.as_slice() != id.secret().as_slice() {
            bail!("キーチェーンから読み返した鍵が一致しません");
        }
        self.write_marker()
    }

    fn write_marker(&self) -> Result<()> {
        if let Some(d) = self.marker.parent() {
            std::fs::create_dir_all(d)?;
        }
        std::fs::write(&self.marker, format!("{SERVICE}\n{}\n", self.account))?;
        Ok(())
    }

    /// 鍵を読む. なければ作る. 保存先(`backend`)もここで決まる
    pub fn load_or_create(&mut self) -> Result<Identity> {
        if self.mode != Mode::File {
            match self.load_keychain() {
                Ok(id) => {
                    self.backend = Backend::Keychain;
                    return Ok(id);
                }
                Err(e) if self.mode == Mode::Keychain || self.marker.exists() => {
                    return Err(e.context("キーチェーンから秘密鍵を読めません"));
                }
                Err(e) => tracing::warn!("キーチェーンを使えないので、秘密鍵をファイルに保存します: {e:#}"),
            }
        }
        if self.marker.exists() && self.mode == Mode::File {
            self.move_back_to_file();
        }
        self.backend = Backend::File;
        Identity::load_or_create(&self.file)
    }

    fn load_keychain(&self) -> Result<Identity> {
        let entry = self.entry()?;
        match entry.get_secret() {
            Ok(secret) => {
                let id = Identity::from_secret(&zeroize::Zeroizing::new(secret))?;
                // 移した後に残ったファイル(同じ鍵)は消す. 違う鍵なら消さずに知らせる
                if self.file.exists() {
                    match Identity::load_file(&self.file) {
                        Ok(f) if f.user_id() == id.user_id() => remove(&self.file),
                        _ => tracing::warn!(
                            "キーチェーンの鍵と違う {} があります(キーチェーンの鍵を使います)",
                            self.file.display()
                        ),
                    }
                }
                if !self.marker.exists() {
                    self.write_marker()?;
                }
                Ok(id)
            }
            Err(keyring::Error::NoEntry) => {
                let (id, migrated) = if self.file.exists() {
                    (Identity::load_file(&self.file)?, true)
                } else {
                    if self.marker.exists() {
                        tracing::warn!("キーチェーンに秘密鍵がないので、新しい ID を作ります");
                    }
                    (Identity::generate(), false)
                };
                self.put_keychain(&id)?;
                if migrated {
                    remove(&self.file);
                    tracing::info!("秘密鍵をファイルから OS のキーチェーンに移しました");
                }
                Ok(id)
            }
            Err(e) => Err(e.into()),
        }
    }

    /// ファイルに保存する設定なのに、前にキーチェーンへ入れた鍵があれば、ファイルに戻す(別の ID を作らないように)
    fn move_back_to_file(&self) {
        let r = (|| -> Result<()> {
            let entry = self.entry()?;
            let id = Identity::from_secret(&zeroize::Zeroizing::new(entry.get_secret()?))?;
            if self.file.exists() && Identity::load_file(&self.file)?.user_id() != id.user_id() {
                bail!("キーチェーンの鍵と違う {} があります", self.file.display());
            }
            id.save_file(&self.file)?;
            entry.delete_credential()?;
            std::fs::remove_file(&self.marker)?;
            Ok(())
        })();
        match r {
            Ok(()) => tracing::info!("秘密鍵を OS のキーチェーンからファイルに戻しました(TSUMAMI_KEY_STORE=file)"),
            Err(e) => tracing::warn!("キーチェーンの秘密鍵をファイルに戻せません(ファイルの鍵を使います): {e:#}"),
        }
    }

    /// 鍵を置き換える(インポート). 今の保存先に書く
    pub fn replace(&self, id: &Identity) -> Result<()> {
        match self.backend {
            Backend::Keychain => self.put_keychain(id).context("キーチェーンに保存できません"),
            Backend::File => id.save_file(&self.file),
        }
    }
}

fn remove(path: &Path) {
    if let Err(e) = std::fs::remove_file(path) {
        tracing::warn!("{} を消せません: {e}", path.display());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn account_differs_by_dir() {
        let a = account_for(Path::new("/tmp/tsumami-a"));
        let b = account_for(Path::new("/tmp/tsumami-b"));
        assert_ne!(a, b);
        assert!(a.starts_with("identity-") && a.len() == "identity-".len() + 16);
    }

    /// ファイルに保存するとき(キーチェーンには触らない)
    #[test]
    fn file_backend() {
        let dir = std::env::temp_dir().join(format!("tsumami-store-{}", std::process::id()));
        let mut s = KeyStore { mode: Mode::File, ..KeyStore::new(&dir) };
        let a = s.load_or_create().unwrap();
        assert_eq!(s.backend(), Backend::File);
        let b = Identity::generate();
        s.replace(&b).unwrap();
        let mut s2 = KeyStore { mode: Mode::File, ..KeyStore::new(&dir) };
        let c = s2.load_or_create().unwrap();
        assert_eq!(c.user_id(), b.user_id());
        assert_ne!(a.user_id(), b.user_id());
        std::fs::remove_dir_all(dir).unwrap();
    }
}
