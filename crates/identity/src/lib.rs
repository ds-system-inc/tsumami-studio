//! 鍵ペアとユーザー ID.
//!
//! 初回起動時に Ed25519 の鍵ペアを作り、公開鍵のハッシュからユーザー ID を決める.
//! ID は公開鍵から決まるので、変更できず、なりすませない.

use std::path::Path;

use anyhow::{Context, Result, bail};
use base64::Engine;
use base64::engine::general_purpose::STANDARD as B64;
use ed25519_dalek::{Signature, Signer, SigningKey, Verifier, VerifyingKey};
use sha2::{Digest, Sha256};

pub mod export;
#[cfg(feature = "keychain")]
pub mod store;

pub struct Identity {
    key: SigningKey,
}

impl Identity {
    pub fn generate() -> Identity {
        Identity { key: SigningKey::generate(&mut rand::rngs::OsRng) }
    }

    /// 秘密鍵(32 バイト)から作る
    pub fn from_secret(secret: &[u8]) -> Result<Identity> {
        let arr: [u8; 32] = secret.try_into().context("秘密鍵の長さが不正です")?;
        Ok(Identity { key: SigningKey::from_bytes(&arr) })
    }

    /// 秘密鍵(32 バイト). 保存とエクスポートにだけ使う
    pub fn secret(&self) -> zeroize::Zeroizing<[u8; 32]> {
        zeroize::Zeroizing::new(self.key.to_bytes())
    }

    /// 秘密鍵のファイルを読む. なければ作る(ファイルは本人だけが読めるようにする)
    pub fn load_or_create(path: &Path) -> Result<Identity> {
        if path.exists() {
            return Identity::load_file(path);
        }
        let id = Identity::generate();
        id.save_file(path)?;
        Ok(id)
    }

    /// 秘密鍵のファイルを読む
    pub fn load_file(path: &Path) -> Result<Identity> {
        let bytes =
            zeroize::Zeroizing::new(std::fs::read(path).with_context(|| format!("{} を読めません", path.display()))?);
        Identity::from_secret(&bytes)
    }

    /// 秘密鍵をファイルに書く(本人だけが読める権限. 一時ファイルに書いてから置き換える)
    pub fn save_file(&self, path: &Path) -> Result<()> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let tmp = path.with_extension("tmp");
        write_private(&tmp, self.secret().as_slice())?;
        std::fs::rename(&tmp, path)?;
        Ok(())
    }

    pub fn public_key_b64(&self) -> String {
        B64.encode(self.key.verifying_key().as_bytes())
    }

    pub fn user_id(&self) -> String {
        user_id_of(self.key.verifying_key().as_bytes())
    }

    /// 署名(base64)
    pub fn sign(&self, msg: &[u8]) -> String {
        B64.encode(self.key.sign(msg).to_bytes())
    }
}

/// 本人だけが読めるファイルとして書く(Unix は作るときから 0600. 書いた後に権限を変えると、その間ほかのユーザーが読める).
/// 前のファイルが残っていれば消してから作る(前のファイルの権限を引き継がないように)
pub fn write_private(path: &Path, data: &[u8]) -> Result<()> {
    use std::io::Write;
    let _ = std::fs::remove_file(path);
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut f = opts.open(path).with_context(|| format!("{} を作れません", path.display()))?;
    f.write_all(data)?;
    f.sync_all()?;
    Ok(())
}

/// 公開鍵(32 バイト)からユーザー ID を作る: `tsm_` + SHA-256 の先頭 10 バイトの base32(小文字)
pub fn user_id_of(public_key: &[u8]) -> String {
    let hash = Sha256::digest(public_key);
    format!("tsm_{}", data_encoding::BASE32_NOPAD.encode(&hash[..10]).to_lowercase())
}

/// base64 の公開鍵からユーザー ID を作る
pub fn user_id_of_b64(public_key_b64: &str) -> Result<String> {
    Ok(user_id_of(&B64.decode(public_key_b64)?))
}

/// 署名を確かめる
pub fn verify(public_key_b64: &str, msg: &[u8], signature_b64: &str) -> Result<()> {
    let pk: [u8; 32] = B64.decode(public_key_b64)?.as_slice().try_into().context("公開鍵の長さが不正です")?;
    let sig: [u8; 64] = B64.decode(signature_b64)?.as_slice().try_into().context("署名の長さが不正です")?;
    let vk = VerifyingKey::from_bytes(&pk)?;
    if vk.verify(msg, &Signature::from_bytes(&sig)).is_err() {
        bail!("署名が一致しません");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sign_and_verify() {
        let id = Identity::generate();
        let sig = id.sign(b"hello");
        verify(&id.public_key_b64(), b"hello", &sig).unwrap();
        assert!(verify(&id.public_key_b64(), b"other", &sig).is_err());
        assert_eq!(user_id_of_b64(&id.public_key_b64()).unwrap(), id.user_id());
        assert!(id.user_id().starts_with("tsm_"));
        assert_eq!(id.user_id().len(), 4 + 16);
    }

    #[test]
    fn persist() {
        let dir = std::env::temp_dir().join(format!("tsumami-id-{}", std::process::id()));
        let p = dir.join("key");
        let a = Identity::load_or_create(&p).unwrap();
        let b = Identity::load_or_create(&p).unwrap();
        assert_eq!(a.user_id(), b.user_id());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(&p).unwrap().permissions().mode() & 0o777, 0o600);
        }
        std::fs::remove_dir_all(dir).unwrap();
    }
}
