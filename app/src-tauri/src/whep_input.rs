//! 入力チャネル「サーバーの配信(WHEP)」: tsumami-server の配信(ブラウザーから参加したゲストなど)を WHEP で受け、
//! 映像チャネルと音声チャネル(どちらも `local:<id>`)にする. カメラ・マイクと同じく、ミキサーのストリップ・シーンの入力元・
//! 収録・相手への送信に使える.
//!
//! - 映像: H.264 を復号して映像チャネルに渡す(プレビュー・合成・相手ごとの符号化は [`crate::media`] のまま).
//!   欠けたらキーフレームを求め、届くまで復号しない
//! - 音声: Opus を復号して音声チャネルの入力にする(溜めは 40〜120ms. [`tsumami_engine::audio::feed`])
//! - 切れた・まだ配信していないときは、チャネルを残したまま数秒おきにつなぎ直す. どちらかのチャネルを消すと、両方消して止める
//! - 視聴トークンはメモリにだけ持つ(保存しない・ログや画面に出さない). URL はホストまでしか出さない

use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use parking_lot::Mutex;
use serde::Serialize;
use tauri::State;
use tsumami_broadcast::whep::{KeyframeRequester, Media, Whep, parse_target};
use tsumami_engine::audio::feed::OpusFeed;
use tsumami_engine::audio::io::Ring;
use tsumami_engine::audio::{ChannelSettings, LocalSource};
use tsumami_engine::video::{FrameFn, H264Decoder, is_keyframe};
use tsumami_protocol::{MediaKind, SourceKind};

use crate::SharedApp;
use crate::session::Session;

struct Input {
    audio: u32,
    video: u32,
    label: String,
    /// 画面に出す送り元(ホストまで)
    target: String,
    whep: Whep,
}

#[derive(Default)]
pub struct WhepInputs {
    list: Mutex<Vec<Input>>,
}

/// UI 用
#[derive(Debug, Clone, Serialize)]
pub struct InputView {
    pub audio: u32,
    pub video: u32,
    pub label: String,
    pub target: String,
    pub status: String,
    pub live: bool,
}

impl Input {
    fn view(&self) -> InputView {
        InputView {
            audio: self.audio,
            video: self.video,
            label: self.label.clone(),
            target: self.target.clone(),
            status: self.whep.status.lock().clone(),
            live: self.whep.live.load(std::sync::atomic::Ordering::Relaxed),
        }
    }
}

/// 復号の受け渡し(溜めない. 溢れたら捨ててキーフレームを待つ)
enum VideoMsg {
    Reset,
    Frame { data: Arc<[u8]>, contiguous: bool },
}

/// 追加する(tokio のランタイムの中で呼ぶ). input は WHEP の URL か、まとめて貼れる形([`parse_target`])
pub fn add(state: &SharedApp, session: &Session, input: &str, token: &str, label: &str) -> Result<InputView> {
    let (url, token) = parse_target(input, token)?;
    let target = tsumami_broadcast::redact_url(&url);
    let label = match label.trim() {
        "" => "ゲスト".to_string(),
        l => crate::text::prefix(l, 40).to_string(),
    };
    let kind = SourceKind::Stream { url: target.clone() };
    // 失敗しうるものはチャネルを作る前に
    let ring = Ring::new(2);
    let mut feed = OpusFeed::new(ring.clone())?;
    // 音声チャネル
    let audio = session.add_local(MediaKind::Audio, &label, kind.clone())?;
    if let Err(e) = state.audio.add_local(audio.id, &label, LocalSource::Feed(ring.clone()), ChannelSettings::default())
    {
        session.remove_local(audio.id);
        return Err(e);
    }
    // 映像チャネル
    let (video, on_frame) = match crate::media::add_feed(state, session, kind, &label) {
        Ok(v) => v,
        Err(e) => {
            state.audio.remove_local(audio.id);
            session.remove_local(audio.id);
            return Err(e);
        }
    };
    let (tx, rx) = crossbeam_channel::bounded::<VideoMsg>(8);
    // 溢れて捨てた(復号が追いつかない)あとは、次に渡すものを欠けた扱いにする
    let mut dropped = false;
    let whep = Whep::start(url, token, move |m| match m {
        Media::Connected => {
            feed.reset();
            dropped = tx.try_send(VideoMsg::Reset).is_err();
        }
        Media::Audio { rtp, data } => feed.push(rtp, &data),
        Media::Video { data, contiguous } => {
            dropped = tx.try_send(VideoMsg::Frame { data, contiguous: contiguous && !dropped }).is_err();
        }
    });
    let keyframe = whep.keyframe_requester();
    if let Err(e) = std::thread::Builder::new()
        .name(format!("whep-video-{}", video.id))
        .spawn(move || decode_video(rx, on_frame, keyframe))
    {
        drop(whep);
        crate::commands::remove_channel(state, session, video.id);
        crate::commands::remove_channel(state, session, audio.id);
        return Err(e).context("映像の復号を始められません");
    }
    let input = Input { audio: audio.id, video: video.id, label, target, whep };
    let view = input.view();
    tracing::info!("サーバーの配信を入力にしました: {}(チャネル {}・{})", view.target, view.audio, view.video);
    state.whep_inputs.list.lock().push(input);
    Ok(view)
}

/// 復号のスレッド. 送り手が止まる(チャネルを消した)と終わる
fn decode_video(rx: crossbeam_channel::Receiver<VideoMsg>, mut on_frame: FrameFn, keyframe: KeyframeRequester) {
    let Ok(mut dec) = H264Decoder::new() else {
        tracing::warn!("H.264 の復号を始められません");
        return;
    };
    let mut gate = KeyGate::default();
    while let Ok(m) = rx.recv() {
        match m {
            VideoMsg::Reset => {
                if let Ok(d) = H264Decoder::new() {
                    dec = d;
                }
                gate = KeyGate::default();
            }
            VideoMsg::Frame { data, contiguous } => {
                let now = Instant::now();
                if !gate.accept(contiguous, !data.is_empty() && is_keyframe(&data)) {
                    if gate.should_request(now) {
                        keyframe.request();
                    }
                    continue;
                }
                match dec.decode(&data) {
                    Ok(Some((w, h, rgba))) => on_frame(w, h, rgba, now),
                    Ok(None) => {}
                    Err(e) => {
                        tracing::debug!("映像を復号できません: {e:#}");
                        gate.broken();
                        keyframe.request();
                    }
                }
            }
        }
    }
}

/// 欠けたら、次のキーフレームまで復号しない(壊れた絵を出さない). キーフレームを求めるのは 0.5 秒に 1 回まで
#[derive(Debug)]
struct KeyGate {
    waiting: bool,
    last_request: Option<Instant>,
}

impl Default for KeyGate {
    fn default() -> Self {
        // つながった直後はキーフレームから
        KeyGate { waiting: true, last_request: None }
    }
}

impl KeyGate {
    /// 復号してよいか
    fn accept(&mut self, contiguous: bool, key: bool) -> bool {
        if !contiguous {
            self.waiting = true;
        }
        if key {
            self.waiting = false;
        }
        !self.waiting
    }

    fn broken(&mut self) {
        self.waiting = true;
    }

    fn should_request(&mut self, now: Instant) -> bool {
        if self.last_request.is_some_and(|t| now.duration_since(t) < Duration::from_millis(500)) {
            return false;
        }
        self.last_request = Some(now);
        true
    }
}

pub fn list(state: &SharedApp) -> Vec<InputView> {
    state.whep_inputs.list.lock().iter().map(Input::view).collect()
}

/// チャネルが消されたとき: そのチャネルの入力なら止め、組のもう一方のチャネルも消す
pub fn on_channel_removed(state: &SharedApp, session: &Session, id: u32) {
    let removed = {
        let mut g = state.whep_inputs.list.lock();
        let i = g.iter().position(|x| x.audio == id || x.video == id);
        i.map(|i| g.remove(i))
    };
    if let Some(input) = removed {
        let other = if input.audio == id { input.video } else { input.audio };
        tracing::info!("サーバーの配信の入力を止めました: {}", input.target);
        drop(input);
        crate::commands::remove_channel(state, session, other);
    }
}

#[tauri::command]
pub async fn whep_add(
    state: State<'_, SharedApp>,
    session: State<'_, Session>,
    input: String,
    token: String,
    label: String,
) -> Result<InputView, String> {
    add(&state, &session, &input, &token, &label).map_err(|e| format!("{e:#}"))
}

#[tauri::command]
pub fn whep_list(state: State<SharedApp>) -> Vec<InputView> {
    list(&state)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn キーフレームまで待つ() {
        let t = Instant::now();
        let mut g = KeyGate::default();
        assert!(!g.accept(true, false), "つながった直後はキーフレームを待つ");
        assert!(g.should_request(t) && !g.should_request(t + Duration::from_millis(100)));
        assert!(g.accept(true, true));
        assert!(g.accept(true, false));
        // 欠けたら次のキーフレームまで
        assert!(!g.accept(false, false));
        assert!(!g.accept(true, false));
        assert!(g.should_request(t + Duration::from_millis(600)));
        assert!(g.accept(false, true));
        g.broken();
        assert!(!g.accept(true, false));
    }
}
