//! 友達リスト(docs/04-network.md). 友達は自分の端末(`friends.json`)にだけ保存する(D8).
//!
//! 友達になる方法:
//! - 招待コード: 発行(ランデブー)→ 相手がコードを使う → 発行者に申請が届く → 承認
//! - ID を指定: 相手がオンラインなら申請が届く → 承認
//! - 同じ会議の相手と P2P で: `FriendOffer` → `FriendAccept`(サーバーを使わない)
//!
//! 受け取った公開鍵から計算した ID が、名乗っている ID と一致するときだけ登録する.

use std::collections::{HashMap, HashSet};

use anyhow::{Result, bail};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Emitter};
use tsumami_protocol::{ClientMsg, PeerInfo, PeerMsg, ServerMsg};

use crate::SharedApp;
use crate::session::Session;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Friend {
    pub user_id: String,
    pub public_key: String,
    pub nickname: String,
}

#[derive(Default)]
pub struct Friends {
    list: Mutex<Option<Vec<Friend>>>,
    online: Mutex<HashSet<String>>,
    /// 承認を待っている申請(相手の ID → 情報)
    pending: Mutex<HashMap<String, PendingRequest>>,
    /// こちらから申請した相手(承認が届いたら登録する)
    requested: Mutex<HashSet<String>>,
}

#[derive(Debug, Clone, Serialize)]
pub struct PendingRequest {
    pub peer: PeerInfo,
    /// `server`(招待コード・ID)/ `peer`(会議の相手)
    pub via: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct FriendView {
    pub user_id: String,
    pub nickname: String,
    pub online: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct FriendsView {
    pub friends: Vec<FriendView>,
    pub pending: Vec<PendingRequest>,
}

fn path(state: &SharedApp) -> std::path::PathBuf {
    state.me.lock().dir.join("friends.json")
}

fn load(state: &SharedApp) -> Vec<Friend> {
    let mut g = state.friends.list.lock();
    if g.is_none() {
        *g = Some(crate::json_file::load(&path(state)).unwrap_or_default());
    }
    g.clone().unwrap()
}

fn save(state: &SharedApp, list: Vec<Friend>) {
    crate::json_file::save_or_warn(&path(state), &list, "友達リスト");
    *state.friends.list.lock() = Some(list);
}

/// 友達のユーザー ID(オンライン状態の通知先)
pub fn ids(state: &SharedApp) -> Vec<String> {
    load(state).into_iter().map(|f| f.user_id).collect()
}

pub fn view(state: &SharedApp) -> FriendsView {
    let online = state.friends.online.lock().clone();
    let mut friends: Vec<FriendView> = load(state)
        .into_iter()
        .map(|f| FriendView { online: online.contains(&f.user_id), user_id: f.user_id, nickname: f.nickname })
        .collect();
    friends.sort_by(|a, b| b.online.cmp(&a.online).then(a.nickname.cmp(&b.nickname)));
    FriendsView { friends, pending: state.friends.pending.lock().values().cloned().collect() }
}

fn notify(app: &AppHandle, state: &SharedApp) {
    let _ = app.emit("friends", view(state));
}

/// 公開鍵と ID が合っているか
pub fn valid(p: &PeerInfo) -> bool {
    tsumami_identity::user_id_of_b64(&p.public_key).is_ok_and(|id| id == p.user_id)
}

fn add(app: &AppHandle, state: &SharedApp, session: &Session, p: &PeerInfo) -> Result<()> {
    if !valid(p) {
        bail!("相手の公開鍵と ID が一致しません");
    }
    let mut list = load(state);
    match list.iter_mut().find(|f| f.user_id == p.user_id) {
        Some(f) => f.nickname = p.nickname.clone(),
        None => list.push(Friend {
            user_id: p.user_id.clone(),
            public_key: p.public_key.clone(),
            nickname: p.nickname.clone(),
        }),
    }
    save(state, list);
    // オンライン状態の通知先を更新する
    session.send(ClientMsg::Watch { users: ids(state) });
    let _ = app.emit("toast", format!("{} と友達になりました", p.nickname));
    notify(app, state);
    Ok(())
}

pub fn remove(app: &AppHandle, state: &SharedApp, session: &Session, uid: &str) {
    let list: Vec<Friend> = load(state).into_iter().filter(|f| f.user_id != uid).collect();
    save(state, list);
    state.friends.online.lock().remove(uid);
    session.send(ClientMsg::Watch { users: ids(state) });
    notify(app, state);
}

/// ID を指定して申請する(ランデブー経由)
pub fn request(state: &SharedApp, session: &Session, uid: &str) -> Result<()> {
    if !session.is_connected() {
        bail!("ランデブーに接続していません");
    }
    state.friends.requested.lock().insert(uid.to_string());
    session.send(ClientMsg::FriendRequest { to: uid.to_string() });
    Ok(())
}

/// 招待コードを使う(コードを発行した人に申請が届く)
pub fn use_invite(state: &SharedApp, session: &Session, code: &str) -> Result<()> {
    if !session.is_connected() {
        bail!("ランデブーに接続していません");
    }
    // 誰に届くかはまだ分からないので、承認が届いた相手を登録する(「*」は招待コード待ち)
    state.friends.requested.lock().insert("*".into());
    session.send(ClientMsg::UseInvite { code: code.to_string() });
    Ok(())
}

/// 会議の相手に、サーバーを使わずに申請する
pub fn offer_peer(state: &SharedApp, session: &Session, uid: &str) {
    state.friends.requested.lock().insert(uid.to_string());
    session.peer_send(uid, PeerMsg::FriendOffer { peer: state.me.lock().peer_info() });
}

/// 申請に答える
pub fn respond(app: &AppHandle, state: &SharedApp, session: &Session, uid: &str, accept: bool) -> Result<()> {
    let Some(req) = state.friends.pending.lock().remove(uid) else { bail!("申請がありません") };
    if accept {
        add(app, state, session, &req.peer)?;
    }
    match req.via.as_str() {
        "peer" if accept => session.peer_send(uid, PeerMsg::FriendAccept { peer: state.me.lock().peer_info() }),
        "peer" => {}
        _ => session.send(ClientMsg::FriendResponse { to: uid.to_string(), accept }),
    }
    notify(app, state);
    Ok(())
}

/// 友達を呼び出す(相手がオンラインのとき). 呼んだ側はそのルームに入る
pub fn call(session: &Session, uid: &str) -> Result<String> {
    let room = match session.room() {
        Some(r) => r,
        None => {
            let r = format!("call-{}", hex::encode(rand::random::<[u8; 4]>()));
            session.join(&r)?;
            r
        }
    };
    session.send(ClientMsg::Call { to: uid.to_string(), room: room.clone() });
    Ok(room)
}

/// 承認を待つ申請の数の上限(ランデブーや相手が送り続けても増え続けないように)
const MAX_PENDING: usize = 50;

/// 承認を待つ申請に入れる. 多すぎれば入れずに false
fn add_pending(state: &SharedApp, req: PendingRequest) -> bool {
    let mut g = state.friends.pending.lock();
    if g.len() >= MAX_PENDING && !g.contains_key(&req.peer.user_id) {
        tracing::warn!("友達申請が多すぎるので、{} からの申請を捨てます", req.peer.user_id);
        return false;
    }
    g.insert(req.peer.user_id.clone(), req);
    true
}

pub fn on_server(app: &AppHandle, state: &SharedApp, session: &Session, m: ServerMsg) {
    match m {
        ServerMsg::Presence { user_id, online } => {
            let mut g = state.friends.online.lock();
            if online {
                g.insert(user_id);
            } else {
                g.remove(&user_id);
            }
            drop(g);
            notify(app, state);
        }
        ServerMsg::Invite { code, expires_in_sec } => {
            let _ = app.emit("invite", serde_json::json!({ "code": code, "expires_in_sec": expires_in_sec }));
        }
        ServerMsg::FriendRequest { from } => {
            if !valid(&from) {
                return;
            }
            let from = from.limited();
            // すでに友達なら、そのまま承認する
            if ids(state).contains(&from.user_id) {
                session.send(ClientMsg::FriendResponse { to: from.user_id.clone(), accept: true });
                return;
            }
            if !add_pending(state, PendingRequest { peer: from.clone(), via: "server".into() }) {
                return;
            }
            let _ = app.emit("toast", format!("{} から友達申請が届きました", from.nickname));
            notify(app, state);
        }
        ServerMsg::FriendResponse { from, accept } => {
            let from = from.limited();
            let asked = {
                let mut g = state.friends.requested.lock();
                g.remove(&from.user_id) || g.remove("*")
            };
            if !asked {
                return;
            }
            if accept {
                if let Err(e) = add(app, state, session, &from) {
                    tracing::warn!("{e:#}");
                }
            } else {
                let _ = app.emit("toast", format!("{} は友達申請を断りました", from.nickname));
            }
        }
        ServerMsg::Call { from, room } => {
            let from = from.limited();
            let room = crate::text::prefix(&room, 64);
            let known = ids(state).contains(&from.user_id);
            let _ = app.emit("call", serde_json::json!({ "from": from, "room": room, "friend": known }));
        }
        _ => {}
    }
}

pub fn on_peer_msg(app: &AppHandle, state: &SharedApp, session: &Session, uid: &str, m: PeerMsg) {
    match m {
        PeerMsg::FriendOffer { peer } if peer.user_id == uid && valid(&peer) => {
            if ids(state).contains(&peer.user_id) {
                session.peer_send(uid, PeerMsg::FriendAccept { peer: state.me.lock().peer_info() });
                return;
            }
            if !add_pending(state, PendingRequest { peer: peer.clone(), via: "peer".into() }) {
                return;
            }
            let _ = app.emit("toast", format!("{} から友達申請が届きました", peer.nickname));
            notify(app, state);
        }
        PeerMsg::FriendAccept { peer } if peer.user_id == uid => {
            if state.friends.requested.lock().remove(uid)
                && let Err(e) = add(app, state, session, &peer)
            {
                tracing::warn!("{e:#}");
            }
        }
        _ => {}
    }
}
