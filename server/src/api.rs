//! REST API(`/api/v1`). 管理用は `Authorization: Bearer <管理トークン>` が要る. 仕様は docs/11-server.md の「API」.

use std::sync::Arc;
use std::time::{Duration, SystemTime};

use axum::extract::{Path, Query, Request, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::Ctx;
use crate::config::valid_stream_name;
use crate::token::{MAX_TTL, unix};

/// API の誤り. 本文は `{"error": "..."}`
pub struct ApiError(pub StatusCode, pub String);

impl ApiError {
    pub fn new(code: StatusCode, msg: impl Into<String>) -> ApiError {
        ApiError(code, msg.into())
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (self.0, Json(json!({ "error": self.1 }))).into_response()
    }
}

type ApiResult<T> = Result<Json<T>, ApiError>;

pub fn router(ctx: Arc<Ctx>) -> Router {
    Router::new()
        .route("/server", get(server_status))
        .route("/streams", get(list_streams))
        .route("/streams/{name}", get(get_stream).delete(stop_stream))
        .route("/streams/{name}/viewer-tokens", post(issue_viewer_token))
        .route("/streams/{name}/viewers", axum::routing::delete(revoke_viewers))
        .route("/streams/{name}/publish-tokens", post(issue_publish_token).delete(revoke_publish_tokens))
        .route("/turn/credentials", post(turn_credentials))
        .route("/streams/{name}/recordings", post(start_recording).get(stream_recordings))
        .route("/streams/{name}/recordings/{id}/stop", post(stop_recording))
        .route("/recordings", get(list_recordings))
        .route("/recordings/{id}", get(get_recording).delete(delete_recording))
        .route("/recordings/{id}/file", get(recording_file))
        .layer(axum::middleware::from_fn_with_state(ctx.clone(), require_admin))
        .with_state(ctx)
}

/// `Authorization: Bearer <トークン>` のトークン
pub fn bearer(h: &HeaderMap) -> Option<&str> {
    h.get(header::AUTHORIZATION)?.to_str().ok()?.strip_prefix("Bearer ").map(str::trim)
}

/// 管理トークンを確かめる(CORS の事前確認 OPTIONS は CORS の層が先に答える)
async fn require_admin(State(ctx): State<Arc<Ctx>>, req: Request, next: Next) -> Response {
    let tokens = &ctx.config.api.admin_tokens;
    if tokens.is_empty() {
        return ApiError::new(StatusCode::FORBIDDEN, "管理トークンが設定されていません").into_response();
    }
    let ip = req.extensions().get::<axum::extract::ConnectInfo<std::net::SocketAddr>>().map(|c| c.0.ip());
    if ctx.access.failures.blocked(ip, &crate::access::Target::Admin) {
        return crate::http::too_many();
    }
    let ok = bearer(req.headers())
        .is_some_and(|t| tokens.iter().any(|k| tsumami_turn::proto::ct_eq(k.as_bytes(), t.as_bytes())));
    if !ok {
        ctx.access.failures.fail(ip, crate::access::Target::Admin);
        return ApiError::new(StatusCode::UNAUTHORIZED, "管理トークンが違います").into_response();
    }
    next.run(req).await
}

/// 外から見たこのサーバーの URL(`[http] public_url`、なければ要求の Host)
pub fn public_base(ctx: &Ctx, h: &HeaderMap) -> String {
    let p = ctx.config.http.public_url.trim_end_matches('/');
    if !p.is_empty() {
        return p.to_string();
    }
    let host = h
        .get(header::HOST)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string)
        .unwrap_or_else(|| ctx.ports.http.to_string());
    format!("{}://{host}", if ctx.config.http.tls { "https" } else { "http" })
}

/// URL のホスト名の部分(ポートなし)
fn host_of(base: &str) -> String {
    let rest = base.split_once("://").map(|(_, r)| r).unwrap_or(base);
    let hostport = rest.split('/').next().unwrap_or(rest);
    match hostport.strip_prefix('[') {
        Some(v6) => format!("[{}]", v6.split(']').next().unwrap_or(v6)),
        None => hostport.rsplit_once(':').map(|(h, _)| h).unwrap_or(hostport).to_string(),
    }
}

#[derive(Serialize)]
struct ServerStatus {
    version: &'static str,
    features: Vec<&'static str>,
    streams: usize,
    rendezvous_online: Option<usize>,
    turn: Option<TurnStatus>,
    /// 起動時の自己診断
    diagnostics: Vec<crate::diag::Diag>,
}

#[derive(Serialize)]
struct TurnStatus {
    allocations: usize,
    relayed_packets: u64,
    relayed_bytes: u64,
    dropped_packets: u64,
}

async fn server_status(State(ctx): State<Arc<Ctx>>) -> Json<ServerStatus> {
    Json(ServerStatus {
        version: env!("CARGO_PKG_VERSION"),
        features: ctx.config.features(),
        streams: ctx.hub.list().len(),
        rendezvous_online: ctx.rendezvous.as_ref().map(|r| r.online_count()),
        turn: ctx.turn.as_ref().map(|t| {
            let s = t.snapshot();
            TurnStatus {
                allocations: s.allocations,
                relayed_packets: s.relayed_packets,
                relayed_bytes: s.relayed_bytes,
                dropped_packets: s.dropped_packets,
            }
        }),
        diagnostics: {
            let mut d = ctx.diagnostics.clone();
            if ctx.forwarding.unconfigured() {
                d.push(crate::diag::Diag {
                    level: crate::diag::Level::Warn,
                    message: crate::forwarded::UNCONFIGURED.into(),
                });
            }
            d
        },
    })
}

async fn list_streams(State(ctx): State<Arc<Ctx>>) -> Json<serde_json::Value> {
    let streams: Vec<_> = ctx.hub.list().iter().map(|s| stream_status(&ctx, s)).collect();
    Json(json!({ "streams": streams }))
}

async fn get_stream(State(ctx): State<Arc<Ctx>>, Path(name): Path<String>) -> ApiResult<crate::streams::StreamStatus> {
    live(&ctx, &name).map(|s| Json(stream_status(&ctx, &s)))
}

/// 配信中のストリーム(なければ 404)
fn live(ctx: &Ctx, name: &str) -> Result<Arc<crate::streams::Stream>, ApiError> {
    ctx.hub.get(name).ok_or_else(|| ApiError::new(StatusCode::NOT_FOUND, crate::http::not_live(name)))
}

/// ストリームの状態に視聴者の数を足したもの
fn stream_status(ctx: &Ctx, s: &crate::streams::Stream) -> crate::streams::StreamStatus {
    let mut st = s.status();
    st.viewers = crate::streams::ViewerCount { whep: ctx.viewers.count_for(&s.name), hls: ctx.hls.viewers(&s.name) };
    st
}

/// 配信を切る(受け取りに止める合図を送る. ストリームが消えるのは受け取りが終えたとき)
async fn stop_stream(State(ctx): State<Arc<Ctx>>, Path(name): Path<String>) -> ApiResult<serde_json::Value> {
    let s = live(&ctx, &name)?;
    s.stop("API で止めました");
    let closed = tokio::time::timeout(Duration::from_secs(3), s.closed()).await.is_ok();
    Ok(Json(json!({ "stopped": closed })))
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct TokenRequest {
    /// 期限(秒). なければ `[viewer] token_ttl_sec`
    ttl_sec: Option<u64>,
    /// 視聴者の名前など
    sub: Option<String>,
}

/// 視聴の URL(トークン付き)
#[derive(Serialize)]
pub struct WatchUrls {
    /// 視聴ページ(ブラウザで開く)
    pub watch: String,
    /// WHEP のエンドポイント(トークンは `Authorization: Bearer` で渡す)
    pub whep: String,
    /// LL-HLS のマスタープレイリスト
    pub hls: String,
}

impl WatchUrls {
    pub fn new(base: &str, stream: &str, token: Option<&str>) -> WatchUrls {
        let q = token.map(|t| format!("?token={t}")).unwrap_or_default();
        WatchUrls {
            watch: format!("{base}/watch/{stream}{q}"),
            whep: format!("{base}/whep/{stream}"),
            hls: format!("{base}/hls/{stream}/master.m3u8{q}"),
        }
    }
}

#[derive(Serialize)]
struct TokenResponse {
    token: String,
    expires_at: u64,
    urls: WatchUrls,
    /// ブラウザの `RTCPeerConnection` の `iceServers` にそのまま渡せる TURN(`[turn] for_viewers`. なければ空)
    ice_servers: Vec<TurnCredentials>,
}

async fn issue_viewer_token(
    State(ctx): State<Arc<Ctx>>,
    Path(name): Path<String>,
    headers: HeaderMap,
    body: Option<Json<TokenRequest>>,
) -> ApiResult<TokenResponse> {
    let tokens = ctx.access.tokens.as_ref().ok_or_else(|| {
        ApiError::new(StatusCode::SERVICE_UNAVAILABLE, "視聴トークンの鍵([viewer] token_secret)が設定されていません")
    })?;
    if !valid_stream_name(&name) {
        return Err(ApiError::new(StatusCode::BAD_REQUEST, crate::config::BAD_STREAM_NAME));
    }
    let req = body.map(|b| b.0).unwrap_or_default();
    let ttl = Duration::from_secs(req.ttl_sec.unwrap_or(ctx.config.viewer.token_ttl_sec).clamp(1, MAX_TTL.as_secs()));
    let (token, claims) = tokens.issue(&name, ttl, req.sub.clone());
    let base = public_base(&ctx, &headers);
    let urls = WatchUrls::new(&base, &name, Some(&token));
    let ice_servers = viewer_ice_servers(&ctx, &base, req.sub.as_deref().unwrap_or(&name), ttl);
    Ok(Json(TokenResponse { token, expires_at: claims.exp, urls, ice_servers }))
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct RevokeQuery {
    /// この `sub` の視聴トークンだけ(なければストリームのすべての視聴)
    sub: Option<String>,
}

#[derive(Serialize)]
struct RevokeResponse {
    /// この時刻(UNIX 時刻・ミリ秒)までに発行した視聴トークンを、このストリームでは無効にした
    revoked_before_ms: u64,
    /// 切った WHEP の視聴の数
    whep: usize,
    /// 消した LL-HLS の許可の覚えの数(視聴トークンごと. トークンなしなら IP ごと)
    hls: usize,
}

/// 視聴を取り消す: 今までに発行した視聴トークンを無効にし、今の視聴を切る(配信していなくてもよい)
async fn revoke_viewers(
    State(ctx): State<Arc<Ctx>>,
    Path(name): Path<String>,
    Query(q): Query<RevokeQuery>,
) -> ApiResult<RevokeResponse> {
    if !valid_stream_name(&name) {
        return Err(ApiError::new(StatusCode::BAD_REQUEST, crate::config::BAD_STREAM_NAME));
    }
    let sub = q.sub.as_deref().filter(|s| !s.is_empty());
    let revoked_before_ms = ctx.access.revocations.revoke(&name, sub);
    let (whep, hls) = (ctx.viewers.cut(&name, sub), ctx.hls.cut(&name, sub));
    tracing::info!("視聴を取り消しました: {name}(sub {sub:?}): WHEP {whep}、LL-HLS {hls}");
    Ok(Json(RevokeResponse { revoked_before_ms, whep, hls }))
}

// ---- ゲストの配信用トークン([guest]) ----

#[derive(Serialize)]
struct PublishTokenResponse {
    token: String,
    expires_at: u64,
    stream: String,
    /// WHIP のエンドポイント(トークンは `Authorization: Bearer` で渡す)
    whip_url: String,
    /// ブラウザの `RTCPeerConnection` の `iceServers` にそのまま渡せる TURN(なければ空)
    ice_servers: Vec<TurnCredentials>,
}

/// ゲストのストリーム名を確かめる(`[guest]` が有効で、名前が正しく、接頭辞が付いている)
fn guest_stream(ctx: &Ctx, name: &str) -> Result<(), ApiError> {
    let g = &ctx.config.guest;
    if !g.enabled {
        return Err(ApiError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "ゲストの配信が有効ではありません([guest] enabled)",
        ));
    }
    if !valid_stream_name(name) {
        return Err(ApiError::new(StatusCode::BAD_REQUEST, crate::config::BAD_STREAM_NAME));
    }
    if !g.is_guest(name) {
        return Err(ApiError::new(
            StatusCode::BAD_REQUEST,
            format!("ゲストのストリーム名は {} で始めてください", g.prefix),
        ));
    }
    Ok(())
}

/// ゲストの配信用トークンを発行する. 前に発行したもの(そのストリームの)は使えなくなり、今のゲストの配信は切る(同時に 1 本だけ)
async fn issue_publish_token(
    State(ctx): State<Arc<Ctx>>,
    Path(name): Path<String>,
    headers: HeaderMap,
    body: Option<Json<TokenRequest>>,
) -> Result<(StatusCode, Json<PublishTokenResponse>), ApiError> {
    guest_stream(&ctx, &name)?;
    let tokens = ctx.access.tokens.as_ref().ok_or_else(|| {
        ApiError::new(StatusCode::SERVICE_UNAVAILABLE, "トークンの鍵([viewer] token_secret)が設定されていません")
    })?;
    let req = body.map(|b| b.0).unwrap_or_default();
    let ttl = Duration::from_secs(req.ttl_sec.unwrap_or(ctx.config.guest.token_ttl_sec).clamp(1, MAX_TTL.as_secs()));
    // 取り消しの境より後の時刻で発行する(同じミリ秒でも新しいものは使える)
    let before = ctx.access.publish_revocations.revoke(&name, None);
    let now = SystemTime::now().max(SystemTime::UNIX_EPOCH + Duration::from_millis(before + 1));
    let (token, claims) = tokens.issue_kind(&name, ttl, req.sub.clone(), Some(crate::token::PUBLISH), now);
    if let Some(s) = ctx.hub.get(&name) {
        s.stop("新しい配信用トークンを発行しました");
    }
    let base = public_base(&ctx, &headers);
    let ice_servers = turn_credentials_for(&ctx, &base, req.sub.as_deref().unwrap_or(&name), ttl).into_iter().collect();
    tracing::info!("ゲストの配信用トークンを発行しました: {name}(sub {:?})", req.sub);
    let whip_url = format!("{base}/whip/{name}");
    Ok((
        StatusCode::CREATED,
        Json(PublishTokenResponse { token, expires_at: claims.exp, stream: name, whip_url, ice_servers }),
    ))
}

/// ゲストの配信用トークンを取り消す: 今までに発行したものを無効にし、今の配信を切る(配信していなくてもよい)
async fn revoke_publish_tokens(State(ctx): State<Arc<Ctx>>, Path(name): Path<String>) -> ApiResult<serde_json::Value> {
    guest_stream(&ctx, &name)?;
    let revoked_before_ms = ctx.access.publish_revocations.revoke(&name, None);
    let stopped = ctx.hub.get(&name).map(|s| s.stop("ゲストの配信を取り消しました")).is_some();
    tracing::info!("ゲストの配信用トークンを取り消しました: {name}(配信を切った: {stopped})");
    Ok(Json(json!({ "revoked_before_ms": revoked_before_ms, "stopped": stopped })))
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct TurnCredentialRequest {
    /// ユーザー名に入れる名前(視聴者の ID など)
    name: Option<String>,
    ttl_sec: Option<u64>,
}

#[derive(Serialize)]
pub struct TurnCredentials {
    /// ブラウザの `RTCIceServer` の `urls` にそのまま渡せる
    urls: Vec<String>,
    username: String,
    credential: String,
    expires_at: u64,
}

/// TURN の期限付きの認証情報(REST API の共有の秘密の先頭で作る). TURN か共有の秘密がなければ None
pub fn turn_credentials_for(ctx: &Ctx, base: &str, name: &str, ttl: Duration) -> Option<TurnCredentials> {
    let secret = ctx.config.turn.secrets.first().filter(|_| ctx.turn.is_some())?;
    let ttl = ttl.clamp(Duration::from_secs(60), Duration::from_secs(7 * 24 * 3600));
    let name = name.replace(':', "_");
    let expires = SystemTime::now() + ttl;
    let (username, credential) = tsumami_turn::proto::rest_credentials(secret, &name, expires);
    let host = host_of(base);
    let mut urls = vec![];
    if let Some(a) = ctx.ports.stun {
        urls.push(format!("turn:{host}:{}", a.port()));
    }
    if let Some(a) = ctx.ports.turn_tcp {
        urls.push(format!("turn:{host}:{}?transport=tcp", a.port()));
    }
    if let Some(a) = ctx.ports.turn_tls {
        urls.push(format!("turns:{host}:{}", a.port()));
    }
    Some(TurnCredentials { urls, username, credential, expires_at: unix(expires) })
}

/// 視聴者(ブラウザの WHEP)に渡す `iceServers`(`[turn] for_viewers`)
pub fn viewer_ice_servers(ctx: &Ctx, base: &str, name: &str, ttl: Duration) -> Vec<TurnCredentials> {
    if !ctx.config.turn.for_viewers {
        return vec![];
    }
    turn_credentials_for(ctx, base, name, ttl).into_iter().collect()
}

/// TURN の期限付きの認証情報(API)
async fn turn_credentials(
    State(ctx): State<Arc<Ctx>>,
    headers: HeaderMap,
    body: Option<Json<TurnCredentialRequest>>,
) -> ApiResult<TurnCredentials> {
    let req = body.map(|b| b.0).unwrap_or_default();
    let ttl = Duration::from_secs(req.ttl_sec.unwrap_or(ctx.config.turn.credential_ttl_sec));
    turn_credentials_for(&ctx, &public_base(&ctx, &headers), &req.name.unwrap_or_default(), ttl).map(Json).ok_or_else(
        || ApiError::new(StatusCode::SERVICE_UNAVAILABLE, "TURN の共有の秘密([turn] secrets)が設定されていません"),
    )
}

// ---- 録画 ----

fn recordings(ctx: &Ctx) -> Result<&crate::record::Recordings, ApiError> {
    ctx.recordings
        .as_ref()
        .ok_or_else(|| ApiError::new(StatusCode::SERVICE_UNAVAILABLE, "録画が有効ではありません([recording] enabled)"))
}

#[derive(Deserialize, Default)]
#[serde(default, deny_unknown_fields)]
struct RecordingRequest {
    /// `mp4`(fMP4. いまはこれだけ)
    format: Option<String>,
}

async fn start_recording(
    State(ctx): State<Arc<Ctx>>,
    Path(name): Path<String>,
    body: Option<Json<RecordingRequest>>,
) -> Result<(StatusCode, Json<crate::record::RecordingInfo>), ApiError> {
    let recs = recordings(&ctx)?;
    let req = body.map(|b| b.0).unwrap_or_default();
    if req.format.as_deref().is_some_and(|f| f != "mp4") {
        return Err(ApiError::new(StatusCode::BAD_REQUEST, "format は mp4 だけです"));
    }
    let s = live(&ctx, &name)?;
    let info = recs.start(&ctx, s).map_err(|(c, m)| ApiError(c, m))?;
    Ok((StatusCode::CREATED, Json(info)))
}

async fn stream_recordings(State(ctx): State<Arc<Ctx>>, Path(name): Path<String>) -> ApiResult<serde_json::Value> {
    Ok(Json(json!({ "recordings": recordings(&ctx)?.list(Some(&name)) })))
}

async fn list_recordings(State(ctx): State<Arc<Ctx>>) -> ApiResult<serde_json::Value> {
    Ok(Json(json!({ "recordings": recordings(&ctx)?.list(None) })))
}

fn no_recording(id: &str) -> ApiError {
    ApiError::new(StatusCode::NOT_FOUND, format!("録画 {id} はありません"))
}

async fn get_recording(State(ctx): State<Arc<Ctx>>, Path(id): Path<String>) -> ApiResult<crate::record::RecordingInfo> {
    recordings(&ctx)?.get(&id).map(|r| Json(r.info())).ok_or_else(|| no_recording(&id))
}

async fn stop_recording(
    State(ctx): State<Arc<Ctx>>,
    Path((name, id)): Path<(String, String)>,
) -> ApiResult<crate::record::RecordingInfo> {
    let recs = recordings(&ctx)?;
    if recs.get(&id).is_none_or(|r| r.info().stream != name) {
        return Err(no_recording(&id));
    }
    recs.stop(&id, "API で止めました").await.map(Json).ok_or_else(|| no_recording(&id))
}

async fn delete_recording(
    State(ctx): State<Arc<Ctx>>,
    Path(id): Path<String>,
) -> ApiResult<crate::record::RecordingInfo> {
    recordings(&ctx)?.delete(&id).await.map(Json).ok_or_else(|| no_recording(&id))
}

/// 録画のファイル(録画中なら、その時点まで書けたもの)
async fn recording_file(State(ctx): State<Arc<Ctx>>, Path(id): Path<String>) -> Result<Response, ApiError> {
    let recs = recordings(&ctx)?;
    let info = recs.get(&id).map(|r| r.info()).ok_or_else(|| no_recording(&id))?;
    let f = tokio::fs::File::open(recs.path(&info))
        .await
        .map_err(|e| ApiError::new(StatusCode::NOT_FOUND, format!("録画のファイルを開けません: {e}")))?;
    let len = f.metadata().await.map(|m| m.len()).unwrap_or(0);
    let name = format!("{}-{}.mp4", info.stream, info.id);
    // 録画中は書き足されるので、開いた時点の長さまで返す
    let body = axum::body::Body::from_stream(tokio_util::io::ReaderStream::new(tokio::io::AsyncReadExt::take(f, len)));
    Ok((
        [
            (header::CONTENT_TYPE, "video/mp4".to_string()),
            (header::CONTENT_LENGTH, len.to_string()),
            (header::CONTENT_DISPOSITION, format!("attachment; filename=\"{name}\"")),
        ],
        body,
    )
        .into_response())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hosts_and_urls() {
        assert_eq!(host_of("https://live.example.com"), "live.example.com");
        assert_eq!(host_of("http://192.168.1.10:7700"), "192.168.1.10");
        assert_eq!(host_of("http://[::1]:7700/x"), "[::1]");
        let u = WatchUrls::new("https://h", "main", Some("t.s"));
        assert_eq!(u.watch, "https://h/watch/main?token=t.s");
        assert_eq!(u.whep, "https://h/whep/main");
        assert_eq!(u.hls, "https://h/hls/main/master.m3u8?token=t.s");
    }
}
