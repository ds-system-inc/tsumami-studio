//! 配信する側が自分の配信の状態を読む: `GET /whip/{stream}/status`(`Authorization: Bearer <ストリームキー>`).
//! RTMP で配信していても同じ URL で読める(受け取りが有効なら、WHIP が無効でもある).
//!
//! | 状況 | 答え |
//! |---|---|
//! | キーがない | 401 |
//! | 配信中で、配信に使ったキーと一致 | 200 と [`PublisherStatus`] |
//! | 配信していないが、`[[streams]]` のキーと一致 | 200 と `{"live": false}` |
//! | キーが違う | 403 |
//! | キーの誤りが多すぎる(IP ごとに 1 分に 20 回. 配信・管理の API の誤りと合わせて数える) | 429 |
//! | 配信しておらず、`[[streams]]` にもない | 404 |
//!
//! 返すのは数だけ(視聴者の数・画質ごとの様子など). 配信する側・視聴者の IP やトークン、WHIP のリソースの ID は返さない.
//! Webhook には問い合わせない(1〜2 秒ごとに読まれるため).

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::SystemTime;

use axum::extract::{ConnectInfo, Path, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use serde::Serialize;

use crate::Ctx;
use crate::api::bearer;
use crate::config::valid_stream_name;
use crate::http::text;
use crate::record::RecState;
use crate::streams::{Ingest, IngestStatsSnapshot, Stream, TrackInfo, TranscodeStatus, ViewerCount};
use crate::token::unix_ms;

/// 配信する側に見せる配信の状態
#[derive(Debug, Serialize)]
pub struct PublisherStatus {
    pub live: bool,
    pub name: String,
    pub ingest: Ingest,
    pub started_at: u64,
    /// サーバーの今の時刻(UNIX 時刻・ミリ秒)
    pub server_time_ms: u64,
    /// 映像も音声も届いていない時間(ミリ秒)
    pub media_idle_ms: u64,
    /// 受けている映像(source)の大きさ・測ったフレームレートとビットレート
    pub video: TrackInfo,
    /// 受けている音声のビットレート(kbps. 音声がなければ 0)
    pub audio_kbps: u32,
    pub stats: IngestStatsSnapshot,
    pub viewers: ViewerCount,
    /// ABR で作っている画質(source を除く)
    pub renditions: Vec<RenditionView>,
    /// サーバーで録画中か
    pub recording: bool,
}

#[derive(Debug, Serialize)]
pub struct RenditionView {
    pub id: String,
    pub width: u32,
    pub height: u32,
    /// 目標のビットレート(kbps)
    pub bitrate_kbps: u32,
    /// この画質を受け取っているもの(視聴・録画など)の数
    pub viewers: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub transcode: Option<TranscodeStatus>,
}

pub fn router(ctx: Arc<Ctx>) -> Router {
    Router::new().route("/whip/{stream}/status", get(publisher_status)).with_state(ctx)
}

pub fn build(ctx: &Ctx, s: &Stream) -> PublisherStatus {
    let st = s.status();
    let audio_kbps = st.audio_tracks.iter().find(|a| a.source).map(|a| a.info.bitrate_kbps).unwrap_or(0);
    let recording =
        ctx.recordings.as_ref().is_some_and(|r| r.list(Some(&s.name)).iter().any(|i| i.state == RecState::Recording));
    PublisherStatus {
        live: true,
        name: s.name.clone(),
        ingest: s.ingest,
        started_at: st.started_at,
        server_time_ms: unix_ms(SystemTime::now()),
        media_idle_ms: s.media_idle().as_millis() as u64,
        video: s.source().track.info(),
        audio_kbps,
        stats: st.stats,
        viewers: ViewerCount { whep: ctx.viewers.count_for(&s.name), hls: ctx.hls.viewers(&s.name) },
        renditions: st
            .renditions
            .into_iter()
            .skip(1)
            .map(|r| RenditionView {
                id: r.id,
                width: r.info.width,
                height: r.info.height,
                bitrate_kbps: r.info.bitrate_kbps,
                viewers: r.viewers,
                transcode: r.transcode,
            })
            .collect(),
        recording,
    }
}

pub async fn publisher_status(
    State(ctx): State<Arc<Ctx>>,
    Path(name): Path<String>,
    ConnectInfo(remote): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
) -> Response {
    let Some(key) = bearer(&headers).filter(|k| !k.is_empty()) else {
        let mut res = text(StatusCode::UNAUTHORIZED, "ストリームキーが必要です");
        res.headers_mut().insert(header::WWW_AUTHENTICATE, "Bearer".parse().unwrap());
        return res;
    };
    if !valid_stream_name(&name) {
        return text(StatusCode::BAD_REQUEST, crate::config::BAD_STREAM_NAME);
    }
    let ip = Some(remote.ip());
    let failures = &ctx.access.failures;
    let target = ctx.access.target(&name);
    if failures.blocked(ip, &target) {
        return crate::http::too_many();
    }
    let forbidden = || {
        failures.fail(ip, target.clone());
        text(StatusCode::FORBIDDEN, "ストリームキーが違います")
    };
    match ctx.hub.get(&name) {
        Some(s) => {
            if s.publish_key.get().is_some_and(|k| tsumami_turn::proto::ct_eq(k.as_bytes(), key.as_bytes())) {
                Json(build(&ctx, &s)).into_response()
            } else {
                forbidden()
            }
        }
        None => match ctx.access.static_key_matches(&name, key) {
            Some(true) => {
                Json(serde_json::json!({ "live": false, "name": name, "server_time_ms": unix_ms(SystemTime::now()) }))
                    .into_response()
            }
            Some(false) => forbidden(),
            None => text(StatusCode::NOT_FOUND, crate::http::not_live(&name)),
        },
    }
}
