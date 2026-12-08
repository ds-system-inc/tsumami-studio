//! 視聴トークン: ストリーム名と期限に HMAC-SHA256 で署名したもの(サーバーに状態を持たない).
//!
//! 形式: `base64url(JSON の中身).base64url(HMAC-SHA256(鍵, 1 つ目の部分))`.
//! 中身は `{"s": ストリーム名, "exp": 期限の UNIX 時刻(秒), "iat_ms": 発行の UNIX 時刻(ミリ秒), "sub": 任意の名前}`.
//! 外部のサービスは API で発行するか、同じ鍵で自分で作ってもよい.
//!
//! 取り消し([`Revocations`]): ストリーム(と `sub`)ごとに「この時刻までに発行したものは無効」を覚える(メモリだけ).
//!
//! ゲストの配信用トークン(`[guest]`)も同じ形と鍵で作り、中身の `"k": "publish"` で区別する. 視聴には使えず、視聴トークンは配信に使えない.

use std::collections::HashMap;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD as B64;
use hmac::{Hmac, KeyInit, Mac};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use sha2::Sha256;

/// トークンの中身
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Claims {
    /// ストリーム名
    pub s: String,
    /// 期限(UNIX 時刻・秒)
    pub exp: u64,
    /// 視聴者の名前など(外部のサービスが決める. Webhook とログに出す. 取り消しの単位にもなる)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sub: Option<String>,
    /// 発行した時刻(UNIX 時刻・ミリ秒. 取り消しと期限の長さの確認に使う)
    pub iat_ms: u64,
    /// 種類. なければ視聴、[`PUBLISH`] ならゲストの配信(WHIP)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub k: Option<String>,
}

/// ゲストの配信用トークンの種類(`k`)
pub const PUBLISH: &str = "publish";

/// トークンの期限の上限(発行から. API の `ttl_sec` もこれまで). 取り消しはこの間だけ覚える
pub const MAX_TTL: Duration = Duration::from_secs(30 * 24 * 3600);

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TokenError {
    Malformed,
    BadSignature,
    Expired,
    WrongStream,
    /// 発行から期限までが [`MAX_TTL`] より長い
    TooLong,
    Revoked,
    /// 視聴トークンを配信に、配信用トークンを視聴に使った
    WrongKind,
}

impl std::fmt::Display for TokenError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            TokenError::Malformed => "トークンの形式が不正です",
            TokenError::BadSignature => "トークンの署名が違います",
            TokenError::Expired => "トークンの期限が切れています",
            TokenError::WrongStream => "トークンのストリームが違います",
            TokenError::TooLong => "トークンの期限が長すぎます(発行から 30 日まで)",
            TokenError::Revoked => "トークンは取り消されています",
            TokenError::WrongKind => "トークンの種類が違います(視聴用と配信用は別です)",
        })
    }
}

impl std::error::Error for TokenError {}

#[derive(Clone)]
pub struct ViewerTokens {
    secret: Vec<u8>,
}

impl ViewerTokens {
    pub fn new(secret: &str) -> ViewerTokens {
        ViewerTokens { secret: secret.as_bytes().to_vec() }
    }

    fn mac(&self, data: &[u8]) -> Vec<u8> {
        let mut m = <Hmac<Sha256> as KeyInit>::new_from_slice(&self.secret).expect("HMAC の鍵は任意の長さでよい");
        m.update(data);
        m.finalize().into_bytes().to_vec()
    }

    /// 視聴トークンを発行する. 戻り値は (トークン, 中身)
    pub fn issue(&self, stream: &str, ttl: Duration, sub: Option<String>) -> (String, Claims) {
        self.issue_kind(stream, ttl, sub, None, SystemTime::now())
    }

    /// 種類(`kind`)と発行の時刻を指定して発行する
    pub fn issue_kind(
        &self,
        stream: &str,
        ttl: Duration,
        sub: Option<String>,
        kind: Option<&str>,
        now: SystemTime,
    ) -> (String, Claims) {
        let claims = Claims {
            s: stream.to_string(),
            exp: unix(now + ttl),
            sub,
            iat_ms: unix_ms(now),
            k: kind.map(str::to_string),
        };
        let body = B64.encode(serde_json::to_vec(&claims).expect("JSON にできる"));
        let sig = B64.encode(self.mac(body.as_bytes()));
        (format!("{body}.{sig}"), claims)
    }

    /// 視聴トークンを確かめる(署名・期限・ストリーム名・種類)
    pub fn verify(&self, token: &str, stream: &str) -> Result<Claims, TokenError> {
        self.verify_kind(token, stream, None)
    }

    /// 種類(`kind`. None は視聴)を指定して確かめる
    pub fn verify_kind(&self, token: &str, stream: &str, kind: Option<&str>) -> Result<Claims, TokenError> {
        let (body, sig) = token.split_once('.').ok_or(TokenError::Malformed)?;
        let sig = B64.decode(sig).map_err(|_| TokenError::Malformed)?;
        if !tsumami_turn::proto::ct_eq(&self.mac(body.as_bytes()), &sig) {
            return Err(TokenError::BadSignature);
        }
        let claims: Claims = serde_json::from_slice(&B64.decode(body).map_err(|_| TokenError::Malformed)?)
            .map_err(|_| TokenError::Malformed)?;
        if claims.exp < unix(SystemTime::now()) {
            return Err(TokenError::Expired);
        }
        if claims.s != stream {
            return Err(TokenError::WrongStream);
        }
        if claims.exp.saturating_mul(1000) > claims.iat_ms.saturating_add(MAX_TTL.as_millis() as u64) {
            return Err(TokenError::TooLong);
        }
        if claims.k.as_deref() != kind {
            return Err(TokenError::WrongKind);
        }
        Ok(claims)
    }
}

/// 覚えている取り消し
struct Revoked {
    /// この時刻(UNIX 時刻・ミリ秒)までに発行したトークンは無効
    before_ms: u64,
    /// ここまで覚える
    keep_until: SystemTime,
}

/// 視聴の取り消し. キーは (ストリーム名, `sub`). `sub` が `None` ならストリームのすべてのトークン
#[derive(Default)]
pub struct Revocations {
    map: Mutex<HashMap<(String, Option<String>), Revoked>>,
}

impl Revocations {
    /// 今までに発行したトークン(`sub` を指定したらその `sub` のもの)を無効にする. 戻り値はその境の時刻(UNIX 時刻・ミリ秒)
    pub fn revoke(&self, stream: &str, sub: Option<&str>) -> u64 {
        let now = SystemTime::now();
        let before_ms = unix_ms(now);
        let mut g = self.map.lock();
        g.retain(|_, r| r.keep_until > now);
        g.insert((stream.to_string(), sub.map(str::to_string)), Revoked { before_ms, keep_until: now + MAX_TTL });
        before_ms
    }

    /// 取り消されているか
    pub fn is_revoked(&self, c: &Claims) -> bool {
        let now = SystemTime::now();
        let g = self.map.lock();
        let hit = |sub: Option<String>| {
            g.get(&(c.s.clone(), sub)).is_some_and(|r| r.keep_until > now && c.iat_ms <= r.before_ms)
        };
        hit(None) || (c.sub.is_some() && hit(c.sub.clone()))
    }
}

pub fn unix(t: SystemTime) -> u64 {
    t.duration_since(UNIX_EPOCH).unwrap_or_default().as_secs()
}

pub fn unix_ms(t: SystemTime) -> u64 {
    t.duration_since(UNIX_EPOCH).unwrap_or_default().as_millis() as u64
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn issue_and_verify() {
        let t = ViewerTokens::new("k");
        let (tok, c) = t.issue("main", Duration::from_secs(60), Some("viewer-1".into()));
        assert_eq!(t.verify(&tok, "main").unwrap(), c);
        assert_eq!(c.sub.as_deref(), Some("viewer-1"));
        assert_eq!(t.verify(&tok, "other"), Err(TokenError::WrongStream));
        assert_eq!(ViewerTokens::new("x").verify(&tok, "main"), Err(TokenError::BadSignature));
        // 中身を書き換えると署名が合わない
        let (body, sig) = tok.split_once('.').unwrap();
        let forged = B64.encode(br#"{"s":"main","exp":99999999999}"#);
        assert_ne!(forged, body);
        assert_eq!(t.verify(&format!("{forged}.{sig}"), "main"), Err(TokenError::BadSignature));
        assert_eq!(t.verify("garbage", "main"), Err(TokenError::Malformed));
        // 期限切れ
        let sign = |c: &Claims| {
            let body = B64.encode(serde_json::to_vec(c).unwrap());
            let sig = B64.encode(t.mac(body.as_bytes()));
            format!("{body}.{sig}")
        };
        let now_ms = unix_ms(SystemTime::now());
        let old = |exp| Claims { s: "main".into(), exp, sub: None, iat_ms: now_ms, k: None };
        assert_eq!(t.verify(&sign(&old(1)), "main"), Err(TokenError::Expired));
        let far = unix(SystemTime::now()) + 3600;
        assert!(t.verify(&sign(&old(far)), "main").is_ok());
        // 発行時刻(iat_ms)のないものは受け付けない
        let body = B64.encode(format!(r#"{{"s":"main","exp":{far}}}"#));
        let sig = B64.encode(t.mac(body.as_bytes()));
        assert_eq!(t.verify(&format!("{body}.{sig}"), "main"), Err(TokenError::Malformed));
        // 発行から 30 日より長い期限
        let long = Claims { exp: far + MAX_TTL.as_secs(), ..old(0) };
        assert_eq!(t.verify(&sign(&long), "main"), Err(TokenError::TooLong));
    }

    #[test]
    fn publish_tokens_are_separate() {
        let t = ViewerTokens::new("k");
        let now = SystemTime::now();
        let (p, c) = t.issue_kind("guest-a", Duration::from_secs(60), None, Some(PUBLISH), now);
        assert_eq!(c.k.as_deref(), Some(PUBLISH));
        assert_eq!(t.verify_kind(&p, "guest-a", Some(PUBLISH)).unwrap(), c);
        assert_eq!(t.verify_kind(&p, "guest-b", Some(PUBLISH)), Err(TokenError::WrongStream));
        // 配信用は視聴に、視聴用は配信に使えない
        assert_eq!(t.verify(&p, "guest-a"), Err(TokenError::WrongKind));
        let (v, _) = t.issue("guest-a", Duration::from_secs(60), None);
        assert_eq!(t.verify_kind(&v, "guest-a", Some(PUBLISH)), Err(TokenError::WrongKind));
    }

    #[test]
    fn revocations() {
        let t = ViewerTokens::new("k");
        let r = Revocations::default();
        let ttl = Duration::from_secs(60);
        let a = t.issue("main", ttl, Some("a".into())).1;
        let b = t.issue("main", ttl, Some("b".into())).1;
        let other = t.issue("cam", ttl, Some("a".into())).1;
        assert!(!r.is_revoked(&a) && !r.is_revoked(&b));
        // sub を指定した取り消しは、その sub だけ
        let before = r.revoke("main", Some("a"));
        assert!(before >= a.iat_ms);
        assert!(r.is_revoked(&a) && !r.is_revoked(&b) && !r.is_revoked(&other));
        // 後で発行したものは使える
        let a2 = Claims { iat_ms: before + 1, ..a.clone() };
        assert!(!r.is_revoked(&a2));
        // ストリーム全体の取り消し
        std::thread::sleep(Duration::from_millis(3));
        r.revoke("main", None);
        assert!(r.is_revoked(&b) && r.is_revoked(&a2) && !r.is_revoked(&other));
        let b2 = Claims { iat_ms: unix_ms(SystemTime::now()) + 1, ..b.clone() };
        assert!(!r.is_revoked(&b2));
    }
}
