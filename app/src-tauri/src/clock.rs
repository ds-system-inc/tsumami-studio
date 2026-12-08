//! 参加者同士の時計合わせ(NTP と同じ考え方). 録音のファイルの位置合わせに使う.
//!
//! TimePing(t0) → TimePong(t0, t1) を受け取った時刻 t2 から、
//! 往復時間 = t2 - t0、相手の時計 - 自分の時計 = t1 - (t0 + t2) / 2 を求める.
//! 往復時間が短いときの値ほど正確なので、直近の中で往復時間が一番短いものを使う.
//!
//! 収録中は、エンジンの tick を受け取った時刻を共通時刻で記録し(`DriftTracker`)、
//! 録音のサンプル数の進み方と共通時刻の比(ドリフト)を最小二乗法で求める.

use std::collections::{HashMap, VecDeque};
use std::time::{SystemTime, UNIX_EPOCH};

use parking_lot::Mutex;
use serde::{Deserialize, Serialize};

use crate::SharedApp;

/// 自分の時計(UNIX 時刻, マイクロ秒)
pub fn now_micros() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_micros() as i64).unwrap_or(0)
}

#[derive(Default)]
pub struct Clocks {
    /// 相手ごとの (往復時間, 時計の差) の直近の記録
    samples: Mutex<HashMap<String, VecDeque<(i64, i64)>>>,
}

impl Clocks {
    /// 相手の時計 - 自分の時計(マイクロ秒). 分からなければ None
    pub fn offset(&self, uid: &str) -> Option<i64> {
        self.samples.lock().get(uid)?.iter().min_by_key(|(rtt, _)| *rtt).map(|(_, o)| *o)
    }

    pub fn forget(&self, uid: &str) {
        self.samples.lock().remove(uid);
    }
}

/// 往復時間として受け入れる上限(マイクロ秒). 相手が返す t0・t1 は信用できないので、範囲外は捨てる
const MAX_RTT_US: i64 = 10_000_000;

/// 往復時間と時計の差(マイクロ秒). 値がおかしければ None
fn sample(t0: i64, t1: i64, t2: i64) -> Option<(i64, i64)> {
    let rtt = t2.checked_sub(t0).filter(|r| (0..=MAX_RTT_US).contains(r))?;
    let offset = t1.checked_sub(t0 + rtt / 2)?;
    Some((rtt, offset))
}

/// TimePong を受け取った. 受け入れた往復時間(ミリ秒)を返す
pub fn on_pong(state: &SharedApp, uid: &str, t0: i64, t1: i64, t2: i64) -> Option<f64> {
    let (rtt, offset) = sample(t0, t1, t2)?;
    let mut g = state.clocks.samples.lock();
    let q = g.entry(uid.to_string()).or_default();
    q.push_back((rtt, offset));
    while q.len() > 16 {
        q.pop_front();
    }
    Some(rtt as f64 / 1000.0)
}

/// 収録中の時刻の記録. エンジンの tick(10ms ごと)を受け取った時刻を、自分の時計と共通時刻で残す
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct Checkpoint {
    pub tick: u64,
    /// 自分の時計(マイクロ秒)
    pub local_us: i64,
    /// 共通時刻(マイクロ秒)
    pub common_us: i64,
}

/// 収録中の時刻の記録から求めた、時計の進み方の違い(ドリフト)
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Drift {
    /// 録音のサンプル数の進み方(共通時刻の 1 秒あたりのサンプル数. ずれがなければ 48000)
    pub audio_rate: f64,
    /// audio_rate の 48000 からのずれ(ppm)
    pub audio_ppm: f64,
    /// 自分の時計の進み方の、共通時刻からのずれ(ppm). 映像のタイムスタンプの補正に使う
    pub clock_ppm: f64,
    /// tick 0 の共通時刻(マイクロ秒)
    pub tick0_us: f64,
    /// 1 tick の長さ(共通時刻, マイクロ秒. ずれがなければ 10000)
    pub tick_us: f64,
    pub checkpoints: Vec<Checkpoint>,
}

impl Drift {
    /// tick の共通時刻(マイクロ秒)
    pub fn tick_time(&self, tick: u64) -> f64 {
        self.tick0_us + self.tick_us * tick as f64
    }
}

/// 1 tick の名目の長さ(マイクロ秒)
const TICK_US: i64 = 10_000;
/// 記録の間隔(tick). この間で受け取りの遅れが一番小さかったものを残す
const WINDOW: u64 = 500;
/// これを超えるずれは測り間違いとみなす(ppm)
const MAX_PPM: f64 = 2_000.0;

/// 収録中に tick と時刻を集めて、ドリフトを求める
#[derive(Default)]
pub struct DriftTracker {
    points: Vec<Checkpoint>,
    best: Option<(i64, Checkpoint)>,
    window_start: Option<u64>,
}

impl DriftTracker {
    /// tick のフレームを受け取ったときに呼ぶ
    pub fn observe(&mut self, tick: u64, local_us: i64, common_us: i64) {
        let start = *self.window_start.get_or_insert(tick);
        // 受け取りの遅れ(スレッドの切り替えなど)は常に正なので、区間の中で一番早く受け取ったものを使う
        let lateness = common_us - tick as i64 * TICK_US;
        if self.best.is_none_or(|(l, _)| lateness < l) {
            self.best = Some((lateness, Checkpoint { tick, local_us, common_us }));
        }
        if tick >= start + WINDOW || self.points.is_empty() {
            if let Some((_, c)) = self.best.take() {
                self.points.push(c);
            }
            self.window_start = Some(tick);
        }
    }

    pub fn fit(&self) -> Option<Drift> {
        let mut points = self.points.clone();
        if let Some((_, c)) = self.best {
            points.push(c);
        }
        fit(points)
    }
}

/// 最小二乗法で y = a + b x を求める(x・y は最初の点からの差で計算して桁落ちを防ぐ)
fn line(xs: &[f64], ys: &[f64]) -> Option<(f64, f64)> {
    let n = xs.len() as f64;
    let (mx, my) = (xs.iter().sum::<f64>() / n, ys.iter().sum::<f64>() / n);
    let sxx: f64 = xs.iter().map(|x| (x - mx).powi(2)).sum();
    if sxx <= 0.0 {
        return None;
    }
    let sxy: f64 = xs.iter().zip(ys).map(|(x, y)| (x - mx) * (y - my)).sum();
    let b = sxy / sxx;
    Some((my - b * mx, b))
}

/// 記録からドリフトを求める. 記録が 1 つだけならずれなしとみなす
pub fn fit(points: Vec<Checkpoint>) -> Option<Drift> {
    let first = *points.first()?;
    let xs: Vec<f64> = points.iter().map(|p| (p.tick - first.tick) as f64).collect();
    let ys: Vec<f64> = points.iter().map(|p| (p.common_us - first.common_us) as f64).collect();
    let nominal = TICK_US as f64;
    let (a, tick_us) = match line(&xs, &ys) {
        Some((a, b)) if ((b / nominal - 1.0) * 1e6).abs() < MAX_PPM => (a, b),
        _ => {
            // 傾きを名目の値にして、切片だけ合わせる
            let a = xs.iter().zip(&ys).map(|(x, y)| y - nominal * x).sum::<f64>() / xs.len() as f64;
            (a, nominal)
        }
    };
    let ls: Vec<f64> = points.iter().map(|p| (p.local_us - first.local_us) as f64).collect();
    let clock_ppm = match line(&ls, &ys) {
        Some((_, b)) if ((b - 1.0) * 1e6).abs() < MAX_PPM => (b - 1.0) * 1e6,
        _ => 0.0,
    };
    let audio_rate = 480.0 * 1e6 / tick_us;
    Some(Drift {
        audio_rate,
        audio_ppm: (audio_rate / 48_000.0 - 1.0) * 1e6,
        clock_ppm,
        tick0_us: first.common_us as f64 + a - tick_us * first.tick as f64,
        tick_us,
        checkpoints: points,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 相手が返した t0 がおかしい(未来・大昔・あふれる値)ものは捨てる
    #[test]
    fn 時計合わせの値の検査() {
        assert_eq!(sample(1_000, 5_600, 2_000), Some((1_000, 4_100)));
        assert_eq!(sample(3_000, 0, 2_000), None);
        assert_eq!(sample(i64::MIN, 0, 2_000), None);
        assert_eq!(sample(0, i64::MIN, MAX_RTT_US), None);
        assert_eq!(sample(0, 0, MAX_RTT_US + 1), None);
    }

    /// 受け取りの遅れ(0〜5ms)と時計合わせの誤差(±0.3ms)があっても、+300ppm を求められる
    #[test]
    fn drift_from_noisy_ticks() {
        let mut t = DriftTracker::default();
        let ppm = 300.0;
        let base = 1_700_000_000_000_000i64;
        // 1 時間分
        for tick in 1_000..(1_000 + 360_000u64) {
            let real = base as f64 + (tick - 1_000) as f64 * 10_000.0 / (1.0 + ppm * 1e-6);
            let late = rand::random::<f64>() * 5_000.0;
            let ntp = (rand::random::<f64>() - 0.5) * 600.0;
            let common = (real + late + ntp) as i64;
            t.observe(tick, common - 123_456, common);
        }
        let d = t.fit().unwrap();
        assert!((d.audio_ppm - ppm).abs() < 2.0, "{}", d.audio_ppm);
        assert!(d.clock_ppm.abs() < 2.0, "{}", d.clock_ppm);
        // tick 1000 の時刻(誤差は時計合わせの誤差と、受け取りの遅れの最小値の分. 1ms 以内)
        let err = d.tick_time(1_000) - base as f64;
        assert!((-400.0..1_000.0).contains(&err), "{err}");
    }
}
