//! LL-HLS(WHEP の予備の視聴). 仕組みは docs/11-server.md の「LL-HLS」.
//!
//! | パス | 中身 |
//! |---|---|
//! | `/hls/{stream}/master.m3u8` | 画質ごとの `EXT-X-STREAM-INF`(映像と音声を 1 つの fMP4 に入れる) |
//! | `/hls/{stream}/{rendition}/index.m3u8` | メディアプレイリスト(`_HLS_msn`・`_HLS_part` のブロッキング) |
//! | `/hls/{stream}/{rendition}/init.mp4`・`{n}.m4s`・`{n}.{part}.m4s` | 初期化セグメント・セグメント・部分セグメント |
//!
//! | モジュール | 内容 |
//! |---|---|
//! | [`fmp4`] | fMP4 の組み立て(録画と共有) |
//! | [`segmenter`] | 画質ごとのセグメンター(見ている人がいる間だけ動く) |
//! | [`playlist`] | プレイリストの文字列 |
//! | [`aac`] | Opus → AAC(FFmpeg の別プロセス) |
//!
//! 視聴トークンはどの要求でも `?token=` で確かめ、プレイリストの中の URI にも付ける.

pub mod aac;
pub mod fmp4;
pub mod playlist;
pub mod segmenter;

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use axum::Router;
use axum::extract::{ConnectInfo, Path, Query, State};
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use bytes::Bytes;
use parking_lot::Mutex;
use serde::Deserialize;
use tokio::sync::broadcast;

use crate::Ctx;
use crate::access::{Grant, Request};
use crate::config::valid_stream_name;
use crate::http::text;
use crate::streams::{AudioCodec, HubEvent, Rendition, Stream, TrackInfo};
use crate::token::Claims;
use segmenter::{Cuts, Params, Segmenter};

/// 許可を覚えておく時間(Webhook に要求ごとに問い合わせないため)
const GRANT_CACHE: Duration = Duration::from_secs(30);

/// この時間のうちに読んだ人を、LL-HLS の視聴者として数える
const VIEWER_WINDOW: Duration = Duration::from_secs(30);

/// 許可の覚え・視聴者の数えに覚える数の上限(いっぱいなら覚えない. 許可は毎回確かめ、視聴者の数は少なめになる).
/// トークンを変えながら要求を送り続けられても、メモリが増え続けないように
const MAX_ENTRIES: usize = 10_000;

/// 視聴トークンの長さの上限(バイト)
const MAX_TOKEN: usize = 4096;

/// 上限のある表に入れる. いっぱいなら `live` でないものを消し、それでもいっぱいなら入れない
fn insert_capped<K: std::hash::Hash + Eq, V>(map: &mut HashMap<K, V>, k: K, v: V, live: impl Fn(&V) -> bool) {
    if map.len() >= MAX_ENTRIES && !map.contains_key(&k) {
        map.retain(|_, v| live(v));
        if map.len() >= MAX_ENTRIES {
            return;
        }
    }
    map.insert(k, v);
}

/// LL-HLS の状態(配信ごとのセグメンターと許可の覚え)
#[derive(Default)]
pub struct Hls {
    streams: Mutex<HashMap<String, Arc<HlsStream>>>,
    /// 許可の覚え((ストリーム名, トークンか IP))
    grants: Mutex<HashMap<(String, String), HlsGrant>>,
    /// 最後に読んだ時刻((ストリーム名, トークンか IP))
    seen: Mutex<HashMap<(String, String), Instant>>,
}

/// 覚えている許可
struct HlsGrant {
    until: Instant,
    /// 視聴トークンで許可したときの中身(取り消しで見る)
    token: Option<Claims>,
}

/// 配信ごと
struct HlsStream {
    cuts: Arc<Cuts>,
    segmenters: Mutex<HashMap<String, Arc<Segmenter>>>,
}

impl Hls {
    /// ストリームの LL-HLS の視聴者の数(直近 30 秒に読んだトークン. なければ IP)
    pub fn viewers(&self, stream: &str) -> usize {
        let now = Instant::now();
        let mut g = self.seen.lock();
        g.retain(|_, t| now.duration_since(*t) < VIEWER_WINDOW);
        g.keys().filter(|(s, _)| s == stream).count()
    }

    /// ストリームの許可の覚えを消す(視聴の取り消し. `sub` を指定したら、その `sub` の視聴トークンのものだけ).
    /// 次の要求から許可を確かめ直す. 消した数(期限内のもの)を返す
    pub fn cut(&self, stream: &str, sub: Option<&str>) -> usize {
        let now = Instant::now();
        let mut cut = vec![];
        self.grants.lock().retain(|k, g| {
            let hit = k.0 == stream && (sub.is_none() || g.token.as_ref().and_then(|c| c.sub.as_deref()) == sub);
            if hit && g.until > now {
                cut.push(k.clone());
            }
            !hit
        });
        let mut seen = self.seen.lock();
        for k in &cut {
            seen.remove(k);
        }
        cut.len()
    }

    /// 画質のセグメンター(なければ始める)
    fn segmenter(&self, ctx: &Ctx, stream: &Arc<Stream>, rendition: &Arc<Rendition>) -> Arc<Segmenter> {
        let p = params(ctx);
        let hs = {
            let mut g = self.streams.lock();
            match g.get(&stream.id) {
                Some(h) => h.clone(),
                None => {
                    let h =
                        Arc::new(HlsStream { cuts: Arc::new(Cuts::new(p.segment / 2)), segmenters: Mutex::default() });
                    g.insert(stream.id.clone(), h.clone());
                    h
                }
            }
        };
        let mut g = hs.segmenters.lock();
        if let Some(s) = g.get(&rendition.id).filter(|s| s.is_running() || stream.is_closed()) {
            s.touch();
            return s.clone();
        }
        let seg = Segmenter::new(&rendition.id, ctx.config.hls.segment_sec);
        g.insert(rendition.id.clone(), seg.clone());
        tokio::spawn(segmenter::run(seg.clone(), stream.clone(), rendition.clone(), hs.cuts.clone(), p));
        seg
    }

    /// 終わった配信の状態を捨てる
    fn forget(&self, stream_id: &str) {
        self.streams.lock().remove(stream_id);
    }
}

fn params(ctx: &Ctx) -> Params {
    Params::new(ctx.config.hls.part_ms, ctx.config.hls.segment_sec)
}

/// 配信の始まりに、WHIP(Opus)なら Opus → AAC を用意する(動くのは LL-HLS の視聴者がいる間だけ)
pub async fn serve(ctx: Arc<Ctx>) -> std::io::Result<()> {
    let mut events = ctx.hub.subscribe();
    let mut ffmpeg = aac::find_ffmpeg(&ctx.config.hls.ffmpeg);
    // 見つからなければ、アプリと同じ配布物をダウンロードする(`[hls] ffmpeg_download_dir`. 起動時の自己診断はこれを見越して警告しない)
    if ffmpeg.is_none() && !ctx.config.hls.ffmpeg_download_dir.is_empty() && ctx.config.webrtc.enabled {
        tracing::info!("LL-HLS: FFmpeg をダウンロードします({})", tsumami_deps::base_url());
        match tokio::task::spawn_blocking(tsumami_deps::install_ffmpeg).await {
            Ok(Ok(p)) => ffmpeg = Some(p),
            Ok(Err(e)) => tracing::warn!(
                "LL-HLS: FFmpeg をダウンロードできません. WHIP の配信の LL-HLS は音声なしになります: {e:#}"
            ),
            Err(e) => tracing::warn!("LL-HLS: FFmpeg のダウンロードが止まりました: {e}"),
        }
    }
    if let Some(p) = &ffmpeg {
        tracing::info!("LL-HLS: Opus を AAC にする FFmpeg: {}", p.display());
    }
    loop {
        tokio::select! {
            ev = events.recv() => match ev {
                Ok(HubEvent::Published(s)) => {
                    if let (Some(AudioCodec::Opus), Some(ff)) = (s.audio_codec, &ffmpeg) {
                        tokio::spawn(aac::run(s.clone(), ff.clone(), ctx.config.hls.aac_kbps));
                    }
                    let c = ctx.clone();
                    tokio::spawn(async move {
                        s.closed().await;
                        c.hls.forget(&s.id);
                    });
                }
                Ok(HubEvent::Unpublished(_)) => {}
                Err(broadcast::error::RecvError::Lagged(n)) => tracing::warn!("LL-HLS: 配信の始まりを {n} 件取りこぼしました"),
                Err(broadcast::error::RecvError::Closed) => return Ok(()),
            },
            _ = ctx.shutdown.wait() => return Ok(()),
        }
    }
}

pub fn router(ctx: Arc<Ctx>) -> Router {
    Router::new()
        .route("/hls/{stream}/master.m3u8", get(master))
        .route("/hls/{stream}/{rendition}/{file}", get(media_file))
        .with_state(ctx)
}

#[derive(Deserialize, Default)]
struct HlsQuery {
    token: Option<String>,
    #[serde(rename = "_HLS_msn")]
    msn: Option<u64>,
    #[serde(rename = "_HLS_part")]
    part: Option<usize>,
}

fn playlist_response(body: String) -> Response {
    ([(header::CONTENT_TYPE, "application/vnd.apple.mpegurl"), (header::CACHE_CONTROL, "no-cache")], body)
        .into_response()
}

fn media_response(data: Bytes) -> Response {
    ([(header::CONTENT_TYPE, "video/mp4"), (header::CACHE_CONTROL, "max-age=60")], data).into_response()
}

/// URI に付けるクエリ(視聴トークン)
fn token_query(token: Option<&str>) -> String {
    match token {
        Some(t) => {
            let enc: String = t
                .bytes()
                .map(|b| match b {
                    b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => (b as char).to_string(),
                    _ => format!("%{b:02X}"),
                })
                .collect();
            format!("?token={enc}")
        }
        None => String::new(),
    }
}

/// 視聴してよいか(視聴トークン・Webhook). 許可は少しの間覚えておく
async fn authorize(ctx: &Ctx, stream: &str, token: Option<&str>, remote: SocketAddr) -> Result<(), Response> {
    if !valid_stream_name(stream) {
        return Err(text(StatusCode::BAD_REQUEST, crate::config::BAD_STREAM_NAME));
    }
    if token.is_some_and(|t| t.len() > MAX_TOKEN) {
        return Err(text(StatusCode::BAD_REQUEST, "視聴トークンが長すぎます"));
    }
    let who = token.map(|t| format!("t:{t}")).unwrap_or_else(|| format!("ip:{}", remote.ip()));
    let key = (stream.to_string(), who);
    let now = Instant::now();
    let r = authorize_inner(ctx, &key, token, remote, now).await;
    if r.is_ok() {
        insert_capped(&mut ctx.hls.seen.lock(), key, now, |t| now.duration_since(*t) < VIEWER_WINDOW);
    }
    r
}

async fn authorize_inner(
    ctx: &Ctx,
    key: &(String, String),
    token: Option<&str>,
    remote: SocketAddr,
    now: Instant,
) -> Result<(), Response> {
    let stream = key.0.as_str();
    if ctx.hls.grants.lock().get(key).is_some_and(|g| g.until > now && !ctx.access.revoked(g.token.as_ref())) {
        return Ok(());
    }
    // 配信していなければ、Webhook に問い合わせる前に断る(認証の前の要求で Webhook を埋めさせない)
    if ctx.hub.get(stream).is_none() {
        return Err(not_live(stream));
    }
    let req = Request {
        stream: stream.to_string(),
        protocol: "hls",
        remote: Some(remote),
        secret: token.map(str::to_string),
        session: None,
    };
    let reason = match ctx.access.authorize_play(&req).await {
        Grant::Allowed { until, token } => {
            let left = match until {
                Some(t) => t.duration_since(SystemTime::now()).ok(),
                None => Some(GRANT_CACHE),
            };
            match left {
                Some(left) => {
                    let grant = HlsGrant { until: now + left.min(GRANT_CACHE), token };
                    insert_capped(&mut ctx.hls.grants.lock(), key.clone(), grant, |g| g.until > now);
                    return Ok(());
                }
                None => "許可の期限が切れました".to_string(),
            }
        }
        Grant::Denied(r) => r,
    };
    tracing::debug!("LL-HLS の視聴を断りました: {stream}({remote}): {reason}");
    let code = if token.is_none() { StatusCode::UNAUTHORIZED } else { StatusCode::FORBIDDEN };
    Err(text(code, reason))
}

fn not_live(stream: &str) -> Response {
    text(StatusCode::NOT_FOUND, crate::http::not_live(stream))
}

async fn master(
    State(ctx): State<Arc<Ctx>>,
    Path(stream): Path<String>,
    Query(q): Query<HlsQuery>,
    ConnectInfo(remote): ConnectInfo<SocketAddr>,
) -> Response {
    let token = q.token.as_deref().filter(|t| !t.is_empty());
    if let Err(r) = authorize(&ctx, &stream, token, remote).await {
        return r;
    }
    let Some(s) = ctx.hub.get(&stream) else { return not_live(&stream) };
    // source の解像度(SPS)が分かるまで待つ. 分かると ABR がすぐ下の画質を足す
    let mut info = s.source().track.watch_info();
    if tokio::time::timeout(Duration::from_secs(5), info.wait_for(|i| i.width > 0)).await.is_err() {
        return text(StatusCode::SERVICE_UNAVAILABLE, "映像がまだ届いていません");
    }
    if ctx.config.abr.enabled && s.renditions().len() == 1 {
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let audio = audio_info(&s).await;
    let infos: Vec<(String, TrackInfo)> = s.renditions().iter().map(|r| (r.id.clone(), r.track.info())).collect();
    let variants: Vec<playlist::Variant> =
        infos.iter().map(|(id, video)| playlist::Variant { id, video: video.clone() }).collect();
    tracing::debug!("LL-HLS {stream}/master.m3u8({remote}): 画質 {}", variants.len());
    playlist_response(playlist::master(&variants, audio.as_ref(), &token_query(token)))
}

/// LL-HLS に入れる音声(AAC)の情報. なければ映像だけ
async fn audio_info(s: &Stream) -> Option<TrackInfo> {
    match s.audio_codec {
        Some(AudioCodec::Aac) => {
            let mut rx = s.aac.watch_info();
            let r = tokio::time::timeout(Duration::from_secs(2), rx.wait_for(|i| i.config.is_some())).await;
            r.ok().and_then(|r| r.ok().map(|i| i.clone()))
        }
        Some(AudioCodec::Opus) => Some(s.aac.info()).filter(|i| !i.codec.is_empty()),
        None => None,
    }
}

/// 要求されたファイル
#[derive(Debug, PartialEq, Eq)]
enum File {
    Playlist,
    /// 初期化セグメントの番号
    Init(u32),
    Segment(u64),
    Part(u64, usize),
}

fn parse_file(f: &str) -> Option<File> {
    match f {
        "index.m3u8" => return Some(File::Playlist),
        "init.mp4" => return Some(File::Init(0)),
        _ => {}
    }
    if let Some(n) = f.strip_prefix("init-").and_then(|x| x.strip_suffix(".mp4")) {
        return n.parse().ok().filter(|n| *n > 0).map(File::Init);
    }
    let base = f.strip_suffix(".m4s")?;
    match base.split_once('.') {
        Some((n, p)) => Some(File::Part(n.parse().ok()?, p.parse().ok()?)),
        None => Some(File::Segment(base.parse().ok()?)),
    }
}

async fn media_file(
    State(ctx): State<Arc<Ctx>>,
    Path((stream, rendition, file)): Path<(String, String, String)>,
    Query(q): Query<HlsQuery>,
    ConnectInfo(remote): ConnectInfo<SocketAddr>,
) -> Response {
    let token = q.token.as_deref().filter(|t| !t.is_empty());
    if let Err(r) = authorize(&ctx, &stream, token, remote).await {
        return r;
    }
    let Some(f) = parse_file(&file) else { return text(StatusCode::NOT_FOUND, "ファイルがありません") };
    let t = Instant::now();
    let r = serve_file(&ctx, &stream, &rendition, f, &q, token).await;
    tracing::debug!(
        "LL-HLS {stream}/{rendition}/{file}(msn {:?} part {:?}、{remote}): {}、{:.0}ms",
        q.msn,
        q.part,
        r.status(),
        t.elapsed().as_secs_f64() * 1000.0
    );
    r
}

async fn serve_file(
    ctx: &Arc<Ctx>,
    stream: &str,
    rendition: &str,
    file: File,
    q: &HlsQuery,
    token: Option<&str>,
) -> Response {
    let Some(s) = ctx.hub.get(stream) else { return not_live(stream) };
    let Some(r) = s.rendition(rendition) else {
        return text(StatusCode::NOT_FOUND, format!("画質 {rendition} はありません"));
    };
    let seg = ctx.hls.segmenter(ctx, &s, &r);
    // ブロッキングの要求(まだできていないもの)を待つ時間の上限(ターゲットの長さの 3 倍)
    let blocking = Duration::from_secs(3 * seg.with_state(|st| st.target) as u64);
    match file {
        File::Playlist => media_playlist(ctx, &seg, blocking, q, token).await,
        File::Init(n) => init_segment(&seg, n).await,
        File::Part(msn, part) => partial_segment(&seg, blocking, msn, part).await,
        File::Segment(msn) => full_segment(&seg, blocking, msn).await,
    }
}

/// メディアプレイリスト(`_HLS_msn`・`_HLS_part` があれば、それができるまで待つ)
async fn media_playlist(ctx: &Ctx, seg: &Segmenter, blocking: Duration, q: &HlsQuery, token: Option<&str>) -> Response {
    if q.part.is_some() && q.msn.is_none() {
        return text(StatusCode::BAD_REQUEST, "_HLS_part には _HLS_msn が要ります");
    }
    let ready = match q.msn {
        Some(msn) => {
            let (edge, _) = seg.with_state(|st| st.live_edge());
            if msn > edge + 2 {
                return text(StatusCode::BAD_REQUEST, "_HLS_msn が先すぎます");
            }
            seg.wait(blocking, |st| (st.ended || st.has(msn, q.part)).then_some(())).await
        }
        // 初めは部分セグメントが 1 つできるまで待つ(配信する側のキーフレームを待つことがある)
        None => {
            seg.wait(Duration::from_secs(10), |st| {
                (st.ended || st.segments.iter().any(|x| !x.parts.is_empty())).then_some(())
            })
            .await
        }
    };
    seg.touch();
    if ready.is_none() {
        return text(StatusCode::SERVICE_UNAVAILABLE, "プレイリストの更新を待ちきれませんでした");
    }
    let part = params(ctx).part.as_secs_f64();
    playlist_response(seg.with_state(|st| playlist::media(st, st.part_target.unwrap_or(part), &token_query(token))))
}

/// 初期化セグメント
async fn init_segment(seg: &Segmenter, n: u32) -> Response {
    // 捨てたもの(もっと新しいものがあるのにないもの)はすぐ断る
    let r = seg
        .wait(Duration::from_secs(10), |st| match st.inits.get(&n) {
            Some(b) => Some(Some(b.clone())),
            None if st.latest_init().is_some_and(|l| l > n) => Some(None),
            None => None,
        })
        .await;
    match r {
        Some(Some(b)) => media_response(b),
        Some(None) => text(StatusCode::NOT_FOUND, "その初期化セグメントはもうありません"),
        None => text(StatusCode::SERVICE_UNAVAILABLE, "初期化セグメントがまだできていません"),
    }
}

/// 部分セグメント(すぐできるものだけ待つ)
async fn partial_segment(seg: &Segmenter, blocking: Duration, msn: u64, part: usize) -> Response {
    let r = seg
        .wait(blocking, |st| {
            if let Some(x) = st.segment(msn) {
                if let Some(p) = x.parts.get(part) {
                    return Some(Ok(p.data.clone()));
                }
                if x.complete {
                    return Some(Err(()));
                }
            }
            let (edge, parts) = st.live_edge();
            // 待ってよいのは、すぐできるもの(EXT-X-PRELOAD-HINT など)だけ
            let soon = (msn == edge && part <= parts + 2) || (msn == edge + 1 && part <= 1);
            let gone = st.segments.front().is_some_and(|f| msn < f.msn);
            if st.ended || gone || !soon { Some(Err(())) } else { None }
        })
        .await;
    match r {
        Some(Ok(b)) => media_response(b),
        Some(Err(())) => text(StatusCode::NOT_FOUND, "部分セグメントがありません"),
        None => text(StatusCode::SERVICE_UNAVAILABLE, "部分セグメントを待ちきれませんでした"),
    }
}

/// セグメント(部分セグメントをつないだもの)
async fn full_segment(seg: &Segmenter, blocking: Duration, msn: u64) -> Response {
    let r = seg
        .wait(blocking, |st| {
            match st.segment(msn) {
                // 状態のロックの間は部分セグメントの参照を写すだけにする(つなぐのはロックの外で、1 回だけ)
                Some(x) if x.complete => {
                    Some(Ok((x.joined.clone(), x.parts.iter().map(|p| p.data.clone()).collect::<Vec<Bytes>>())))
                }
                // 作っている途中なら、できるまで待つ
                Some(_) if !st.ended => None,
                _ => Some(Err(())),
            }
        })
        .await;
    match r {
        Some(Ok((joined, parts))) => media_response(joined.get_or_init(|| Bytes::from(parts.concat())).clone()),
        Some(Err(())) => text(StatusCode::NOT_FOUND, "セグメントがありません"),
        None => text(StatusCode::SERVICE_UNAVAILABLE, "セグメントを待ちきれませんでした"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn files_and_tokens() {
        assert_eq!(parse_file("index.m3u8"), Some(File::Playlist));
        assert_eq!(parse_file("init.mp4"), Some(File::Init(0)));
        assert_eq!(parse_file("init-3.mp4"), Some(File::Init(3)));
        assert_eq!(parse_file("init-0.mp4"), None);
        assert_eq!(parse_file("init-x.mp4"), None);
        assert_eq!(parse_file("12.m4s"), Some(File::Segment(12)));
        assert_eq!(parse_file("12.3.m4s"), Some(File::Part(12, 3)));
        assert_eq!(parse_file("x.m4s"), None);
        assert_eq!(parse_file("../a"), None);
        assert_eq!(token_query(Some("ab.c_-")), "?token=ab.c_-");
        assert_eq!(token_query(Some("a b&")), "?token=a%20b%26");
        assert_eq!(token_query(None), "");
    }

    #[test]
    fn capped_map() {
        let mut m = HashMap::new();
        for i in 0..MAX_ENTRIES + 10 {
            insert_capped(&mut m, i, true, |live| *live);
        }
        assert_eq!(m.len(), MAX_ENTRIES);
        // 期限の切れたものがあれば、それを消して入れる
        m.insert(0, false);
        insert_capped(&mut m, usize::MAX, true, |live| *live);
        assert!(m.contains_key(&usize::MAX) && !m.contains_key(&0));
    }
}
