//! STUN(RFC 5389)の Binding 要求に答えるだけの、最小限の STUN サーバー.
//! 相手から見た送信元アドレスを XOR-MAPPED-ADDRESS で返す.

use std::net::{IpAddr, SocketAddr};

use anyhow::Result;
use tokio::net::UdpSocket;

pub const MAGIC: u32 = 0x2112_A442;
const BINDING_REQUEST: u16 = 0x0001;
const BINDING_SUCCESS: u16 = 0x0101;
const XOR_MAPPED_ADDRESS: u16 = 0x0020;

pub async fn serve(socket: UdpSocket) -> Result<()> {
    let mut buf = [0u8; 1500];
    loop {
        let (n, from) = crate::udp::recv_from(&socket, &mut buf).await?;
        if let Some(resp) = binding_response(&buf[..n], from) {
            let _ = socket.send_to(&resp, from).await;
        }
    }
}

/// Binding 要求なら、成功応答を作る.
/// 応答(32〜44 バイト)は要求(20 バイト以上)と大きく変わらないので、送信元を偽った増幅には向かない.
/// 長さの欄と実際の大きさが合わないもの(STUN でないもの・切れたもの)には答えない
pub fn binding_response(req: &[u8], from: SocketAddr) -> Option<Vec<u8>> {
    if req.len() < 20 {
        return None;
    }
    let typ = u16::from_be_bytes([req[0], req[1]]);
    let len = u16::from_be_bytes([req[2], req[3]]) as usize;
    let cookie = u32::from_be_bytes([req[4], req[5], req[6], req[7]]);
    if typ != BINDING_REQUEST || cookie != MAGIC || len != req.len() - 20 || !len.is_multiple_of(4) {
        return None;
    }
    let tid: [u8; 12] = req[8..20].try_into().ok()?;
    let attr = encode_xor_addr(from, &tid);
    let mut resp = vec![];
    resp.extend_from_slice(&BINDING_SUCCESS.to_be_bytes());
    resp.extend_from_slice(&((attr.len() + 4) as u16).to_be_bytes());
    resp.extend_from_slice(&MAGIC.to_be_bytes());
    resp.extend_from_slice(&tid);
    resp.extend_from_slice(&XOR_MAPPED_ADDRESS.to_be_bytes());
    resp.extend_from_slice(&(attr.len() as u16).to_be_bytes());
    resp.extend_from_slice(&attr);
    Some(resp)
}

/// Binding 要求を作る(テスト・クライアント用)
pub fn binding_request(tid: [u8; 12]) -> Vec<u8> {
    let mut r = vec![];
    r.extend_from_slice(&BINDING_REQUEST.to_be_bytes());
    r.extend_from_slice(&0u16.to_be_bytes());
    r.extend_from_slice(&MAGIC.to_be_bytes());
    r.extend_from_slice(&tid);
    r
}

/// 全体が `size` バイトになるよう PADDING 属性で詰めた Binding 要求(上りの帯域の目安を測るのに使う)
pub fn binding_request_padded(tid: [u8; 12], size: usize) -> Vec<u8> {
    const PADDING: u16 = 0x0026;
    let mut r = binding_request(tid);
    let pad = size.saturating_sub(r.len() + 4) & !3;
    if pad == 0 {
        return r;
    }
    r[2..4].copy_from_slice(&((pad + 4) as u16).to_be_bytes());
    r.extend_from_slice(&PADDING.to_be_bytes());
    r.extend_from_slice(&(pad as u16).to_be_bytes());
    r.resize(r.len() + pad, 0);
    r
}

/// 応答のトランザクション ID
pub fn transaction_id(resp: &[u8]) -> Option<[u8; 12]> {
    resp.get(8..20)?.try_into().ok()
}

/// 成功応答から XOR-MAPPED-ADDRESS を読む
pub fn parse_mapped_address(resp: &[u8]) -> Option<SocketAddr> {
    if resp.len() < 20 || u16::from_be_bytes([resp[0], resp[1]]) != BINDING_SUCCESS {
        return None;
    }
    let tid = &resp[8..20];
    let mut i = 20;
    while i + 4 <= resp.len() {
        let t = u16::from_be_bytes([resp[i], resp[i + 1]]);
        let l = u16::from_be_bytes([resp[i + 2], resp[i + 3]]) as usize;
        let v = resp.get(i + 4..i + 4 + l)?;
        if t == XOR_MAPPED_ADDRESS {
            return decode_xor_addr(v, tid.try_into().ok()?);
        }
        i += 4 + ((l + 3) & !3);
    }
    None
}

/// XOR-MAPPED-ADDRESS などの XOR したアドレスの属性の値を作る(RFC 5389 15.2)
pub fn encode_xor_addr(addr: SocketAddr, tid: &[u8; 12]) -> Vec<u8> {
    let mut attr = vec![];
    let port = addr.port() ^ (MAGIC >> 16) as u16;
    match addr.ip() {
        IpAddr::V4(ip) => {
            attr.extend_from_slice(&[0, 1]);
            attr.extend_from_slice(&port.to_be_bytes());
            attr.extend_from_slice(&(u32::from(ip) ^ MAGIC).to_be_bytes());
        }
        IpAddr::V6(ip) => {
            attr.extend_from_slice(&[0, 2]);
            attr.extend_from_slice(&port.to_be_bytes());
            let key = xor_key(tid);
            attr.extend(ip.octets().iter().zip(key).map(|(b, k)| b ^ k));
        }
    }
    attr
}

/// XOR したアドレスの属性の値を読む
pub fn decode_xor_addr(v: &[u8], tid: &[u8; 12]) -> Option<SocketAddr> {
    if v.len() < 8 {
        return None;
    }
    let port = u16::from_be_bytes([v[2], v[3]]) ^ (MAGIC >> 16) as u16;
    match v[1] {
        1 => {
            let x = u32::from_be_bytes([v[4], v[5], v[6], v[7]]) ^ MAGIC;
            Some(SocketAddr::new(IpAddr::V4(x.into()), port))
        }
        2 if v.len() >= 20 => {
            let key = xor_key(tid);
            let mut o = [0u8; 16];
            for k in 0..16 {
                o[k] = v[4 + k] ^ key[k];
            }
            Some(SocketAddr::new(IpAddr::V6(o.into()), port))
        }
        _ => None,
    }
}

fn xor_key(tid: &[u8; 12]) -> [u8; 16] {
    let mut key = [0u8; 16];
    key[..4].copy_from_slice(&MAGIC.to_be_bytes());
    key[4..].copy_from_slice(tid);
    key
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_v4_v6() {
        for from in ["203.0.113.5:47000", "[2001:db8::1]:5000"] {
            let from: SocketAddr = from.parse().unwrap();
            let req = binding_request([7; 12]);
            let resp = binding_response(&req, from).unwrap();
            assert_eq!(parse_mapped_address(&resp), Some(from));
        }
    }

    #[test]
    fn padded_request_is_answered() {
        let req = binding_request_padded([3; 12], 1200);
        assert_eq!(req.len(), 1200);
        // 長さの欄は属性の分(ヘッダーの 20 バイトを除く)
        assert_eq!(u16::from_be_bytes([req[2], req[3]]) as usize, 1200 - 20);
        let from: SocketAddr = "198.51.100.1:4000".parse().unwrap();
        let resp = binding_response(&req, from).unwrap();
        assert_eq!(parse_mapped_address(&resp), Some(from));
        assert_eq!(transaction_id(&resp), Some([3; 12]));
        // 小さすぎる指定は詰めない
        assert_eq!(binding_request_padded([0; 12], 10).len(), 20);
        // 応答は詰め物を返さない(大きな要求に大きな応答を返さない)
        assert!(resp.len() <= 44);
    }

    #[test]
    fn 長さの合わない要求には答えない() {
        let from: SocketAddr = "198.51.100.1:4000".parse().unwrap();
        let mut req = binding_request_padded([3; 12], 100);
        assert!(binding_response(&req, from).is_some());
        // 切れている・後ろに余分なものがある
        assert!(binding_response(&req[..req.len() - 4], from).is_none());
        req.extend_from_slice(&[0; 4]);
        assert!(binding_response(&req, from).is_none());
        // 4 の倍数でない
        let mut req = binding_request([1; 12]);
        req[2..4].copy_from_slice(&2u16.to_be_bytes());
        req.extend_from_slice(&[0; 2]);
        assert!(binding_response(&req, from).is_none());
    }
}
