//! 視聴者コメント: Lounge のコメント読み取り API(`GET {Lounge}/api/streams/{配信}/comments`. 長いポーリング)を読み、
//! パネル「視聴者コメント」に出す. 選んだコメントは、配信の合成にテロップとして一定時間出す([`crate::telop`]).
//!
//! - 設定(Lounge の URL・配信の名前・アプリ用の鍵・テロップの時間)は `comments.json`(データフォルダ. 本人だけが読める)に保存する.
//!   鍵は画面に返さず、ログにも出さない(URL はホストまで)
//! - 通信するのは設定した Lounge の URL だけ(転送には従わない). https のみ. http はローカル開発(localhost)のときだけ
//! - 誤り・つながらないときは 5 秒(続けば 30 秒まで)待ってからやり直す. 429 は `Retry-After` に従う. 401・403 は止めて鍵の入れ直しを待つ

use std::collections::VecDeque;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use anyhow::{Result, bail};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use tauri::State;

use crate::SharedApp;

/// 画面に残すコメントの数
const KEEP: usize = 200;
/// コメントの名前・本文の長さの上限(文字)
const MAX_NAME: usize = 64;
const MAX_BODY: usize = 500;
/// 長いポーリングの待ち(秒. API の上限は 25)
const WAIT_SEC: u32 = 25;
/// HTTP のタイムアウト(長いポーリングの待ちより長く)
const HTTP_TIMEOUT: Duration = Duration::from_secs(40);

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct CommentsConfig {
    /// Lounge の公開 URL(例 `https://lounge.example.jp`)
    pub url: String,
    /// 配信の名前(tsumami-server のストリーム名)
    pub stream: String,
    /// アプリ用の鍵(`onk_…`)
    pub key: String,
    /// テロップに出す時間(秒)
    pub telop_sec: u32,
}

impl Default for CommentsConfig {
    fn default() -> Self {
        CommentsConfig { url: String::new(), stream: String::new(), key: String::new(), telop_sec: 8 }
    }
}

impl CommentsConfig {
    fn complete(&self) -> bool {
        !self.url.is_empty() && !self.stream.is_empty() && !self.key.is_empty()
    }
}

/// 1 つのコメント
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Comment {
    pub id: i64,
    pub name: String,
    pub body: String,
    /// 書いた時刻(ISO 8601、UTC)
    #[serde(default)]
    pub at: String,
}

/// API の応答
#[derive(Debug, Clone, Deserialize, Default)]
#[serde(default)]
struct Page {
    comments: Vec<Comment>,
    deleted: Vec<i64>,
    next: Option<i64>,
    since: Option<String>,
}

#[derive(Default)]
struct Inner {
    config: Option<CommentsConfig>,
    /// 設定を変えるたびに増やす(古い読み取りのスレッドは止まる)
    generation: u64,
    list: VecDeque<Comment>,
    status: String,
    connected: bool,
}

#[derive(Default)]
pub struct Comments {
    inner: Mutex<Inner>,
}

/// UI 用(鍵は返さない)
#[derive(Debug, Clone, Serialize)]
pub struct CommentsView {
    pub url: String,
    pub stream: String,
    pub has_key: bool,
    pub telop_sec: u32,
    pub status: String,
    pub connected: bool,
    pub comments: Vec<Comment>,
}

fn path(state: &SharedApp) -> PathBuf {
    state.me.lock().dir.join("comments.json")
}

fn config(state: &SharedApp) -> CommentsConfig {
    let mut g = state.comments.inner.lock();
    if g.config.is_none() {
        g.config = Some(crate::json_file::load(&path(state)).unwrap_or_default());
    }
    g.config.clone().unwrap_or_default()
}

/// Lounge の URL を確かめて、末尾の `/` を除いたものを返す. https だけ(http はローカル開発の localhost だけ)
pub fn check_base(url: &str) -> Result<String> {
    let u = url::Url::parse(url.trim()).map_err(|_| anyhow::anyhow!("Lounge の URL が不正です"))?;
    let local = tsumami_broadcast::plain_http_ok(&u, false);
    match u.scheme() {
        "https" if u.host_str().is_some_and(|h| !h.is_empty()) => {}
        "http" if local => {}
        _ => bail!("Lounge の URL は https:// で始めてください(http はローカル開発の localhost だけ)"),
    }
    if u.query().is_some() || u.fragment().is_some() || !u.username().is_empty() || u.password().is_some() {
        bail!("Lounge の URL にはクエリ・認証情報を付けないでください");
    }
    Ok(u.as_str().trim_end_matches('/').to_string())
}

/// 配信の名前(tsumami-server のストリーム名と同じ決まり)
fn valid_stream(name: &str) -> bool {
    (1..=64).contains(&name.len())
        && !name.starts_with('.')
        && name.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

/// 鍵の形(英数字と記号だけ. 空白・改行を入れない)
fn valid_key(key: &str) -> bool {
    (8..=200).contains(&key.len()) && key.bytes().all(|b| b.is_ascii_graphic())
}

/// 読む URL. 初回は待たずに最近のものを読み、以後は新しいものが来るまで待つ(after がまだなければ最近のものを読み直す)
fn poll_url(base: &str, stream: &str, first: bool, after: Option<i64>, since: Option<&str>) -> String {
    let mut u = url::Url::parse(&format!("{base}/api/streams/{stream}/comments")).expect("確かめた URL");
    {
        let mut q = u.query_pairs_mut();
        if let Some(a) = after {
            q.append_pair("after", &a.to_string());
        }
        if let Some(s) = since {
            q.append_pair("since", s);
        }
        q.append_pair("wait", &if first { 0 } else { WAIT_SEC }.to_string());
    }
    u.to_string()
}

/// 届いたものを一覧に入れる(古い順. 同じ ID は入れない. 消されたものは外す. 多すぎたら古いものから捨てる)
fn apply(list: &mut VecDeque<Comment>, page: &Page) {
    for c in &page.comments {
        if list.back().is_none_or(|l| c.id > l.id) {
            // 外から届いた文字列なので、画面・テロップに出す長さを限る
            list.push_back(Comment {
                id: c.id,
                name: crate::text::prefix(&c.name, MAX_NAME).to_string(),
                body: crate::text::prefix(&c.body, MAX_BODY).to_string(),
                at: crate::text::prefix(&c.at, 40).to_string(),
            });
        }
    }
    if !page.deleted.is_empty() {
        list.retain(|c| !page.deleted.contains(&c.id));
    }
    while list.len() > KEEP {
        list.pop_front();
    }
}

fn set_status(state: &SharedApp, generation: u64, status: &str, connected: bool) {
    let mut g = state.comments.inner.lock();
    if g.generation == generation {
        g.status = status.into();
        g.connected = connected;
    }
}

/// 起動時と設定を変えたとき: 前の読み取りを止め、設定がそろっていれば読み始める
pub fn start(state: &SharedApp) {
    let cfg = config(state);
    let generation = {
        let mut g = state.comments.inner.lock();
        g.generation += 1;
        g.list.clear();
        g.connected = false;
        g.status = if cfg.complete() { "接続しています".into() } else { "設定してください".into() };
        g.generation
    };
    if !cfg.complete() {
        return;
    }
    let state = state.clone();
    let _ = std::thread::Builder::new().name("comments".into()).spawn(move || run(state, generation, cfg));
}

fn current(state: &SharedApp, generation: u64) -> bool {
    state.comments.inner.lock().generation == generation
}

/// 待つ(設定が変わったら false)
fn sleep(state: &SharedApp, generation: u64, d: Duration) -> bool {
    let until = Instant::now() + d;
    while Instant::now() < until {
        if !current(state, generation) {
            return false;
        }
        std::thread::sleep(Duration::from_millis(250));
    }
    current(state, generation)
}

/// 読み取りのスレッド(設定ごとに 1 つ. 設定が変わったら終わる)
fn run(state: SharedApp, generation: u64, cfg: CommentsConfig) {
    let agent = tsumami_broadcast::http_agent(HTTP_TIMEOUT, false);
    let host = tsumami_broadcast::redact_url(&cfg.url);
    tracing::info!("視聴者コメント: {host} の {} を読みます", cfg.stream);
    let auth = format!("Bearer {}", cfg.key);
    let (mut after, mut since): (Option<i64>, Option<String>) = (None, None);
    let mut backoff = Duration::from_secs(5);
    let mut first = true;
    loop {
        if !current(&state, generation) {
            return;
        }
        let url = poll_url(&cfg.url, &cfg.stream, first, after, since.as_deref());
        let r = agent.get(&url).header("Authorization", &auth).header("Accept", "application/json").call();
        if !current(&state, generation) {
            return;
        }
        let wait = match r {
            Ok(mut resp) => {
                let code = resp.status().as_u16();
                let retry_after = resp
                    .headers()
                    .get("retry-after")
                    .and_then(|v| v.to_str().ok())
                    .and_then(|v| v.trim().parse::<u64>().ok());
                let body = resp.body_mut().read_to_string().unwrap_or_default();
                match code {
                    200 => match serde_json::from_str::<Page>(&body) {
                        Ok(page) => {
                            {
                                let mut g = state.comments.inner.lock();
                                if g.generation != generation {
                                    return;
                                }
                                apply(&mut g.list, &page);
                                g.status = "受信しています".into();
                                g.connected = true;
                            }
                            after = page.next.or(after);
                            if page.since.is_some() {
                                since = page.since;
                            }
                            // 初回(最近のもの)の後は長いポーリング. 間は空けない
                            first = false;
                            backoff = Duration::from_secs(5);
                            continue;
                        }
                        Err(_) => {
                            set_status(&state, generation, "応答が読めません(Lounge の URL を確かめてください)", false);
                            Some(backoff)
                        }
                    },
                    401 | 403 => {
                        let msg = if code == 401 {
                            "鍵が違うか、取り消されています. Lounge で発行した鍵を入れ直してください"
                        } else {
                            "この鍵は別の配信のものです. 配信の名前と鍵を確かめてください"
                        };
                        tracing::info!("視聴者コメント: 読めません({code})");
                        set_status(&state, generation, msg, false);
                        None
                    }
                    429 => {
                        set_status(&state, generation, "読む回数が多すぎます. 少し待ちます", false);
                        Some(Duration::from_secs(retry_after.unwrap_or(30).clamp(1, 300)))
                    }
                    _ => {
                        let e = serde_json::from_str::<serde_json::Value>(&body)
                            .ok()
                            .and_then(|v| v["error"].as_str().map(str::to_string))
                            .unwrap_or_else(|| format!("HTTP {code}"));
                        set_status(&state, generation, &format!("読めません: {e}"), false);
                        Some(backoff)
                    }
                }
            }
            Err(e) => {
                tracing::debug!("視聴者コメント: {host} につながりません: {e}");
                set_status(&state, generation, &format!("{host} につながりません. やり直します"), false);
                Some(backoff)
            }
        };
        let Some(wait) = wait else { return };
        if wait == backoff {
            backoff = (backoff * 2).min(Duration::from_secs(30));
        }
        if !sleep(&state, generation, wait) {
            return;
        }
    }
}

pub fn view(state: &SharedApp) -> CommentsView {
    let cfg = config(state);
    let g = state.comments.inner.lock();
    CommentsView {
        url: cfg.url.clone(),
        stream: cfg.stream.clone(),
        has_key: !cfg.key.is_empty(),
        telop_sec: cfg.telop_sec,
        status: g.status.clone(),
        connected: g.connected,
        comments: g.list.iter().cloned().collect(),
    }
}

/// 設定を変える. key が空なら今の鍵のまま、forget_key なら鍵を消す
pub fn set(state: &SharedApp, url: &str, stream: &str, key: &str, forget_key: bool, telop_sec: u32) -> Result<()> {
    let mut cfg = config(state);
    cfg.url = if url.trim().is_empty() { String::new() } else { check_base(url)? };
    let stream = stream.trim();
    if !stream.is_empty() && !valid_stream(stream) {
        bail!("配信の名前が不正です(英数字と - _ . で 64 文字まで)");
    }
    cfg.stream = stream.to_string();
    let key = key.trim();
    if forget_key {
        cfg.key.clear();
    } else if !key.is_empty() {
        if !valid_key(key) {
            bail!("鍵の形が違います(Lounge で発行した onk_ で始まる鍵を貼ってください)");
        }
        cfg.key = key.to_string();
    }
    cfg.telop_sec = telop_sec.clamp(1, 120);
    crate::json_file::save(&path(state), &cfg)?;
    state.comments.inner.lock().config = Some(cfg);
    start(state);
    Ok(())
}

/// コメントをテロップに出す
pub fn telop(state: &SharedApp, id: i64) -> Result<()> {
    let c = state.comments.inner.lock().list.iter().find(|c| c.id == id).cloned();
    let Some(c) = c else { bail!("そのコメントはありません") };
    let secs = config(state).telop_sec.clamp(1, 120);
    state.telop.show(&c.body, &c.name, Duration::from_secs(secs as u64), Instant::now());
    Ok(())
}

#[tauri::command]
pub fn comments_view(state: State<SharedApp>) -> CommentsView {
    view(&state)
}

#[tauri::command]
pub fn comments_set(
    state: State<SharedApp>,
    url: String,
    stream: String,
    key: String,
    forget_key: bool,
    telop_sec: u32,
) -> Result<(), String> {
    set(&state, &url, &stream, &key, forget_key, telop_sec).map_err(|e| format!("{e:#}"))
}

#[tauri::command]
pub fn comments_telop(state: State<SharedApp>, id: i64) -> Result<(), String> {
    telop(&state, id).map_err(|e| format!("{e:#}"))
}

#[tauri::command]
pub fn comments_telop_clear(state: State<SharedApp>) {
    state.telop.clear(Instant::now());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn urls() {
        assert_eq!(check_base("https://lounge.example.jp/").unwrap(), "https://lounge.example.jp");
        assert_eq!(check_base(" https://h.example:8443/base ").unwrap(), "https://h.example:8443/base");
        assert_eq!(check_base("http://localhost:8080").unwrap(), "http://localhost:8080");
        assert!(check_base("http://127.0.0.1:8080").is_ok() && check_base("http://[::1]:8080").is_ok());
        for bad in [
            "http://lounge.example.jp",
            "http://192.168.0.2:8080",
            "ftp://h",
            "https://h/?key=x",
            "https://user:pw@h",
            "lounge.example.jp",
        ] {
            assert!(check_base(bad).is_err(), "{bad}");
        }
        assert_eq!(poll_url("https://h", "main", true, None, None), "https://h/api/streams/main/comments?wait=0");
        assert_eq!(poll_url("https://h", "main", false, None, None), "https://h/api/streams/main/comments?wait=25");
        assert_eq!(
            poll_url("https://h", "main", false, Some(12), Some("2026-11-27T12:35:00.120Z")),
            "https://h/api/streams/main/comments?after=12&since=2026-11-27T12%3A35%3A00.120Z&wait=25"
        );
        assert!(valid_stream("main") && !valid_stream("a/b") && !valid_stream(""));
        assert!(valid_key("onk_abcdefghijklmnopqrstuvwxyz0123456789-_ABCDEFG") && !valid_key("onk_ a"));
    }

    #[test]
    fn 一覧に入れる() {
        let c = |id: i64| Comment { id, name: format!("n{id}"), body: "b".into(), at: String::new() };
        let mut list = VecDeque::new();
        let page: Page = serde_json::from_str(
            r#"{"comments":[{"id":1,"name":"たろう","body":"こんにちは","at":"2026-11-27T12:34:56.789Z"},{"id":2,"name":"x","body":"y","at":""}],"deleted":[],"next":2,"since":"s"}"#,
        )
        .unwrap();
        apply(&mut list, &page);
        assert_eq!(list.len(), 2);
        assert_eq!((page.next, page.since.as_deref()), (Some(2), Some("s")));
        // 同じものは入れない. 消されたものは外す
        apply(&mut list, &Page { comments: vec![c(2), c(3)], deleted: vec![1, 99], ..Default::default() });
        assert_eq!(list.iter().map(|c| c.id).collect::<Vec<_>>(), vec![2, 3]);
        // 多すぎたら古いものから
        apply(&mut list, &Page { comments: (4..300).map(c).collect(), ..Default::default() });
        assert_eq!(list.len(), KEEP);
        assert_eq!(list.back().unwrap().id, 299);
        // 長すぎる名前・本文は切る
        let long = Comment { id: 1000, name: "名".repeat(100), body: "あ".repeat(2000), at: String::new() };
        apply(&mut list, &Page { comments: vec![long], ..Default::default() });
        let last = list.back().unwrap();
        assert_eq!((last.name.chars().count(), last.body.chars().count()), (MAX_NAME, MAX_BODY));
    }
}
