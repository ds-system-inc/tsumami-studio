//! アプリ・ランデブー(補助サーバー / ホスト)・参加者同士でやり取りするメッセージ.
//!
//! - [`ClientMsg`] / [`ServerMsg`]: アプリとランデブーの間(WebSocket, JSON)
//! - [`PeerMsg`]: 参加者同士(WebRTC の DataChannel, JSON)

use serde::{Deserialize, Serialize};

/// ユーザー ID(公開鍵から決まる. 例: `tsm_xxxx`)
pub type UserId = String;

/// 参加者の公開情報
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PeerInfo {
    pub user_id: UserId,
    /// Ed25519 公開鍵(base64)
    pub public_key: String,
    pub nickname: String,
}

/// アプリ → ランデブー
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ClientMsg {
    /// 接続直後に送る. サーバーは `Challenge` を返す
    Hello {
        public_key: String,
        nickname: String,
        /// ホストに署名してもらう乱数(ホストの公開鍵を確かめるとき. [`host_proof_message`])
        #[serde(default, skip_serializing_if = "Option::is_none")]
        host_challenge: Option<String>,
    },
    /// `Challenge` の nonce に秘密鍵で署名したもの(base64)
    Auth {
        signature: String,
    },
    /// ニックネームの変更
    SetNickname {
        nickname: String,
    },
    /// ルームに入る. 既にいる参加者が `RoomPeers` で返る
    Join {
        room: String,
    },
    Leave {
        room: String,
    },
    /// 相手への接続情報(SDP など)の中継
    Signal {
        to: UserId,
        payload: SignalPayload,
    },
    /// オンライン状態を知らせてよい相手(友達)の一覧. 相手も自分を登録していれば通知し合う
    Watch {
        users: Vec<UserId>,
    },
    /// 友達になるための招待コードを作る
    CreateInvite,
    /// 招待コードを使って、発行者に友達申請を送る
    UseInvite {
        code: String,
    },
    /// ID を直接指定して友達申請を送る(相手がオンラインのときだけ届く)
    FriendRequest {
        to: UserId,
    },
    /// 友達申請への返事
    FriendResponse {
        to: UserId,
        accept: bool,
    },
    /// 相手を呼び出す(相手がオンラインのときだけ届く)
    Call {
        to: UserId,
        room: String,
    },
    /// ホストモードの待合室: 待っている人を入れる / 断る(ホストだけが送れる)
    LobbyAdmit {
        user_id: UserId,
        accept: bool,
    },
    Ping,
}

/// ランデブー → アプリ
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ServerMsg {
    Challenge {
        nonce: String,
        /// ホストモードのとき: ホストの公開鍵(base64)
        #[serde(default, skip_serializing_if = "Option::is_none")]
        host_key: Option<String>,
        /// ホストモードのとき: `host_challenge` への、ホストの秘密鍵による署名
        #[serde(default, skip_serializing_if = "Option::is_none")]
        host_sig: Option<String>,
    },
    /// 認証できた. `observed_addr` はサーバーから見た接続元
    Welcome {
        user_id: UserId,
        observed_addr: String,
        stun_port: Option<u16>,
        /// ホストモードのとき: ホストが参加者に使わせる TURN サーバー(ホストが設定していて、配る設定のとき)
        #[serde(default, skip_serializing_if = "Option::is_none")]
        turn: Option<TurnServer>,
    },
    RoomPeers {
        room: String,
        peers: Vec<PeerInfo>,
    },
    PeerJoined {
        room: String,
        peer: PeerInfo,
    },
    PeerLeft {
        room: String,
        user_id: UserId,
    },
    Signal {
        from: UserId,
        payload: SignalPayload,
    },
    /// 友達のオンライン状態の変化
    Presence {
        user_id: UserId,
        online: bool,
    },
    Invite {
        code: String,
        expires_in_sec: u64,
    },
    FriendRequest {
        from: PeerInfo,
    },
    FriendResponse {
        from: PeerInfo,
        accept: bool,
    },
    Call {
        from: PeerInfo,
        room: String,
    },
    Error {
        message: String,
    },
    /// ホストモードの待合室(ホストへ): 承認を待っている人の一覧(変わるたびに送る)
    Lobby {
        waiting: Vec<PeerInfo>,
    },
    /// 待合室(参加者へ): ルームに入るにはホストの承認が要る. 承認されるまで、ほかの参加者は知らされない
    LobbyWait {
        room: String,
    },
    /// 待合室(参加者へ): 承認された. 続けて `RoomPeers` が届く. ホストの TURN サーバーはここで渡す
    LobbyAdmitted {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        turn: Option<TurnServer>,
    },
    /// 待合室(参加者へ): 断られた
    LobbyDenied {
        room: String,
    },
    Pong,
}

/// ホストが参加者に渡す TURN サーバーの設定. 共有の秘密(TURN の REST API)を使うホストは、
/// 参加者ごとの期限付きの認証情報を渡す(`username` が `<期限の UNIX 時刻>:<参加者の ID>`)
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TurnServer {
    /// `turn:ホスト:ポート`・`turn:ホスト:ポート?transport=tcp`・`turns:ホスト:ポート`
    pub url: String,
    pub username: String,
    pub credential: String,
}

/// 接続情報. ICE の候補は SDP に含める(trickle しない)
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SignalPayload {
    Offer { sdp: String, fingerprint_sig: String },
    Answer { sdp: String, fingerprint_sig: String },
}

/// チャネルの種類
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MediaKind {
    Audio,
    Video,
}

/// チャネルの入力元
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum SourceKind {
    Microphone {
        device: String,
    },
    Player,
    Camera {
        device: String,
    },
    Screen {
        target: String,
    },
    TestPattern,
    /// サーバーの配信(WHEP で受けたもの). url は `スキーム://ホスト:ポート/…` まで(トークンなどの秘密は入れない)
    Stream {
        url: String,
    },
}

/// 送信しているチャネルの情報(相手に知らせる)
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChannelInfo {
    /// 送信側で一意なチャネル ID
    pub id: u32,
    pub kind: MediaKind,
    pub label: String,
    pub source: SourceKind,
    /// WebRTC の mid(どのトラックで送っているか)
    pub mid: String,
    /// トークバック(配信に乗らない打ち合わせの声). 受け取った側はモニターにだけ流し、配信バス・収録・配信のタップには入れない.
    /// 声のチャネルとは別のチャネル(別のトラック)で送るので、音と印が食い違わない
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub talkback: bool,
}

/// 収録の回収で送るファイル 1 つ
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecordFileInfo {
    pub name: String,
    pub size: u64,
}

/// 参加者同士のメッセージ(DataChannel "control")
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum PeerMsg {
    Hello {
        peer: PeerInfo,
    },
    /// 送信しているチャネルの一覧(変わるたびに送る)
    Channels {
        channels: Vec<ChannelInfo>,
    },
    /// 映像チャネルを表示している大きさ. 送信側は解像度を合わせる
    VideoRequest {
        channel: u32,
        width: u32,
        height: u32,
    },
    /// 時計合わせ(NTP と同じ考え方). t0 = 送信側の時刻(マイクロ秒)
    TimePing {
        t0: i64,
    },
    TimePong {
        t0: i64,
        t1: i64,
    },
    /// 全員の収録への誘い(始めたとき・収録中に相手がつながったとき). `session_time` は共通時刻(マイクロ秒).
    /// 受けた人は自分の分も録るか聞かれ、答えを `RecordAnswer` で返す
    RecordStart {
        session: String,
        session_time: i64,
    },
    /// 全員の収録の終わり. 収録を始めた人から届いたものだけ受け付ける
    RecordStop {
        session: String,
    },
    /// `RecordStart` への答え(自分の分も録るか)
    RecordAnswer {
        session: String,
        accept: bool,
    },
    /// 収録のマーカー(印). 付けたとき・名前を変えたときに送る(id が同じなら名前の変更). `time_us` は共通時刻
    RecordMark {
        session: String,
        id: String,
        time_us: i64,
        name: String,
    },
    /// 収録の回収: 収録を止めた参加者が、収録を始めた人に送るファイルの一覧(名前は送るときと同じ相対パス).
    /// 始めた人はこれで「全員の分がそろったか」を判断する
    RecordFiles {
        session: String,
        files: Vec<RecordFileInfo>,
    },
    /// ファイル送信の申し出
    FileOffer {
        transfer: String,
        name: String,
        size: u64,
        sha256: String,
    },
    /// 受け取る(offset から送ってほしい)
    FileAccept {
        transfer: String,
        offset: u64,
    },
    FileDone {
        transfer: String,
    },
    /// 受け取った結果(SHA-256 が一致したか). 送る側は一致するまで送信待ちの一覧に残す
    FileResult {
        transfer: String,
        ok: bool,
    },
    /// 申し出を断った(ディスクの空きが足りないなど). 送る側は送信待ちの一覧に残し、次につながったときに申し出直す
    FileReject {
        transfer: String,
        reason: String,
    },
    /// 友達になる(同じ会議にいる相手と、サーバーを使わずに)
    FriendOffer {
        peer: PeerInfo,
    },
    FriendAccept {
        peer: PeerInfo,
    },
    Chat {
        text: String,
    },
    /// プロデューサーの操作(相手のマイクのチャネルの入力の音量・送信停止を変えてほしい). None は変えない.
    /// 受け取った側は、許可した相手からのものだけを、範囲を確かめて([`PeerMsg::limited`])から使う
    ProducerSet {
        channel: u32,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        gain_db: Option<f32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        mute: Option<bool>,
    },
    /// プロデューサーの操作への返事(操作した後の今の値). allowed が false なら操作は使われていない(許可の確認中・許可していない)
    ProducerState {
        channel: u32,
        allowed: bool,
        gain_db: f32,
        mute: bool,
    },
}

/// プロデューサーの操作で変えられる入力の音量の範囲(dB. ミキサーの入力のつまみと同じ)
pub const PRODUCER_GAIN_MIN: f32 = -30.0;
pub const PRODUCER_GAIN_MAX: f32 = 24.0;

/// 入力の音量を範囲に収める. 数でない値は使わない
fn producer_gain(v: Option<f32>) -> Option<f32> {
    v.filter(|g| g.is_finite()).map(|g| g.clamp(PRODUCER_GAIN_MIN, PRODUCER_GAIN_MAX))
}

/// 相手から届く文字列・一覧の上限(UI・保存するファイルを大きくされないように. 受け取った側で [`PeerMsg::limited`] で切る)
pub const MAX_NICKNAME: usize = 32;
pub const MAX_LABEL: usize = 64;
pub const MAX_CHAT: usize = 2000;
/// 送れるチャネルの数(トラックの枠は音声 8・映像 4)
pub const MAX_CHANNELS: usize = 12;
/// 収録の回収で 1 人が送るファイルの数の上限
pub const MAX_RECORD_FILES: usize = 256;
/// ファイル名(相対パス)の長さの上限(バイト)
pub const MAX_FILE_NAME: usize = 512;
/// 送信・収録の ID の長さの上限
const MAX_ID: usize = 64;

/// 先頭の max 文字だけにする
pub fn clip(s: &mut String, max: usize) {
    if let Some((i, _)) = s.char_indices().nth(max) {
        s.truncate(i);
    }
}

impl PeerInfo {
    /// ニックネーム・ID・鍵を上限の長さにしたもの(ID・鍵は正しければ短い. 長いものは検証で弾かれる)
    pub fn limited(mut self) -> PeerInfo {
        clip(&mut self.nickname, MAX_NICKNAME);
        clip(&mut self.user_id, MAX_ID);
        clip(&mut self.public_key, MAX_ID);
        self
    }
}

impl PeerMsg {
    /// 相手から届いたメッセージの文字列・一覧を上限までにする
    pub fn limited(self) -> PeerMsg {
        match self {
            PeerMsg::Hello { peer } => PeerMsg::Hello { peer: peer.limited() },
            PeerMsg::FriendOffer { peer } => PeerMsg::FriendOffer { peer: peer.limited() },
            PeerMsg::FriendAccept { peer } => PeerMsg::FriendAccept { peer: peer.limited() },
            PeerMsg::Channels { mut channels } => {
                channels.truncate(MAX_CHANNELS);
                for c in &mut channels {
                    clip(&mut c.label, MAX_LABEL);
                    clip(&mut c.mid, 8);
                    match &mut c.source {
                        SourceKind::Microphone { device } | SourceKind::Camera { device } => clip(device, MAX_LABEL),
                        SourceKind::Screen { target } | SourceKind::Stream { url: target } => clip(target, MAX_LABEL),
                        SourceKind::Player | SourceKind::TestPattern => {}
                    }
                }
                PeerMsg::Channels { channels }
            }
            PeerMsg::Chat { mut text } => {
                clip(&mut text, MAX_CHAT);
                PeerMsg::Chat { text }
            }
            PeerMsg::FileReject { mut transfer, mut reason } => {
                clip(&mut transfer, MAX_ID);
                clip(&mut reason, 300);
                PeerMsg::FileReject { transfer, reason }
            }
            // ファイル名は切ると別の名前になるので、長すぎるものは空にする(受け取る側で不正な名前として断る)
            PeerMsg::FileOffer { mut transfer, mut name, size, mut sha256 } => {
                clip(&mut transfer, MAX_ID);
                clip(&mut sha256, MAX_ID);
                if name.len() > MAX_FILE_NAME {
                    name.clear();
                }
                PeerMsg::FileOffer { transfer, name, size, sha256 }
            }
            PeerMsg::FileAccept { mut transfer, offset } => {
                clip(&mut transfer, MAX_ID);
                PeerMsg::FileAccept { transfer, offset }
            }
            PeerMsg::FileDone { mut transfer } => {
                clip(&mut transfer, MAX_ID);
                PeerMsg::FileDone { transfer }
            }
            PeerMsg::FileResult { mut transfer, ok } => {
                clip(&mut transfer, MAX_ID);
                PeerMsg::FileResult { transfer, ok }
            }
            PeerMsg::RecordStart { mut session, session_time } => {
                clip(&mut session, MAX_ID);
                PeerMsg::RecordStart { session, session_time }
            }
            PeerMsg::RecordStop { mut session } => {
                clip(&mut session, MAX_ID);
                PeerMsg::RecordStop { session }
            }
            PeerMsg::RecordAnswer { mut session, accept } => {
                clip(&mut session, MAX_ID);
                PeerMsg::RecordAnswer { session, accept }
            }
            PeerMsg::RecordMark { mut session, mut id, time_us, mut name } => {
                clip(&mut session, MAX_ID);
                clip(&mut id, 32);
                clip(&mut name, MAX_LABEL);
                PeerMsg::RecordMark { session, id, time_us, name }
            }
            PeerMsg::RecordFiles { mut session, mut files } => {
                clip(&mut session, MAX_ID);
                files.truncate(MAX_RECORD_FILES);
                files.retain(|f| f.name.len() <= MAX_FILE_NAME);
                PeerMsg::RecordFiles { session, files }
            }
            PeerMsg::ProducerSet { channel, gain_db, mute } => {
                PeerMsg::ProducerSet { channel, gain_db: producer_gain(gain_db), mute }
            }
            PeerMsg::ProducerState { channel, allowed, gain_db, mute } => {
                PeerMsg::ProducerState { channel, allowed, gain_db: producer_gain(Some(gain_db)).unwrap_or(0.0), mute }
            }
            m @ (PeerMsg::VideoRequest { .. } | PeerMsg::TimePing { .. } | PeerMsg::TimePong { .. }) => m,
        }
    }
}

/// ホストが署名する内容. 参加者の乱数とランデブーの nonce を含めるので、使い回せない
pub fn host_proof_message(host_challenge: &str, nonce: &str) -> String {
    format!("tsumami-host:{host_challenge}:{nonce}")
}

impl ClientMsg {
    pub fn to_json(&self) -> String {
        serde_json::to_string(self).expect("serialize")
    }
}

impl ServerMsg {
    pub fn to_json(&self) -> String {
        serde_json::to_string(self).expect("serialize")
    }
}

impl PeerMsg {
    pub fn to_json(&self) -> String {
        serde_json::to_string(self).expect("serialize")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn limits_peer_strings() {
        let long = "あ".repeat(5000);
        let peer = PeerInfo { user_id: "tsm_a".into(), public_key: "k".into(), nickname: long.clone() };
        let PeerMsg::Hello { peer } = (PeerMsg::Hello { peer }).limited() else { unreachable!() };
        assert_eq!(peer.nickname.chars().count(), MAX_NICKNAME);
        let PeerMsg::Chat { text } = (PeerMsg::Chat { text: long.clone() }).limited() else { unreachable!() };
        assert_eq!(text.chars().count(), MAX_CHAT);
        let c = ChannelInfo {
            id: 1,
            kind: MediaKind::Audio,
            label: long,
            source: SourceKind::Player,
            mid: "a0".into(),
            talkback: false,
        };
        let PeerMsg::Channels { channels } = (PeerMsg::Channels { channels: vec![c; 100] }).limited() else {
            unreachable!()
        };
        assert_eq!(channels.len(), MAX_CHANNELS);
        assert_eq!(channels[0].label.chars().count(), MAX_LABEL);
        assert_eq!(channels[0].mid, "a0");
    }

    #[test]
    fn limits_file_and_record_ids() {
        let long = "x".repeat(5000);
        let offer = PeerMsg::FileOffer { transfer: long.clone(), name: long.clone(), size: 1, sha256: long.clone() };
        let PeerMsg::FileOffer { transfer, name, sha256, .. } = offer.limited() else { unreachable!() };
        assert_eq!((transfer.len(), name.len(), sha256.len()), (MAX_ID, 0, MAX_ID));
        let ok = PeerMsg::FileOffer { transfer: "t".into(), name: "a/b.wav".into(), size: 1, sha256: "h".into() };
        assert_eq!(ok.clone().limited(), ok);
        let PeerMsg::FileAccept { transfer, .. } =
            (PeerMsg::FileAccept { transfer: long.clone(), offset: 0 }).limited()
        else {
            unreachable!()
        };
        assert_eq!(transfer.len(), MAX_ID);
        let PeerMsg::RecordStart { session, .. } =
            (PeerMsg::RecordStart { session: long.clone(), session_time: 0 }).limited()
        else {
            unreachable!()
        };
        assert_eq!(session.len(), MAX_ID);
        let peer = PeerInfo { user_id: long.clone(), public_key: long, nickname: "n".into() }.limited();
        assert_eq!((peer.user_id.len(), peer.public_key.len()), (MAX_ID, MAX_ID));
    }

    #[test]
    fn producer_values_are_limited() {
        let set = |g: f32| PeerMsg::ProducerSet { channel: 3, gain_db: Some(g), mute: Some(true) };
        let PeerMsg::ProducerSet { gain_db, mute, channel } = set(100.0).limited() else { unreachable!() };
        assert_eq!((gain_db, mute, channel), (Some(PRODUCER_GAIN_MAX), Some(true), 3));
        let PeerMsg::ProducerSet { gain_db, .. } = set(-1000.0).limited() else { unreachable!() };
        assert_eq!(gain_db, Some(PRODUCER_GAIN_MIN));
        let PeerMsg::ProducerSet { gain_db, .. } = set(f32::NAN).limited() else { unreachable!() };
        assert_eq!(gain_db, None, "数でない値は使わない");
        let PeerMsg::ProducerSet { gain_db, .. } = set(3.5).limited() else { unreachable!() };
        assert_eq!(gain_db, Some(3.5));
        // JSON の数として送れない値(無限大)は、届いても形が合わず捨てられる
        assert!(serde_json::from_str::<PeerMsg>(r#"{"type":"producer_set","channel":1,"gain_db":"x"}"#).is_err());
        let j = PeerMsg::ProducerSet { channel: 1, gain_db: None, mute: Some(false) }.to_json();
        assert_eq!(j, r#"{"type":"producer_set","channel":1,"mute":false}"#);
    }

    #[test]
    fn talkback_mark_is_optional() {
        // トークバックでないチャネルは印を送らない(省いたものは false)
        let j = r#"{"id":1,"kind":"audio","label":"m","source":{"type":"player"},"mid":"a0"}"#;
        let c: ChannelInfo = serde_json::from_str(j).unwrap();
        assert!(!c.talkback);
        assert!(!serde_json::to_string(&c).unwrap().contains("talkback"));
        let tb = ChannelInfo { talkback: true, ..c };
        assert!(serde_json::to_string(&tb).unwrap().contains(r#""talkback":true"#));
    }

    #[test]
    fn roundtrip() {
        let m = ClientMsg::Signal {
            to: "tsm_a".into(),
            payload: SignalPayload::Offer { sdp: "v=0".into(), fingerprint_sig: "s".into() },
        };
        let j = m.to_json();
        assert!(j.contains("\"type\":\"signal\""));
        assert_eq!(serde_json::from_str::<ClientMsg>(&j).unwrap(), m);
    }
}
