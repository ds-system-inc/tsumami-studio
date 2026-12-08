//! STUN・TURN のメッセージ(RFC 5389 / 8489・5766 / 8656). クライアント(`tsumami-transport`)とサーバーで共有する.

use std::net::SocketAddr;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Result, anyhow};
use base64::Engine;
use hmac::{Hmac, KeyInit, Mac};
use md5::{Digest, Md5};
use sha1::Sha1;
pub use tsumami_rendezvous::stun::{MAGIC, decode_xor_addr, encode_xor_addr};

/// TURN の REST API の認証情報: ユーザー名 `<期限の UNIX 時刻>:<名前>`、パスワード base64(HMAC-SHA1(秘密, ユーザー名))
pub fn rest_credentials(secret: &str, name: &str, expires: SystemTime) -> (String, String) {
    let t = expires.duration_since(UNIX_EPOCH).unwrap_or_default().as_secs();
    let username = if name.is_empty() { t.to_string() } else { format!("{t}:{name}") };
    let mac = hmac_sha1(secret.as_bytes(), username.as_bytes());
    (username, base64::engine::general_purpose::STANDARD.encode(mac))
}

// --- STUN のメッセージ -------------------------------------------------------------

pub const BINDING: u16 = 0x001;
pub const ALLOCATE: u16 = 0x003;
pub const REFRESH: u16 = 0x004;
pub const SEND: u16 = 0x006;
pub const DATA: u16 = 0x007;
pub const CREATE_PERMISSION: u16 = 0x008;
pub const CHANNEL_BIND: u16 = 0x009;

/// クラス(メソッドと組み合わせてメッセージの種類になる)
pub const REQUEST: u16 = 0x0000;
pub const INDICATION: u16 = 0x0010;
pub const SUCCESS: u16 = 0x0100;
pub const ERROR: u16 = 0x0110;

pub const ATTR_USERNAME: u16 = 0x0006;
pub const ATTR_MESSAGE_INTEGRITY: u16 = 0x0008;
pub const ATTR_ERROR_CODE: u16 = 0x0009;
pub const ATTR_CHANNEL_NUMBER: u16 = 0x000C;
pub const ATTR_LIFETIME: u16 = 0x000D;
pub const ATTR_XOR_PEER_ADDRESS: u16 = 0x0012;
pub const ATTR_DATA: u16 = 0x0013;
pub const ATTR_REALM: u16 = 0x0014;
pub const ATTR_NONCE: u16 = 0x0015;
pub const ATTR_XOR_RELAYED_ADDRESS: u16 = 0x0016;
pub const ATTR_REQUESTED_TRANSPORT: u16 = 0x0019;
pub const ATTR_XOR_MAPPED_ADDRESS: u16 = 0x0020;
pub const ATTR_SOFTWARE: u16 = 0x8022;

/// STUN のメッセージ(属性は並んだ順に持つ)
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Msg {
    pub method: u16,
    pub class: u16,
    pub tid: [u8; 12],
    pub attrs: Vec<(u16, Vec<u8>)>,
}

impl Msg {
    pub fn new(method: u16, class: u16, tid: [u8; 12]) -> Msg {
        Msg { method, class, tid, attrs: vec![] }
    }

    pub fn with(mut self, t: u16, v: impl Into<Vec<u8>>) -> Msg {
        self.attrs.push((t, v.into()));
        self
    }

    pub fn with_addr(self, t: u16, a: SocketAddr) -> Msg {
        let v = encode_xor_addr(a, &self.tid);
        self.with(t, v)
    }

    pub fn get(&self, t: u16) -> Option<&[u8]> {
        self.attrs.iter().find(|(n, _)| *n == t).map(|(_, v)| v.as_slice())
    }

    pub fn addr(&self, t: u16) -> Option<SocketAddr> {
        decode_xor_addr(self.get(t)?, &self.tid)
    }

    pub fn text(&self, t: u16) -> Option<String> {
        self.get(t).map(|v| String::from_utf8_lossy(v).into_owned())
    }

    /// エラー応答の番号(401 など)
    pub fn error_code(&self) -> Option<u16> {
        let v = self.get(ATTR_ERROR_CODE)?;
        (v.len() >= 4).then(|| (v[2] & 0x07) as u16 * 100 + v[3] as u16)
    }

    pub fn lifetime(&self) -> Option<Duration> {
        let v: [u8; 4] = self.get(ATTR_LIFETIME)?.try_into().ok()?;
        Some(Duration::from_secs(u32::from_be_bytes(v) as u64))
    }

    /// 種類のフィールド: メソッドの 12 ビットの間にクラスの 2 ビットが挟まる
    fn typ(&self) -> u16 {
        let m = self.method;
        (m & 0x000F) | ((m & 0x0070) << 1) | ((m & 0x0F80) << 2) | self.class
    }

    /// バイト列にする. `key` を渡すと MESSAGE-INTEGRITY を付ける
    pub fn encode(&self, key: Option<&[u8]>) -> Vec<u8> {
        let mut body = vec![];
        for (t, v) in &self.attrs {
            push_attr(&mut body, *t, v);
        }
        let mut out = Vec::with_capacity(20 + body.len() + 24);
        out.extend_from_slice(&self.typ().to_be_bytes());
        let mi_len = if key.is_some() { 24 } else { 0 };
        out.extend_from_slice(&((body.len() + mi_len) as u16).to_be_bytes());
        out.extend_from_slice(&MAGIC.to_be_bytes());
        out.extend_from_slice(&self.tid);
        out.extend_from_slice(&body);
        if let Some(key) = key {
            let mac = hmac_sha1(key, &out);
            push_attr(&mut out, ATTR_MESSAGE_INTEGRITY, &mac);
        }
        out
    }

    /// バイト列を読む. STUN のメッセージでなければ None
    pub fn decode(b: &[u8]) -> Option<Msg> {
        if b.len() < 20 || b[0] & 0xC0 != 0 || u32::from_be_bytes([b[4], b[5], b[6], b[7]]) != MAGIC {
            return None;
        }
        let typ = u16::from_be_bytes([b[0], b[1]]);
        let len = u16::from_be_bytes([b[2], b[3]]) as usize;
        // 長さの欄の後ろにあるもの(TCP の次のメッセージなど)は読まない
        let b = b.get(..20 + len)?;
        let class = typ & 0x0110;
        let method = (typ & 0x000F) | ((typ & 0x00E0) >> 1) | ((typ & 0x3E00) >> 2);
        let mut m = Msg::new(method, class, b[8..20].try_into().ok()?);
        let mut i = 20;
        while i + 4 <= b.len() {
            let t = u16::from_be_bytes([b[i], b[i + 1]]);
            let l = u16::from_be_bytes([b[i + 2], b[i + 3]]) as usize;
            let v = b.get(i + 4..i + 4 + l)?;
            m.attrs.push((t, v.to_vec()));
            i += 4 + ((l + 3) & !3);
        }
        Some(m)
    }
}

fn push_attr(out: &mut Vec<u8>, t: u16, v: &[u8]) {
    out.extend_from_slice(&t.to_be_bytes());
    out.extend_from_slice(&(v.len() as u16).to_be_bytes());
    out.extend_from_slice(v);
    out.resize(out.len() + ((4 - v.len() % 4) % 4), 0);
}

pub fn hmac_sha1(key: &[u8], data: &[u8]) -> Vec<u8> {
    let mut mac = <Hmac<Sha1> as KeyInit>::new_from_slice(key).expect("HMAC の鍵は任意の長さでよい");
    mac.update(data);
    mac.finalize().into_bytes().to_vec()
}

/// 長期認証の鍵: MD5(ユーザー名:realm:パスワード)
pub fn long_term_key(username: &str, realm: &str, password: &str) -> Vec<u8> {
    Md5::digest(format!("{username}:{realm}:{password}").as_bytes()).to_vec()
}

/// MESSAGE-INTEGRITY が正しいか(なければ false)
pub fn check_integrity(raw: &[u8], key: &[u8]) -> bool {
    // 長さの欄の範囲だけを見る(後ろに足したものは計算に入れない)
    if raw.len() < 20 {
        return false;
    }
    let Some(raw) = raw.get(..20 + u16::from_be_bytes([raw[2], raw[3]]) as usize) else { return false };
    let mut i = 20;
    while i + 4 <= raw.len() {
        let t = u16::from_be_bytes([raw[i], raw[i + 1]]);
        let l = u16::from_be_bytes([raw[i + 2], raw[i + 3]]) as usize;
        if t == ATTR_MESSAGE_INTEGRITY {
            let Some(mac) = raw.get(i + 4..i + 4 + 20) else { return false };
            // 長さのフィールドを MESSAGE-INTEGRITY の終わりまでにして計算する
            let mut head = raw[..i].to_vec();
            head[2..4].copy_from_slice(&((i + 24 - 20) as u16).to_be_bytes());
            return ct_eq(&hmac_sha1(key, &head), mac);
        }
        i += 4 + ((l + 3) & !3);
    }
    false
}

/// 長さの同じバイト列を、内容によらない時間で比べる(認証の値の比較用)
pub fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// ERROR-CODE の値(RFC 8489 14.8)
pub fn error_value(code: u16, reason: &str) -> Vec<u8> {
    let mut v = vec![0, 0, (code / 100) as u8, (code % 100) as u8];
    v.extend_from_slice(reason.as_bytes());
    v
}

/// ChannelData のメッセージ(チャネル番号 0x4000〜0x4FFF). `pad` なら 4 バイト境界まで埋める(TCP・TLS)
pub fn channel_data(channel: u16, data: &[u8], pad: bool) -> Vec<u8> {
    let mut out = Vec::with_capacity(4 + data.len() + 3);
    out.extend_from_slice(&channel.to_be_bytes());
    out.extend_from_slice(&(data.len() as u16).to_be_bytes());
    out.extend_from_slice(data);
    if pad {
        out.resize(out.len() + ((4 - data.len() % 4) % 4), 0);
    }
    out
}

/// ChannelData を読む. 戻り値は (チャネル番号, データ)
pub fn parse_channel_data(b: &[u8]) -> Option<(u16, &[u8])> {
    if b.len() < 4 || b[0] >> 6 != 1 {
        return None;
    }
    let len = u16::from_be_bytes([b[2], b[3]]) as usize;
    Some((u16::from_be_bytes([b[0], b[1]]), b.get(4..4 + len)?))
}

/// TCP・TLS の上のメッセージの長さ(先頭から). まだ足りなければ None.
/// STUN は 20 バイトのヘッダー + 本文、ChannelData は 4 バイトのヘッダー + データ(4 バイト境界まで埋める)
pub fn frame_len(b: &[u8]) -> Option<Result<usize>> {
    if b.len() < 4 {
        return None;
    }
    let len = u16::from_be_bytes([b[2], b[3]]) as usize;
    let total = match b[0] >> 6 {
        0 => 20 + len,
        1 => 4 + ((len + 3) & !3),
        _ => return Some(Err(anyhow!("STUN でも ChannelData でもないものが届きました"))),
    };
    (b.len() >= total).then_some(Ok(total))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stream_framing() {
        let stun = Msg::new(ALLOCATE, SUCCESS, [1; 12]).with(ATTR_DATA, vec![9; 5]).encode(None);
        assert!(frame_len(&stun[..3]).is_none());
        assert!(frame_len(&stun[..stun.len() - 1]).is_none());
        let mut two = stun.clone();
        two.extend_from_slice(&stun);
        assert_eq!(frame_len(&two).unwrap().unwrap(), stun.len());
        // ChannelData: 長さ 5 は TCP では 8 に埋める
        let cd = [0x40, 0x00, 0x00, 0x05, 1, 2, 3, 4, 5, 0, 0, 0];
        assert_eq!(frame_len(&cd).unwrap().unwrap(), 12);
        assert!(frame_len(&cd[..11]).is_none());
        assert!(frame_len(&[0x80, 0, 0, 0]).unwrap().is_err());
        assert_eq!(channel_data(0x4000, &[1, 2, 3, 4, 5], true), cd);
        assert_eq!(parse_channel_data(&cd), Some((0x4000, &[1u8, 2, 3, 4, 5][..])));
        assert_eq!(channel_data(0x4001, &[7], false).len(), 5);
    }

    #[test]
    fn message_type_bits() {
        // RFC 5766: Allocate 要求 0x0003、成功 0x0103、Send indication 0x0016、Data indication 0x0017
        let enc = |method, class| Msg::new(method, class, [0; 12]).encode(None);
        assert_eq!(&enc(ALLOCATE, REQUEST)[..2], &[0x00, 0x03]);
        assert_eq!(&enc(ALLOCATE, SUCCESS)[..2], &[0x01, 0x03]);
        assert_eq!(&enc(CREATE_PERMISSION, ERROR)[..2], &[0x01, 0x18]);
        assert_eq!(&enc(SEND, INDICATION)[..2], &[0x00, 0x16]);
        assert_eq!(&enc(DATA, INDICATION)[..2], &[0x00, 0x17]);
        for (m, c) in [(ALLOCATE, SUCCESS), (REFRESH, ERROR), (DATA, INDICATION), (CREATE_PERMISSION, REQUEST)] {
            let d = Msg::decode(&enc(m, c)).unwrap();
            assert_eq!((d.method, d.class), (m, c));
        }
    }

    #[test]
    fn roundtrip_and_integrity() {
        let key = long_term_key("user", "example.org", "pass");
        let peer: SocketAddr = "198.51.100.7:4000".parse().unwrap();
        let m = Msg::new(SEND, INDICATION, [9; 12])
            .with_addr(ATTR_XOR_PEER_ADDRESS, peer)
            .with(ATTR_DATA, vec![1, 2, 3])
            .with(ATTR_USERNAME, b"user".to_vec());
        let raw = m.encode(Some(&key));
        assert_eq!(raw.len() % 4, 0);
        let d = Msg::decode(&raw).unwrap();
        assert_eq!(d.addr(ATTR_XOR_PEER_ADDRESS), Some(peer));
        assert_eq!(d.get(ATTR_DATA), Some(&[1u8, 2, 3][..]));
        assert!(check_integrity(&raw, &key));
        assert!(!check_integrity(&raw, &long_term_key("user", "example.org", "wrong")));
        let mut broken = raw.clone();
        broken[30] ^= 1;
        assert!(!check_integrity(&broken, &key));
        // 長さの欄より後ろは読まない
        let mut extra = raw.clone();
        extra.extend_from_slice(&[0, 0x13, 0, 4, 1, 2, 3, 4]);
        assert_eq!(Msg::decode(&extra).unwrap().attrs.len(), d.attrs.len());
        assert!(check_integrity(&extra, &key));
        assert!(!check_integrity(&raw[..raw.len() - 4], &key));
    }

    #[test]
    fn rfc5769_long_term_vector() {
        // RFC 5769 2.4: 長期認証の要求の例(ユーザー名・パスワードに Unicode を含む)
        let raw: Vec<u8> = [
            "000100602112a44278ad3433c6ad72c029da412e",
            "00060012e3839ee38388e383aae38383e382afe382b90000",
            "0015001c662f2f3439396b39353464364f4c33346f4c394653547679363473410014000b6578616d706c652e6f7267",
            "00",
            "00080014f67024656dd64a3e02b8e0712e85c9a28ca89666",
        ]
        .concat()
        .as_bytes()
        .chunks(2)
        .map(|h| u8::from_str_radix(std::str::from_utf8(h).unwrap(), 16).unwrap())
        .collect();
        // RFC 5769 の値は SASLprep 後のパスワード "TheMatrIX"
        let key = long_term_key("\u{30DE}\u{30C8}\u{30EA}\u{30C3}\u{30AF}\u{30B9}", "example.org", "TheMatrIX");
        assert!(check_integrity(&raw, &key));
        let m = Msg::decode(&raw).unwrap();
        assert_eq!(m.text(ATTR_REALM).as_deref(), Some("example.org"));
    }
}
