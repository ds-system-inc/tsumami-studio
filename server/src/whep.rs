//! WHEP の視聴: `POST /whep/{stream}`(SDP の offer. 視聴トークンは `Authorization: Bearer` か `?token=`)に 201 と answer を返し、
//! WebRTC のセッション([`crate::webrtc`])で、選んだ画質の H.264 と Opus を送る. 終わりは `DELETE /whep/{stream}/{session}`.
//!
//! - `{session}` は視聴ごとの推測できない ID. この URL を知っていることを、終える・画質を変える権限とする
//! - 画質: 視聴者ごとに `auto`(既定)か固定. `GET`・`POST /whep/{stream}/{session}/layer`(本文 `{"rendition": "480p" | "auto"}`)
//! - `auto`: str0m の帯域推定(TWCC)の 8 割に収まるいちばん上の画質. 下げるのはすぐ、上げるのは 5 秒続いてから.
//!   切り替え先の画質にキーフレームを求め、届いたキーフレームから切り替える(それまでは今の画質を送る)
//! - RTP の時刻は配信の時間軸(`pts`)から作り、画質をまたいでも戻らないようにする(連番・SSRC は str0m が続ける)
//! - 映像と音声は同じ MediaStream(answer の `a=msid` の stream id が同じ)にし、RTCP の送信者レポートの時計も
//!   配信の時間軸から作る(ブラウザが映像と音声を同期できるように)
//! - 視聴の取り消し(API)は [`Viewers::cut`] で切る
//! - 視聴者の PLI・FIR は、今の画質の Track に伝える(source なら受け取りが配信する側に PLI を送る. 500ms に 1 回まで)
//! - 遅れ(受け取りに届いてから送り出すまで)を 10 秒ごとにログに出し、`layer` の答えにも入れる

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant, SystemTime};

use axum::extract::{ConnectInfo, Path, Query, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use str0m::bwe::{Bitrate, BweKind};
use str0m::change::SdpOffer;
use str0m::format::Codec;
use str0m::media::{Frequency, MediaKind, MediaTime, Mid, Pt};
use str0m::{Event, IceConnectionState};
use tokio::sync::{Notify, broadcast, watch};

use crate::Ctx;
use crate::access::{Grant, Request};
use crate::api::bearer;
use crate::config::valid_stream_name;
use crate::http::text;
use crate::streams::{AudioFrame, Rendition, Stream, VideoFrame, recv_opt};
use crate::token::Claims;
use crate::webhook::EventKind;
use crate::webrtc::{CONNECT_TIMEOUT, Polled, Role, Session, WebRtc};

/// 帯域推定の初めの値
const BWE_START_KBPS: u64 = 1500;
/// 推定のうち映像と音声に使う割合(上げる・選ぶとき)
const BWE_USE: f64 = 0.8;
/// 今の画質を続けてよい割合(これを超えたら下げる. 上げる割合との差で、推定の揺れで行き来しないようにする)
const BWE_KEEP: f64 = 1.0;
/// 上の画質に上げるまでに、推定が足りている状態が続く時間
const UP_HOLD: Duration = Duration::from_secs(5);
/// 切り替え先のキーフレームが来ないとき、求め直す間隔
const KEY_RETRY: Duration = Duration::from_secs(1);
/// ビットレートが分からない画質(測り始める前の source)の見積もり
const UNKNOWN_KBPS: u32 = 3000;
/// str0m に渡す時計(送信者レポートの NTP の時刻になる)を、配信の時間軸からこれだけ前にずらす.
/// 時計が今より後だと str0m がレポートの RTP の時刻を作れないため(B フレームの pts は届いた時刻より後になる).
/// 映像と音声で同じだけずらすので、同期には影響しない
const WALLCLOCK_LEAD: Duration = Duration::from_secs(2);

pub fn router(ctx: Arc<Ctx>) -> Router {
    Router::new()
        .route("/whep/{stream}", post(play))
        .route(
            "/whep/{stream}/{session}",
            axum::routing::delete(stop).patch(|| async { StatusCode::METHOD_NOT_ALLOWED }),
        )
        .route("/whep/{stream}/{session}/layer", get(get_layer).post(set_layer))
        .with_state(ctx)
}

/// 視聴者の選んだ画質
#[derive(Debug, Clone, PartialEq, Eq)]
enum Choice {
    Auto,
    Fixed(String),
}

impl Choice {
    fn parse(s: Option<&str>) -> Choice {
        match s {
            None | Some("") | Some("auto") => Choice::Auto,
            Some(id) => Choice::Fixed(id.to_string()),
        }
    }

    fn label(&self) -> String {
        match self {
            Choice::Auto => "auto".into(),
            Choice::Fixed(id) => id.clone(),
        }
    }
}

/// 視聴の様子(`layer` の答え)
#[derive(Debug, Clone, Default, Serialize)]
pub struct ViewerStatus {
    /// `auto` か画質の ID
    pub mode: String,
    /// 今送っている画質
    pub current: Option<String>,
    /// 切り替え先(キーフレーム待ち)
    pub pending: Option<String>,
    /// 帯域推定(kbps)
    pub estimate_kbps: Option<u64>,
    /// 往復の時間(ms)
    pub rtt_ms: Option<f32>,
    /// サーバーの中の遅れ(受け取りに届いてから送り出すまで. 直近 10 秒の平均・最大. ms)
    pub delay_ms: f32,
    pub delay_max_ms: f32,
    /// 送った映像のフレーム
    pub frames: u64,
    pub renditions: Vec<RenditionChoice>,
}

#[derive(Debug, Clone, Serialize)]
pub struct RenditionChoice {
    pub id: String,
    pub width: u32,
    pub height: u32,
    pub bitrate_kbps: u32,
}

pub struct Viewer {
    stream: String,
    /// 視聴トークンで許可したときの中身(取り消しで `sub` を見る)
    token: Option<Claims>,
    choice: watch::Sender<Choice>,
    status: Mutex<ViewerStatus>,
    stop: Notify,
    /// 終える理由(`stop` の前に入れる)
    stop_reason: Mutex<Option<String>>,
}

impl Viewer {
    fn stop(&self, reason: &str) {
        self.stop_reason.lock().get_or_insert_with(|| reason.to_string());
        self.stop.notify_one();
    }
}

/// 視聴中のセッション(DELETE と画質の選択のため)
#[derive(Default)]
pub struct Viewers {
    map: Mutex<HashMap<String, Arc<Viewer>>>,
}

impl Viewers {
    fn get(&self, stream: &str, id: &str) -> Option<Arc<Viewer>> {
        self.map.lock().get(id).filter(|v| v.stream == stream).cloned()
    }

    /// 視聴中の数
    pub fn count(&self) -> usize {
        self.map.lock().len()
    }

    /// ストリームを視聴中の数
    pub fn count_for(&self, stream: &str) -> usize {
        self.map.lock().values().filter(|v| v.stream == stream).count()
    }

    /// ストリームの視聴を切る(`sub` を指定したら、その `sub` の視聴トークンで見ているものだけ). 切った数を返す
    pub fn cut(&self, stream: &str, sub: Option<&str>) -> usize {
        let g = self.map.lock();
        let hit = g
            .values()
            .filter(|v| v.stream == stream)
            .filter(|v| sub.is_none() || v.token.as_ref().and_then(|c| c.sub.as_deref()) == sub);
        hit.map(|v| v.stop("視聴を取り消しました")).count()
    }
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct PlayQuery {
    token: Option<String>,
    /// 初めの画質(`auto` か ID)
    rendition: Option<String>,
}

fn full() -> Response {
    text(StatusCode::SERVICE_UNAVAILABLE, "視聴が多すぎます")
}

async fn play(
    State(ctx): State<Arc<Ctx>>,
    Path(name): Path<String>,
    Query(q): Query<PlayQuery>,
    ConnectInfo(remote): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    body: String,
) -> Response {
    let Some(net) = ctx.webrtc.clone() else {
        return text(StatusCode::NOT_FOUND, "WHEP は使えません");
    };
    // 名前はログと Webhook に出るので、問い合わせる前に確かめる
    if !valid_stream_name(&name) {
        return text(StatusCode::BAD_REQUEST, crate::config::BAD_STREAM_NAME);
    }
    if net.is_full(Role::Play) {
        return full();
    }
    // 配信していなければ、Webhook に問い合わせる前に断る(認証の前の要求で Webhook を埋めさせない)
    if ctx.hub.get(&name).is_none() {
        return text(StatusCode::NOT_FOUND, crate::http::not_live(&name));
    }
    let sid = hex::encode(rand::random::<[u8; 16]>());
    let offer = match SdpOffer::from_sdp_string(&one_stream(&body, &sid)) {
        Ok(o) => o,
        Err(e) => return text(StatusCode::BAD_REQUEST, format!("SDP の offer が不正です: {e}")),
    };
    let token = bearer(&headers).map(str::to_string).or(q.token).filter(|t| !t.is_empty());
    let req = Request {
        stream: name.clone(),
        protocol: "whep",
        remote: Some(remote),
        secret: token,
        session: Some(sid.clone()),
    };
    let (until, token) = match ctx.access.authorize_play(&req).await {
        Grant::Allowed { until, token } => (until, token),
        Grant::Denied(reason) => {
            tracing::info!("視聴を断りました: {name}({remote}): {reason}");
            let code = if req.secret.is_none() { StatusCode::UNAUTHORIZED } else { StatusCode::FORBIDDEN };
            return text(code, reason);
        }
    };
    let Some(stream) = ctx.hub.get(&name) else {
        return text(StatusCode::NOT_FOUND, crate::http::not_live(&name));
    };
    let choice = Choice::parse(q.rendition.as_deref());
    if let Choice::Fixed(id) = &choice
        && stream.rendition(id).is_none()
    {
        return text(StatusCode::BAD_REQUEST, format!("画質 {id} はありません"));
    }
    let cfg = WebRtc::rtc_config()
        .enable_bwe(Some(Bitrate::kbps(BWE_START_KBPS)))
        .set_stats_interval(Some(Duration::from_secs(1)));
    let mut rtc = match net.new_rtc(cfg) {
        Ok(r) => r,
        Err(e) => return text(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    };
    let answer = match rtc.sdp_api().accept_offer(offer) {
        Ok(a) => a.to_sdp_string(),
        Err(e) => return text(StatusCode::BAD_REQUEST, format!("offer を受けられません: {e}")),
    };
    let viewer = Arc::new(Viewer {
        stream: name.clone(),
        token,
        choice: watch::channel(choice.clone()).0,
        status: Mutex::new(ViewerStatus { mode: choice.label(), ..Default::default() }),
        stop: Notify::new(),
        stop_reason: Mutex::new(None),
    });
    ctx.viewers.map.lock().insert(sid.clone(), viewer.clone());
    // 許可を確かめてから登録するまでの間に取り消されたとき
    if ctx.access.revoked(viewer.token.as_ref()) {
        ctx.viewers.map.lock().remove(&sid);
        return text(StatusCode::FORBIDDEN, crate::token::TokenError::Revoked.to_string());
    }
    // 許可を確かめている間に埋まったとき
    let Some(mut sess) = net.session(rtc, Role::Play) else {
        ctx.viewers.map.lock().remove(&sid);
        return full();
    };
    if !ctx.config.webrtc.send_limit.is_empty() {
        sess.limit_send(&ctx.config.webrtc.send_limit);
    }
    tracing::info!("WHEP: {name} を見せます({remote}, {}, 画質 {})", short(&sid), choice.label());
    let location = format!("/whep/{name}/{sid}");
    let sid_header = sid.clone();
    {
        let ctx = ctx.clone();
        tokio::spawn(async move {
            let reason = Play::new(stream, viewer, &sid, choice).run(&ctx, sess, until).await;
            tracing::info!("WHEP: {name} の視聴を終えます({}): {reason}", short(&sid));
            ctx.viewers.map.lock().remove(&sid);
            ctx.access.notify_done(EventKind::PlayDone, &req);
        });
    }
    (
        StatusCode::CREATED,
        [
            (header::CONTENT_TYPE, "application/sdp".to_string()),
            (header::LOCATION, location),
            (header::HeaderName::from_static("x-tsumami-session"), sid_header),
        ],
        answer,
    )
        .into_response()
}

/// offer の各メディアの `a=msid` を、視聴ごとの 1 つの stream id(`stream_id`)にそろえる.
/// str0m 0.26 は answer の `a=msid` を offer のものから取り(なければメディアごとに乱数)、後から変える API がないため、
/// 受け取る前の offer に入れる. ブラウザは同じ MediaStream の中でだけ映像と音声を同期する
fn one_stream(offer: &str, stream_id: &str) -> String {
    let mut out = String::with_capacity(offer.len() + 128);
    // 今のメディアの番号と、`a=msid` を入れたか
    let mut media: Option<(usize, bool)> = None;
    let mut n = 0;
    let close = |out: &mut String, media: Option<(usize, bool)>| {
        if let Some((i, false)) = media {
            out.push_str(&format!("a=msid:{stream_id} {stream_id}-{i}\r\n"));
        }
    };
    for line in offer.lines() {
        let line = line.trim_end_matches('\r');
        if line.is_empty() {
            continue;
        }
        if line.starts_with("m=") {
            close(&mut out, media);
            media = Some((n, false));
            n += 1;
        } else if media.is_some() && line.starts_with("a=msid:") {
            continue;
        }
        out.push_str(line);
        out.push_str("\r\n");
        if let Some((i, done @ false)) = &mut media
            && line.starts_with("a=mid:")
        {
            out.push_str(&format!("a=msid:{stream_id} {stream_id}-{i}\r\n"));
            *done = true;
        }
    }
    close(&mut out, media);
    out
}

/// ログ用の短い ID
fn short(sid: &str) -> &str {
    &sid[..8.min(sid.len())]
}

async fn stop(State(ctx): State<Arc<Ctx>>, Path((name, id)): Path<(String, String)>) -> Response {
    match ctx.viewers.get(&name, &id) {
        Some(v) => {
            v.stop("視聴する側が終えました");
            StatusCode::OK.into_response()
        }
        None => text(StatusCode::NOT_FOUND, "その視聴はありません"),
    }
}

async fn get_layer(State(ctx): State<Arc<Ctx>>, Path((name, id)): Path<(String, String)>) -> Response {
    match ctx.viewers.get(&name, &id) {
        Some(v) => Json(v.status.lock().clone()).into_response(),
        None => text(StatusCode::NOT_FOUND, "その視聴はありません"),
    }
}

#[derive(Deserialize)]
struct LayerRequest {
    rendition: String,
}

async fn set_layer(
    State(ctx): State<Arc<Ctx>>,
    Path((name, id)): Path<(String, String)>,
    Json(req): Json<LayerRequest>,
) -> Response {
    let Some(v) = ctx.viewers.get(&name, &id) else {
        return text(StatusCode::NOT_FOUND, "その視聴はありません");
    };
    let choice = Choice::parse(Some(&req.rendition));
    if let Choice::Fixed(r) = &choice
        && ctx.hub.get(&name).and_then(|s| s.rendition(r)).is_none()
    {
        return text(StatusCode::BAD_REQUEST, format!("画質 {r} はありません"));
    }
    v.choice.send_replace(choice);
    Json(v.status.lock().clone()).into_response()
}

/// 送っている画質
struct Current {
    rendition: Arc<Rendition>,
    rx: broadcast::Receiver<Arc<VideoFrame>>,
}

/// 切り替え先(キーフレーム待ち)
struct Pending {
    rendition: Arc<Rendition>,
    rx: broadcast::Receiver<Arc<VideoFrame>>,
    asked: Instant,
}

/// 10 秒ごとの遅れ
#[derive(Default)]
struct DelayMeter {
    sum: Duration,
    max: Duration,
    n: u32,
}

/// 1 つの視聴
struct Play {
    stream: Arc<Stream>,
    viewer: Arc<Viewer>,
    sid: String,
    choice: Choice,
    kinds: HashMap<Mid, MediaKind>,
    video: Option<(Mid, Pt)>,
    audio: Option<(Mid, Pt)>,
    connected: bool,
    cur: Option<Current>,
    pending: Option<Pending>,
    need_key: bool,
    audio_rx: Option<broadcast::Receiver<Arc<AudioFrame>>>,
    /// 帯域推定(bps)
    estimate: Option<u64>,
    rtt: Option<Duration>,
    /// 上の画質が収まり始めた時刻
    up_since: Option<Instant>,
    /// 帯域推定に伝えた、送りたいビットレート(kbps)
    desired: u64,
    /// 前に送った映像の RTP の時刻(いちばん大きいもの)
    last_rtp: Option<u64>,
    /// 画質を切り替えたとき、時刻が戻らないように足す量
    rtp_offset: u64,
    /// 画質を切り替えた直後(次に送るフレームで `rtp_offset` を決める)
    switched: bool,
    frames: u64,
    meter: DelayMeter,
    last: (f32, f32),
    last_log: Instant,
    /// ABR に復号を続けてもらっている(自動のとき)
    warm: bool,
}

/// 推定に収まるかの判定に使う、画質ごとのビットレート(`all` と同じ順). source は測った値、下の画質は目標.
/// 下の画質は上の画質より多くは使わないとみなす(動きの少ない映像では、source が下の画質の目標より小さいことがある)
fn needs_kbps(all: &[Arc<Rendition>]) -> Vec<u32> {
    let mut cap = u32::MAX;
    all.iter()
        .map(|r| {
            let k = match r.track.info().bitrate_kbps {
                0 => UNKNOWN_KBPS,
                k => k,
            };
            cap = cap.min(k);
            cap
        })
        .collect()
}

impl Play {
    fn new(stream: Arc<Stream>, viewer: Arc<Viewer>, sid: &str, choice: Choice) -> Play {
        Play {
            stream,
            viewer,
            sid: sid.to_string(),
            choice,
            kinds: HashMap::new(),
            video: None,
            audio: None,
            connected: false,
            cur: None,
            pending: None,
            need_key: true,
            audio_rx: None,
            estimate: None,
            rtt: None,
            up_since: None,
            desired: 0,
            last_rtp: None,
            rtp_offset: 0,
            switched: false,
            frames: 0,
            meter: DelayMeter::default(),
            last: (0.0, 0.0),
            last_log: Instant::now(),
            warm: false,
        }
    }

    fn name(&self) -> String {
        format!("{}({})", self.stream.name, short(&self.sid))
    }

    async fn run(mut self, ctx: &Arc<Ctx>, mut sess: Session, until: Option<SystemTime>) -> String {
        let connect_deadline = Instant::now() + CONNECT_TIMEOUT;
        let mut choice_rx = self.viewer.choice.subscribe();
        let mut tick = tokio::time::interval(Duration::from_millis(500));
        let expire = async {
            match until {
                Some(t) => tokio::time::sleep(t.duration_since(SystemTime::now()).unwrap_or_default()).await,
                None => std::future::pending().await,
            }
        };
        tokio::pin!(expire);
        let stream = self.stream.clone();
        let viewer = self.viewer.clone();
        let reason = loop {
            let deadline = loop {
                match sess.poll() {
                    Ok(Polled::Timeout(t)) => break Ok(t),
                    Ok(Polled::Event(e)) => {
                        if let Err(r) = self.on_event(&mut sess, e) {
                            break Err(r);
                        }
                    }
                    Err(e) => break Err(format!("WebRTC の誤り: {e}")),
                }
            };
            let deadline = match deadline {
                Ok(d) => d,
                Err(r) => break r,
            };
            tokio::select! {
                r = sess.input(deadline) => match r {
                    Ok(true) => {}
                    Ok(false) => break "セッションが終わりました".into(),
                    Err(e) => break format!("WebRTC の誤り: {e}"),
                },
                f = recv_opt(self.cur.as_mut().map(|c| &mut c.rx)) => self.on_video(&mut sess, f, false),
                f = recv_opt(self.pending.as_mut().map(|p| &mut p.rx)) => self.on_video(&mut sess, f, true),
                a = recv_opt(self.audio_rx.as_mut()) => self.on_audio(&mut sess, a),
                r = choice_rx.changed() => {
                    if r.is_ok() {
                        let c = choice_rx.borrow_and_update().clone();
                        self.set_choice(&mut sess, c);
                    }
                }
                _ = tick.tick() => {
                    self.follow_removed(&mut sess);
                    self.adapt(&mut sess);
                    self.report();
                }
                _ = viewer.stop.notified() => break viewer.stop_reason.lock().take().unwrap_or_default(),
                _ = stream.closed() => break "配信が終わりました".into(),
                _ = &mut expire => break "許可の期限が切れました".into(),
                _ = ctx.shutdown.wait() => break "サーバーを止めます".into(),
                _ = tokio::time::sleep_until(connect_deadline.into()), if !self.connected => break "つながりませんでした".into(),
            }
        };
        if self.warm {
            self.stream.abr_warm.fetch_sub(1, Ordering::Relaxed);
        }
        reason
    }

    fn on_event(&mut self, sess: &mut Session, e: Event) -> Result<(), String> {
        match e {
            Event::Connected => {
                self.connected = true;
                tracing::info!("WHEP: {} がつながりました", self.name());
                self.start_media(sess);
            }
            Event::IceConnectionStateChange(IceConnectionState::Disconnected) => return Err("接続が切れました".into()),
            Event::MediaAdded(m) => {
                self.kinds.insert(m.mid, m.kind);
                self.start_media(sess);
            }
            Event::KeyframeRequest(r) if self.video.is_some_and(|(m, _)| m == r.mid) => {
                if let Some(c) = &self.cur {
                    c.rendition.track.request_keyframe();
                }
            }
            Event::EgressBitrateEstimate(BweKind::Twcc { estimate, .. }) => {
                self.estimate = Some(estimate.as_u64());
                self.adapt(sess);
            }
            Event::PeerStats(s) => self.rtt = s.rtt,
            _ => {}
        }
        Ok(())
    }

    /// つながっていて、送る PT が決まったら、送り始める(つながるのと MediaAdded のどちらが先でもよい)
    fn start_media(&mut self, sess: &mut Session) {
        if !self.connected {
            return;
        }
        if self.video.is_none() {
            self.video = self.pick_pt(sess, MediaKind::Video);
            if self.video.is_some() {
                let c = self.choice.clone();
                self.set_choice(sess, c);
            }
        }
        if self.audio.is_none() {
            self.audio = self.pick_pt(sess, MediaKind::Audio);
            if self.audio.is_some() && self.stream.audio_codec.is_some() {
                // RTMP(AAC)の配信は、受け手がいる間だけ受け取りが Opus を作る
                self.audio_rx = Some(self.stream.opus.subscribe());
            }
        }
    }

    /// 送る PT. H.264 は packetization-mode=1 の Constrained Baseline を優先する
    fn pick_pt(&self, sess: &mut Session, kind: MediaKind) -> Option<(Mid, Pt)> {
        let mid = self.kinds.iter().find(|(_, k)| **k == kind).map(|(m, _)| *m)?;
        let w = sess.rtc().writer(mid)?;
        let pt = match kind {
            MediaKind::Audio => w.payload_params().find(|p| p.spec().codec == Codec::Opus).map(|p| p.pt()),
            MediaKind::Video => {
                let h264: Vec<_> = w.payload_params().filter(|p| p.spec().codec == Codec::H264).collect();
                let score = |p: &&&str0m::format::PayloadParams| {
                    let f = p.spec().format;
                    (f.packetization_mode == Some(1)) as u8 * 2
                        + (f.profile_level_id.map(|v| v >> 8) == Some(0x42e0)) as u8
                };
                h264.iter().max_by_key(score).map(|p| p.pt())
            }
        }?;
        Some((mid, pt))
    }

    fn renditions(&self) -> Vec<Arc<Rendition>> {
        self.stream.renditions()
    }

    fn audio_kbps(&self) -> u32 {
        if self.audio_rx.is_some() { self.stream.opus.info().bitrate_kbps.max(64) } else { 0 }
    }

    /// 画質の選び方が変わった(初め・視聴者の選択)
    fn set_choice(&mut self, sess: &mut Session, c: Choice) {
        let auto = c == Choice::Auto;
        if auto != self.warm {
            self.warm = auto;
            if auto {
                self.stream.abr_warm.fetch_add(1, Ordering::Relaxed);
            } else {
                self.stream.abr_warm.fetch_sub(1, Ordering::Relaxed);
            }
        }
        self.choice = c;
        self.up_since = None;
        if self.video.is_none() {
            self.publish_status();
            return;
        }
        match self.choice.clone() {
            Choice::Fixed(id) => match self.stream.rendition(&id) {
                Some(r) => self.switch(r),
                None => tracing::info!("WHEP: {}: 画質 {id} はありません", self.name()),
            },
            Choice::Auto => {
                let t = self.auto_target();
                self.switch(t);
            }
        }
        self.update_bwe(sess);
        self.publish_status();
    }

    /// 見ている画質が除かれた(source の解像度が下がった)ら移る. 自動なら推定に収まる画質、固定なら高さのいちばん近い画質
    fn follow_removed(&mut self, sess: &mut Session) {
        let all = self.renditions();
        let gone = |r: &Arc<Rendition>| !all.iter().any(|x| Arc::ptr_eq(x, r));
        if self.pending.as_ref().is_some_and(|p| gone(&p.rendition)) {
            self.pending = None;
        }
        let Some(cur) = self.cur.as_ref().map(|c| c.rendition.clone()) else { return };
        if !gone(&cur) || self.pending.is_some() {
            return;
        }
        let target = match self.choice {
            Choice::Auto => self.auto_target(),
            Choice::Fixed(_) => {
                let h = cur.track.info().height as i64;
                all.iter()
                    .min_by_key(|r| (r.track.info().height as i64 - h).abs())
                    .cloned()
                    .unwrap_or_else(|| all[0].clone())
            }
        };
        tracing::info!("WHEP: {}: 画質 {} がなくなったので {} にします", self.name(), cur.id, target.id);
        if target.id == cur.id {
            // 同じ名前で作り直された段: 受け直して、キーフレームから続ける
            target.track.request_keyframe();
            self.cur = Some(Current { rx: target.track.subscribe(), rendition: target });
            self.need_key = true;
            self.switched = true;
        } else {
            self.switch(target);
        }
        self.update_bwe(sess);
        self.publish_status();
    }

    /// 推定に収まるいちばん上の画質(収まらなければいちばん下)
    fn auto_target(&self) -> Arc<Rendition> {
        let all = self.renditions();
        let i = self.fitting(&all, BWE_USE);
        all[i].clone()
    }

    /// 推定の `share` 倍から音声を引いた量に収まる、いちばん上の画質の位置(収まらなければいちばん下)
    fn fitting(&self, all: &[Arc<Rendition>], share: f64) -> usize {
        let est = self.estimate.map(|b| b / 1000).unwrap_or(BWE_START_KBPS) as f64;
        let budget = est * share - self.audio_kbps() as f64;
        needs_kbps(all).iter().position(|&k| k as f64 <= budget).unwrap_or(all.len() - 1)
    }

    /// 自動のとき: 今の画質が推定に収まらなくなったらすぐ下げ、上の画質が収まる状態が 5 秒続いたら 1 段上げる
    fn adapt(&mut self, sess: &mut Session) {
        if self.choice != Choice::Auto || self.video.is_none() {
            return;
        }
        let all = self.renditions();
        let rank = |id: &str| all.iter().position(|r| r.id == id).unwrap_or(usize::MAX);
        let now_id = match (&self.pending, &self.cur) {
            (Some(p), _) => p.rendition.id.clone(),
            (None, Some(c)) => c.rendition.id.clone(),
            _ => return,
        };
        let n = rank(&now_id);
        let t = self.fitting(&all, BWE_USE);
        let target = all[t].clone();
        // 下げるのは、今の画質が推定の `BWE_KEEP` 倍にも収まらないとき
        if t > n && self.fitting(&all, BWE_KEEP) > n {
            self.up_since = None;
            tracing::info!(
                "WHEP: {}: 推定 {}kbps に下がったので {} → {}",
                self.name(),
                self.estimate.unwrap_or(0) / 1000,
                now_id,
                target.id
            );
            self.switch(target);
        } else if t < n && n != usize::MAX {
            let since = *self.up_since.get_or_insert_with(Instant::now);
            if since.elapsed() >= UP_HOLD {
                self.up_since = None;
                // 上げるのは 1 段ずつ
                let next = all[n - 1].clone();
                tracing::info!(
                    "WHEP: {}: 推定 {}kbps が続いたので {} → {}",
                    self.name(),
                    self.estimate.unwrap_or(0) / 1000,
                    now_id,
                    next.id
                );
                self.switch(next);
            }
        } else {
            self.up_since = None;
        }
        self.update_bwe(sess);
    }

    /// 帯域推定に、送りたいビットレート(1 つ上の画質が収まる量)を伝える. 推定はそこまで探りに行く
    fn update_bwe(&mut self, sess: &mut Session) {
        let all = self.renditions();
        let now_id = self.pending.as_ref().map(|p| &p.rendition).or(self.cur.as_ref().map(|c| &c.rendition));
        let Some(now) = now_id else { return };
        let n = all.iter().position(|r| r.id == now.id).unwrap_or(0);
        let needs = needs_kbps(&all);
        let goal = match &self.choice {
            Choice::Auto if n > 0 => needs[n - 1],
            _ => needs[n],
        };
        let desired = ((goal + self.audio_kbps()) as f64 / BWE_USE) as u64;
        if desired != self.desired {
            self.desired = desired;
            sess.rtc().bwe().set_bitrate(Bitrate::ZERO, Bitrate::kbps(desired));
        }
    }

    /// 画質を変える. 初めはすぐ、途中ならキーフレームを待つ
    fn switch(&mut self, r: Arc<Rendition>) {
        if self.cur.as_ref().is_some_and(|c| c.rendition.id == r.id) {
            self.pending = None;
            return;
        }
        if self.pending.as_ref().is_some_and(|p| p.rendition.id == r.id) {
            return;
        }
        r.track.request_keyframe();
        let rx = r.track.subscribe();
        if self.cur.is_none() {
            self.cur = Some(Current { rendition: r, rx });
            self.need_key = true;
        } else {
            self.pending = Some(Pending { rendition: r, rx, asked: Instant::now() });
        }
        self.publish_status();
    }

    fn on_video(&mut self, sess: &mut Session, f: Result<Arc<VideoFrame>, broadcast::error::RecvError>, pending: bool) {
        let f = match f {
            Ok(f) => f,
            Err(broadcast::error::RecvError::Lagged(_)) => {
                // 遅れたので、次のキーフレームから
                let r = if pending {
                    self.pending.as_ref().map(|p| &p.rendition)
                } else {
                    self.cur.as_ref().map(|c| &c.rendition)
                };
                if let Some(r) = r {
                    r.track.request_keyframe();
                }
                if !pending {
                    self.need_key = true;
                }
                return;
            }
            Err(broadcast::error::RecvError::Closed) => return,
        };
        if pending {
            let Some(p) = self.pending.as_mut() else { return };
            if !f.keyframe {
                if p.asked.elapsed() >= KEY_RETRY {
                    p.rendition.track.request_keyframe();
                    p.asked = Instant::now();
                }
                return;
            }
            let p = self.pending.take().expect("ある");
            let from = self.cur.as_ref().map(|c| c.rendition.id.clone()).unwrap_or_default();
            tracing::info!("WHEP: {}: 画質を切り替えました {from} → {}", self.name(), p.rendition.id);
            self.cur = Some(Current { rendition: p.rendition, rx: p.rx });
            self.need_key = false;
            self.switched = true;
            self.publish_status();
        } else if self.need_key {
            if !f.keyframe {
                return;
            }
            self.need_key = false;
        }
        self.write_video(sess, &f);
    }

    fn write_video(&mut self, sess: &mut Session, f: &VideoFrame) {
        let Some((mid, pt)) = self.video else { return };
        // 画質を切り替えても時刻が戻らないように、切り替えのときだけずらす量を決め直す
        // (下の画質は変換のぶん少し遅れて届く. source に戻ると 0 に戻る. 同じ画質の中では B フレームの順のまま)
        let raw = f.pts_us.max(0) as u64 * 90 / 1000;
        if std::mem::take(&mut self.switched) {
            self.rtp_offset = self.last_rtp.map(|l| (l + 1).saturating_sub(raw)).unwrap_or(0);
        }
        let rtp = raw + self.rtp_offset;
        self.last_rtp = Some(self.last_rtp.map_or(rtp, |l| l.max(rtp)));
        let wall = self.wallclock(f.pts_us);
        let Some(w) = sess.rtc().writer(mid) else { return };
        if let Err(e) = w.write(pt, wall, MediaTime::new(rtp, Frequency::NINETY_KHZ), f.shared_data()) {
            tracing::debug!("WHEP: {}: 映像を送れません: {e}", self.name());
            return;
        }
        self.frames += 1;
        let d = f.arrival.elapsed();
        self.meter.sum += d;
        self.meter.max = self.meter.max.max(d);
        self.meter.n += 1;
    }

    fn on_audio(&mut self, sess: &mut Session, a: Result<Arc<AudioFrame>, broadcast::error::RecvError>) {
        let Ok(a) = a else { return };
        let Some((mid, pt)) = self.audio else { return };
        let rtp = a.pts_us.max(0) as u64 * 48 / 1000;
        let wall = self.wallclock(a.pts_us);
        if let Some(w) = sess.rtc().writer(mid) {
            let _ = w.write(pt, wall, MediaTime::new(rtp, Frequency::FORTY_EIGHT_KHZ), Arc::<[u8]>::from(&a.data[..]));
        }
    }

    /// str0m に渡す時計(送信者レポートの NTP の時刻になる). 届いた時刻ではなく配信の時間軸の `pts` から作り、
    /// 映像と音声で「RTP の時刻 ↔ 時計」の対応をそろえる(映像の RTP の時刻を画質の切り替えでずらしても、時計は `pts` のまま)
    fn wallclock(&self, pts_us: i64) -> Instant {
        let epoch = self.stream.epoch;
        let base = epoch.checked_sub(WALLCLOCK_LEAD).unwrap_or(epoch);
        (base + Duration::from_micros(pts_us.max(0) as u64)).min(Instant::now())
    }

    fn publish_status(&self) {
        let renditions = self
            .renditions()
            .iter()
            .map(|r| {
                let i = r.track.info();
                RenditionChoice { id: r.id.clone(), width: i.width, height: i.height, bitrate_kbps: i.bitrate_kbps }
            })
            .collect();
        *self.viewer.status.lock() = ViewerStatus {
            mode: self.choice.label(),
            current: self.cur.as_ref().map(|c| c.rendition.id.clone()),
            pending: self.pending.as_ref().map(|p| p.rendition.id.clone()),
            estimate_kbps: self.estimate.map(|b| b / 1000),
            rtt_ms: self.rtt.map(|d| d.as_secs_f32() * 1000.0),
            delay_ms: self.last.0,
            delay_max_ms: self.last.1,
            frames: self.frames,
            renditions,
        };
    }

    /// 様子を更新し、10 秒ごとにログに出す
    fn report(&mut self) {
        if self.last_log.elapsed() >= Duration::from_secs(10) {
            let m = std::mem::take(&mut self.meter);
            self.last =
                ((m.sum.as_secs_f64() * 1000.0 / m.n.max(1) as f64) as f32, (m.max.as_secs_f64() * 1000.0) as f32);
            tracing::info!(
                "WHEP: {}: 画質 {}({})、推定 {:?}kbps、往復 {:?}、サーバーの中の遅れ 平均 {:.1}ms・最大 {:.1}ms、送った映像 {} フレーム",
                self.name(),
                self.cur.as_ref().map(|c| c.rendition.id.as_str()).unwrap_or("-"),
                self.choice.label(),
                self.estimate.map(|b| b / 1000),
                self.rtt,
                self.last.0,
                self.last.1,
                self.frames
            );
            self.last_log = Instant::now();
        }
        self.publish_status();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_stream_sets_msid() {
        let offer = "v=0\r\nm=video 9 UDP/TLS/RTP/SAVPF 96\r\nc=IN IP4 0.0.0.0\r\na=mid:0\r\na=msid:- t1\r\na=recvonly\r\n\
                     m=audio 9 UDP/TLS/RTP/SAVPF 111\r\nc=IN IP4 0.0.0.0\r\na=recvonly\r\n";
        let s = one_stream(offer, "s1");
        let msids: Vec<&str> = s.lines().filter(|l| l.starts_with("a=msid:")).collect();
        assert_eq!(msids, ["a=msid:s1 s1-0", "a=msid:s1 s1-1"], "{s}");
        // a=mid の直後(なければメディアの終わり)
        assert!(s.contains("a=mid:0\r\na=msid:s1 s1-0\r\na=recvonly\r\n"), "{s}");
        assert!(s.ends_with("a=recvonly\r\na=msid:s1 s1-1\r\n"), "{s}");
    }
}
