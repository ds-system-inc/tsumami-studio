//! ファイル用の DataChannel の送る速さ(映像・音声を優先し、回線の余裕の分だけファイルを送る).
//!
//! SCTP は自分の輻輳制御で回線を埋めるので、そのまま書くと待ち行列が伸び、帯域推定(TWCC)が下がって
//! 映像の目標が落ちる. そこで書く速さをここで決め(トークンバケット. まとめて書かないよう 10ms 分まで)、
//! 往復時間を主な手がかりにして調整する(LEDBAT 風).
//!
//! - 往復時間の伸び(直近 4 秒の中央値 − 120 秒の最小値. 一瞬の揺れは無視する)が `DELAY_DECREASE` を超えたら下げ、
//!   `DELAY_INCREASE` より小さければ上げる. パケットロスが多いときも下げる
//! - 帯域推定が、メディアが送りたい量より小さく、しかも下がってきたときは、往復時間も伸びていればすぐに下げる
//!   (推定が届くたびに見るので、1 秒ごとの報告より早い). 推定だけの揺れでは下げない(往復時間が伸びていなければ、
//!   ファイルのせいではない)
//! - 一度詰まったら、その速さ(`limit`)の手前までは速く戻し、その先はゆっくり探る
//! - しばらく送っていなければ、初めの速さに戻す

use std::collections::VecDeque;
use std::time::{Duration, Instant};

/// 送り始めの速さ(バイト/秒)
const START_RATE: f64 = 64.0 * 1024.0;
/// 速さの下限(回線が細くても少しずつは進める)
pub const MIN_RATE: f64 = 8.0 * 1024.0;
/// 速さの上限の既定(100Mbps)
pub const MAX_RATE: f64 = 12.5 * 1024.0 * 1024.0;
/// 往復時間の伸び: これを超えたら下げる / これより小さければ上げてよい
const DELAY_DECREASE: f64 = 0.025;
const DELAY_INCREASE: f64 = 0.010;
/// まだ詰まったことがないときに 1 秒で上げる割合
const SLOW_START: f64 = 1.3;
/// 詰まった速さの手前までは速く戻し、その先はゆっくり探る
const BELOW_LIMIT: f64 = 0.85;
const RECOVER: f64 = 1.25;
const PROBE: f64 = 1.03;
/// 下げるときの倍率
const DECREASE_ESTIMATE: f64 = 0.6;
const DECREASE_DELAY: f64 = 0.75;
const DECREASE_LOSS: f64 = 0.5;
/// 下げたあと、上げ始めるまで待つ時間 / 続けて下げない時間
const HOLD_AFTER_DECREASE: Duration = Duration::from_secs(3);
const DECREASE_INTERVAL: Duration = Duration::from_secs(1);
/// パケットロスの割合: これを超えたら下げる / これを超えたら上げない
const LOSS_DECREASE: f32 = 0.05;
const LOSS_HOLD: f32 = 0.01;
/// 推定がメディアの送りたい量のこの割合より小さければ、メディアに足りていないとみる
const ESTIMATE_SHORT: f64 = 0.9;
/// 往復時間の基準を求める期間(最小値)
const BASE_WINDOW: Duration = Duration::from_secs(120);
/// 今の往復時間とみなす期間(中央値. 一瞬の揺れを除く)
const RECENT: Duration = Duration::from_millis(4500);
/// これだけ送っていなければ初めの速さに戻す
const IDLE_RESET: Duration = Duration::from_secs(5);

/// 1 秒ごとの送信の状況
#[derive(Debug, Clone, Copy, Default)]
pub struct PacerReport {
    pub rtt: Option<Duration>,
    pub loss: Option<f32>,
}

/// 調整の結果(ログ用)
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PacerChange {
    Keep,
    Increase,
    Delay,
    Estimate,
    Loss,
}

#[derive(Debug)]
pub struct FilePacer {
    /// 書く速さ(バイト/秒)
    rate: f64,
    max_rate: f64,
    tokens: f64,
    last_refill: Instant,
    /// 最後にファイルのデータを書いた時刻
    last_write: Option<Instant>,
    /// 往復時間の記録(基準を求める)
    rtts: VecDeque<(Instant, f64)>,
    /// 直近の往復時間の伸び(秒)
    delay: Option<f64>,
    /// メディアが送りたい量(bps)
    desired: Option<u64>,
    prev_estimate: Option<u64>,
    /// 前に詰まったときの速さ
    limit: Option<f64>,
    last_decrease: Option<Instant>,
}

impl FilePacer {
    pub fn new(now: Instant, max_rate: Option<f64>) -> FilePacer {
        let max_rate = max_rate.unwrap_or(MAX_RATE).max(MIN_RATE);
        FilePacer {
            rate: START_RATE.min(max_rate),
            max_rate,
            tokens: 0.0,
            last_refill: now,
            last_write: None,
            rtts: VecDeque::new(),
            delay: None,
            desired: None,
            prev_estimate: None,
            limit: None,
            last_decrease: None,
        }
    }

    /// 今の速さ(バイト/秒)
    pub fn rate(&self) -> f64 {
        self.rate
    }

    /// メディアが送りたい量(bps. 帯域推定に探らせる量)
    pub fn set_desired(&mut self, bps: u64) {
        self.desired = Some(bps);
    }

    /// バケットにためられる量: 10ms 分(少なくとも 1 つ分). まとめて書くと回線の待ち行列が一時的に伸び、
    /// 帯域推定が下がるので小さくする
    fn capacity(&self, len: usize) -> f64 {
        (self.rate * 0.010).max(len as f64)
    }

    fn refill(&mut self, now: Instant, len: usize) {
        let dt = now.saturating_duration_since(self.last_refill).as_secs_f64();
        self.last_refill = now;
        self.tokens = (self.tokens + self.rate * dt).min(self.capacity(len));
    }

    /// `len` バイトを今書いてよいか. よければその分を使う
    pub fn try_take(&mut self, now: Instant, len: usize) -> bool {
        self.refill(now, len);
        // しばらく休んでいたら、初めの速さからやり直す(回線の状況が変わっているかもしれない)
        if self.last_write.is_none_or(|t| now.saturating_duration_since(t) > IDLE_RESET) {
            self.rate = START_RATE.min(self.max_rate);
            self.limit = None;
            self.tokens = self.tokens.max(len as f64);
        }
        if self.tokens < len as f64 {
            return false;
        }
        self.tokens -= len as f64;
        self.last_write = Some(now);
        true
    }

    /// [`FilePacer::try_take`] で使った分を戻す(書けなかったとき)
    pub fn give_back(&mut self, len: usize) {
        self.tokens += len as f64;
    }

    /// `len` バイトを書けるようになる時刻
    pub fn ready_at(&self, now: Instant, len: usize) -> Instant {
        let lack = len as f64 - self.tokens;
        if lack <= 0.0 { now } else { now + Duration::from_secs_f64(lack / self.rate).max(Duration::from_millis(1)) }
    }

    /// 送っているところか(最後に書いてから少ししか経っていない)
    fn active(&self, now: Instant) -> bool {
        self.last_write.is_some_and(|t| now.saturating_duration_since(t) < Duration::from_secs(2))
    }

    fn estimate_short(&self, estimate: u64) -> bool {
        self.desired.is_some_and(|d| (estimate as f64) < d as f64 * ESTIMATE_SHORT)
    }

    /// 下げる(続けて下げすぎないよう、前に下げてから `DECREASE_INTERVAL` は下げない). 下げたら true
    fn decrease(&mut self, now: Instant, factor: f64) -> bool {
        if self.last_decrease.is_some_and(|t| now.saturating_duration_since(t) < DECREASE_INTERVAL) {
            return false;
        }
        // 続けて下げているあいだは、詰まり始めた速さを覚えておく
        if self.last_decrease.is_none_or(|t| now.saturating_duration_since(t) > HOLD_AFTER_DECREASE * 2) {
            self.limit = Some(self.rate);
        }
        self.rate = (self.rate * factor).max(MIN_RATE);
        self.last_decrease = Some(now);
        true
    }

    /// 帯域推定が届いたとき. 推定が下がってきて、往復時間も伸びていたら、1 秒ごとの報告を待たずに下げる. 下げたら true
    pub fn on_estimate(&mut self, now: Instant, estimate: u64) -> bool {
        let fell = self.prev_estimate.is_some_and(|p| (estimate as f64) < p as f64 * 0.9);
        self.prev_estimate = Some(estimate);
        let queued = self.delay.is_some_and(|d| d > DELAY_INCREASE);
        fell && queued && self.estimate_short(estimate) && self.active(now) && self.decrease(now, DECREASE_ESTIMATE)
    }

    /// 往復時間の伸び(秒): 直近の中央値 − 基準(期間内の最小値)
    fn queuing_delay(&mut self, now: Instant, rtt: Option<Duration>) -> Option<f64> {
        let rtt = rtt?.as_secs_f64();
        self.rtts.push_back((now, rtt));
        while self.rtts.front().is_some_and(|(t, _)| now.saturating_duration_since(*t) > BASE_WINDOW) {
            self.rtts.pop_front();
        }
        let base = self.rtts.iter().map(|(_, r)| *r).fold(f64::INFINITY, f64::min);
        let mut recent: Vec<f64> =
            self.rtts.iter().filter(|(t, _)| now.saturating_duration_since(*t) <= RECENT).map(|(_, r)| *r).collect();
        recent.sort_by(f64::total_cmp);
        Some((recent[recent.len() / 2] - base).max(0.0))
    }

    /// 1 秒ごとの送信の状況で速さを調整する
    pub fn update(&mut self, now: Instant, r: &PacerReport) -> PacerChange {
        let delay = self.queuing_delay(now, r.rtt);
        self.delay = delay;
        if !self.active(now) {
            return PacerChange::Keep;
        }
        let loss = r.loss.unwrap_or(0.0);
        if loss > LOSS_DECREASE {
            return if self.decrease(now, DECREASE_LOSS) { PacerChange::Loss } else { PacerChange::Keep };
        }
        if delay.is_some_and(|d| d > DELAY_DECREASE) {
            return if self.decrease(now, DECREASE_DELAY) { PacerChange::Delay } else { PacerChange::Keep };
        }
        let held = self.last_decrease.is_some_and(|t| now.saturating_duration_since(t) < HOLD_AFTER_DECREASE);
        if held || loss > LOSS_HOLD || delay.is_some_and(|d| d > DELAY_INCREASE) {
            return PacerChange::Keep;
        }
        self.rate = match self.limit {
            // 前に詰まった速さの手前までは速く戻し、その先はゆっくり探る
            Some(l) if self.rate < l * BELOW_LIMIT => (self.rate * RECOVER + MIN_RATE).min(l * BELOW_LIMIT),
            Some(_) => self.rate * PROBE,
            None => self.rate * SLOW_START + MIN_RATE,
        }
        .min(self.max_rate);
        PacerChange::Increase
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn report(rtt_ms: u64) -> PacerReport {
        PacerReport { rtt: Some(Duration::from_millis(rtt_ms)), loss: Some(0.0) }
    }

    /// 1 秒分、書けるだけ書く. 書いたバイト数
    fn drain(p: &mut FilePacer, t: &mut Instant) -> usize {
        let mut sent = 0;
        let end = *t + Duration::from_secs(1);
        while *t < end {
            if p.try_take(*t, 4_100) {
                sent += 4_100;
            } else {
                *t = p.ready_at(*t, 4_100).min(end);
            }
        }
        sent
    }

    /// 1 秒送って、往復時間を報告する
    fn step(p: &mut FilePacer, t: &mut Instant, rtt_ms: u64) -> PacerChange {
        drain(p, t);
        p.update(*t, &report(rtt_ms))
    }

    fn pacer(t: Instant, max: Option<f64>) -> FilePacer {
        let mut p = FilePacer::new(t, max);
        p.set_desired(1_500_000);
        p
    }

    #[test]
    fn grows_while_the_link_is_idle() {
        let mut t = Instant::now();
        let mut p = pacer(t, None);
        let first = drain(&mut p, &mut t);
        assert!(first < 120_000, "初めは控えめ: {first}");
        for _ in 0..16 {
            assert_eq!(step(&mut p, &mut t, 5), PacerChange::Increase);
        }
        let later = drain(&mut p, &mut t);
        assert!(later > 4_000_000, "空いていれば速くなる: {later}");
        assert!(p.rate() <= MAX_RATE);
    }

    #[test]
    fn backs_off_on_delay_and_remembers_the_limit() {
        let mut t = Instant::now();
        let mut p = pacer(t, None);
        for _ in 0..12 {
            step(&mut p, &mut t, 5);
        }
        // 一瞬の揺れ(1 回だけ伸びた往復時間)では下げない. 上げもしない
        let fast = p.rate();
        assert_eq!(step(&mut p, &mut t, 60), PacerChange::Increase);
        assert!(p.rate() > fast);
        // 伸びたままなら下げる
        let congested = p.rate();
        for _ in 0..6 {
            step(&mut p, &mut t, 60);
        }
        assert!(p.rate() < congested);
        let low = p.rate();
        // 往復時間が戻ったら、詰まった速さの手前までは速く戻し、その先はゆっくり
        for _ in 0..12 {
            step(&mut p, &mut t, 5);
        }
        assert!(p.rate() > low * 2.0 && p.rate() < congested * 1.8, "{} / {congested}", p.rate());
        // 下限より下げない
        for _ in 0..60 {
            step(&mut p, &mut t, 200);
        }
        assert_eq!(p.rate(), MIN_RATE);
    }

    #[test]
    fn estimate_drop_counts_only_with_delay() {
        let mut t = Instant::now();
        let mut p = pacer(t, None);
        for _ in 0..8 {
            step(&mut p, &mut t, 5);
        }
        // 往復時間が伸びていなければ、推定が下がってもファイルのせいとはみない
        let r = p.rate();
        assert!(!p.on_estimate(t, 1_500_000));
        assert!(!p.on_estimate(t, 900_000));
        assert_eq!(p.rate(), r);
        // 往復時間が伸びていて推定が下がったら、すぐに下げる(続けては下げない)
        for _ in 0..5 {
            step(&mut p, &mut t, 20);
        }
        let r = p.rate();
        assert!(!p.on_estimate(t, 1_500_000));
        assert!(p.on_estimate(t, 1_000_000));
        assert!((p.rate() - r * DECREASE_ESTIMATE).abs() < 1.0);
        assert!(!p.on_estimate(t, 800_000));
    }

    #[test]
    fn idle_resets_and_max_rate() {
        let mut t = Instant::now();
        let mut p = pacer(t, Some(100_000.0));
        for _ in 0..10 {
            step(&mut p, &mut t, 5);
        }
        assert_eq!(p.rate(), 100_000.0);
        // 送っていないあいだは調整しない. 再開したら初めの速さから
        t += Duration::from_secs(10);
        assert_eq!(p.update(t, &report(5)), PacerChange::Keep);
        assert!(p.try_take(t, 4_100));
        assert_eq!(p.rate(), 64.0 * 1024.0);
    }
}
