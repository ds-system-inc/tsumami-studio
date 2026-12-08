//! 収録の回収(docs/05-recording.md の「収録の回収」).
//!
//! - 参加者: 全員の収録(相手が始めたもの)を止めたら、自分の収録のフォルダのファイルの一覧(`PeerMsg::RecordFiles`)を
//!   始めた人に送り、ファイルを送信待ちに入れる(files.rs. 切れても次につながったときに続きから)
//! - 始めた人: 収録ごとに、参加者ごとの「送り待ち・送信中・届いた・確認失敗・退出中」を集計する.
//!   全員の分がそろったら、設定がオンなら位置をそろえた書き出し(align.rs)を始める
//! - 一覧と設定はデータフォルダの `collect.json` に保存する
//!
//! 状態の集計([`phase`]・[`bytes`]・[`RateMeter`])は純粋な関数にしてある.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::Instant;

use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Emitter};
use tsumami_protocol::{PeerMsg, RecordFileInfo};

use crate::SharedApp;
use crate::session::Session;

/// 残しておく収録の数(始めた人・参加者それぞれ)
const KEEP: usize = 20;

// ---- 集計(純粋な部分) ----

/// ファイル 1 つの状態
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ItemState {
    /// まだ申し出がない
    NotStarted,
    /// 申し出たが相手とつながるのを待っている
    Waiting,
    Active,
    Done,
    /// SHA-256 が一致しなかった(送り直しの回数を超えた)
    Failed,
    /// 相手に断られた(ディスクの空きが足りないなど. 次につながったときに申し出直す)
    Rejected,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Item {
    pub size: u64,
    /// 送った・受け取ったバイト数
    pub done: u64,
    pub state: ItemState,
}

/// 参加者 1 人の分の状態
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Phase {
    /// 送り待ち(一覧が届いていない・まだ送り始めていない)
    Pending,
    Sending,
    /// 全部届いた
    Done,
    /// 確認失敗(内容が一致しない)
    Failed,
    /// 相手が退出中(次につながったら続きから)
    Away,
    /// 相手に断られた(次につながったら申し出直す)
    Rejected,
}

/// 参加者 1 人の状態. items はファイルの一覧が届いていなければ None
pub fn phase(items: Option<&[Item]>, connected: bool) -> Phase {
    let Some(items) = items else { return if connected { Phase::Pending } else { Phase::Away } };
    if items.iter().any(|i| i.state == ItemState::Failed) {
        Phase::Failed
    } else if items.iter().all(|i| i.state == ItemState::Done) {
        Phase::Done
    } else if !connected {
        Phase::Away
    } else if items.iter().any(|i| i.state == ItemState::Rejected) {
        Phase::Rejected
    } else if items.iter().any(|i| i.state == ItemState::Active) {
        Phase::Sending
    } else {
        Phase::Pending
    }
}

/// 全体の大きさと、送った・受け取った大きさ
pub fn bytes(items: &[Item]) -> (u64, u64) {
    // 大きさは相手が知らせたものなので、足し算で溢れないように
    items.iter().fold((0u64, 0u64), |(t, d), i| {
        let done = if i.state == ItemState::Done { i.size } else { i.done.min(i.size) };
        (t.saturating_add(i.size), d.saturating_add(done))
    })
}

/// 残り時間の目安(秒). 速さが分からなければ None
pub fn eta(total: u64, done: u64, bps: f64) -> Option<f64> {
    (bps > 1.0 && total > done).then(|| (total - done) as f64 / bps)
}

/// 送る速さ(バイト/秒). 0.5 秒以上あけて測り、なめらかにする
#[derive(Debug, Default, Clone)]
pub struct RateMeter {
    last: Option<(f64, u64)>,
    bps: f64,
}

impl RateMeter {
    /// t は秒、done はそれまでのバイト数. 今の速さを返す
    pub fn update(&mut self, t: f64, done: u64) -> f64 {
        match self.last {
            Some((_, d0)) if done < d0 => {
                // 最初から送り直した
                self.last = Some((t, done));
                self.bps = 0.0;
            }
            Some((t0, d0)) if t - t0 >= 0.5 => {
                let now = (done - d0) as f64 / (t - t0);
                self.bps = if self.bps == 0.0 { now } else { self.bps * 0.7 + now * 0.3 };
                self.last = Some((t, done));
            }
            Some(_) => {}
            None => self.last = Some((t, done)),
        }
        self.bps
    }
}

// ---- 保存する一覧 ----

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Participant {
    uid: String,
    nickname: String,
    /// 送られてくるファイルの一覧(届いていなければ None)
    files: Option<Vec<RecordFileInfo>>,
}

/// 自分が始めた収録(集める側)
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Collection {
    session: String,
    dir: PathBuf,
    participants: Vec<Participant>,
    /// 書き出したフォルダ(自動の書き出しを 1 回だけにする)
    exported: Option<String>,
}

/// 相手が始めた収録(送る側)
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Outgoing {
    session: String,
    dir: PathBuf,
    uid: String,
    nickname: String,
    files: Vec<RecordFileInfo>,
}

#[derive(Debug, Serialize, Deserialize)]
struct Saved {
    /// 全員の分がそろったら自動で書き出す
    auto_export: bool,
    collections: Vec<Collection>,
    outgoing: Vec<Outgoing>,
}

impl Default for Saved {
    fn default() -> Self {
        Saved { auto_export: true, collections: vec![], outgoing: vec![] }
    }
}

#[derive(Default)]
pub struct Collect {
    saved: Mutex<Option<Saved>>,
    /// (収録の ID, 相手) ごとの速さ
    rates: Mutex<HashMap<(String, String), RateMeter>>,
    /// 書き出し中の収録
    exporting: Mutex<HashSet<String>>,
    base: Mutex<Option<Instant>>,
}

fn store_path(state: &SharedApp) -> PathBuf {
    state.me.lock().dir.join("collect.json")
}

/// 一覧を読んで(まだなら読み込んで)f を呼ぶ. changed が true を返したら保存する
fn with<R>(state: &SharedApp, f: impl FnOnce(&mut Saved) -> (R, bool)) -> R {
    let path = store_path(state);
    let mut g = state.files.collect.saved.lock();
    let saved = g.get_or_insert_with(|| crate::json_file::load(&path).unwrap_or_default());
    let (r, changed) = f(saved);
    if changed {
        crate::json_file::save_or_warn(&path, saved, "収録の回収の一覧");
    }
    r
}

/// 収録のフォルダのファイル(送る名前は収録全体のフォルダからの相対パス、`/` 区切り). session.json を先頭に
fn folder_files(root: &Path, dir: &Path) -> Vec<(PathBuf, RecordFileInfo)> {
    let mut v: Vec<(PathBuf, RecordFileInfo)> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|f| {
            let p = f.path();
            let meta = f.metadata().ok().filter(|m| m.is_file())?;
            if p.extension().is_some_and(|e| e == "part" || e == "tmp") {
                return None;
            }
            let rel = p.strip_prefix(root).ok()?;
            let name = rel.iter().map(|c| c.to_string_lossy()).collect::<Vec<_>>().join("/");
            Some((p.clone(), RecordFileInfo { name, size: meta.len() }))
        })
        .collect();
    v.sort_by_key(|(p, f)| (!p.ends_with("session.json"), f.name.clone()));
    v
}

// ---- 始めた人 ----

/// 全員の収録を始めたとき: 集める収録として覚える. 参加者は誘いに応じた人([`add_participant`])
pub fn on_started(state: &SharedApp, id: &str, dir: &Path) {
    with(state, |s| {
        s.collections.retain(|c| c.session != id);
        s.collections.push(Collection { session: id.into(), dir: dir.into(), participants: vec![], exported: None });
        let n = s.collections.len();
        if n > KEEP {
            s.collections.drain(..n - KEEP);
        }
        ((), true)
    });
}

/// 誘いに応じた人を、集める相手に足す. 新しく足したかを返す
pub fn add_participant(state: &SharedApp, id: &str, uid: &str, nickname: &str) -> bool {
    with(state, |s| {
        let Some(c) = s.collections.iter_mut().find(|c| c.session == id) else { return (false, false) };
        if c.participants.iter().any(|p| p.uid == uid) {
            return (false, false);
        }
        c.participants.push(Participant { uid: uid.into(), nickname: nickname.into(), files: None });
        (true, true)
    })
}

/// 参加者 uid のうち、ファイルの一覧がまだ届いていない収録
pub fn awaiting(state: &SharedApp, uid: &str) -> Vec<String> {
    with(state, |s| {
        let v = s
            .collections
            .iter()
            .filter(|c| c.participants.iter().any(|p| p.uid == uid && p.files.is_none()))
            .map(|c| c.session.clone())
            .collect();
        (v, false)
    })
}

/// 参加者からファイルの一覧が届いた. 収録の途中で抜けて入り直した人は、収録のフォルダごとに届くので合わせる
pub fn on_files(
    app: &AppHandle,
    state: &SharedApp,
    session: &Session,
    uid: &str,
    id: &str,
    files: Vec<RecordFileInfo>,
) {
    let nickname = session.peer_info(uid).map(|p| p.nickname).unwrap_or_else(|| uid.to_string());
    // 受け取る側で置けない名前は数えない(届かないので)
    let files: Vec<RecordFileInfo> =
        files.into_iter().filter(|f| crate::files::received_target(state, uid, &nickname, &f.name).is_some()).collect();
    let known = with(state, |s| {
        let Some(c) = s.collections.iter_mut().find(|c| c.session == id) else { return (false, false) };
        match c.participants.iter_mut().find(|p| p.uid == uid) {
            Some(p) => {
                p.nickname = nickname.clone();
                let mut all = p.files.take().unwrap_or_default();
                all.retain(|f| !files.iter().any(|n| n.name == f.name));
                all.extend(files);
                all.truncate(tsumami_protocol::MAX_RECORD_FILES * 4);
                p.files = Some(all);
            }
            None => {
                c.participants.push(Participant { uid: uid.into(), nickname: nickname.clone(), files: Some(files) })
            }
        }
        (true, true)
    });
    if known {
        tracing::info!("collect: {nickname} から収録 {id} のファイルの一覧が届きました");
        check(app, state);
    }
}

/// 参加者を待たない(収録していなかった人など)
pub fn skip(state: &SharedApp, id: &str, uid: &str) {
    with(state, |s| {
        if let Some(c) = s.collections.iter_mut().find(|c| c.session == id) {
            c.participants.retain(|p| p.uid != uid);
        }
        ((), true)
    });
}

pub fn set_auto_export(state: &SharedApp, on: bool) {
    with(state, |s| {
        s.auto_export = on;
        ((), true)
    });
}

/// 始めた人の側: 参加者 p のファイルの状態(一覧が届いていなければ None)
fn host_items(state: &SharedApp, transfers: &[crate::files::Transfer], p: &Participant) -> Option<Vec<Item>> {
    let files = p.files.as_ref()?;
    Some(
        files
            .iter()
            .map(|f| {
                let t = transfers.iter().find(|t| t.direction == "receive" && t.uid == p.uid && t.name == f.name);
                let on_disk = crate::files::received_target(state, &p.uid, &p.nickname, &f.name)
                    .and_then(|t| std::fs::metadata(t).ok())
                    .is_some_and(|m| m.len() == f.size);
                let (state, done) = match t {
                    _ if on_disk => (ItemState::Done, f.size),
                    Some(t) => (item_state(&t.state), t.done),
                    None => (ItemState::NotStarted, 0),
                };
                Item { size: f.size, done, state }
            })
            .collect(),
    )
}

fn item_state(s: &str) -> ItemState {
    match s {
        "active" => ItemState::Active,
        "done" => ItemState::Done,
        "failed" => ItemState::Failed,
        "rejected" => ItemState::Rejected,
        _ => ItemState::Waiting,
    }
}

/// 全員の分がそろった収録があれば(設定がオンなら)書き出しを始める
pub fn check(app: &AppHandle, state: &SharedApp) {
    let transfers = crate::files::transfers(state);
    let ready: Vec<(String, PathBuf)> = with(state, |s| {
        if !s.auto_export {
            return (vec![], false);
        }
        let v = s
            .collections
            .iter()
            .filter(|c| c.exported.is_none() && !c.participants.is_empty())
            .filter(|c| {
                c.participants.iter().all(|p| {
                    let items = host_items(state, &transfers, p);
                    phase(items.as_deref(), true) == Phase::Done
                })
            })
            .map(|c| (c.session.clone(), c.dir.clone()))
            .collect();
        (v, false)
    });
    for (id, dir) in ready {
        if !state.files.collect.exporting.lock().insert(id.clone()) {
            continue;
        }
        let (app, state) = (app.clone(), state.clone());
        std::thread::spawn(move || {
            tracing::info!("collect: 収録 {id} は全員の分がそろったので書き出します");
            let _ = app.emit("toast", "全員の収録がそろったので、位置をそろえて書き出しています".to_string());
            let r = crate::align::export(&crate::recording::root(&state), &dir);
            let out = match &r {
                Ok(p) => p.display().to_string(),
                // 失敗しても繰り返さない(手で「そろえて書き出す」を押せる)
                Err(_) => String::new(),
            };
            with(&state, |s| {
                if let Some(c) = s.collections.iter_mut().find(|c| c.session == id) {
                    c.exported = Some(out.clone());
                }
                ((), true)
            });
            state.files.collect.exporting.lock().remove(&id);
            match r {
                Ok(_) => {
                    let _ = app.emit("collect_exported", serde_json::json!({ "session": id, "dir": out }));
                    let _ = app.emit("recordings_changed", ());
                }
                Err(e) => {
                    tracing::warn!("collect: 書き出しに失敗しました: {e:#}");
                    let _ = app.emit("toast", format!("自動の書き出しに失敗しました: {e:#}"));
                }
            }
        });
    }
}

// ---- 参加者 ----

/// 収録を止めたとき: 相手が始めた収録なら、ファイルの一覧を送り、ファイルを始めた人への送信待ちに入れる
pub fn on_stopped(app: &AppHandle, state: &SharedApp, session: &Session, dir: &Path) {
    let Some(meta) = crate::json_file::load::<crate::recording::SessionMeta>(&dir.join("session.json")) else {
        return;
    };
    let me = state.me.lock().identity.user_id();
    if meta.initiator == me {
        return;
    }
    let root = crate::recording::root(state);
    let files = folder_files(&root, dir);
    if files.is_empty() {
        return;
    }
    let uid = meta.initiator.clone();
    let nickname = session.peer_info(&uid).map(|p| p.nickname).unwrap_or_else(|| crate::text::prefix(&uid, 12).into());
    let infos: Vec<RecordFileInfo> = files.iter().map(|(_, f)| f.clone()).collect();
    with(state, |s| {
        // 収録の途中で抜けて入り直したら、同じ収録でもフォルダごとに送る
        s.outgoing.retain(|o| !(o.session == meta.session && o.dir == dir));
        s.outgoing.push(Outgoing {
            session: meta.session.clone(),
            dir: dir.into(),
            uid: uid.clone(),
            nickname: nickname.clone(),
            files: infos.clone(),
        });
        let n = s.outgoing.len();
        if n > KEEP {
            s.outgoing.drain(..n - KEEP);
        }
        ((), true)
    });
    session.peer_send(&uid, PeerMsg::RecordFiles { session: meta.session.clone(), files: infos });
    tracing::info!("collect: 収録 {} の {} ファイルを {nickname} に送ります", meta.session, files.len());
    let (app, state, session) = (app.clone(), state.clone(), session.clone());
    // SHA-256 の計算に時間がかかるので、別のスレッドで
    std::thread::spawn(move || {
        for (path, f) in files {
            if let Err(e) = crate::files::send(&app, &state, &session, &uid, path, f.name.clone()) {
                tracing::warn!("collect: {} を送信待ちに入れられません: {e:#}", f.name);
            }
        }
    });
}

/// 参加者の側: 送る分の状態
fn sender_items(state: &SharedApp, transfers: &[crate::files::Transfer], o: &Outgoing) -> Vec<Item> {
    let outbox = crate::files::outbox_for(state, &o.uid);
    o.files
        .iter()
        .map(|f| match outbox.iter().find(|(n, ..)| *n == f.name) {
            Some((_, size, sent, id)) => {
                let st = transfers.iter().find(|t| t.id == *id).map(|t| item_state(&t.state));
                let state = match st {
                    Some(s @ (ItemState::Active | ItemState::Rejected)) => s,
                    _ => ItemState::Waiting,
                };
                let done = transfers.iter().find(|t| t.id == *id).map(|t| t.done).unwrap_or(*sent);
                Item { size: *size, done, state }
            }
            // 送信待ちにない: 届いた(確認済み)か、送り直しの回数を超えて諦めた
            None => {
                let failed = transfers
                    .iter()
                    .any(|t| t.direction == "send" && t.uid == o.uid && t.name == f.name && t.state == "failed");
                let state = if failed { ItemState::Failed } else { ItemState::Done };
                Item { size: f.size, done: f.size, state }
            }
        })
        .collect()
}

/// 相手とつながったら、送り終えていない収録のファイルの一覧を送り直す(相手が受け取っていないかもしれないため)
pub fn on_peer_connected(state: &SharedApp, session: &Session, uid: &str) {
    let transfers = crate::files::transfers(state);
    let pending: Vec<(String, Vec<RecordFileInfo>)> = with(state, |s| {
        let v = s
            .outgoing
            .iter()
            .filter(|o| o.uid == uid)
            .filter(|o| phase(Some(&sender_items(state, &transfers, o)), true) != Phase::Done)
            .map(|o| (o.session.clone(), o.files.clone()))
            .collect();
        (v, false)
    });
    for (id, files) in pending {
        session.peer_send(uid, PeerMsg::RecordFiles { session: id, files });
    }
}

// ---- UI ----

#[derive(Debug, Clone, Serialize)]
pub struct PeerView {
    pub uid: String,
    pub nickname: String,
    pub phase: Phase,
    pub total: u64,
    pub done: u64,
    /// バイト/秒
    pub bps: f64,
    /// 残り時間の目安(秒)
    pub eta_s: Option<f64>,
}

#[derive(Debug, Clone, Serialize)]
pub struct CollectView {
    pub session: String,
    /// 収録のフォルダの名前
    pub name: String,
    pub dir: String,
    /// `host`(集める側)/ `sender`(送る側. peers は始めた人 1 人で、自分の分の送り具合)
    pub role: String,
    pub exported: Option<String>,
    pub exporting: bool,
    pub peers: Vec<PeerView>,
}

#[derive(Debug, Clone, Serialize)]
pub struct CollectStatus {
    pub auto_export: bool,
    /// 新しい順
    pub items: Vec<CollectView>,
}

pub fn status(app: &AppHandle, state: &SharedApp, session: &Session) -> CollectStatus {
    // アプリを再起動したあとなど、そろっていて書き出していないものがあれば書き出す
    check(app, state);
    let transfers = crate::files::transfers(state);
    let connected: HashSet<String> = session.connected_peers().into_iter().map(|p| p.user_id).collect();
    let t = state.files.collect.base.lock().get_or_insert_with(Instant::now).elapsed().as_secs_f64();
    let exporting = state.files.collect.exporting.lock().clone();
    let mut rates = state.files.collect.rates.lock();
    let mut view = |id: &str, uid: &str, nickname: &str, items: Option<Vec<Item>>| {
        let ph = phase(items.as_deref(), connected.contains(uid));
        let (total, done) = items.as_deref().map(bytes).unwrap_or((0, 0));
        let bps = rates.entry((id.to_string(), uid.to_string())).or_default().update(t, done);
        let bps = if ph == Phase::Sending { bps } else { 0.0 };
        PeerView {
            uid: uid.into(),
            nickname: nickname.into(),
            phase: ph,
            total,
            done,
            bps,
            eta_s: if ph == Phase::Sending { eta(total, done, bps) } else { None },
        }
    };
    let folder = |d: &Path| d.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    with(state, |s| {
        let mut items: Vec<CollectView> = vec![];
        // 誰も応じなかった収録は出さない
        for c in s.collections.iter().filter(|c| !c.participants.is_empty()) {
            items.push(CollectView {
                session: c.session.clone(),
                name: folder(&c.dir),
                dir: c.dir.display().to_string(),
                role: "host".into(),
                exported: c.exported.clone().filter(|e| !e.is_empty()),
                exporting: exporting.contains(&c.session),
                peers: c
                    .participants
                    .iter()
                    .map(|p| view(&c.session, &p.uid, &p.nickname, host_items(state, &transfers, p)))
                    .collect(),
            });
        }
        for o in &s.outgoing {
            let peer = view(&o.session, &o.uid, &o.nickname, Some(sender_items(state, &transfers, o)));
            items.push(CollectView {
                session: o.session.clone(),
                name: folder(&o.dir),
                dir: o.dir.display().to_string(),
                role: "sender".into(),
                exported: None,
                exporting: false,
                peers: vec![peer],
            });
        }
        // フォルダの名前は日時で始まるので、名前の逆順 = 新しい順
        items.sort_by(|a, b| b.name.cmp(&a.name));
        (CollectStatus { auto_export: s.auto_export, items }, false)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn it(size: u64, done: u64, state: ItemState) -> Item {
        Item { size, done, state }
    }

    #[test]
    fn 参加者の状態() {
        use ItemState::*;
        // 一覧が届いていない
        assert_eq!(phase(None, true), Phase::Pending);
        assert_eq!(phase(None, false), Phase::Away);
        // 送信中・送り待ち・退出中
        let v = [it(100, 40, Active), it(50, 0, NotStarted)];
        assert_eq!(phase(Some(&v), true), Phase::Sending);
        assert_eq!(phase(Some(&v), false), Phase::Away);
        let v = [it(100, 40, Waiting), it(50, 0, NotStarted)];
        assert_eq!(phase(Some(&v), true), Phase::Pending);
        // 全部届いた(切れていても届いたまま)
        let v = [it(100, 100, Done), it(50, 0, Done)];
        assert_eq!(phase(Some(&v), false), Phase::Done);
        assert_eq!(phase(Some(&[]), true), Phase::Done);
        // 1 つでも確認失敗なら失敗
        let v = [it(100, 100, Done), it(50, 50, Failed)];
        assert_eq!(phase(Some(&v), true), Phase::Failed);
        // 断られたものがあれば、送信中より先に知らせる. 退出中なら退出中
        let v = [it(100, 40, Active), it(50, 0, Rejected)];
        assert_eq!(phase(Some(&v), true), Phase::Rejected);
        assert_eq!(phase(Some(&v), false), Phase::Away);
    }

    #[test]
    fn 大きさと残り時間() {
        use ItemState::*;
        // 届いたものは done が古くても大きさを数える. 大きさを超えた分は数えない
        let v = [it(100, 0, Done), it(50, 20, Active), it(30, 99, Waiting)];
        assert_eq!(bytes(&v), (180, 150));
        assert_eq!(eta(180, 150, 10.0), Some(3.0));
        assert_eq!(eta(180, 150, 0.0), None);
        assert_eq!(eta(180, 180, 10.0), None);
        // 偽の大きさでも溢れない
        let v = [it(u64::MAX, 0, Done), it(u64::MAX, 5, Active)];
        assert_eq!(bytes(&v), (u64::MAX, u64::MAX));
    }

    #[test]
    fn 速さ() {
        let mut r = RateMeter::default();
        assert_eq!(r.update(0.0, 0), 0.0);
        // 0.5 秒たつまでは測らない
        assert_eq!(r.update(0.2, 100), 0.0);
        assert_eq!(r.update(1.0, 1000), 1000.0);
        // なめらかにする: 0.7 × 1000 + 0.3 × 2000
        assert!((r.update(2.0, 3000) - 1300.0).abs() < 1e-9);
        // 最初から送り直したら測り直す
        assert_eq!(r.update(2.5, 0), 0.0);
        assert_eq!(r.update(3.5, 500), 500.0);
    }

    #[test]
    fn 保存形式() {
        // 自動の書き出しは既定でオン
        let s: Saved = serde_json::from_value(serde_json::to_value(Saved::default()).unwrap()).unwrap();
        assert!(s.auto_export && s.collections.is_empty());
        // 一覧・書き出したフォルダが届いていなければ None
        let c: Collection =
            serde_json::from_str(r#"{"session":"a","dir":"/x","participants":[{"uid":"u","nickname":"n"}]}"#).unwrap();
        assert!(c.participants[0].files.is_none() && c.exported.is_none());
    }
}
