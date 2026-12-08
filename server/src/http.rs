//! HTTP の入り口: ランデブー(`/ws`)・API(`/api/v1`)・WHIP(`/whip`)・WHEP(`/whep`)・LL-HLS(`/hls`)・視聴ページ(`/watch`)を 1 つのポートにまとめる.

use std::sync::Arc;

use axum::Router;
use axum::http::{HeaderName, HeaderValue, Method, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use tower_http::cors::{AllowOrigin, CorsLayer};

use crate::Ctx;

pub fn router(ctx: &Arc<Ctx>) -> Router {
    let mut r = match &ctx.rendezvous {
        // ランデブーの /ws と /health
        Some(rv) => rv.clone().router(),
        None => Router::new().route("/health", get(|| async { "ok" })),
    };
    if ctx.config.api.enabled {
        r = r.nest("/api/v1", crate::api::router(ctx.clone()).layer(cors(ctx)));
    }
    if ctx.webrtc.is_some() {
        // ブラウザから WHIP で送ることもあるので CORS も付ける
        r = r.merge(crate::ingest::whip::router(ctx.clone()).layer(cors(ctx)));
        r = r.merge(crate::whep::router(ctx.clone()).layer(cors(ctx)));
    }
    if ctx.config.hls_enabled() {
        r = r.merge(crate::hls::router(ctx.clone()).layer(cors(ctx)));
    }
    if ctx.config.ingest_enabled() {
        // 配信する側が自分の配信の状態を読む(RTMP だけのときも同じ URL)
        r = r.merge(crate::ingest::status::router(ctx.clone()).layer(cors(ctx)));
        r = r.merge(crate::web::router(ctx.clone()));
    }
    // 答えの種類をブラウザに推測させない(text/plain の誤りのメッセージなどを HTML として扱わせない)
    r = r.layer(axum::middleware::map_response(|mut res: Response| async move {
        res.headers_mut().insert(header::X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
        res
    }));
    // リバースプロキシの後ろ: 相手のアドレスを X-Forwarded-For から決める(すべてのパスの ConnectInfo を入れ直す)
    // (設定がなくても掛け、信頼しない LAN のプロキシからのヘッダーを見張る)
    r.layer(axum::middleware::from_fn_with_state(ctx.forwarding.clone(), crate::forwarded::layer))
}

/// 文字だけの答え(WHIP・WHEP・LL-HLS の誤りなど)
pub fn text(code: StatusCode, msg: impl Into<String>) -> Response {
    (code, [(header::CONTENT_TYPE, "text/plain; charset=utf-8")], msg.into()).into_response()
}

/// 鍵の誤りが多すぎる相手への答え(429. [`crate::access::Failures`])
pub fn too_many() -> Response {
    let mut res = text(StatusCode::TOO_MANY_REQUESTS, crate::ingest::TOO_MANY_FAILURES);
    res.headers_mut().insert(header::RETRY_AFTER, HeaderValue::from(crate::access::Failures::WINDOW.as_secs()));
    res
}

/// 配信していないストリームの誤りのメッセージ
pub fn not_live(stream: &str) -> String {
    format!("ストリーム {stream} は配信していません")
}

/// ブラウザから呼ぶもの(API・WHEP・LL-HLS)の CORS. 許すオリジンは `[api] cors_origins`
pub fn cors(ctx: &Ctx) -> CorsLayer {
    let origins = &ctx.config.api.cors_origins;
    let allow = if origins.iter().any(|o| o == "*") {
        AllowOrigin::any()
    } else {
        AllowOrigin::list(origins.iter().filter_map(|o| HeaderValue::from_str(o).ok()))
    };
    CorsLayer::new()
        .allow_origin(allow)
        .allow_methods([Method::GET, Method::POST, Method::PATCH, Method::DELETE, Method::OPTIONS])
        // `*` は Authorization を含まない(Fetch の仕様)ので並べる. If-Match は WHIP・WHEP の PATCH、Range は hls.js が送る
        .allow_headers([header::AUTHORIZATION, header::CONTENT_TYPE, header::IF_MATCH, header::RANGE])
        // WHEP の答えの Location・ETag・Link をブラウザの JS から読めるように
        .expose_headers([header::LOCATION, header::ETAG, header::LINK, HeaderName::from_static("x-tsumami-session")])
}
