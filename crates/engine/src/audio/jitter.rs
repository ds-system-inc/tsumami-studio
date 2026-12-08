//! ジッターバッファ: 受信した音声フレームを RTP タイムスタンプ順に並べ、一定の遅れで取り出す.
//! 到着のばらつき(ジッター)に合わせて待つ量を自動で変える(増やすのはすぐ、減らすのは 20 秒続いてから 1 フレームずつ).
//! 途切れたら(送信側が一時的に止まったなど)待つ量を 1 フレーム増やし、途切れない状態が続いたら少しずつ戻す. 欠けたフレームは「なし」として返し、
//! 呼ぶ側が Opus のパケットロス補完(PLC)で埋める.
//! 送信側との時計のずれは、呼ぶ側(playout.rs)が取り出す速さをリサンプルで変えて吸収する.
//! ここで古いものを捨てるのは、それでも追いつかないとき(一時的な詰まりなど)だけ.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Instant;

/// 1 フレームの長さ(48kHz で 10ms)
pub const STEP: u64 = 480;
/// 待つフレーム数の下限・上限
const MIN_TARGET: usize = 2;
const MAX_TARGET: usize = 20;
/// 待つフレーム数より、これ以上溜まったら古いものを捨てる
const OVERFLOW: usize = 8;
/// 途切れて増やした待ち量を 1 フレーム戻すまでの、途切れずに取り出した回数(20 秒)
const BOOST_DECAY: u32 = 2000;
const MAX_BOOST: usize = 10;
/// 待つ量を 1 フレーム減らすまでの、減らしてよい状態が続いた取り出しの回数(20 秒)
const TARGET_DECAY: u32 = 2000;
/// 到着の遅れの最大の減り方(届くたび. 約 30 秒で 1/e)
const PEAK_DECAY: f64 = 0.999_67;

pub struct JitterBuffer {
    frames: BTreeMap<u64, Arc<[u8]>>,
    next: Option<u64>,
    /// 待つフレーム数
    target: usize,
    /// RFC 3550 と同じ考え方のジッター推定(サンプル数)
    jitter: f64,
    /// 到着の遅れの最大(サンプル数. ゆっくり減る). 送信側がときどき止まってまとめて届くときに効く
    peak: f64,
    last_arrival: Option<(Instant, u64)>,
    /// 取り出すものがなく、止まっている
    starving: bool,
    /// 途切れたために足している待ち量(フレーム)
    boost: usize,
    calm: u32,
    /// 待つ量を減らしてよい状態が続いた回数
    low: u32,
    pub stats: JitterStats,
}

#[derive(Debug, Default, Clone, Copy, serde::Serialize)]
pub struct JitterStats {
    pub received: u64,
    pub late: u64,
    pub lost: u64,
    pub dropped: u64,
    /// 鳴らしている途中で、届くものがなくなった回数
    pub starved: u64,
    /// 待つフレーム数
    pub target: usize,
}

impl Default for JitterBuffer {
    fn default() -> Self {
        Self::new()
    }
}

impl JitterBuffer {
    pub fn new() -> JitterBuffer {
        JitterBuffer {
            frames: BTreeMap::new(),
            next: None,
            target: MIN_TARGET + 1,
            jitter: 0.0,
            peak: 0.0,
            last_arrival: None,
            starving: true,
            boost: 0,
            calm: 0,
            low: 0,
            stats: JitterStats { target: MIN_TARGET + 1, ..Default::default() },
        }
    }

    /// 届いたフレームを入れる(受信のバッファをそのまま持つ. 複製しない)
    pub fn push(&mut self, ts: u64, data: impl Into<Arc<[u8]>>) {
        self.push_at(ts, data, Instant::now());
    }

    /// 届いた時刻を指定して入れる(テスト用. 時刻はジッターの推定に使う)
    pub fn push_at(&mut self, ts: u64, data: impl Into<Arc<[u8]>>, now: Instant) {
        self.stats.received += 1;
        if let Some((t0, ts0)) = self.last_arrival {
            // 到着間隔と送信間隔の差
            let arrival = now.duration_since(t0).as_secs_f64() * 48_000.0;
            let sent = ts as f64 - ts0 as f64;
            let d = (arrival - sent).abs();
            self.jitter += (d - self.jitter) / 16.0;
            self.peak = (self.peak * PEAK_DECAY).max(d);
        }
        self.last_arrival = Some((now, ts));
        if let Some(n) = self.next
            && ts < n
        {
            self.stats.late += 1;
            return;
        }
        self.frames.insert(ts, data.into());
        // ジッターの 3 倍(または到着の遅れの最大)+ 10ms を目安に待つ
        self.update_target();
    }

    /// 今のジッターの推定と途切れから求めた、待つべきフレーム数
    fn want(&self) -> usize {
        let want = ((self.jitter * 3.0).max(self.peak) / STEP as f64).ceil() as usize + 1;
        (want.max(MIN_TARGET) + self.boost).min(MAX_TARGET)
    }

    /// 待つ量を増やす必要があれば増やす(減らすのは pop で時間をかけて)
    fn update_target(&mut self) {
        let want = self.want();
        if want >= self.target {
            self.target = want;
            self.low = 0;
        }
        self.stats.target = self.target;
    }

    /// 10ms ごとに呼ぶ. None: 鳴らすものがない(無音)、Some(None): 欠けた(PLC で埋める)、Some(Some(data)): フレーム
    pub fn pop(&mut self) -> Option<Option<Arc<[u8]>>> {
        if self.starving {
            if self.frames.len() < self.target {
                return None;
            }
            self.starving = false;
            self.next = self.frames.keys().next().copied();
        }
        let next = self.next?;
        self.calm += 1;
        if self.calm >= BOOST_DECAY && self.boost > 0 {
            self.boost -= 1;
            self.calm = 0;
        }
        if self.want() < self.target {
            self.low += 1;
            if self.low >= TARGET_DECAY {
                self.target -= 1;
                self.stats.target = self.target;
                self.low = 0;
            }
        } else {
            self.low = 0;
        }
        // 溜まりすぎたら(送信側の時計が速い・一時的な詰まり)、古いものを捨てて遅れを戻す
        while self.frames.len() > self.target + OVERFLOW {
            let (&k, _) = self.frames.iter().next().unwrap();
            self.frames.remove(&k);
            self.stats.dropped += 1;
            self.next = self.frames.keys().next().copied();
        }
        let next = self.next.unwrap_or(next);
        if let Some(d) = self.frames.remove(&next) {
            self.next = Some(next + STEP);
            return Some(Some(d));
        }
        if self.frames.is_empty() {
            // 送られてこなくなった. 次に届いたらやり直す. 一時的に止まっただけのこともあるので、待つ量を増やす
            self.starving = true;
            self.next = None;
            self.boost = (self.boost + 1).min(MAX_BOOST);
            self.calm = 0;
            self.update_target();
            self.stats.starved += 1;
            return None;
        }
        self.stats.lost += 1;
        self.next = Some(next + STEP);
        Some(None)
    }

    /// 溜まっているフレーム数
    pub fn len(&self) -> usize {
        self.frames.len()
    }

    pub fn is_empty(&self) -> bool {
        self.frames.is_empty()
    }

    /// 待つフレーム数(目標)
    pub fn target(&self) -> usize {
        self.target
    }

    /// 鳴らし始める前(または途切れて待っている)
    pub fn is_starving(&self) -> bool {
        self.starving
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn orders_and_fills_gaps() {
        let mut j = JitterBuffer::new();
        for ts in [0u64, 480 * 2, 480, 480 * 4] {
            j.push(ts, vec![ts as u8]);
        }
        let mut out = vec![];
        for _ in 0..5 {
            out.push(j.pop());
        }
        assert_eq!(out[0], Some(Some(vec![0].into())));
        assert_eq!(out[1], Some(Some(vec![(480u64 % 256) as u8].into())));
        assert_eq!(out[2], Some(Some(vec![(960u64 % 256) as u8].into())));
        assert_eq!(out[3], Some(None)); // 480*3 が欠けている
        assert_eq!(out[4], Some(Some(vec![(1920u64 % 256) as u8].into())));
        assert_eq!(j.pop(), None);
    }

    #[test]
    fn ignores_late() {
        let mut j = JitterBuffer::new();
        for ts in 0..5u64 {
            j.push(ts * 480, vec![1]);
        }
        j.pop();
        j.pop();
        j.push(0, vec![9]);
        assert_eq!(j.stats.late, 1);
    }
}
