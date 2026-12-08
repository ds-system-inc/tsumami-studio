//! 視聴ページ: `GET /watch/{stream}`(`?token=`)でプレーヤーのページを、`GET /web/watch.js` でその JS を配る.
//! 依存のない素の HTML・JS で、サーバーに埋め込む.
//!
//! - ページには設定(ストリーム名・WHEP と LL-HLS の URL)を JSON で埋め込む. JS は WHEP でつなぎ、だめなら LL-HLS に切り替える
//! - LL-HLS は Safari ではそのまま、ほかのブラウザでは hls.js(`vendor/hls.js-<版>/`. 取得元と SHA-256 は docs/11-server.md)で再生する.
//!   hls.js は LL-HLS を使うときだけ読み込む(`/web/hls.min.js`). ライセンスは `/web/hls.js-LICENSE.txt`

use std::sync::Arc;

use axum::Router;
use std::time::{Duration, SystemTime};

use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use serde_json::json;

use crate::Ctx;
use crate::api::{public_base, viewer_ice_servers};
use crate::config::valid_stream_name;

const PAGE: &str = include_str!("watch.html");
const SCRIPT: &str = include_str!("watch.js");
/// hls.js(Apache-2.0). 版を変えたら docs/11-server.md の SHA-256 も直す
const HLS_JS: &str = include_str!("vendor/hls.js-1.7.4/hls.min.js");
const HLS_JS_LICENSE: &str = include_str!("vendor/hls.js-1.7.4/LICENSE");

pub fn router(ctx: Arc<Ctx>) -> Router {
    Router::new()
        .route("/watch/{stream}", get(page))
        .route("/web/watch.js", get(|| async { ([(header::CONTENT_TYPE, "text/javascript; charset=utf-8")], SCRIPT) }))
        .route(
            "/web/hls.min.js",
            get(|| async {
                (
                    [
                        (header::CONTENT_TYPE, "text/javascript; charset=utf-8"),
                        (header::CACHE_CONTROL, "max-age=86400"),
                    ],
                    HLS_JS,
                )
            }),
        )
        .route(
            "/web/hls.js-LICENSE.txt",
            get(|| async { ([(header::CONTENT_TYPE, "text/plain; charset=utf-8")], HLS_JS_LICENSE) }),
        )
        .with_state(ctx)
}

/// ページに埋め込む設定. `iceServers`(TURN)は、正しい視聴トークン(取り消していないもの)が付いているときだけ入れる
/// (誰でも開けるページで TURN の認証情報を配らないため)
pub fn page_config(ctx: &Ctx, stream: &str, token: Option<&str>, base: &str) -> serde_json::Value {
    let ice = token
        .and_then(|t| ctx.access.tokens.as_ref()?.verify(t, stream).ok())
        .filter(|c| !ctx.access.revoked(Some(c)))
        .map(|c| {
            let left = (SystemTime::UNIX_EPOCH + Duration::from_secs(c.exp))
                .duration_since(SystemTime::now())
                .unwrap_or_default();
            viewer_ice_servers(ctx, base, c.sub.as_deref().unwrap_or(stream), left)
        })
        .unwrap_or_default();
    json!({
        "stream": stream,
        "whep": ctx.webrtc.as_ref().map(|_| format!("/whep/{stream}")),
        "hls": ctx.config.hls_enabled().then(|| format!("/hls/{stream}/master.m3u8")),
        "iceServers": ice,
    })
}

#[derive(serde::Deserialize, Default)]
struct PageQuery {
    token: Option<String>,
}

async fn page(
    State(ctx): State<Arc<Ctx>>,
    Path(stream): Path<String>,
    Query(q): Query<PageQuery>,
    headers: HeaderMap,
) -> Response {
    if !valid_stream_name(&stream) {
        return (StatusCode::BAD_REQUEST, crate::config::BAD_STREAM_NAME).into_response();
    }
    let base = public_base(&ctx, &headers);
    // `<` を逃がして、script の中で閉じられないようにする
    let cfg = page_config(&ctx, &stream, q.token.as_deref().filter(|t| !t.is_empty()), &base)
        .to_string()
        .replace('<', "\\u003c");
    let html = PAGE.replace("__TSUMAMI_CONFIG__", &cfg).replace("__TSUMAMI_STREAM__", &stream);
    (
        [
            (header::CONTENT_TYPE, "text/html; charset=utf-8"),
            (header::CACHE_CONTROL, "no-store"),
            (header::REFERRER_POLICY, "no-referrer"),
        ],
        html,
    )
        .into_response()
}
