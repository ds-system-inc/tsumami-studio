//! P2P 通信.
//!
//! - [`signaling`]: ランデブー(補助サーバー / ホスト)への接続. 公開鍵の署名で認証する
//! - [`peer`]: 相手 1 人との WebRTC 接続(str0m). 相手ごとに UDP ソケットと tokio のタスクを 1 つ持つ
//! - [`pacer`]: ファイル用の DataChannel の送る速さ(映像・音声を優先する)
//! - [`net`]: 接続候補(ホストのアドレス・STUN で調べたアドレス)
//! - [`turn`]: TURN クライアント(relay の候補. 直接つながらないとき)
//! - [`invite`]: ホストの招待リンク(`tsumami://join?...` の形)の読み書き
//! - [`portmap`]: ルーターのポート開放(UPnP IGD / NAT-PMP / PCP)
//! - [`probe`]: 参加前の回線の確認(STUN の往復時間・NAT の種類・上りの帯域の目安)
//! - [`shaper`]: 動作確認用に送信を絞る(`TSUMAMI_NET_LIMIT` で指定)仕組み
//!
//! チャネルを追加するたびに SDP を交渉し直さなくてよいように、最初の接続で音声・映像のトラックの枠
//! ([`Slot`])と DataChannel(制御用・ファイル用)をまとめて用意する. どのチャネルをどの枠で送るかは、
//! 制御用の DataChannel で相手に知らせる(`PeerMsg::Channels`).

pub mod invite;
pub mod net;
pub mod pacer;
pub mod peer;
pub mod portmap;
pub mod probe;
pub mod shaper;
pub mod signaling;
pub mod turn;

pub use net::Route;
pub use peer::{NetStats, PeerCmd, PeerConfig, PeerEvent, PeerHandle, spawn_peer};
pub use signaling::{Signaling, SignalingInfo};
pub use tsumami_rendezvous::udp;

/// 音声トラックの枠の数(参加者 1 人が送れる音声チャネルの最大数)
pub const AUDIO_SLOTS: usize = 8;
/// 映像トラックの枠の数(参加者 1 人が送れる映像チャネルの最大数)
pub const VIDEO_SLOTS: usize = 4;

/// トラックの枠
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Slot {
    Audio(u8),
    Video(u8),
}

impl Slot {
    /// `a0`・`v1` のような名前(`ChannelInfo::mid` に使う)
    pub fn name(&self) -> String {
        match self {
            Slot::Audio(i) => format!("a{i}"),
            Slot::Video(i) => format!("v{i}"),
        }
    }

    /// 名前から枠を読む. 相手から届いた文字列でもよい(形の違うものは None)
    pub fn parse(s: &str) -> Option<Slot> {
        let (k, n) = s.split_at_checked(1)?;
        let n: u8 = n.parse().ok()?;
        match k {
            "a" if (n as usize) < AUDIO_SLOTS => Some(Slot::Audio(n)),
            "v" if (n as usize) < VIDEO_SLOTS => Some(Slot::Video(n)),
            _ => None,
        }
    }
}

/// 署名をする関数(秘密鍵はアプリ側にある)
pub use tsumami_rendezvous::Signer;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slot_names() {
        assert_eq!(Slot::parse("a7"), Some(Slot::Audio(7)));
        assert_eq!(Slot::parse("v3").map(|s| s.name()), Some("v3".into()));
        for bad in ["", "a", "a8", "v4", "x0", "あ0", "a-1"] {
            assert_eq!(Slot::parse(bad), None, "{bad}");
        }
    }
}
