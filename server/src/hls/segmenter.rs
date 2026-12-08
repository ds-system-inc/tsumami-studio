//! 画質ごとの LL-HLS のセグメンター. 画質の Track(と aac の Track)を受けて、fMP4 の部分セグメントとセグメントをメモリに作る.
//!
//! - 見ている人がいる間だけ動く(プレイリスト・セグメントの要求が [`IDLE_STOP`] 来なければ止まり、Track の受け手もやめる.
//!   下の画質は ABR が Track の受け手がいる間だけ変換するので、LL-HLS で見ている画質だけ変換が動く)
//! - セグメントの境目は、ストリームで共通の [`Cuts`](source のキーフレームのうち、前の境目から `segment_sec` の半分以上たったもの)
//!   の時刻以上の最初の IDR. 画質の間でセグメントがそろう
//! - 部分セグメントは約 `part_ms`(映像のフレームの境目で切る). 1 つの部分セグメントは 1 つの `moof` + `mdat`(映像と音声)
//! - 直近の [`KEEP_SEGMENTS`] セグメントだけ持つ
//! - キーフレームの SPS・PPS が変わったら(配信の途中で解像度を変えた・ABR の段を作り直した)、そこでセグメントを切り、
//!   新しい初期化セグメント(`init-<番号>.mp4`)を作る. プレイリストはそのセグメントの前に `EXT-X-DISCONTINUITY` と `EXT-X-MAP` を置く

use std::collections::{BTreeMap, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant, SystemTime};

use bytes::Bytes;
use parking_lot::Mutex;
use tokio::sync::broadcast::error::{RecvError, TryRecvError};
use tokio::sync::watch;

use super::fmp4::{Fragment, Fragmenter, TrackDesc, init_segment};
use crate::streams::{AudioCodec, Rendition, Stream, VideoFrame};

/// メモリに持つセグメントの数
pub const KEEP_SEGMENTS: usize = 10;
/// 要求が来なくなってから止めるまで
pub const IDLE_STOP: Duration = Duration::from_secs(15);

/// セグメントの境目(ストリームで共通. source のキーフレームの時刻)
pub struct Cuts {
    min_us: i64,
    inner: Mutex<(i64, VecDeque<i64>)>,
}

impl Cuts {
    pub fn new(min: Duration) -> Cuts {
        Cuts { min_us: min.as_micros() as i64, inner: Mutex::new((i64::MIN, VecDeque::new())) }
    }

    /// source のキーフレームを見た(何度呼んでも同じ結果になる)
    pub fn observe(&self, pts_us: i64) {
        let mut g = self.inner.lock();
        if pts_us <= g.0 {
            return;
        }
        g.0 = pts_us;
        if g.1.back().is_none_or(|b| pts_us - b >= self.min_us) {
            g.1.push_back(pts_us);
            if g.1.len() > 64 {
                g.1.pop_front();
            }
        }
    }

    /// `pts_us` 以下でいちばん新しい境目
    pub fn latest_at(&self, pts_us: i64) -> Option<i64> {
        self.inner.lock().1.iter().rev().find(|c| **c <= pts_us).copied()
    }
}

pub struct Part {
    pub data: Bytes,
    pub duration: f64,
    pub independent: bool,
}

pub struct Segment {
    pub msn: u64,
    pub parts: Vec<Part>,
    /// 完成したセグメントの長さ(秒)
    pub duration: f64,
    pub complete: bool,
    /// 最初のフレームの表示時刻の実時間(`EXT-X-PROGRAM-DATE-TIME`)
    pub pdt: SystemTime,
    /// 使う初期化セグメントの番号
    pub init: u32,
    /// 完成したセグメントの部分セグメントをつないだもの(初めて要求されたときに作り、ほかの視聴者と共有する)
    pub joined: Arc<OnceLock<Bytes>>,
}

/// 初期化セグメントの URI(0 番は `init.mp4`)
pub fn init_name(n: u32) -> String {
    if n == 0 { "init.mp4".into() } else { format!("init-{n}.mp4") }
}

/// セグメンターの状態(プレイリストとセグメントの要求が読む)
pub struct State {
    /// 初期化セグメント(番号 → 中身). 持っているセグメントが使うものだけ残す
    pub inits: BTreeMap<u32, Bytes>,
    pub segments: VecDeque<Segment>,
    /// 捨てたセグメントの間にあった不連続(初期化セグメントの替わり目)の数. `EXT-X-DISCONTINUITY-SEQUENCE` の元
    pub dropped_discontinuities: u64,
    /// `EXT-X-TARGETDURATION`(セグメントの最長を切り上げたもの. 減らさない)
    pub target: u32,
    /// 配信が終わった(`EXT-X-ENDLIST`)
    pub ended: bool,
    /// `PART-TARGET`(秒. 最初の部分セグメントができたときにフレームの間隔から決める)
    pub part_target: Option<f64>,
}

impl State {
    pub fn new(target: u32) -> State {
        State {
            inits: BTreeMap::new(),
            segments: VecDeque::new(),
            dropped_discontinuities: 0,
            target,
            ended: false,
            part_target: None,
        }
    }

    /// 最新の初期化セグメントの番号
    pub fn latest_init(&self) -> Option<u32> {
        self.inits.keys().next_back().copied()
    }

    /// 作っている途中のセグメントの番号と、できている部分セグメントの数
    pub fn live_edge(&self) -> (u64, usize) {
        match self.segments.back() {
            Some(s) if !s.complete => (s.msn, s.parts.len()),
            Some(s) => (s.msn + 1, 0),
            None => (0, 0),
        }
    }

    pub fn segment(&self, msn: u64) -> Option<&Segment> {
        let first = self.segments.front()?.msn;
        self.segments.get(msn.checked_sub(first)? as usize)
    }

    /// プレイリストが、セグメント `msn` の部分セグメント `part`(なければセグメントそのもの)を含むか
    pub fn has(&self, msn: u64, part: Option<usize>) -> bool {
        let (cur, parts) = self.live_edge();
        match part {
            Some(p) => msn < cur || (msn == cur && p < parts),
            None => msn < cur,
        }
    }
}

pub struct Segmenter {
    pub rendition: String,
    state: Mutex<State>,
    changed: watch::Sender<u64>,
    last_access: Mutex<Instant>,
    running: AtomicBool,
}

impl Segmenter {
    pub fn new(rendition: &str, segment_sec: u32) -> Arc<Segmenter> {
        Arc::new(Segmenter {
            rendition: rendition.to_string(),
            state: Mutex::new(State::new(segment_sec)),
            changed: watch::channel(0).0,
            last_access: Mutex::new(Instant::now()),
            running: AtomicBool::new(true),
        })
    }

    /// 要求が来た(止めない)
    pub fn touch(&self) {
        *self.last_access.lock() = Instant::now();
    }

    pub fn is_running(&self) -> bool {
        self.running.load(Ordering::Relaxed)
    }

    pub fn with_state<R>(&self, f: impl FnOnce(&State) -> R) -> R {
        f(&self.state.lock())
    }

    /// `f` が値を返すまで待つ(状態が変わるたびに確かめる). 時間切れ・止まったら None
    pub async fn wait<T>(&self, timeout: Duration, mut f: impl FnMut(&State) -> Option<T>) -> Option<T> {
        let deadline = tokio::time::Instant::now() + timeout;
        let mut rx = self.changed.subscribe();
        loop {
            rx.borrow_and_update();
            if let Some(v) = f(&self.state.lock()) {
                return Some(v);
            }
            if !self.is_running() {
                return None;
            }
            tokio::select! {
                r = rx.changed() => if r.is_err() { return None },
                _ = tokio::time::sleep_until(deadline) => return None,
            }
        }
    }

    fn update(&self, f: impl FnOnce(&mut State)) {
        f(&mut self.state.lock());
        self.changed.send_modify(|v| *v += 1);
    }
}

/// セグメンターの設定
#[derive(Clone, Copy)]
pub struct Params {
    /// 部分セグメントの長さの目安
    pub part: Duration,
    pub segment: Duration,
}

/// 映像の時刻をフレームの間隔にそろえる.
/// 配信する側の時刻は揺れる(アプリは取り込んだ時刻、ABR は元の時刻)が、Safari は部分セグメントの長さが
/// `PART-TARGET` の 85〜100% に収まらないと再生しない. フレームの間隔(初めは間隔の中央値、9 フレーム目からは
/// 始めからの経過 ÷ フレームの数)の倍数に並べ直し、実際の時刻と 1 フレーム以上ずれたら合わせ直す(映像と音声のずれは 1 フレーム未満)
pub struct Cadence {
    step: f64,
    first: Vec<i64>,
    last_real: Option<i64>,
    last: f64,
    /// 間隔を測り始めた時刻と、それからのフレームの数(抜けた分も数える)
    anchor: i64,
    steps: f64,
}

impl Cadence {
    pub fn new() -> Cadence {
        Cadence { step: 1e6 / 30.0, first: vec![], last_real: None, last: 0.0, anchor: 0, steps: 0.0 }
    }

    /// 間隔を 9 つ測った(PART-TARGET を決められる)
    pub fn ready(&self) -> bool {
        self.first.len() >= 9
    }

    /// フレームの間隔(マイクロ秒)
    pub fn step(&self) -> f64 {
        self.step
    }

    /// 遅れて飛んだときなど、続きでなくなったとき(間隔は覚えておく)
    pub fn reset(&mut self) {
        self.last_real = None;
        self.first.clear();
    }

    /// 実際の復号時刻を、そろえた時刻にする
    pub fn next(&mut self, real: i64) -> i64 {
        let Some(prev) = self.last_real.replace(real) else {
            self.last = real as f64;
            (self.anchor, self.steps) = (real, 0.0);
            return real;
        };
        let gap = real - prev;
        if gap > 0 && self.first.len() < 9 {
            self.first.push(gap);
            let mut v = self.first.clone();
            v.sort_unstable();
            self.step = v[v.len() / 2] as f64;
        }
        let n = (gap as f64 / self.step).round().max(1.0);
        self.steps += n;
        if self.first.len() >= 9 {
            self.step = (real - self.anchor) as f64 / self.steps;
        }
        let mut t = self.last + n * self.step;
        if (t - real as f64).abs() > self.step {
            t = real as f64;
        }
        self.last = t;
        t.round() as i64
    }
}

impl Default for Cadence {
    fn default() -> Self {
        Cadence::new()
    }
}

/// `PART-TARGET`(マイクロ秒): 目安に近いフレームの数 × 間隔の 1.06 倍(ミリ秒に切り上げ).
/// 部分セグメント(最後のもの以外)はフレームの数 × 間隔なので、上限の 94% になる
pub fn part_target_us(part: Duration, step_us: f64) -> i64 {
    let n = (part.as_micros() as f64 / step_us).round().max(1.0);
    ((n * step_us * 1.06 / 1000.0).ceil() * 1000.0) as i64
}

impl Params {
    pub fn new(part_ms: u32, segment_sec: u32) -> Params {
        Params { part: Duration::from_millis(part_ms as u64), segment: Duration::from_secs(segment_sec as u64) }
    }
}

/// 作っている途中のセグメント
struct Cur {
    fr: Fragmenter,
    /// このセグメントを始めた境目
    seg_cut: i64,
    seg_start_dts: i64,
    part_start_dts: i64,
    /// 長すぎるセグメントのために source にキーフレームを求めた
    asked_key: bool,
}

/// 遅れの記録(届いてから部分セグメントができるまで)
#[derive(Default)]
struct Delay {
    n: u32,
    sum_ms: f64,
    max_ms: f64,
}

/// セグメンターを動かす(配信の終わり・要求が来なくなるまで)
pub async fn run(seg: Arc<Segmenter>, stream: Arc<Stream>, rendition: Arc<Rendition>, cuts: Arc<Cuts>, p: Params) {
    let track = rendition.track.clone();
    let is_source = rendition.id == "source";
    let mut vrx = track.subscribe();
    let mut srx = (!is_source).then(|| stream.source().track.subscribe());
    // 音声: RTMP は受けた AAC、WHIP は FFmpeg で作る AAC(作れるときだけ aac の Track の情報がある)
    let mut arx = match stream.audio_codec {
        Some(AudioCodec::Aac) => Some(stream.aac.subscribe()),
        Some(AudioCodec::Opus) if !stream.aac.info().codec.is_empty() => Some(stream.aac.subscribe()),
        _ => None,
    };
    let audio_desc = match arx {
        Some(_) => {
            let mut info_rx = stream.aac.watch_info();
            let ok = tokio::time::timeout(Duration::from_secs(3), info_rx.wait_for(|i| i.config.is_some())).await;
            match ok {
                Ok(Ok(i)) => Some(TrackDesc::aac(i.config.as_deref().unwrap_or_default(), i.sample_rate, i.channels)),
                _ => {
                    tracing::warn!(
                        "LL-HLS {}/{}: AAC の設定が分からないので音声なしにします",
                        stream.name,
                        seg.rendition
                    );
                    None
                }
            }
        }
        None => None,
    };
    if audio_desc.is_none() {
        arx = None;
    }
    let audio_scale = audio_desc.as_ref().map(|d| d.timescale).unwrap_or(0);
    tracing::info!(
        "LL-HLS {}/{}: 始めます(音声 {})",
        stream.name,
        seg.rendition,
        if arx.is_some() { "AAC" } else { "なし" }
    );
    track.request_keyframe();

    let closed = stream.closed();
    tokio::pin!(closed);
    let mut idle = tokio::time::interval(Duration::from_secs(1));
    let mut cur: Option<Cur> = None;
    let mut wait_key = true;
    let mut delay = Delay::default();
    let mut last_log = Instant::now();
    let mut cadence = Cadence::new();
    let mut asked_ready = false;
    let mut stream_ended = false;
    // 今の初期化セグメントの映像のトラック(SPS・PPS)
    let mut video_desc: Option<TrackDesc> = None;
    loop {
        let f = tokio::select! {
            r = vrx.recv() => match r {
                Ok(f) => f,
                Err(RecvError::Lagged(n)) => {
                    tracing::info!("LL-HLS {}/{}: {n} フレーム遅れたので次のキーフレームからにします", stream.name, seg.rendition);
                    if let Some(c) = cur.as_mut() {
                        finish_segment(&seg, c, &stream, &mut delay);
                    }
                    wait_key = true;
                    cadence.reset();
                    track.request_keyframe();
                    continue;
                }
                Err(RecvError::Closed) => break,
            },
            _ = idle.tick() => {
                if seg.last_access.lock().elapsed() >= IDLE_STOP {
                    break;
                }
                continue;
            }
            _ = &mut closed => {
                stream_ended = true;
                break;
            }
        };
        // 時刻をフレームの間隔にそろえる(境目は元の時刻で決める)
        let real_pts = f.pts_us;
        let dts = cadence.next(f.dts_us);
        let f = VideoFrame { pts_us: dts + (f.pts_us - f.dts_us), dts_us: dts, ..(*f).clone() };
        // source のキーフレームを境目の候補にする(この画質のフレームより先に source に届いている)
        if let Some(rx) = srx.as_mut() {
            loop {
                match rx.try_recv() {
                    Ok(sf) if sf.keyframe => cuts.observe(sf.pts_us),
                    Ok(_) | Err(TryRecvError::Lagged(_)) => {}
                    Err(_) => break,
                }
            }
        } else if f.keyframe {
            cuts.observe(real_pts);
        }
        if let (Some(c), Some(rx)) = (cur.as_mut(), arx.as_mut()) {
            loop {
                match rx.try_recv() {
                    Ok(a) => c.fr.push_audio(a),
                    Err(TryRecvError::Lagged(_)) => {}
                    Err(_) => break,
                }
            }
        }
        // SPS・PPS が変わったら、ここでセグメントを切って初期化セグメントを作り直す
        if !wait_key && f.keyframe && TrackDesc::video(&f.data).is_some_and(|d| video_desc.as_ref() != Some(&d)) {
            tracing::info!(
                "LL-HLS {}/{}: 映像の設定(SPS・PPS)が変わったので、初期化セグメントを作り直します",
                stream.name,
                seg.rendition
            );
            if let Some(c) = cur.as_mut() {
                finish_segment(&seg, c, &stream, &mut delay);
            }
            cur = None;
            wait_key = true;
        }
        if wait_key {
            // フレームの間隔を測り終えてから、次のキーフレームで始める(PART-TARGET を正しく決めるため)
            if !cadence.ready() {
                asked_ready = false;
                continue;
            }
            if !asked_ready {
                asked_ready = true;
                if !f.keyframe {
                    track.request_keyframe();
                }
            }
            if !f.keyframe {
                continue;
            }
            let Some(video) = TrackDesc::video(&f.data) else {
                tracing::debug!("LL-HLS {}/{}: キーフレームに SPS・PPS がありません", stream.name, seg.rendition);
                continue;
            };
            if video_desc.as_ref() != Some(&video) {
                let mut tracks = vec![video.clone()];
                tracks.extend(audio_desc.clone());
                let (init, _) = init_segment(&tracks, false);
                seg.update(|s| {
                    let n = s.latest_init().map_or(0, |n| n + 1);
                    s.inits.insert(n, Bytes::from(init));
                });
                video_desc = Some(video);
            }
            wait_key = false;
            start_segment(&seg, &stream, real_pts);
            // 音声は映像の始まりから(前のものは Fragmenter が捨てる)
            let mut fr = Fragmenter::new(0, audio_scale);
            if let Some(rx) = arx.as_mut() {
                while let Ok(a) = rx.try_recv() {
                    fr.push_audio(a);
                }
            }
            fr.hold(&f);
            cur = Some(Cur {
                fr,
                seg_cut: real_pts,
                seg_start_dts: f.dts_us,
                part_start_dts: f.dts_us,
                asked_key: false,
            });
            continue;
        }
        let Some(c) = cur.as_mut() else { continue };
        on_frame(&seg, c, &f, real_pts, &stream, &cuts, &cadence, &p, &mut delay);
        if last_log.elapsed() >= Duration::from_secs(10) {
            last_log = Instant::now();
            let (msn, parts) = seg.with_state(|s| s.live_edge());
            if delay.n > 0 {
                tracing::info!(
                    "LL-HLS {}/{}: セグメント {msn}(部分 {parts})、部分セグメントの遅れ 平均 {:.0}ms・最大 {:.0}ms(届いてから部分セグメントができるまで)",
                    stream.name,
                    seg.rendition,
                    delay.sum_ms / delay.n as f64,
                    delay.max_ms
                );
            }
            delay = Delay::default();
        }
    }
    if let Some(c) = cur.as_mut() {
        finish_segment(&seg, c, &stream, &mut delay);
    }
    seg.running.store(false, Ordering::Relaxed);
    seg.update(|s| s.ended = stream_ended);
    tracing::info!(
        "LL-HLS {}/{}: 止めました({})",
        stream.name,
        seg.rendition,
        if stream_ended { "配信が終わりました" } else { "見ている人がいません" }
    );
}

#[allow(clippy::too_many_arguments)]
fn on_frame(
    seg: &Segmenter,
    c: &mut Cur,
    f: &VideoFrame,
    real_pts: i64,
    stream: &Stream,
    cuts: &Cuts,
    cadence: &Cadence,
    p: &Params,
    delay: &mut Delay,
) {
    let step = cadence.step() as i64;
    let new_seg = f.keyframe && cuts.latest_at(real_pts).is_some_and(|cut| cut > c.seg_cut);
    let new_part = !new_seg && f.dts_us - c.part_start_dts >= p.part.as_micros() as i64 - step / 2;
    c.fr.advance(f.dts_us);
    if new_seg || new_part {
        // PART-TARGET は最初の部分セグメントで決める. フレームが抜けて長くなった分は詰める(次との間が少し空く)
        let target = seg.with_state(|s| s.part_target).map(|t| (t * 1e6) as i64).unwrap_or_else(|| {
            let t = part_target_us(p.part, cadence.step());
            seg.update(|s| s.part_target = Some(t as f64 / 1e6));
            t
        });
        if f.dts_us - c.part_start_dts > target {
            c.fr.clamp_end(c.part_start_dts + target);
        }
        if let Some(frag) = c.fr.flush(f.dts_us) {
            push_part(seg, frag, delay);
        }
        c.part_start_dts = f.dts_us;
    }
    if new_seg {
        complete_segment(seg);
        start_segment(seg, stream, real_pts);
        c.seg_cut = cuts.latest_at(real_pts).unwrap_or(real_pts);
        c.seg_start_dts = f.dts_us;
        c.asked_key = false;
    } else if !c.asked_key && f.dts_us - c.seg_start_dts > p.segment.as_micros() as i64 * 3 / 2 {
        // キーフレームの間隔が長い: source に求める(WHIP は PLI. RTMP は求められない)
        stream.source().track.request_keyframe();
        c.asked_key = true;
    }
    c.fr.hold(f);
}

fn push_part(seg: &Segmenter, frag: Fragment, delay: &mut Delay) {
    let ms = frag.arrival.elapsed().as_secs_f64() * 1000.0;
    delay.n += 1;
    delay.sum_ms += ms;
    delay.max_ms = delay.max_ms.max(ms);
    let duration = frag.duration_us.max(1) as f64 / 1e6;
    seg.update(|s| {
        if let Some(cur) = s.segments.back_mut().filter(|x| !x.complete) {
            cur.parts.push(Part { data: Bytes::from(frag.data), duration, independent: frag.independent });
        }
    });
}

fn start_segment(seg: &Segmenter, stream: &Stream, pts_us: i64) {
    let pdt = stream.started + Duration::from_micros(pts_us.max(0) as u64);
    seg.update(|s| {
        let msn = s.segments.back().map(|x| x.msn + 1).unwrap_or(0);
        let init = s.latest_init().unwrap_or(0);
        s.segments.push_back(Segment {
            msn,
            parts: vec![],
            duration: 0.0,
            complete: false,
            pdt,
            init,
            joined: Arc::default(),
        });
        while s.segments.len() > KEEP_SEGMENTS {
            let old = s.segments.pop_front().map(|x| x.init);
            if let (Some(old), Some(front)) = (old, s.segments.front().map(|x| x.init)) {
                if old != front {
                    s.dropped_discontinuities += 1;
                }
                s.inits.retain(|n, _| *n >= front);
            }
        }
    });
}

fn complete_segment(seg: &Segmenter) {
    seg.update(|s| {
        let Some(cur) = s.segments.back_mut().filter(|x| !x.complete) else { return };
        if cur.parts.is_empty() {
            // 部分セグメントのないセグメントは残さない
            s.segments.pop_back();
            return;
        }
        cur.duration = cur.parts.iter().map(|p| p.duration).sum();
        cur.complete = true;
        // EXTINF を四捨五入したものが TARGETDURATION 以下であればよい
        s.target = s.target.max(cur.duration.round() as u32);
    });
}

/// 溜まっているものを出し切ってセグメントを閉じる(遅れ・終わり)
fn finish_segment(seg: &Segmenter, c: &mut Cur, _stream: &Stream, delay: &mut Delay) {
    if let Some(end) = c.fr.finish()
        && let Some(frag) = c.fr.flush(end)
    {
        push_part(seg, frag, delay);
    }
    complete_segment(seg);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cuts_need_min_interval() {
        let c = Cuts::new(Duration::from_secs(1));
        for t in [0, 500_000, 2_000_000, 2_000_000, 2_400_000, 3_100_000] {
            c.observe(t);
        }
        assert_eq!(c.latest_at(1_999_999), Some(0));
        assert_eq!(c.latest_at(2_500_000), Some(2_000_000));
        assert_eq!(c.latest_at(3_200_000), Some(3_100_000));
        assert_eq!(c.latest_at(-1), None);
    }

    #[test]
    fn cadence_and_part_target() {
        let mut c = Cadence::new();
        // 25fps に ±8ms の揺れ. そろえると 40ms ごと
        let real: Vec<i64> =
            (0..40).map(|i| 1_000_000 + i * 40_000 + [0, 8_000, -6_000, 3_000][i as usize % 4]).collect();
        let out: Vec<i64> = real.iter().map(|r| c.next(*r)).collect();
        assert!((c.step() - 40_000.0).abs() < 2_000.0, "{}", c.step());
        for w in out[12..].windows(2) {
            assert!((w[1] - w[0] - 40_000).abs() <= 1_000, "{out:?}");
        }
        for (o, r) in out.iter().zip(&real) {
            assert!((o - r).abs() <= 40_000);
        }
        // 1 フレーム抜けても 2 つ分進む
        let t = c.next(real[39] + 80_000);
        assert!((t - out[39] - 80_000).abs() <= 1_000);
        // 大きく飛んでも、そろえた時刻は実際の時刻から 1 フレーム以内
        assert!((c.next(real[39] + 5_000_000) - (real[39] + 5_000_000)).abs() <= 40_000);
        // PART-TARGET: 25fps → 5 フレーム 200ms の 1.06 倍、30fps → 6 フレーム、12fps → 2 フレーム
        assert_eq!(part_target_us(Duration::from_millis(200), 40_000.0), 212_000);
        assert_eq!(part_target_us(Duration::from_millis(200), 33_333.3), 212_000);
        assert_eq!(part_target_us(Duration::from_millis(200), 83_333.3), 177_000);
    }

    #[test]
    fn live_edge_and_has() {
        let mut s = State::new(2);
        assert_eq!(s.live_edge(), (0, 0));
        let part = || Part { data: Bytes::new(), duration: 0.2, independent: false };
        s.segments.push_back(Segment {
            msn: 4,
            parts: vec![part(), part()],
            duration: 0.4,
            complete: true,
            pdt: SystemTime::now(),
            init: 0,
            joined: Arc::default(),
        });
        s.segments.push_back(Segment {
            msn: 5,
            parts: vec![part()],
            duration: 0.0,
            complete: false,
            pdt: SystemTime::now(),
            init: 0,
            joined: Arc::default(),
        });
        assert_eq!(s.live_edge(), (5, 1));
        assert!(s.has(4, None) && s.has(4, Some(7)) && s.has(5, Some(0)));
        assert!(!s.has(5, Some(1)) && !s.has(5, None) && !s.has(6, Some(0)));
        assert_eq!(s.segment(5).unwrap().parts.len(), 1);
        assert!(s.segment(3).is_none());
    }
}
