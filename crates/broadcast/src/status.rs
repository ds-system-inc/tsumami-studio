//! 配信先の tsumami-server から、自分の配信の状態を読む(`GET /whip/{stream}/status`、`Authorization: Bearer <ストリームキー>`).
//! 仕様は docs/11-server.md の「配信する側の状態」. ほかのサーバーでは読めない(404 など)ので、読めなくても配信は続ける.

use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

/// サーバーから見た配信の状態(知らない項目は既定の値)
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ServerStatus {
    /// サーバーが受けているか
    pub live: bool,
    pub name: String,
    /// `whip` / `rtmp`
    pub ingest: String,
    pub started_at: u64,
    /// サーバーの時刻(UNIX 時刻・ミリ秒)
    pub server_time_ms: u64,
    /// 映像も音声も届いていない時間(ミリ秒)
    pub media_idle_ms: u64,
    pub video: VideoInfo,
    pub audio_kbps: u32,
    pub stats: IngestStats,
    pub viewers: Viewers,
    /// ABR で作っている画質
    pub renditions: Vec<Rendition>,
    /// サーバーで録画中か
    pub recording: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct VideoInfo {
    pub codec: String,
    pub width: u32,
    pub height: u32,
    /// 届いているフレームレート
    pub fps: f32,
    /// 届いている映像のビットレート(kbps)
    pub bitrate_kbps: u32,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct IngestStats {
    pub video_frames: u64,
    pub keyframes: u64,
    pub audio_frames: u64,
    pub bytes: u64,
    pub keyframe_interval_ms: u64,
    /// 前が欠けたまま届いたフレームの数(配信の始めから)
    pub gaps: u64,
    /// 映像のパケットの損失率(千分率)
    pub loss_permille: u64,
    /// 届くのが遅れている目安(ミリ秒)
    pub lag_ms: u64,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Viewers {
    pub whep: usize,
    pub hls: usize,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Rendition {
    pub id: String,
    pub width: u32,
    pub height: u32,
    pub bitrate_kbps: u32,
    pub viewers: usize,
    pub transcode: Option<Transcode>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Transcode {
    pub active: bool,
    pub frames: u64,
    pub fps: f32,
    pub delay_ms: f32,
    pub delay_max_ms: f32,
}

/// 状態を読む URL. `custom` があればそれ、なければ WHIP のエンドポイント(`…/whip/{stream}`)に `/status` を足したもの.
/// RTMP は HTTP の場所が分からないので `custom` が要る
pub fn status_url(kind: &str, endpoint: &str, custom: &str) -> Option<String> {
    let custom = custom.trim();
    if !custom.is_empty() {
        return Some(custom.to_string());
    }
    if kind != "whip" {
        return None;
    }
    let mut u = url::Url::parse(endpoint).ok()?;
    let segs: Vec<String> = u.path_segments()?.filter(|s| !s.is_empty()).map(str::to_string).collect();
    match segs.as_slice() {
        [.., w, _name] if w == "whip" => {}
        _ => return None,
    }
    u.set_query(None);
    u.set_fragment(None);
    let path = format!("{}/status", u.path().trim_end_matches('/'));
    u.set_path(&path);
    Some(u.to_string())
}

/// 状態を読む HTTP のクライアント(読むたびに使い回す. 転送には従わない)
pub fn agent() -> ureq::Agent {
    crate::http_agent(Duration::from_secs(3), true)
}

/// 状態を 1 回だけ読む(ブロックする). 続けて読むなら [`agent`] を使い回して [`fetch_with`]
pub fn fetch(url: &str, token: Option<&str>) -> Result<(ServerStatus, u64)> {
    fetch_with(&agent(), url, token)
}

/// 状態を読む(ブロックする. 別のスレッドで呼ぶ). agent は [`agent`]. 答えまでの往復の時間(ミリ秒)も返す. 誤りは `HTTP 404` などの短い文
pub fn fetch_with(agent: &ureq::Agent, url: &str, token: Option<&str>) -> Result<(ServerStatus, u64)> {
    let mut req = agent.get(url);
    if let Some(t) = token.filter(|t| !t.is_empty()) {
        crate::check_plain_http(url, "ストリームキー")?;
        req = req.header("Authorization", &format!("Bearer {t}"));
    }
    let t0 = Instant::now();
    // 誤りの文には URL(ストリーム名)を入れない
    let mut resp = req.call().map_err(|e| match e {
        ureq::Error::StatusCode(c) => anyhow::anyhow!("HTTP {c}"),
        e => anyhow::anyhow!("{e}"),
    })?;
    let rtt = t0.elapsed().as_millis() as u64;
    let body = resp.body_mut().read_to_string()?;
    let s: ServerStatus = serde_json::from_str(&body).context("答えが配信の状態ではありません")?;
    Ok((s, rtt))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 状態の_url() {
        assert_eq!(
            status_url("whip", "https://live.example.com/whip/main", "").as_deref(),
            Some("https://live.example.com/whip/main/status")
        );
        assert_eq!(
            status_url("whip", "http://127.0.0.1:7700/whip/main/?x=1", "").as_deref(),
            Some("http://127.0.0.1:7700/whip/main/status")
        );
        assert_eq!(status_url("whip", "https://other.example.com/ingest/abc", ""), None);
        assert_eq!(status_url("rtmp", "rtmp://live.example.com/live", ""), None);
        assert_eq!(
            status_url("rtmp", "rtmp://live.example.com/live", " https://live.example.com/whip/main/status ")
                .as_deref(),
            Some("https://live.example.com/whip/main/status")
        );
    }

    #[test]
    fn 知らない項目と足りない項目() {
        let s: ServerStatus =
            serde_json::from_str(r#"{"live":true,"video":{"fps":29.5},"stats":{"gaps":3},"extra":1}"#).unwrap();
        assert!(s.live);
        assert_eq!((s.video.fps, s.stats.gaps, s.viewers.whep), (29.5, 3, 0));
    }
}
