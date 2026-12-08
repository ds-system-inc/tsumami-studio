//! WHIP の受け取り: `POST /whip/{stream}`(SDP の offer、`Authorization: Bearer <ストリームキー>`)に 201 と answer を返し、
//! WebRTC のセッション([`crate::webrtc`])で届いた H.264 と Opus を Hub に流す. 終わりは `DELETE /whip/{stream}/{id}`.
//!
//! - `{id}` は配信ごとの推測できない ID([`crate::streams::Stream::id`]). この URL を知っていることを、終える権限とする
//! - 映像の時刻は RTP の時刻を、最初のパケットが届いた時刻に合わせてストリームの時間軸に直す(音声も同じ).
//!   RTCP の送信者レポートが届いたら、映像と音声を送る側の時計にそろえる([`Clock::sync`])
//! - 配信する側は、同じストリームキーで `GET /whip/{stream}/status` から自分の配信の状態を読める([`super::status`])
//! - キーフレームを求められたら PLI を送る(500ms に 1 回まで. 間に来た要求はまとめて 500ms 後に送る)

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use axum::Router;
use axum::extract::{ConnectInfo, Path, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, post};
use bytes::Bytes;
use str0m::change::SdpOffer;
use str0m::media::{KeyframeRequestKind, MediaKind, Mid};
use str0m::{Event, IceConnectionState};

use super::{AudioIn, Clock, Live, MEDIA_TIMEOUT, Reject, VideoIn};
use crate::Ctx;
use crate::api::bearer;
use crate::http::text;
use crate::streams::{AudioCodec, Ingest, KEYFRAME_INTERVAL as PLI_INTERVAL, TrackInfo};
use crate::webrtc::{CONNECT_TIMEOUT, Polled, Role, Session, WebRtc};

pub fn router(ctx: Arc<Ctx>) -> Router {
    Router::new()
        .route("/whip/{stream}", post(publish))
        .route("/whip/{stream}/{id}", delete(unpublish).patch(|| async { StatusCode::METHOD_NOT_ALLOWED }))
        .with_state(ctx)
}

async fn publish(
    State(ctx): State<Arc<Ctx>>,
    Path(name): Path<String>,
    ConnectInfo(remote): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    body: String,
) -> Response {
    let Some(net) = ctx.webrtc.clone() else {
        return text(StatusCode::NOT_FOUND, "WHIP は使えません");
    };
    if net.is_full(Role::Publish) {
        return full();
    }
    let offer = match SdpOffer::from_sdp_string(&body) {
        Ok(o) => o,
        Err(e) => return text(StatusCode::BAD_REQUEST, format!("SDP の offer が不正です: {e}")),
    };
    let audio = body.contains("m=audio").then_some(AudioCodec::Opus);
    let key = bearer(&headers).map(str::to_string);
    let live = match Live::start(&ctx, Ingest::Whip, &name, Some(remote), key, audio).await {
        Ok(l) => l,
        Err(r) => {
            let code = match r {
                Reject::BadName => StatusCode::BAD_REQUEST,
                Reject::Unauthorized(_) => StatusCode::UNAUTHORIZED,
                Reject::Forbidden(_) => StatusCode::FORBIDDEN,
                Reject::Busy(_) => StatusCode::CONFLICT,
                Reject::TooMany => return crate::http::too_many(),
            };
            let mut res = text(code, r.to_string());
            if code == StatusCode::UNAUTHORIZED {
                res.headers_mut().insert(header::WWW_AUTHENTICATE, "Bearer".parse().unwrap());
            }
            return res;
        }
    };
    // 受信の統計(パケットの損失率)を 2 秒ごとに受け取る
    let mut rtc = match net.new_rtc(WebRtc::rtc_config().set_stats_interval(Some(Duration::from_secs(2)))) {
        Ok(r) => r,
        Err(e) => return text(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    };
    let answer = match rtc.sdp_api().accept_offer(offer) {
        Ok(a) => a.to_sdp_string(),
        Err(e) => return text(StatusCode::BAD_REQUEST, format!("offer を受けられません: {e}")),
    };
    // 許可を確かめている間に埋まったとき
    let Some(sess) = net.session(rtc, Role::Publish) else { return full() };
    let location = format!("/whip/{name}/{}", live.stream().id);
    tracing::info!("WHIP: {name} を受け取ります({remote})");
    tokio::spawn(run(live, sess));
    (StatusCode::CREATED, [(header::CONTENT_TYPE, "application/sdp".to_string()), (header::LOCATION, location)], answer)
        .into_response()
}

fn full() -> Response {
    text(StatusCode::SERVICE_UNAVAILABLE, "WebRTC のセッションが多すぎます")
}

async fn unpublish(State(ctx): State<Arc<Ctx>>, Path((name, id)): Path<(String, String)>) -> Response {
    match ctx.hub.get(&name) {
        Some(s) if s.ingest == Ingest::Whip && tsumami_turn::proto::ct_eq(s.id.as_bytes(), id.as_bytes()) => {
            s.stop("配信する側が終えました");
            StatusCode::OK.into_response()
        }
        _ => text(StatusCode::NOT_FOUND, "その配信はありません"),
    }
}

/// セッションを回す. 終わったら `live` を落とす(ストリームが消える)
async fn run(live: Live, mut sess: Session) {
    let stream = live.stream().clone();
    let src = stream.source().track.clone();
    let mut video = VideoIn::new(&stream);
    let opus = TrackInfo { codec: "opus".into(), sample_rate: 48_000, channels: 2, ..Default::default() };
    let mut audio = AudioIn::new(&stream, AudioCodec::Opus, opus);
    let (mut vclock, mut aclock) = (Clock::new(90_000), Clock::new(48_000));
    // 送る側の時計とストリームの時刻の差(映像と音声で共有)
    let mut sync: Option<i64> = None;
    let mut last_audio: Option<i64> = None;
    let mut kinds: HashMap<Mid, MediaKind> = HashMap::new();
    let mut video_mid: Option<Mid> = None;
    let (mut pli_pending, mut last_pli) = (false, Instant::now() - PLI_INTERVAL);
    let mut connected = false;
    let connect_deadline = Instant::now() + CONNECT_TIMEOUT;
    let stop = live.stopped();
    tokio::pin!(stop);

    let reason: String = 'session: loop {
        let deadline = loop {
            match sess.poll() {
                Ok(Polled::Timeout(t)) => break t,
                Ok(Polled::Event(e)) => match e {
                    Event::Connected => {
                        connected = true;
                        tracing::info!("WHIP: {} がつながりました", stream.name);
                    }
                    Event::IceConnectionStateChange(IceConnectionState::Disconnected) => {
                        break 'session "接続が切れました".into();
                    }
                    Event::MediaAdded(m) => {
                        kinds.insert(m.mid, m.kind);
                        if m.kind == MediaKind::Video {
                            video_mid = Some(m.mid);
                        }
                    }
                    Event::MediaData(d) => match kinds.get(&d.mid) {
                        Some(MediaKind::Video) => {
                            let pts = vclock.to_us(d.time.numer(), d.network_time, stream.epoch);
                            if let Some(sr) = &d.last_sender_info {
                                vclock.sync(d.time.numer(), sr.rtp_time.numer() as u32, sr.ntp_time, &mut sync);
                            }
                            video.push(pts, pts, &d.data, d.network_time);
                            if !d.contiguous {
                                stream.stats.gaps.fetch_add(1, Ordering::Relaxed);
                                // 欠けたので、次のキーフレームを求める
                                pli_pending = true;
                            }
                        }
                        Some(MediaKind::Audio) => {
                            let pts = aclock.to_us(d.time.numer(), d.network_time, stream.epoch);
                            if let Some(sr) = &d.last_sender_info {
                                aclock.sync(d.time.numer(), sr.rtp_time.numer() as u32, sr.ntp_time, &mut sync);
                            }
                            let dur =
                                last_audio.map(|l| pts - l).filter(|d| (1..=120_000).contains(d)).unwrap_or(20_000);
                            last_audio = Some(pts);
                            audio.push(pts, dur, Bytes::copy_from_slice(&d.data), d.network_time);
                        }
                        None => {}
                    },
                    Event::MediaIngressStats(st) if Some(st.mid) == video_mid => {
                        if let Some(loss) = st.loss {
                            let permille = (loss.clamp(0.0, 1.0) * 1000.0).round() as u64;
                            stream.stats.loss_permille.store(permille, Ordering::Relaxed);
                        }
                    }
                    _ => {}
                },
                Err(e) => break 'session format!("WebRTC の誤り: {e}"),
            }
        };
        // キーフレームの要求は 500ms に 1 回まで
        if pli_pending && last_pli.elapsed() >= PLI_INTERVAL {
            if let Some(mid) = video_mid
                && let Some(mut w) = sess.rtc().writer(mid)
            {
                let _ = w.request_keyframe(None, KeyframeRequestKind::Pli);
            }
            pli_pending = false;
            last_pli = Instant::now();
            continue;
        }
        let pli_at = last_pli + PLI_INTERVAL;
        tokio::select! {
            r = sess.input(deadline) => match r {
                Ok(true) => {}
                Ok(false) => break "セッションが終わりました".into(),
                Err(e) => break format!("WebRTC の誤り: {e}"),
            },
            _ = src.keyframe_requested() => pli_pending = true,
            _ = tokio::time::sleep_until(pli_at.into()), if pli_pending => {}
            r = &mut stop => break r,
            _ = tokio::time::sleep_until(connect_deadline.into()), if !connected => break "つながりませんでした".into(),
            // ICE が切れたと分かるまで(約 20 秒)待たない
            _ = tokio::time::sleep(MEDIA_TIMEOUT.saturating_sub(stream.media_idle())), if connected => {
                if stream.media_idle() >= MEDIA_TIMEOUT {
                    break "映像も音声も届かなくなりました".into();
                }
            }
        }
    };
    tracing::info!("WHIP: {} を終えます: {reason}", stream.name);
}
