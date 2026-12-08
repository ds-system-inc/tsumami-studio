//! Webhook: 配信・視聴の許可を外部のサービスに問い合わせ、終わったことを知らせる.
//!
//! - 本文は JSON の [`Event`]. `POST` で送る
//! - 署名: `X-Tsumami-Timestamp: <UNIX 時刻>`、`X-Tsumami-Signature: v1=<hex(HMAC-SHA256(鍵, "<時刻>.<本文>"))>`.
//!   受け手は時刻のずれ(例 5 分以内)と署名を確かめる([`verify`])
//! - 許可の問い合わせ(`publish`・`play`)は、2xx の答えの JSON の [`Decision`] に従う. 答えがない・読めないときは設定に従う
//! - 知らせ(`publish_done` など)は答えを待たない

use std::time::{Duration, SystemTime};

use hmac::{Hmac, KeyInit, Mac};
use serde::{Deserialize, Serialize};
use sha2::Sha256;

use crate::config::WebhookConfig;
use crate::token::unix;

pub const HEADER_TIMESTAMP: &str = "X-Tsumami-Timestamp";
pub const HEADER_SIGNATURE: &str = "X-Tsumami-Signature";
pub const HEADER_EVENT: &str = "X-Tsumami-Event";

/// 同時に送る数の上限. 送るのは別のスレッド(spawn_blocking)なので、認証の前の要求(視聴の `play` など)を大量に送られても、
/// スレッドを使い切らないように. 空きを待つのは `timeout_ms` まで(過ぎたら `deny_on_error` によらず断る)
const MAX_IN_FLIGHT: usize = 32;

/// 視聴の問い合わせ(`play`)が同時に使える数. 残りは配信の問い合わせと知らせのために空けておく. 空きがなければ待たずに断る
const MAX_PLAY_IN_FLIGHT: usize = MAX_IN_FLIGHT * 3 / 4;

/// 同時に送る数が上限に達している(問い合わせなら断る. 埋めて `deny_on_error = false` の許可を引き出させない)
#[derive(Debug)]
struct Busy;

impl std::fmt::Display for Busy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("送るものが詰まっています")
    }
}

impl std::error::Error for Busy {}

/// できごとの種類
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EventKind {
    /// 配信を始めてよいか(答えを待つ)
    Publish,
    /// 配信が終わった
    PublishDone,
    /// 視聴を始めてよいか(答えを待つ)
    Play,
    /// 視聴が終わった
    PlayDone,
    /// 録画が終わった(ファイルができた)
    RecordingDone,
}

impl EventKind {
    pub fn as_str(self) -> &'static str {
        match self {
            EventKind::Publish => "publish",
            EventKind::PublishDone => "publish_done",
            EventKind::Play => "play",
            EventKind::PlayDone => "play_done",
            EventKind::RecordingDone => "recording_done",
        }
    }
}

/// Webhook の本文
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Event {
    pub event: Option<EventKind>,
    /// できごとごとの ID(送り直しの見分け用)
    pub id: String,
    /// 送った時刻(UNIX 時刻・秒)
    pub time: u64,
    pub stream: String,
    /// `whip`・`rtmp`・`whep`・`hls`
    #[serde(skip_serializing_if = "Option::is_none")]
    pub protocol: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub remote_addr: Option<String>,
    /// 配信: 送られてきたストリームキー
    #[serde(skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
    /// 視聴: 送られてきた視聴トークン(あれば)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub token: Option<String>,
    /// 視聴: セッションの ID
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session: Option<String>,
    /// 録画: 録画の ID、ファイルの名前と長さ(秒)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub recording: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub file: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub duration_sec: Option<f64>,
}

impl Event {
    pub fn new(kind: EventKind, stream: &str) -> Event {
        Event {
            event: Some(kind),
            id: hex::encode(rand::random::<[u8; 12]>()),
            time: unix(SystemTime::now()),
            stream: stream.to_string(),
            ..Default::default()
        }
    }
}

/// 許可の答え
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Decision {
    pub allow: bool,
    /// 断る理由(ログと、配信・視聴の相手への答えに出す)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// 許可の期限(秒). 過ぎたら配信・視聴を切る. なければ切らない
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_in_sec: Option<u64>,
}

impl Decision {
    pub fn allow() -> Decision {
        Decision { allow: true, reason: None, expires_in_sec: None }
    }

    pub fn deny(reason: impl Into<String>) -> Decision {
        Decision { allow: false, reason: Some(reason.into()), expires_in_sec: None }
    }
}

/// 署名の値(`v1=<hex>`)
pub fn sign(secret: &str, timestamp: u64, body: &[u8]) -> String {
    let mut m = <Hmac<Sha256> as KeyInit>::new_from_slice(secret.as_bytes()).expect("HMAC の鍵は任意の長さでよい");
    m.update(format!("{timestamp}.").as_bytes());
    m.update(body);
    format!("v1={}", hex::encode(m.finalize().into_bytes()))
}

/// 受け手の側の確かめ方(参考とテスト用). 時刻のずれが `tolerance` を超えるものは断る
pub fn verify(secret: &str, timestamp: &str, signature: &str, body: &[u8], tolerance: Duration) -> bool {
    let Ok(ts) = timestamp.parse::<u64>() else { return false };
    if unix(SystemTime::now()).abs_diff(ts) > tolerance.as_secs() {
        return false;
    }
    tsumami_turn::proto::ct_eq(sign(secret, ts, body).as_bytes(), signature.as_bytes())
}

#[derive(Clone)]
pub struct Webhook {
    cfg: WebhookConfig,
    agent: ureq::Agent,
    in_flight: std::sync::Arc<tokio::sync::Semaphore>,
    play_in_flight: std::sync::Arc<tokio::sync::Semaphore>,
}

impl Webhook {
    /// 設定に送り先がなければ None
    pub fn new(cfg: &WebhookConfig) -> Option<Webhook> {
        if cfg.url.is_empty() {
            return None;
        }
        let agent: ureq::Agent = ureq::Agent::config_builder()
            .timeout_global(Some(Duration::from_millis(cfg.timeout_ms)))
            .http_status_as_error(false)
            .build()
            .into();
        Some(Webhook {
            cfg: cfg.clone(),
            agent,
            in_flight: std::sync::Arc::new(tokio::sync::Semaphore::new(MAX_IN_FLIGHT)),
            play_in_flight: std::sync::Arc::new(tokio::sync::Semaphore::new(MAX_PLAY_IN_FLIGHT)),
        })
    }

    /// 送る. 戻り値は (HTTP の状態, 本文)
    async fn post(&self, ev: &Event) -> anyhow::Result<(u16, String)> {
        let wait = Duration::from_millis(self.cfg.timeout_ms);
        let _permit = tokio::time::timeout(wait, self.in_flight.acquire()).await.map_err(|_| Busy)??;
        let body = serde_json::to_vec(ev)?;
        let ts = unix(SystemTime::now());
        let sig = sign(&self.cfg.secret, ts, &body);
        let (agent, url, kind) = (self.agent.clone(), self.cfg.url.clone(), ev.event.map(|k| k.as_str()).unwrap_or(""));
        tokio::task::spawn_blocking(move || {
            let mut r = agent
                .post(&url)
                .header("Content-Type", "application/json")
                .header(HEADER_TIMESTAMP, &ts.to_string())
                .header(HEADER_SIGNATURE, &sig)
                .header(HEADER_EVENT, kind)
                .send(&body[..])?;
            let status = r.status().as_u16();
            let text = r.body_mut().with_config().limit(64 * 1024).read_to_string().unwrap_or_default();
            anyhow::Ok((status, text))
        })
        .await?
    }

    /// 許可を問い合わせる(`publish`・`play`)
    pub async fn ask(&self, ev: &Event) -> Decision {
        let busy = || {
            tracing::warn!("Webhook: {} の問い合わせが混み合っているので断ります", ev.stream);
            Decision::deny("許可の問い合わせが混み合っています")
        };
        let _play = match ev.event {
            Some(EventKind::Play) => match self.play_in_flight.try_acquire() {
                Ok(p) => Some(p),
                Err(_) => return busy(),
            },
            _ => None,
        };
        let on_error = |why: String| {
            tracing::warn!("Webhook: {} の問い合わせに失敗しました: {why}", ev.stream);
            if self.cfg.deny_on_error { Decision::deny("許可を確かめられません") } else { Decision::allow() }
        };
        match self.post(ev).await {
            Ok((s, text)) if (200..300).contains(&s) => match serde_json::from_str::<Decision>(&text) {
                Ok(d) => d,
                Err(e) => on_error(format!("答えを読めません: {e}")),
            },
            // 4xx は「断る」とみなす
            Ok((s, _)) if (400..500).contains(&s) => Decision::deny(format!("Webhook が断りました(HTTP {s})")),
            Ok((s, _)) => on_error(format!("HTTP {s}")),
            Err(e) if e.is::<Busy>() => busy(),
            Err(e) => on_error(format!("{e:#}")),
        }
    }

    /// 知らせる(答えを待たない)
    pub fn notify(&self, ev: Event) {
        let me = self.clone();
        tokio::spawn(async move {
            if let Err(e) = me.post(&ev).await {
                tracing::debug!("Webhook: {} の知らせを送れません: {e:#}", ev.stream);
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use axum::Router;
    use axum::http::{HeaderMap, StatusCode};
    use axum::routing::post;
    use parking_lot::Mutex;

    use super::*;

    #[test]
    fn signature() {
        let body = br#"{"event":"publish"}"#;
        let ts = unix(SystemTime::now());
        let s = sign("k", ts, body);
        assert!(s.starts_with("v1=") && s.len() == 3 + 64);
        assert!(verify("k", &ts.to_string(), &s, body, Duration::from_secs(300)));
        assert!(!verify("other", &ts.to_string(), &s, body, Duration::from_secs(300)));
        assert!(!verify("k", &ts.to_string(), &s, b"{}", Duration::from_secs(300)));
        // 古い時刻は断る(送り直しの悪用を防ぐ)
        let old = ts - 3600;
        assert!(!verify("k", &old.to_string(), &sign("k", old, body), body, Duration::from_secs(300)));
    }

    /// 受け手を立てて、署名を確かめて答えを返させる
    async fn receiver(reply: (StatusCode, &'static str)) -> (String, Arc<Mutex<Vec<Event>>>) {
        let got = Arc::new(Mutex::new(vec![]));
        let g = got.clone();
        let app = Router::new().route(
            "/hook",
            post(move |h: HeaderMap, body: bytes::Bytes| async move {
                let ts = h[HEADER_TIMESTAMP].to_str().unwrap();
                let sig = h[HEADER_SIGNATURE].to_str().unwrap();
                assert!(verify("hook-secret", ts, sig, &body, Duration::from_secs(300)), "署名が違う");
                let ev: Event = serde_json::from_slice(&body).unwrap();
                assert_eq!(h[HEADER_EVENT].to_str().unwrap(), ev.event.unwrap().as_str());
                g.lock().push(ev);
                reply
            }),
        );
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/hook", l.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(l, app).await });
        (url, got)
    }

    fn hook(url: &str, deny_on_error: bool) -> Webhook {
        Webhook::new(&WebhookConfig { url: url.into(), secret: "hook-secret".into(), timeout_ms: 1000, deny_on_error })
            .unwrap()
    }

    #[tokio::test]
    async fn ask_and_notify() {
        let (url, got) = receiver((StatusCode::OK, r#"{"allow":true,"expires_in_sec":30}"#)).await;
        let w = hook(&url, true);
        let mut ev = Event::new(EventKind::Publish, "main");
        ev.key = Some("k".into());
        ev.protocol = Some("whip".into());
        assert_eq!(w.ask(&ev).await, Decision { allow: true, reason: None, expires_in_sec: Some(30) });
        w.notify(Event::new(EventKind::PublishDone, "main"));
        for _ in 0..50 {
            if got.lock().len() == 2 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        {
            let got = got.lock();
            assert_eq!(got[0], ev);
            assert_eq!(got[1].event, Some(EventKind::PublishDone));
        }

        let (url, _) = receiver((StatusCode::OK, r#"{"allow":false,"reason":"no"}"#)).await;
        assert_eq!(hook(&url, true).ask(&ev).await, Decision::deny("no"));
        let (url, _) = receiver((StatusCode::FORBIDDEN, "")).await;
        assert!(!hook(&url, false).ask(&ev).await.allow);
        // 届かないときは設定に従う
        let (url, _) = receiver((StatusCode::INTERNAL_SERVER_ERROR, "")).await;
        assert!(!hook(&url, true).ask(&ev).await.allow);
        assert!(hook(&url, false).ask(&ev).await.allow);
        assert!(!hook("http://127.0.0.1:1/none", true).ask(&ev).await.allow);

        // 混み合っているときは deny_on_error によらず断る
        let (url, _) = receiver((StatusCode::OK, r#"{"allow":true}"#)).await;
        let w = hook(&url, false);
        let play = Event::new(EventKind::Play, "main");
        assert!(w.ask(&play).await.allow);
        let held = w.play_in_flight.acquire_many(MAX_PLAY_IN_FLIGHT as u32).await.unwrap();
        assert!(!w.ask(&play).await.allow, "視聴の問い合わせの空きがない");
        assert!(w.ask(&ev).await.allow, "配信の問い合わせは視聴に埋められない");
        drop(held);
        let _all = w.in_flight.acquire_many(MAX_IN_FLIGHT as u32).await.unwrap();
        assert!(!w.ask(&ev).await.allow);
    }
}
