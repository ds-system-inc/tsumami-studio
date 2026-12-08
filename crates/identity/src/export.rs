//! 秘密鍵のエクスポート・インポート(パスフレーズで暗号化した 1 つのファイル).
//!
//! 形式は docs/04-network.md の「秘密鍵のエクスポート」. パスフレーズから Argon2id で鍵を導出し、
//! XChaCha20-Poly1305 で秘密鍵(32 バイト)を暗号化する. ヘッダー(版・ID・KDF のパラメーターなど)は
//! 追加の認証データ(AAD)に入れるので、書き換えると復号に失敗する.

use anyhow::{Context, Result, bail};
use base64::Engine;
use base64::engine::general_purpose::STANDARD as B64;
use chacha20poly1305::aead::{Aead, KeyInit, Payload};
use chacha20poly1305::{XChaCha20Poly1305, XNonce};
use rand::RngCore;
use serde::{Deserialize, Serialize};
use zeroize::Zeroizing;

use crate::Identity;

pub const FORMAT: &str = "tsumami-identity";
pub const VERSION: u32 = 1;
/// ファイルの拡張子
pub const EXTENSION: &str = "tsmkey";
/// パスフレーズの最小の長さ(文字数)
pub const MIN_PASSPHRASE: usize = 8;

const KDF: &str = "argon2id";
const CIPHER: &str = "xchacha20poly1305";
const SALT_LEN: usize = 16;
const NONCE_LEN: usize = 24;
/// 秘密鍵 32 バイト + 認証タグ 16 バイト
const CIPHERTEXT_LEN: usize = 48;

/// Argon2id のパラメーター(書き出すときの値. 64MiB・3 回・並列 1)
const MEMORY_KIB: u32 = 64 * 1024;
const ITERATIONS: u32 = 3;
const PARALLELISM: u32 = 1;

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Exported {
    format: String,
    version: u32,
    user_id: String,
    public_key: String,
    kdf: Kdf,
    cipher: Cipher,
    ciphertext: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Kdf {
    name: String,
    memory_kib: u32,
    iterations: u32,
    parallelism: u32,
    salt: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Cipher {
    name: String,
    nonce: String,
}

impl Exported {
    /// 追加の認証データ: 暗号文以外の項目を改行でつないだもの
    fn aad(&self) -> String {
        let (k, c) = (&self.kdf, &self.cipher);
        [
            self.format.clone(),
            self.version.to_string(),
            self.user_id.clone(),
            self.public_key.clone(),
            k.name.clone(),
            k.memory_kib.to_string(),
            k.iterations.to_string(),
            k.parallelism.to_string(),
            k.salt.clone(),
            c.name.clone(),
            c.nonce.clone(),
        ]
        .join("\n")
    }
}

fn derive(
    passphrase: &str,
    salt: &[u8],
    memory_kib: u32,
    iterations: u32,
    parallelism: u32,
) -> Result<Zeroizing<[u8; 32]>> {
    let params = argon2::Params::new(memory_kib, iterations, parallelism, Some(32))
        .map_err(|e| anyhow::anyhow!("Argon2 のパラメーターが不正です: {e}"))?;
    let argon = argon2::Argon2::new(argon2::Algorithm::Argon2id, argon2::Version::V0x13, params);
    let mut key = Zeroizing::new([0u8; 32]);
    argon
        .hash_password_into(passphrase.as_bytes(), salt, key.as_mut_slice())
        .map_err(|e| anyhow::anyhow!("鍵を導出できません: {e}"))?;
    Ok(key)
}

fn cipher(key: &[u8; 32]) -> XChaCha20Poly1305 {
    XChaCha20Poly1305::new(key.into())
}

fn decode(field: &str, v: &str, len: usize) -> Result<Vec<u8>> {
    let b = B64.decode(v).with_context(|| format!("{field} が base64 ではありません"))?;
    if b.len() != len {
        bail!("{field} の長さが不正です");
    }
    Ok(b)
}

/// 秘密鍵をパスフレーズで暗号化して、ファイルの中身(JSON)にする
pub fn export(id: &Identity, passphrase: &str) -> Result<String> {
    if passphrase.chars().count() < MIN_PASSPHRASE {
        bail!("パスフレーズは {MIN_PASSPHRASE} 文字以上にしてください");
    }
    let mut salt = [0u8; SALT_LEN];
    let mut nonce = [0u8; NONCE_LEN];
    rand::rngs::OsRng.fill_bytes(&mut salt);
    rand::rngs::OsRng.fill_bytes(&mut nonce);
    let mut e = Exported {
        format: FORMAT.into(),
        version: VERSION,
        user_id: id.user_id(),
        public_key: id.public_key_b64(),
        kdf: Kdf {
            name: KDF.into(),
            memory_kib: MEMORY_KIB,
            iterations: ITERATIONS,
            parallelism: PARALLELISM,
            salt: B64.encode(salt),
        },
        cipher: Cipher { name: CIPHER.into(), nonce: B64.encode(nonce) },
        ciphertext: String::new(),
    };
    let key = derive(passphrase, &salt, MEMORY_KIB, ITERATIONS, PARALLELISM)?;
    let aad = e.aad();
    let secret = id.secret();
    let ct = cipher(&key)
        .encrypt(&XNonce::from(nonce), Payload { msg: secret.as_slice(), aad: aad.as_bytes() })
        .map_err(|_| anyhow::anyhow!("暗号化できません"))?;
    e.ciphertext = B64.encode(ct);
    Ok(serde_json::to_string_pretty(&e)?)
}

/// ファイルの中身を確かめて、ID(公開鍵から決まるもの)を返す. 復号はしない
pub fn peek_user_id(text: &str) -> Result<String> {
    Ok(parse(text)?.user_id)
}

fn parse(text: &str) -> Result<Exported> {
    let e: Exported = serde_json::from_str(text).context("鍵のファイルの形式が違います")?;
    if e.format != FORMAT {
        bail!("鍵のファイルの形式が違います");
    }
    if e.version > VERSION {
        bail!("新しい版のアプリで書き出した鍵のファイルです(版 {})", e.version);
    }
    if e.version != VERSION {
        bail!("対応していない版の鍵のファイルです(版 {})", e.version);
    }
    if e.kdf.name != KDF || e.cipher.name != CIPHER {
        bail!("対応していない暗号の方式です({} / {})", e.kdf.name, e.cipher.name);
    }
    // 壊れた(悪意のある)ファイルで、極端に重い計算をしないように
    if !(8 * 1024..=1024 * 1024).contains(&e.kdf.memory_kib)
        || !(1..=16).contains(&e.kdf.iterations)
        || !(1..=16).contains(&e.kdf.parallelism)
    {
        bail!("鍵の導出のパラメーターが範囲外です");
    }
    decode("salt", &e.kdf.salt, SALT_LEN)?;
    decode("nonce", &e.cipher.nonce, NONCE_LEN)?;
    decode("ciphertext", &e.ciphertext, CIPHERTEXT_LEN)?;
    if crate::user_id_of_b64(&e.public_key).ok().as_deref() != Some(e.user_id.as_str()) {
        bail!("ID と公開鍵が一致しません");
    }
    Ok(e)
}

/// ファイルの中身をパスフレーズで復号する
pub fn import(text: &str, passphrase: &str) -> Result<Identity> {
    let e = parse(text)?;
    let salt = decode("salt", &e.kdf.salt, SALT_LEN)?;
    let nonce: [u8; NONCE_LEN] = decode("nonce", &e.cipher.nonce, NONCE_LEN)?.try_into().expect("長さは確かめた");
    let ct = decode("ciphertext", &e.ciphertext, CIPHERTEXT_LEN)?;
    let key = derive(passphrase, &salt, e.kdf.memory_kib, e.kdf.iterations, e.kdf.parallelism)?;
    let aad = e.aad();
    let secret = Zeroizing::new(
        cipher(&key)
            .decrypt(&XNonce::from(nonce), Payload { msg: &ct, aad: aad.as_bytes() })
            .map_err(|_| anyhow::anyhow!("パスフレーズが違うか、鍵のファイルが壊れています"))?,
    );
    let id = Identity::from_secret(&secret)?;
    if id.public_key_b64() != e.public_key {
        bail!("秘密鍵と公開鍵が一致しません");
    }
    Ok(id)
}

#[cfg(test)]
mod tests {
    use super::*;

    const PASS: &str = "correct horse battery";

    #[test]
    fn roundtrip() {
        let id = Identity::generate();
        let text = export(&id, PASS).unwrap();
        assert_eq!(peek_user_id(&text).unwrap(), id.user_id());
        let back = import(&text, PASS).unwrap();
        assert_eq!(back.user_id(), id.user_id());
        assert_eq!(*back.secret(), *id.secret());
        // 同じ鍵でも、塩と nonce が毎回違う
        assert_ne!(export(&id, PASS).unwrap(), text);
    }

    #[test]
    fn wrong_passphrase() {
        let text = export(&Identity::generate(), PASS).unwrap();
        let e = import(&text, "wrong passphrase").err().unwrap();
        assert!(e.to_string().contains("パスフレーズが違う"), "{e}");
    }

    #[test]
    fn short_passphrase() {
        assert!(export(&Identity::generate(), "short").is_err());
    }

    /// 項目を書き換えたファイルを拒否する
    #[test]
    fn validates_format() {
        let id = Identity::generate();
        let text = export(&id, PASS).unwrap();
        let tamper = |f: &dyn Fn(&mut serde_json::Value)| {
            let mut v: serde_json::Value = serde_json::from_str(&text).unwrap();
            f(&mut v);
            import(&v.to_string(), PASS)
        };
        assert!(import("not json", PASS).is_err());
        assert!(tamper(&|v| v["format"] = "other".into()).is_err());
        assert!(tamper(&|v| v["version"] = 2.into()).err().unwrap().to_string().contains("新しい版"));
        assert!(tamper(&|v| v["kdf"]["name"] = "scrypt".into()).is_err());
        assert!(tamper(&|v| v["cipher"]["name"] = "aes".into()).is_err());
        assert!(tamper(&|v| v["kdf"]["memory_kib"] = (4u32 << 20).into()).is_err());
        assert!(tamper(&|v| v["kdf"]["salt"] = "AAAA".into()).is_err());
        assert!(tamper(&|v| v["ciphertext"] = B64.encode([0u8; 48]).into()).is_err());
        // 別の人の ID・公開鍵に差し替えると、ID の検査か認証タグで失敗する
        let other = Identity::generate();
        assert!(tamper(&|v| v["user_id"] = other.user_id().into()).is_err());
        assert!(
            tamper(&|v| {
                v["user_id"] = other.user_id().into();
                v["public_key"] = other.public_key_b64().into();
            })
            .is_err()
        );
        // 反復回数を変えても(範囲内でも)AAD が変わるので失敗する
        assert!(tamper(&|v| v["kdf"]["iterations"] = 2.into()).is_err());
        // 書き換えなければ読める
        assert!(tamper(&|_| {}).is_ok());
    }
}
