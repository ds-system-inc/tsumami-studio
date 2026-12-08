//! 録音・録画ファイルの送受信(docs/05-recording.md).
//!
//! 1. 送る側: 送信待ちの一覧に入れて、`FileOffer`(転送 ID・名前・大きさ・SHA-256)を送る
//! 2. 受ける側: 途中まで受け取った `.part` があれば、その続きの位置を `FileAccept` で返す(再開)
//! 3. 送る側: ファイル用の DataChannel に [転送 ID 16 バイト][位置 8 バイト][データ] を順に送る. 最後に `FileDone`
//! 4. 受ける側: SHA-256 を確かめて `.part` を本来の名前にし、`FileResult` で結果を返す
//! 5. 送る側: 一致したら送信待ちの一覧から消す. 一致しなければ最初から送り直す
//!
//! 送信待ちの一覧(送る側)と、途中まで受け取ったファイルの一覧(受ける側)はデータフォルダの
//! `transfers.json` に保存する. 相手が退出したり接続が切れたりしたら、次にその相手(同じユーザー ID)と
//! つながったときに、同じ転送 ID で申し出て続きから送る. アプリを再起動しても続けられる.
//!
//! 受け取ったデータの書き込みと、受け取り終えたときの SHA-256 の確認は、ファイルごとの別のスレッドで行う
//! (相手からの出来事は 1 つのタスクで順に処理しているので、映像・音声・チャットを止めないように).
//!
//! 送る速さは、相手との接続が帯域推定・往復時間に合わせて決める(`tsumami_transport::pacer`. 映像・音声を優先する).
//! ここでは、まだ書けていないデータ(`Session::binary_backlog`)が `MAX_BACKLOG` を超えないように読み進めるだけ.

use std::collections::HashMap;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tauri::{AppHandle, Emitter};
use tsumami_protocol::PeerMsg;

use crate::SharedApp;
use crate::session::Session;

/// 1 つのメッセージのデータの大きさ. 書くたびに SCTP がまとめて送るので、大きいと回線の待ち行列が一時的に伸びる
const CHUNK: usize = 4 * 1024;
/// 接続に渡して、まだ書けていないデータの上限(これを超えたら読むのを待つ)
const MAX_BACKLOG: usize = 256 * 1024;
/// 内容が一致しなかったときに送り直す回数
const MAX_RETRY: u32 = 3;
/// 1 人の相手から同時に受け取るファイルの数の上限(開いたままのファイル・一覧が増え続けないように)
const MAX_INCOMING: usize = 64;
/// 受け取るファイルの名前(相対パス)の長さの上限(バイト)
const MAX_NAME: usize = 512;
/// 受け取ったあとにもディスクに残す空き容量. これを割り込むファイルは受け取らない
const KEEP_FREE: u64 = 5 * 1024 * 1024 * 1024;
/// 書き込みのスレッドに渡して、まだ書けていないデータの数(CHUNK ごと). 超えたら受け取りを待つ
const WRITE_QUEUE: usize = 1024;

/// 受け取ったデータを書くスレッド. 送り側を閉じると、書き終えて結果を返す
struct Writer {
    tx: std::sync::mpsc::SyncSender<Vec<u8>>,
    thread: std::thread::JoinHandle<std::io::Result<()>>,
}

impl Writer {
    /// file に順に書く. データは [転送 ID 16 バイト][位置 8 バイト][データ] のまま受け取る
    fn spawn(file: std::fs::File) -> std::io::Result<Writer> {
        let (tx, rx) = std::sync::mpsc::sync_channel::<Vec<u8>>(WRITE_QUEUE);
        let thread = std::thread::Builder::new().name("file-write".into()).spawn(move || {
            let mut w = std::io::BufWriter::with_capacity(1 << 20, file);
            for b in rx {
                w.write_all(&b[24..])?;
            }
            w.flush()
        })?;
        Ok(Writer { tx, thread })
    }

    /// 書き終えるのを待つ
    fn finish(self) -> std::io::Result<()> {
        drop(self.tx);
        self.thread.join().unwrap_or_else(|_| Err(std::io::Error::other("書き込みのスレッドが止まりました")))
    }
}

/// 相手が付けた名前(`/` 区切りの相対パス)を、受け取る側の相対パスにする.
/// 各部分は英数字・`-`・`_`・`.` だけにし(Windows のドライブ・`..`・予約された文字を使わせない)、`.` で始まる部分は `_` にする
fn received_path(name: &str) -> Option<PathBuf> {
    if name.len() > MAX_NAME {
        return None;
    }
    let parts: Vec<String> = name
        .split(['/', '\\'])
        .filter(|s| !s.is_empty() && *s != "." && *s != "..")
        .map(|s| {
            let s: String = s.chars().map(|c| if c.is_alphanumeric() || "-_.".contains(c) { c } else { '_' }).collect();
            crate::text::not_reserved(match s.strip_prefix('.') {
                Some(rest) => format!("_{rest}"),
                None => s,
            })
        })
        .collect();
    (!parts.is_empty()).then(|| parts.iter().collect())
}

/// 受け取ったファイルを置く、相手ごとのフォルダの名前
fn peer_folder(nickname: &str, uid: &str) -> String {
    let id: String = uid.strip_prefix("tsm_").unwrap_or(uid).chars().take(8).collect();
    crate::text::safe_name(&format!("{nickname}-{id}"))
}

/// 相手(uid、名前 nickname)から受け取るファイル name の置き場所. 名前が不正なら None
pub fn received_target(state: &SharedApp, uid: &str, nickname: &str, name: &str) -> Option<PathBuf> {
    let rel = received_path(name)?;
    Some(crate::recording::root(state).join("received").join(peer_folder(nickname, uid)).join(rel))
}

/// 送信待ちのうち相手 uid へのもの(名前・大きさ・送った位置・転送 ID)
pub fn outbox_for(state: &SharedApp, uid: &str) -> Vec<(String, u64, u64, String)> {
    let saved = state.files.saved.lock();
    saved.outbox.iter().filter(|e| e.uid == uid).map(|e| (e.name.clone(), e.size, e.sent, e.id.clone())).collect()
}

/// 送信待ち(送る側). 相手が受け取って SHA-256 が一致するまで残す
#[derive(Debug, Clone, Serialize, Deserialize)]
struct OutEntry {
    /// 転送 ID(再開しても変えない)
    id: String,
    uid: String,
    /// 相手の名前(表示用)
    peer: String,
    path: PathBuf,
    /// 受け取る側での置き場所(相対パス)
    name: String,
    size: u64,
    sha256: String,
    /// どこまで送ったか(相手が最後に返した続きの位置か、その後に送った位置)
    sent: u64,
    failures: u32,
    /// 送っているスレッドの世代. 再開したら古いスレッドを止める
    #[serde(skip)]
    generation: u64,
}

/// 途中まで受け取ったファイル(受ける側)
#[derive(Debug, Clone, Serialize, Deserialize)]
struct InEntry {
    uid: String,
    name: String,
    size: u64,
    sha256: String,
    part: PathBuf,
    target: PathBuf,
}

#[derive(Default, Serialize, Deserialize)]
struct Saved {
    outbox: Vec<OutEntry>,
    inbox: Vec<InEntry>,
}

struct Incoming {
    uid: String,
    part: PathBuf,
    target: PathBuf,
    size: u64,
    sha256: String,
    from: String,
    name: String,
    received: u64,
    writer: Writer,
    last_emit: Instant,
    /// 「送り終えた」がデータより先に届いた(制御用とファイル用の DataChannel の間では順番が保証されない)
    done_received: bool,
}

#[derive(Default)]
pub struct Files {
    saved: Mutex<Saved>,
    /// 申し出を 1 つずつ受ける(同じファイルを同時に開かないように)
    offering: Mutex<()>,
    inc: Mutex<HashMap<String, Incoming>>,
    progress: Mutex<HashMap<String, Transfer>>,
    generation: AtomicU64,
    /// 収録の回収(collect.rs)
    pub collect: crate::collect::Collect,
}

#[derive(Debug, Clone, Serialize)]
pub struct Transfer {
    pub id: String,
    pub name: String,
    pub peer: String,
    /// 相手のユーザー ID
    pub uid: String,
    /// `send` / `receive`
    pub direction: String,
    pub size: u64,
    pub done: u64,
    /// `active` / `waiting`(相手とつながるのを待っている)/ `done` / `failed`
    pub state: String,
}

fn emit(app: &AppHandle, state: &SharedApp) {
    let list: Vec<Transfer> = state.files.progress.lock().values().cloned().collect();
    let _ = app.emit("transfers", list);
}

fn set_progress(app: &AppHandle, state: &SharedApp, t: Transfer) {
    state.files.progress.lock().insert(t.id.clone(), t);
    emit(app, state);
}

fn update_progress(app: &AppHandle, state: &SharedApp, id: &str, done: Option<u64>, st: Option<&str>) {
    if let Some(t) = state.files.progress.lock().get_mut(id) {
        if let Some(d) = done {
            t.done = d;
        }
        if let Some(s) = st {
            t.state = s.into();
        }
    }
    emit(app, state);
}

fn out_progress(e: &OutEntry, st: &str) -> Transfer {
    Transfer {
        id: e.id.clone(),
        name: e.name.clone(),
        peer: e.peer.clone(),
        uid: e.uid.clone(),
        direction: "send".into(),
        size: e.size,
        done: e.sent,
        state: st.into(),
    }
}

fn store_path(state: &SharedApp) -> PathBuf {
    state.me.lock().dir.join("transfers.json")
}

/// 送信待ちと途中まで受け取ったファイルの一覧を保存する
fn save(state: &SharedApp) {
    let path = store_path(state);
    // 書いている間は一覧をロックしておく(同時に保存すると一時ファイルを取り合う)
    let saved = state.files.saved.lock();
    crate::json_file::save_or_warn(&path, &*saved, "送信待ちの一覧");
}

/// 起動時に、保存した送信待ちの一覧を読む
pub fn restore(state: &SharedApp) {
    let Ok(b) = std::fs::read(store_path(state)) else { return };
    let mut saved: Saved = match serde_json::from_slice(&b) {
        Ok(s) => s,
        Err(e) => {
            tracing::warn!("送信待ちの一覧を読めません: {e:#}");
            return;
        }
    };
    // 送るファイルがなくなっていたら諦める
    saved.outbox.retain(|e| e.path.exists());
    let mut p = state.files.progress.lock();
    for e in &saved.outbox {
        p.insert(e.id.clone(), out_progress(e, "waiting"));
    }
    drop(p);
    if !saved.outbox.is_empty() {
        tracing::info!("送信待ちのファイル: {} 件", saved.outbox.len());
    }
    *state.files.saved.lock() = saved;
}

fn sha256_file(path: &Path) -> Result<String> {
    let mut f = std::fs::File::open(path)?;
    let mut h = Sha256::new();
    let mut buf = vec![0u8; 1 << 16];
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
    }
    Ok(hex::encode(h.finalize()))
}

/// ファイルを相手に送る(送信待ちの一覧に入れ、つながっていれば申し出る). name は受け取る側での置き場所(相対パス)
pub fn send(
    app: &AppHandle,
    state: &SharedApp,
    session: &Session,
    uid: &str,
    path: PathBuf,
    name: String,
) -> Result<()> {
    let size = std::fs::metadata(&path).context("ファイルがありません")?.len();
    let sha256 = sha256_file(&path)?;
    let peer = session.peer_info(uid).map(|p| p.nickname).unwrap_or_else(|| uid.to_string());
    let entry = {
        let mut s = state.files.saved.lock();
        // 同じ相手に同じファイルを送っている途中なら、それを続ける
        match s.outbox.iter().position(|e| e.uid == uid && e.name == name) {
            Some(i) if s.outbox[i].sha256 == sha256 => s.outbox[i].clone(),
            found => {
                if let Some(i) = found {
                    s.outbox.remove(i);
                }
                let e = OutEntry {
                    id: hex::encode(rand::random::<[u8; 16]>()),
                    uid: uid.to_string(),
                    peer,
                    path,
                    name,
                    size,
                    sha256,
                    sent: 0,
                    failures: 0,
                    generation: 0,
                };
                s.outbox.push(e.clone());
                e
            }
        }
    };
    save(state);
    set_progress(app, state, out_progress(&entry, "waiting"));
    if session.is_peer_connected(uid) {
        offer(app, state, session, &entry);
    }
    Ok(())
}

fn offer(app: &AppHandle, state: &SharedApp, session: &Session, e: &OutEntry) {
    tracing::debug!("files: 申し出 {} ({} バイト) → {}", e.name, e.size, e.uid);
    update_progress(app, state, &e.id, None, Some("active"));
    session.peer_send(
        &e.uid,
        PeerMsg::FileOffer { transfer: e.id.clone(), name: e.name.clone(), size: e.size, sha256: e.sha256.clone() },
    );
}

/// 相手とつながったら、その相手への送信待ちを続きから送る
pub fn on_peer_connected(state: &SharedApp, session: &Session, uid: &str) {
    let pending: Vec<OutEntry> = state.files.saved.lock().outbox.iter().filter(|e| e.uid == uid).cloned().collect();
    if pending.is_empty() {
        return;
    }
    tracing::info!("files: {uid} への送信待ち {} 件を続けます", pending.len());
    let (state, session, uid) = (state.clone(), session.clone(), uid.to_string());
    std::thread::spawn(move || {
        // 相手の準備(チャネルの一覧など)が済むのを少し待つ
        std::thread::sleep(Duration::from_secs(1));
        // 収録の回収: 送り終えていない収録のファイルの一覧を送り直す
        crate::collect::on_peer_connected(&state, &session, &uid);
        let app = session.app().clone();
        for mut e in pending {
            if let Some(info) = session.peer_info(&e.uid) {
                e.peer = info.nickname;
            }
            offer(&app, &state, &session, &e);
        }
    });
}

pub fn on_msg(app: &AppHandle, state: &SharedApp, session: &Session, uid: &str, m: PeerMsg) {
    let r = match m {
        PeerMsg::FileOffer { transfer, name, size, sha256 } => {
            // 受け取り済みの確認(SHA-256)・ファイルを開く・空き容量を読むので、別のスレッドで
            let (app, state, session, uid) = (app.clone(), state.clone(), session.clone(), uid.to_string());
            std::thread::spawn(move || {
                let _g = state.files.offering.lock();
                // 受け取れなければ、理由を送る側に返す(送る側が待ち続けないように)
                if let Err(e) = on_offer(&app, &state, &session, &uid, transfer.clone(), name, size, sha256) {
                    session.peer_send(&uid, PeerMsg::FileReject { transfer, reason: format!("{e:#}") });
                    tracing::warn!("ファイルの送受信: {e:#}");
                    let _ = app.emit("toast", format!("ファイルの送受信に失敗しました: {e:#}"));
                }
            });
            Ok(())
        }
        PeerMsg::FileReject { transfer, reason } => {
            on_reject(app, state, session, uid, &transfer, &reason);
            Ok(())
        }
        PeerMsg::FileAccept { transfer, offset } => on_accept(app, state, session, uid, transfer, offset),
        PeerMsg::FileDone { transfer } => on_done(app, state, session, uid, transfer),
        PeerMsg::FileResult { transfer, ok } => on_result(app, state, session, uid, transfer, ok),
        _ => Ok(()),
    };
    if let Err(e) = r {
        tracing::warn!("ファイルの送受信: {e:#}");
        let _ = app.emit("toast", format!("ファイルの送受信に失敗しました: {e:#}"));
    }
}

/// 相手が申し出を断った: 送信待ちの一覧には残し(次につながったときに申し出直す)、理由を知らせる
fn on_reject(app: &AppHandle, state: &SharedApp, session: &Session, uid: &str, transfer: &str, reason: &str) {
    let Some(name) =
        state.files.saved.lock().outbox.iter().find(|e| e.id == transfer && e.uid == uid).map(|e| e.name.clone())
    else {
        return;
    };
    let peer = session.peer_info(uid).map(|p| p.nickname).unwrap_or_else(|| uid.to_string());
    // 相手の文(長さは受け取ったときに限ってある)から制御文字を除く
    let reason: String = reason.chars().filter(|c| !c.is_control()).collect();
    tracing::warn!("files: {name} を {peer} に断られました: {reason}");
    update_progress(app, state, transfer, None, Some("rejected"));
    let _ = app.emit("toast", format!("{name} を {peer} に送れません: {reason}(次につながったときに送り直します)"));
}

#[allow(clippy::too_many_arguments)]
fn on_offer(
    app: &AppHandle,
    state: &SharedApp,
    session: &Session,
    uid: &str,
    transfer: String,
    name: String,
    size: u64,
    sha256: String,
) -> Result<()> {
    // 転送 ID はデータの先頭 16 バイト、SHA-256 は 32 バイトの 16 進(相手の文字列をそのまま保存しないように)
    if !is_hex(&transfer, 32) || !is_hex(&sha256, 64) {
        bail!("転送 ID か SHA-256 の形が不正です");
    }
    let from = session.peer_info(uid).map(|p| p.nickname).unwrap_or_else(|| uid.to_string());
    tracing::debug!("files: 申し出を受けた {name} ({size} バイト) ← {from}");
    // 前に途中まで受け取っていれば、同じ置き場所の続きから. 内容が変わっていれば最初から
    let entry = {
        let mut s = state.files.saved.lock();
        let i = s.inbox.iter().position(|e| e.uid == uid && e.name == name);
        if let Some(i) = i.filter(|i| s.inbox[*i].sha256 != sha256 || s.inbox[*i].size != size) {
            let _ = std::fs::remove_file(&s.inbox[i].part);
            s.inbox.remove(i);
        }
        match s.inbox.iter().find(|e| e.uid == uid && e.name == name) {
            Some(e) => e.clone(),
            None => {
                // 受け取ったファイルは recordings/received/<相手の名前>-<ID の一部>/<名前>.
                // 相手ごとにフォルダを分ける(同じ名前を名乗った別の人に上書きされないように)
                let target = received_target(state, uid, &from, &name).context("ファイル名が不正です")?;
                if s.inbox.iter().filter(|e| e.uid == uid).count() >= MAX_INCOMING {
                    bail!("{from} から受け取り中のファイルが多すぎます");
                }
                let ext = target.extension().and_then(|e| e.to_str()).unwrap_or("");
                let part = target.with_extension(format!("{ext}.part"));
                let e =
                    InEntry { uid: uid.to_string(), name: name.clone(), size, sha256: sha256.clone(), part, target };
                s.inbox.push(e.clone());
                e
            }
        }
    };
    // 同じファイルを前の接続で受け取っていたら、それはやめる(書き終えるのを待ってから続きの位置を読む)
    let old: Vec<Incoming> = {
        let mut g = state.files.inc.lock();
        let ids: Vec<String> = g.iter().filter(|(_, i)| i.part == entry.part).map(|(k, _)| k.clone()).collect();
        ids.iter().filter_map(|k| g.remove(k)).collect()
    };
    for i in old {
        if let Err(e) = i.writer.finish() {
            tracing::warn!("files: {} の書き込みに失敗しました: {e}", i.name);
        }
    }
    // すでに同じ内容を受け取っている(結果が相手に届く前に切れた)
    if !entry.part.exists() && entry.target.exists() && sha256_file(&entry.target)? == sha256 {
        remove_inbox(state, &entry.part);
        session.peer_send(uid, PeerMsg::FileResult { transfer, ok: true });
        return Ok(());
    }
    let offset = std::fs::metadata(&entry.part).map(|m| m.len()).unwrap_or(0).min(size);
    // 空き容量が足りなければ断る(受け取り中のほかのファイルの残りも数える)
    let pending: u64 = state
        .files
        .inc
        .lock()
        .values()
        .filter(|i| i.part != entry.part)
        .map(|i| i.size.saturating_sub(i.received))
        .fold(0, u64::saturating_add);
    let need = (size - offset).saturating_add(pending).saturating_add(KEEP_FREE);
    let free = crate::disk::free_space(&entry.part).context("ディスクの空き容量を読めません")?;
    if free < need {
        remove_inbox(state, &entry.part);
        bail!(
            "{from} からの {name}({} MB)を受け取れません. ディスクの空きが足りません(空き {} MB、{} MB は残します)",
            size / 1_000_000,
            free / 1_000_000,
            KEEP_FREE / 1_000_000
        );
    }
    std::fs::create_dir_all(entry.part.parent().context("置き場所がありません")?)?;
    let mut file = std::fs::OpenOptions::new().create(true).write(true).truncate(false).open(&entry.part)?;
    file.set_len(offset)?;
    // 書き込む位置を続きの位置にする(開いた直後は先頭)
    file.seek(SeekFrom::Start(offset))?;
    let writer = Writer::spawn(file)?;
    state.files.inc.lock().insert(
        transfer.clone(),
        Incoming {
            uid: uid.to_string(),
            part: entry.part.clone(),
            target: entry.target.clone(),
            size,
            sha256,
            from: from.clone(),
            name: name.clone(),
            received: offset,
            writer,
            last_emit: Instant::now(),
            done_received: false,
        },
    );
    save(state);
    if offset > 0 {
        tracing::info!("files: {name} を {offset} バイト目から受け取ります");
    }
    set_progress(
        app,
        state,
        Transfer {
            id: transfer.clone(),
            name,
            peer: from,
            uid: uid.to_string(),
            direction: "receive".into(),
            size,
            done: offset,
            state: "active".into(),
        },
    );
    session.peer_send(uid, PeerMsg::FileAccept { transfer, offset });
    Ok(())
}

/// 長さ len の 16 進(小文字)か
fn is_hex(s: &str, len: usize) -> bool {
    s.len() == len && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn remove_inbox(state: &SharedApp, part: &Path) {
    state.files.saved.lock().inbox.retain(|e| e.part != part);
    save(state);
}

fn on_accept(
    app: &AppHandle,
    state: &SharedApp,
    session: &Session,
    uid: &str,
    transfer: String,
    offset: u64,
) -> Result<()> {
    let generation = state.files.generation.fetch_add(1, Ordering::Relaxed) + 1;
    let (path, id_bytes) = {
        let mut s = state.files.saved.lock();
        let e = s.outbox.iter_mut().find(|e| e.id == transfer).context("送っていないファイルです")?;
        if e.uid != uid {
            anyhow::bail!("送り先が違います");
        }
        e.generation = generation;
        e.sent = offset;
        (e.path.clone(), hex::decode(&e.id)?)
    };
    if offset > 0 {
        tracing::info!("files: {} を {offset} バイト目から送ります", path.display());
    }
    update_progress(app, state, &transfer, Some(offset), Some("active"));
    let (app, state, session, uid) = (app.clone(), state.clone(), session.clone(), uid.to_string());
    std::thread::spawn(move || {
        // 再開して新しいスレッドができた・相手と切れた・一覧から消えたら止める
        let current = || {
            let same = state.files.saved.lock().outbox.iter().any(|e| e.id == transfer && e.generation == generation);
            match (same, session.is_peer_connected(&uid)) {
                (true, true) => None,
                (true, false) => Some("waiting"),
                (false, _) => Some(""),
            }
        };
        let r = (|| -> Result<Option<&'static str>> {
            let mut f = std::fs::File::open(&path)?;
            let size = f.metadata()?.len();
            f.seek(SeekFrom::Start(offset))?;
            let mut pos = offset;
            let mut buf = vec![0u8; CHUNK];
            let mut last_emit = Instant::now();
            while pos < size {
                if let Some(st) = current() {
                    return Ok(Some(st));
                }
                let n = f.read(&mut buf)?;
                if n == 0 {
                    break;
                }
                let mut b = Vec::with_capacity(24 + n);
                b.extend_from_slice(&id_bytes);
                b.extend_from_slice(&pos.to_be_bytes());
                b.extend_from_slice(&buf[..n]);
                // 送信待ちが多いあいだは待つ(接続が書く速さより速く積まない)
                while session.binary_backlog(&uid) > MAX_BACKLOG {
                    if let Some(st) = current() {
                        return Ok(Some(st));
                    }
                    std::thread::sleep(Duration::from_millis(5));
                }
                session.send_binary(&uid, b);
                pos += n as u64;
                if last_emit.elapsed() > Duration::from_millis(300) {
                    last_emit = Instant::now();
                    set_sent(&state, &transfer, generation, pos);
                    update_progress(&app, &state, &transfer, Some(pos), None);
                }
            }
            // 送信待ちのデータが DataChannel に書かれるまで待ってから「送り終えた」を送る
            while session.binary_backlog(&uid) > 0 {
                if let Some(st) = current() {
                    return Ok(Some(st));
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            tracing::debug!("files: 送り終えた {} ({pos} バイト)", path.display());
            set_sent(&state, &transfer, generation, pos);
            session.peer_send(&uid, PeerMsg::FileDone { transfer: transfer.clone() });
            // 一覧から消すのは、相手から一致したと返ってきてから
            update_progress(&app, &state, &transfer, Some(size), None);
            Ok(None)
        })();
        match r {
            Ok(Some(st)) => {
                if !st.is_empty() {
                    tracing::info!("files: {} の送信を中断しました(次につながったときに続けます)", path.display());
                    update_progress(&app, &state, &transfer, None, Some(st));
                }
                save(&state);
            }
            Ok(None) => save(&state),
            Err(e) => {
                tracing::warn!("ファイルを送れません: {e:#}");
                update_progress(&app, &state, &transfer, None, Some("failed"));
            }
        }
    });
    Ok(())
}

fn set_sent(state: &SharedApp, transfer: &str, generation: u64, pos: u64) {
    if let Some(e) = state.files.saved.lock().outbox.iter_mut().find(|e| e.id == transfer && e.generation == generation)
    {
        e.sent = pos;
    }
}

/// 受け取った側から結果が届いた
fn on_result(
    app: &AppHandle,
    state: &SharedApp,
    session: &Session,
    uid: &str,
    transfer: String,
    ok: bool,
) -> Result<()> {
    let retry = {
        let mut s = state.files.saved.lock();
        let Some(i) = s.outbox.iter().position(|e| e.id == transfer && e.uid == uid) else { return Ok(()) };
        if ok {
            s.outbox.remove(i);
            None
        } else {
            let e = &mut s.outbox[i];
            e.failures += 1;
            e.sent = 0;
            if e.failures >= MAX_RETRY {
                let e = s.outbox.remove(i);
                let _ = app.emit("toast", format!("{} を送れませんでした(内容が一致しません)", e.name));
                None
            } else {
                Some(e.clone())
            }
        }
    };
    save(state);
    match retry {
        Some(e) => {
            tracing::warn!("files: {} の内容が相手で一致しなかったので、最初から送り直します", e.name);
            offer(app, state, session, &e);
        }
        None => update_progress(app, state, &transfer, None, Some(if ok { "done" } else { "failed" })),
    }
    Ok(())
}

pub fn on_binary(state: &SharedApp, session: &Session, uid: &str, data: Vec<u8>) {
    if data.len() < 24 {
        return;
    }
    let transfer = hex::encode(&data[..16]);
    let pos = u64::from_be_bytes(data[16..24].try_into().unwrap());
    let len = (data.len() - 24) as u64;
    let mut g = state.files.inc.lock();
    // 申し出た相手からのデータだけ受け取る
    let Some(inc) = g.get_mut(&transfer).filter(|i| i.uid == uid) else { return };
    if inc.received + len > inc.size {
        tracing::warn!("申し出より大きいファイルが届いたので捨てます({} / {} バイト)", inc.received, inc.size);
        return;
    }
    if pos != inc.received {
        tracing::warn!("ファイルの位置がずれています: {pos} != {}", inc.received);
        return;
    }
    // 書くのは書き込みのスレッド(書くのが遅れて溜まりすぎたときだけ待つ)
    if inc.writer.tx.send(data).is_ok() {
        inc.received += len;
    }
    // 「送り終えた」が先に届いていて、データがそろったら仕上げる
    if inc.done_received && inc.received >= inc.size {
        drop(g);
        if let Err(e) = finish(session.app(), state, session, transfer) {
            tracing::warn!("ファイルの受け取り: {e:#}");
        }
        return;
    }
    if inc.last_emit.elapsed() > Duration::from_millis(300) {
        inc.last_emit = Instant::now();
        let done = inc.received;
        drop(g);
        if let Some(t) = state.files.progress.lock().get_mut(&transfer) {
            t.done = done;
        }
    }
}

fn on_done(app: &AppHandle, state: &SharedApp, session: &Session, uid: &str, transfer: String) -> Result<()> {
    {
        let mut g = state.files.inc.lock();
        let Some(inc) = g.get_mut(&transfer).filter(|i| i.uid == uid) else { return Ok(()) };
        if inc.received < inc.size {
            // データがまだ届ききっていない. そろったら on_binary が仕上げる
            inc.done_received = true;
            return Ok(());
        }
    }
    finish(app, state, session, transfer)
}

/// 受け取り終えた: 書き終えるのを待ち、SHA-256 を確かめるのは別のスレッドで([`verify`])
fn finish(app: &AppHandle, state: &SharedApp, session: &Session, transfer: String) -> Result<()> {
    let Some(inc) = state.files.inc.lock().remove(&transfer) else { return Ok(()) };
    let (app, state, session) = (app.clone(), state.clone(), session.clone());
    std::thread::Builder::new().name("file-verify".into()).spawn(move || {
        if let Err(e) = verify(&app, &state, &session, transfer, inc) {
            tracing::warn!("ファイルの受け取り: {e:#}");
        }
    })?;
    Ok(())
}

/// 受け取ったファイルを確かめて、本来の名前にする. 結果を送った側に返す
fn verify(app: &AppHandle, state: &SharedApp, session: &Session, transfer: String, inc: Incoming) -> Result<()> {
    let written = inc.writer.finish();
    if let Err(e) = &written {
        tracing::warn!("files: {} の書き込みに失敗しました: {e}", inc.name);
    }
    let ok = written.is_ok() && inc.received == inc.size && sha256_file(&inc.part)? == inc.sha256;
    if ok {
        std::fs::rename(&inc.part, &inc.target)?;
        tracing::info!("files: {} を受け取りました(SHA-256 一致)", inc.name);
        let _ = app.emit("toast", format!("{} から {} を受け取りました", inc.from, inc.name));
        let _ = app.emit("recordings_changed", ());
    } else {
        // 壊れているので消す(次は最初から)
        tracing::warn!("{} の内容が一致しません({} / {} バイト)", inc.name, inc.received, inc.size);
        let _ = std::fs::remove_file(&inc.part);
        let _ = app.emit("toast", format!("{} の受け取りに失敗しました(内容が一致しません)", inc.name));
    }
    remove_inbox(state, &inc.part);
    session.peer_send(&inc.uid, PeerMsg::FileResult { transfer: transfer.clone(), ok });
    update_progress(app, state, &transfer, Some(inc.received), Some(if ok { "done" } else { "failed" }));
    if ok {
        crate::collect::check(app, state);
    }
    Ok(())
}

pub fn transfers(state: &SharedApp) -> Vec<Transfer> {
    state.files.progress.lock().values().cloned().collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 相手が付けた名前で、受け取る側の収録のフォルダの外に書かせない
    #[test]
    fn 受け取る名前() {
        let p =
            |n: &str| received_path(n).map(|p| p.iter().map(|c| c.to_string_lossy().into_owned()).collect::<Vec<_>>());
        assert_eq!(p("20261126-a/session.json").unwrap(), ["20261126-a", "session.json"]);
        assert_eq!(p("a\\b.wav").unwrap(), ["a", "b.wav"]);
        assert_eq!(p("../../etc/passwd").unwrap(), ["etc", "passwd"]);
        assert_eq!(p("/abs/x").unwrap(), ["abs", "x"]);
        assert_eq!(p("C:/Windows/x").unwrap(), ["C_", "Windows", "x"]);
        assert_eq!(p("a/.hidden").unwrap(), ["a", "_hidden"]);
        assert_eq!(p("x:stream").unwrap(), ["x_stream"]);
        assert_eq!(p("a/NUL.wav").unwrap(), ["a", "_NUL.wav"]);
        assert!(p("../..").is_none());
        assert!(p("").is_none());
        assert!(p(&"a".repeat(MAX_NAME + 1)).is_none());
        assert!(is_hex(&"0a".repeat(16), 32) && !is_hex(&"0A".repeat(16), 32) && !is_hex("0a", 32));
        assert_eq!(peer_folder("あい/../x", "tsm_abcdefghijkl"), "あい____x-abcdefgh");
    }

    /// 書き込みのスレッドは、先頭 24 バイト(転送 ID・位置)を除いて順に書く
    #[test]
    fn 書き込みのスレッド() {
        let dir = std::env::temp_dir().join(format!("tsumami-writer-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("a.part");
        let w = Writer::spawn(std::fs::File::create(&path).unwrap()).unwrap();
        for i in 0..3u8 {
            let mut b = vec![0u8; 24];
            b.extend(std::iter::repeat_n(i, 5000));
            w.tx.send(b).unwrap();
        }
        w.finish().unwrap();
        let got = std::fs::read(&path).unwrap();
        assert_eq!(got.len(), 15000);
        assert!(got[..5000].iter().all(|b| *b == 0) && got[10000..].iter().all(|b| *b == 2));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
