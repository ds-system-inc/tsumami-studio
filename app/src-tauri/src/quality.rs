//! 相手ごとの回線品質(docs/04-network.md「回線品質の表示」).
//!
//! - 相手ごとの送信の状況(1 秒ごと. `PeerEvent::Network`)と、受け取っているもの(映像のフレーム・欠け・キーフレームの要求、
//!   音声の欠け・途切れ)から、信号の色(良・注意・悪)と理由を決める. しきい値は [`grade`] の 1 か所
//! - 直近 1 分の往復時間・ロスを覚えて UI のグラフに出す
//! - 「悪」がしばらく続いたらトーストで知らせる. 一度知らせたら、良くなるまで・しばらくの間は知らせない([`Alarm`])

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use serde::Serialize;
use tsumami_transport::{NetStats, Route};

use crate::SharedApp;

/// 信号の色
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Grade {
    Good,
    Warn,
    Bad,
}

/// 判定に使う値(1 秒ごと)
#[derive(Debug, Clone, Copy, Default)]
pub struct Sample {
    /// 往復時間(ミリ秒)
    pub rtt_ms: Option<f64>,
    /// パケットロス(%. 送り・受けの悪い方)
    pub loss_pct: Option<f64>,
    /// 届く音声の揺らぎ(ミリ秒)
    pub jitter_ms: Option<f64>,
    /// 音声の欠け(%. 届かなかった・遅れた・途切れた 10ms のフレームの割合)
    pub audio_gap_pct: Option<f64>,
}

/// しきい値(注意, 悪). 声の会話で気になり始めるところと、話しにくくなるところ
const RTT_MS: (f64, f64) = (150.0, 300.0);
const LOSS_PCT: (f64, f64) = (2.0, 8.0);
const JITTER_MS: (f64, f64) = (30.0, 60.0);
const AUDIO_GAP_PCT: (f64, f64) = (2.0, 8.0);

/// 信号の色と、その理由(注意・悪のもの. 悪いものから)
pub fn grade(s: &Sample) -> (Grade, Vec<String>) {
    let checks = [
        (s.rtt_ms, RTT_MS, "往復", "ms", 0),
        (s.loss_pct, LOSS_PCT, "ロス", "%", 1),
        (s.jitter_ms, JITTER_MS, "揺らぎ", "ms", 0),
        (s.audio_gap_pct, AUDIO_GAP_PCT, "音声の欠け", "%", 1),
    ];
    let mut found: Vec<(Grade, String)> = checks
        .iter()
        .filter_map(|(v, (warn, bad), name, unit, digits)| {
            let v = (*v)?;
            let g = if v >= *bad {
                Grade::Bad
            } else if v >= *warn {
                Grade::Warn
            } else {
                return None;
            };
            Some((g, format!("{name} {v:.digits$}{unit}", digits = *digits)))
        })
        .collect();
    found.sort_by_key(|f| std::cmp::Reverse(f.0));
    let g = found.first().map_or(Grade::Good, |f| f.0);
    (g, found.into_iter().map(|f| f.1).collect())
}

/// 「悪」が続いたときの知らせ. 続けて ALARM_AFTER 回「悪」なら知らせ、そのあとは
/// REARM_AFTER 回続けて「悪」でなくなり、かつ ALARM_GAP がたつまで知らせない
#[derive(Debug, Default)]
pub struct Alarm {
    bad: u32,
    ok: u32,
    fired: bool,
    last: Option<Instant>,
}

const ALARM_AFTER: u32 = 5;
const REARM_AFTER: u32 = 10;
const ALARM_GAP: Duration = Duration::from_secs(120);

impl Alarm {
    /// 1 回分の判定を入れる. 知らせるときは true
    pub fn step(&mut self, g: Grade, now: Instant) -> bool {
        if g == Grade::Bad {
            self.bad += 1;
            self.ok = 0;
        } else {
            self.bad = 0;
            self.ok += 1;
            if self.ok >= REARM_AFTER {
                self.fired = false;
            }
        }
        let quiet = self.last.is_none_or(|t| now.duration_since(t) >= ALARM_GAP);
        if self.bad >= ALARM_AFTER && !self.fired && quiet {
            self.fired = true;
            self.last = Some(now);
            return true;
        }
        false
    }
}

/// 受け取っているものの累計(映像はチャネルごと)
#[derive(Debug, Clone, Default)]
pub struct Counters {
    /// (チャネル, 復号したフレーム, 欠けたフレーム, キーフレームを求めた回数)
    pub video: Vec<(u32, u64, u64, u64)>,
    /// 音声: 届いた・欠けたフレームの数、再生の不足、今の待ち時間の最大
    pub audio_received: u64,
    pub audio_gaps: u64,
    pub underruns: u64,
    pub audio_delay_ms: Option<f32>,
}

/// 相手の映像 1 チャネルの受信の様子
#[derive(Debug, Clone, Serialize)]
pub struct VideoRecv {
    pub channel: u32,
    pub fps: f64,
    /// 直近 1 分の、欠けたフレームとキーフレームを求めた回数
    pub broken: u64,
    pub key_requests: u64,
}

/// 相手 1 人の回線品質(UI 用)
#[derive(Debug, Clone, Serialize)]
pub struct QualityView {
    pub grade: Grade,
    pub reasons: Vec<String>,
    pub route: Option<Route>,
    pub rtt_ms: Option<f64>,
    pub loss_pct: Option<f64>,
    pub jitter_ms: Option<f64>,
    pub video: Vec<VideoRecv>,
    /// 音声の欠け(%)と、直近 1 分の再生の途切れの回数・今の待ち時間
    pub audio_gap_pct: Option<f64>,
    pub underruns: u64,
    pub audio_delay_ms: Option<f32>,
    /// 直近 1 分の往復時間(ミリ秒)・ロス(%)(古い順. 1 秒ごと)
    pub rtt_hist: Vec<Option<f64>>,
    pub loss_hist: Vec<Option<f64>>,
}

/// 履歴の 1 点
#[derive(Debug, Clone, Copy, Default)]
struct Point {
    rtt: Option<f64>,
    loss: Option<f64>,
    /// この間の欠け・キーフレームの要求・途切れ
    broken: u64,
    key_requests: u64,
    underruns: u64,
}

const HISTORY: usize = 60;

/// 相手 1 人の品質の記録
#[derive(Default)]
pub struct Tracker {
    prev: Option<(Counters, Instant)>,
    hist: VecDeque<Point>,
    alarm: Alarm,
    pub view: Option<QualityView>,
}

impl Tracker {
    /// 1 秒ごとの送信の状況と、受け取っているものの累計から更新する. 「悪」が続いて知らせるときは、その理由を返す
    pub fn update(&mut self, n: &NetStats, rtt_ms: Option<f64>, now_c: Counters, now: Instant) -> Option<String> {
        let ms = |d: Duration| d.as_secs_f64() * 1000.0;
        let rtt = n.rtt.map(ms).or(rtt_ms);
        let loss = [n.loss, n.ingress_loss].into_iter().flatten().map(|l| l as f64 * 100.0).reduce(f64::max);
        let jitter = n.jitter.map(ms);
        let (prev, dt) = match self.prev.take() {
            Some((c, t)) => (c, now.duration_since(t).as_secs_f64().max(0.001)),
            None => (now_c.clone(), 1.0),
        };
        let mut video = vec![];
        let (mut broken, mut keys) = (0, 0);
        for &(ch, frames, b, k) in &now_c.video {
            let (pf, pb, pk) = prev.video.iter().find(|v| v.0 == ch).map_or((frames, b, k), |v| (v.1, v.2, v.3));
            broken += b.saturating_sub(pb);
            keys += k.saturating_sub(pk);
            video.push((ch, frames.saturating_sub(pf) as f64 / dt));
        }
        let gaps = now_c.audio_gaps.saturating_sub(prev.audio_gaps);
        let got = now_c.audio_received.saturating_sub(prev.audio_received);
        let audio_gap_pct = (gaps + got > 0).then(|| gaps as f64 * 100.0 / (gaps + got) as f64);
        let underruns = now_c.underruns.saturating_sub(prev.underruns);
        self.hist.push_back(Point { rtt, loss, broken, key_requests: keys, underruns });
        while self.hist.len() > HISTORY {
            self.hist.pop_front();
        }
        let sample = Sample { rtt_ms: rtt, loss_pct: loss, jitter_ms: jitter, audio_gap_pct };
        let (g, reasons) = grade(&sample);
        let alarm = self.alarm.step(g, now).then(|| reasons.join("、"));
        // 1 分の合計はチャネルごとに分けず、相手ごとに出す(チャネルが 1 つのことが多い)
        let sum = |f: fn(&Point) -> u64| self.hist.iter().map(f).sum::<u64>();
        let (b60, k60) = (sum(|p| p.broken), sum(|p| p.key_requests));
        self.view = Some(QualityView {
            grade: g,
            reasons,
            route: n.route,
            rtt_ms: rtt,
            loss_pct: loss,
            jitter_ms: jitter,
            video: video
                .iter()
                .enumerate()
                .map(|(i, (ch, fps))| VideoRecv {
                    channel: *ch,
                    fps: *fps,
                    broken: if i == 0 { b60 } else { 0 },
                    key_requests: if i == 0 { k60 } else { 0 },
                })
                .collect(),
            audio_gap_pct,
            underruns: sum(|p| p.underruns),
            audio_delay_ms: now_c.audio_delay_ms,
            rtt_hist: self.hist.iter().map(|p| p.rtt).collect(),
            loss_hist: self.hist.iter().map(|p| p.loss).collect(),
        });
        self.prev = Some((now_c, now));
        alarm
    }
}

/// 相手 1 人から受け取っているものの累計を集める
pub fn counters(state: &SharedApp, uid: &str) -> Counters {
    let prefix = format!("peer:{uid}:");
    let mut c = Counters { video: crate::media::remote_video_counts(state, uid), ..Default::default() };
    for (_, j, p) in state.audio.remote_stats().into_iter().filter(|(k, _, _)| k.starts_with(&prefix)) {
        c.audio_received += j.received;
        c.audio_gaps += j.lost + j.late + j.starved;
        c.underruns += p.underruns;
        c.audio_delay_ms = Some(c.audio_delay_ms.map_or(p.delay_ms, |d| d.max(p.delay_ms)));
    }
    c
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn grades_and_reasons() {
        let (g, r) =
            grade(&Sample { rtt_ms: Some(40.0), loss_pct: Some(0.0), jitter_ms: Some(5.0), audio_gap_pct: None });
        assert_eq!((g, r.len()), (Grade::Good, 0));
        // 値がないものは判定しない
        assert_eq!(grade(&Sample::default()).0, Grade::Good);
        let (g, r) = grade(&Sample { rtt_ms: Some(180.0), ..Default::default() });
        assert_eq!((g, r), (Grade::Warn, vec!["往復 180ms".to_string()]));
        // 悪いものから並べる
        let (g, r) = grade(&Sample {
            rtt_ms: Some(200.0),
            loss_pct: Some(12.34),
            jitter_ms: Some(10.0),
            audio_gap_pct: Some(3.0),
        });
        assert_eq!(g, Grade::Bad);
        assert_eq!(r, vec!["ロス 12.3%", "往復 200ms", "音声の欠け 3.0%"]);
        // しきい値ちょうどは悪い方
        assert_eq!(grade(&Sample { jitter_ms: Some(60.0), ..Default::default() }).0, Grade::Bad);
        assert_eq!(grade(&Sample { loss_pct: Some(1.99), ..Default::default() }).0, Grade::Good);
    }

    #[test]
    fn alarm_fires_once_until_recovered() {
        let t0 = Instant::now();
        let at = |s: u64| t0 + Duration::from_secs(s);
        let mut a = Alarm::default();
        // 4 回では知らせない、5 回目で知らせる
        let fired: Vec<bool> = (0..8).map(|i| a.step(Grade::Bad, at(i))).collect();
        assert_eq!(fired, vec![false, false, false, false, true, false, false, false]);
        // 少し良くなってまた悪くなっても、知らせない
        for i in 8..12 {
            assert!(!a.step(Grade::Warn, at(i)));
        }
        assert!((12..20).all(|i| !a.step(Grade::Bad, at(i))));
        // 十分に良くなったあとでも、前の知らせから時間がたつまでは知らせない
        for i in 20..30 {
            a.step(Grade::Good, at(i));
        }
        assert!((30..40).all(|i| !a.step(Grade::Bad, at(i))));
        for i in 40..130 {
            a.step(Grade::Good, at(i));
        }
        let fired: Vec<bool> = (130..135).map(|i| a.step(Grade::Bad, at(i))).collect();
        assert_eq!(fired, vec![false, false, false, false, true]);
    }

    #[test]
    fn tracker_rates_and_history() {
        let t0 = Instant::now();
        let mut t = Tracker::default();
        let n = NetStats {
            rtt: Some(Duration::from_millis(400)),
            loss: Some(0.01),
            ingress_loss: Some(0.05),
            route: Some(Route::Direct),
            ..Default::default()
        };
        let c = |frames: u64, broken: u64, got: u64, gaps: u64| Counters {
            video: vec![(1, frames, broken, broken)],
            audio_received: got,
            audio_gaps: gaps,
            ..Default::default()
        };
        assert!(t.update(&n, None, c(0, 0, 0, 0), t0).is_none());
        t.update(&n, None, c(30, 2, 95, 5), t0 + Duration::from_secs(1));
        let v = t.view.clone().unwrap();
        assert_eq!(v.grade, Grade::Bad);
        assert_eq!(v.route, Some(Route::Direct));
        // 送り・受けのロスの悪い方
        assert!((v.loss_pct.unwrap() - 5.0).abs() < 0.01);
        assert!((v.video[0].fps - 30.0).abs() < 0.01);
        assert_eq!((v.video[0].broken, v.video[0].key_requests), (2, 2));
        assert!((v.audio_gap_pct.unwrap() - 5.0).abs() < 0.01);
        assert_eq!(v.rtt_hist, vec![Some(400.0), Some(400.0)]);
        // 履歴は 60 点まで. 5 回続けて悪いと知らせる
        let mut alarms = 0;
        for i in 2..100 {
            alarms += t.update(&n, None, c(30 * i, 2, 95 * i, 5 * i), t0 + Duration::from_secs(i)).is_some() as u32;
        }
        assert_eq!(alarms, 1);
        assert_eq!(t.view.unwrap().rtt_hist.len(), HISTORY);
    }
}
