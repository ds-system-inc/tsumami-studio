//! 送信の帯域の調整(映像のビットレート・フレームレート・解像度を回線に合わせる).
//!
//! - [`LinkRate`]: 相手 1 人への回線の目標(帯域推定・パケットロス・往復時間から. 下げるのは速く、上げるのはゆっくり)
//! - [`allocate`]: 相手 1 人への目標を、音声の分を先に引いてから映像チャネルに配る
//! - [`LayerPlanner`]: 映像チャネル 1 つの符号化の層(サイマルキャスト). 受け手を、回線の配分と表示の大きさで
//!   いくつかの組に分け、組ごとに 1 つ符号化する(全員が同じ層で足りるなら 1 つ)
//! - [`Planner`]: 映像チャネル 1 つのビットレートから、フレームレート・解像度を決める(行ったり来たりしないように幅を持たせる)

use std::collections::HashMap;
use std::time::{Duration, Instant};

/// 回線の目標の下限・上限(bps)
pub const MIN_LINK_BPS: f64 = 150_000.0;
pub const MAX_LINK_BPS: f64 = 20_000_000.0;
/// 推定のうち使う割合(推定ぎりぎりまで使うと詰まりやすい)
const HEADROOM: f64 = 0.9;
/// 上げる速さ(1 秒あたりの割合・最小の量). 推定の 9 割が目標の 1.5 倍以上あるときは速く上げる
const INCREASE_PER_SEC: f64 = 0.08;
const INCREASE_FAR_PER_SEC: f64 = 0.2;
const INCREASE_MIN_BPS: f64 = 20_000.0;
/// 下げたあと、上げ始めるまで待つ時間
const HOLD_AFTER_DECREASE: Duration = Duration::from_secs(4);
/// パケットロスの割合: これを超えたら下げる / これを超えたら上げない
const LOSS_DECREASE: f32 = 0.08;
const LOSS_HOLD: f32 = 0.02;
/// 往復時間が基準からこれだけ増えたら、詰まり始めとみて下げる
const RTT_RISE: Duration = Duration::from_millis(150);
/// 推定が下がったとき、往復時間が基準から「これ + 基準の 1/4」以上増えていれば、回線が詰まっている裏付けとみる
const RTT_CONFIRM: Duration = Duration::from_millis(20);
/// 裏付け(ロス・往復時間の増え)のない推定の下がりは、この回数(秒)続いてから合わせる.
/// str0m は推定の 1.1 倍の速さで映像を送り出す(超えた分は送信側で待たせる)ので、長く待つと映像が遅れる
const UNCONFIRMED_REPORTS: u32 = 2;

/// 相手 1 人への送信の状況(1 秒ごと)
#[derive(Debug, Clone, Copy, Default)]
pub struct NetReport {
    /// 帯域推定(TWCC)
    pub estimate_bps: Option<f64>,
    /// 相手が報告したパケットロスの割合(0〜1)
    pub loss: Option<f32>,
    pub rtt: Option<Duration>,
}

/// 相手 1 人への回線の目標(音声・映像の合計)
#[derive(Debug, Clone)]
pub struct LinkRate {
    target: f64,
    /// 往復時間の基準(空いているときの値. 最小値をゆっくり戻す)
    base_rtt: Option<f64>,
    hold_until: Option<Instant>,
    last: Option<Instant>,
    /// 裏付けのない推定の下がりが続いている回数
    unconfirmed: u32,
}

/// 目標を変えた理由(ログ用)
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RateChange {
    Keep,
    /// 推定より大きいので推定に合わせた(ロス・往復時間の増えの裏付けがあるか、推定の下がりが続いた)
    Estimate,
    /// 推定が目標を下回ったが、裏付けがないので様子を見ている(上げない)
    Doubt,
    Loss,
    Rtt,
    Increase,
}

impl LinkRate {
    pub fn new(start_bps: f64) -> LinkRate {
        LinkRate {
            target: start_bps.clamp(MIN_LINK_BPS, MAX_LINK_BPS),
            base_rtt: None,
            hold_until: None,
            last: None,
            unconfirmed: 0,
        }
    }

    pub fn target(&self) -> f64 {
        self.target
    }

    /// 1 秒ごとの報告で目標を更新する. `demand` は送りたい量の合計(これより上には上げない)
    pub fn update(&mut self, now: Instant, r: &NetReport, demand: f64) -> RateChange {
        let dt = self.last.map_or(1.0, |t| now.duration_since(t).as_secs_f64().clamp(0.0, 5.0));
        self.last = Some(now);
        let ceiling = r.estimate_bps.map(|e| (e * HEADROOM).clamp(MIN_LINK_BPS, MAX_LINK_BPS));

        // 往復時間の基準: 最小値. 経路が変わったときのために、1 秒に 2% ずつ今の値に寄せる
        let (rtt_rise, rtt_confirm) = r.rtt.map_or((false, false), |rtt| {
            let ms = rtt.as_secs_f64() * 1000.0;
            let base = self.base_rtt.map_or(ms, |b| if ms < b { ms } else { b + (ms - b) * 0.02 * dt });
            self.base_rtt = Some(base);
            let rise = ms > base + RTT_RISE.as_secs_f64() * 1000.0 && ms > base * 1.5;
            (rise, ms > base * 1.25 + RTT_CONFIRM.as_secs_f64() * 1000.0)
        });
        let loss = r.loss.unwrap_or(0.0);
        // 推定(遅延から判断する)の下がりの裏付け. 受け手・送り手の CPU が混んで時刻が揺れただけのときは、
        // ロスも往復時間の増えもない
        let confirmed = loss > LOSS_HOLD || rtt_confirm;

        let before = self.target;
        let mut change = RateChange::Keep;
        if loss > LOSS_DECREASE {
            // ロスの割合に応じて下げる(10% で 5% 減、40% 以上で半分)
            self.target *= 1.0 - (loss as f64 * 0.5).min(0.5);
            change = RateChange::Loss;
        } else if rtt_rise {
            self.target *= 0.85;
            change = RateChange::Rtt;
        }
        let mut doubt = false;
        match ceiling {
            Some(c) if self.target > c => {
                self.unconfirmed = if confirmed { 0 } else { self.unconfirmed + 1 };
                if confirmed || self.unconfirmed >= UNCONFIRMED_REPORTS {
                    self.target = c;
                    if change == RateChange::Keep {
                        change = RateChange::Estimate;
                    }
                } else {
                    doubt = true;
                    if change == RateChange::Keep {
                        change = RateChange::Doubt;
                    }
                }
            }
            _ => self.unconfirmed = 0,
        }
        if self.target < before {
            self.hold_until = Some(now + HOLD_AFTER_DECREASE);
        } else if !doubt && loss <= LOSS_HOLD && self.hold_until.is_none_or(|t| now >= t) {
            // 上げるのは推定と送りたい量の範囲で、ゆっくり(推定に十分な余裕があれば速く)
            let limit = ceiling.unwrap_or(self.target).min(demand);
            let rate = if limit >= self.target * 1.5 { INCREASE_FAR_PER_SEC } else { INCREASE_PER_SEC };
            let up = (self.target * rate * dt).max(INCREASE_MIN_BPS * dt);
            let next = (self.target + up).min(limit);
            if next > self.target {
                self.target = next;
                change = RateChange::Increase;
            }
        }
        // 送りたい量より上は使わない(推定が揺れても、使っていない分では下げない)
        self.target = self.target.min(demand).clamp(MIN_LINK_BPS, MAX_LINK_BPS);
        change
    }
}

/// 映像チャネル 1 つあたりの最低限のビットレート
pub const MIN_VIDEO_BPS: f64 = 60_000.0;

/// 相手 1 人への目標 `total` から、音声の分 `audio` を先に引き、残りを映像チャネルに配る.
/// `wants` は (チャネル, 最高画質のときのビットレート). 欲しい量に比例して配り、欲しい量を超えた分は他に回す
pub fn allocate(total: f64, audio: f64, wants: &[(u32, f64)]) -> Vec<(u32, f64)> {
    let mut budget = (total - audio).max(MIN_VIDEO_BPS * wants.len() as f64);
    let mut out: Vec<(u32, f64)> = wants.iter().map(|&(id, _)| (id, 0.0)).collect();
    let mut open: Vec<usize> = (0..wants.len()).collect();
    // 上限に届いたチャネルを除きながら、残りを比例で配る(最大でもチャネル数の回数)
    while !open.is_empty() && budget > 1.0 {
        let sum: f64 = open.iter().map(|&i| wants[i].1.max(1.0)).sum();
        let mut capped = vec![];
        for &i in &open {
            let share = budget * wants[i].1.max(1.0) / sum;
            if out[i].1 + share >= wants[i].1 {
                capped.push(i);
            }
        }
        if capped.is_empty() {
            for &i in &open {
                out[i].1 += budget * wants[i].1.max(1.0) / sum;
            }
            break;
        }
        for i in capped {
            budget -= wants[i].1 - out[i].1;
            out[i].1 = wants[i].1;
            open.retain(|&j| j != i);
        }
    }
    for o in &mut out {
        o.1 = o.1.max(MIN_VIDEO_BPS);
    }
    out
}

/// 解像度に合わせた最高画質のビットレート(画素数 × 1.6. 720p で約 1.5Mbps、150kbps〜2.5Mbps)
pub fn full_bitrate(w: u32, h: u32) -> f64 {
    ((w * h) as f64 * 1.6).clamp(150_000.0, 2_500_000.0)
}

/// 1 つの映像チャネルで作る符号化の層の数の上限
pub const MAX_LAYERS: usize = 3;
/// 受け手の「欲しい量」が、層のいちばん上の受け手のこの割合を下回ったら、下に層を足す
const LAYER_SPLIT: f64 = 0.6;
/// 下の層にいる受け手は、この割合まで戻ったら上の層に戻す(行ったり来たりしない)
const LAYER_MERGE: f64 = 0.8;

/// 受け手 1 人の、映像チャネル 1 つへの求め
#[derive(Debug, Clone, PartialEq)]
pub struct LayerNeed {
    pub peer: String,
    /// 表示している大きさ(元の映像に収めたもの). None なら指定がない(層の大きさに合わせる)
    pub size: Option<(u32, u32)>,
    /// 回線の目標から、このチャネルに配ったビットレート. None なら回線の報告がまだない
    pub rate: Option<f64>,
}

/// 符号化の層 1 つ
#[derive(Debug, Clone, PartialEq)]
pub struct Layer {
    /// 送る大きさ(受け手の表示の最大)
    pub size: (u32, u32),
    /// ビットレート(受け手への配分の最小. 大きさの最高画質まで)
    pub bitrate: f64,
    /// この層を受ける相手
    pub peers: Vec<String>,
}

/// 映像チャネル 1 つの層を決める. 前の組分けを覚えておき、境目で行ったり来たりしないようにする
#[derive(Debug, Clone, Default)]
pub struct LayerPlanner {
    prev: HashMap<String, usize>,
}

impl LayerPlanner {
    /// 受け手を「欲しい量」(配分と、表示の大きさでの最高画質の小さい方)の多い順に並べ、
    /// いちばん上の受け手の [`LAYER_SPLIT`] を下回るところで組を分ける([`MAX_LAYERS`] まで).
    /// 組ごとに、大きさは表示の最大(指定のない受け手は `max_size`)、ビットレートは配分の最小にする.
    /// 小さく表示しているだけの受け手(回線には余裕がある)は、同じ組の大きさを下げない
    pub fn plan(&mut self, needs: &[LayerNeed], max_size: (u32, u32)) -> Vec<Layer> {
        let mut order: Vec<(f64, &LayerNeed)> = needs
            .iter()
            .map(|n| {
                let (w, h) = n.size.unwrap_or(max_size);
                (n.rate.unwrap_or(f64::MAX).min(full_bitrate(w, h)), n)
            })
            .collect();
        order.sort_by(|a, b| b.0.total_cmp(&a.0).then_with(|| a.1.peer.cmp(&b.1.peer)));
        let mut groups: Vec<(f64, Vec<&LayerNeed>)> = vec![];
        for (want, n) in order {
            let split = match groups.last() {
                None => true,
                Some((top, _)) => {
                    // 前に今の組より下の層にいた受け手は、十分に戻るまで下に置く
                    let was_lower = self.prev.get(&n.peer).is_some_and(|&p| p >= groups.len());
                    let ratio = if was_lower { LAYER_MERGE } else { LAYER_SPLIT };
                    want < top * ratio && groups.len() < MAX_LAYERS
                }
            };
            if split {
                groups.push((want, vec![n]));
            } else {
                groups.last_mut().unwrap().1.push(n);
            }
        }
        self.prev =
            groups.iter().enumerate().flat_map(|(i, (_, g))| g.iter().map(move |n| (n.peer.clone(), i))).collect();
        groups
            .into_iter()
            .map(|(_, g)| {
                let size = g.iter().fold((0, 0), |(w, h), n| {
                    let (nw, nh) = n.size.unwrap_or(max_size);
                    (w.max(nw), h.max(nh))
                });
                let full = full_bitrate(size.0, size.1);
                let bitrate = g.iter().filter_map(|n| n.rate).fold(full, f64::min).max(MIN_VIDEO_BPS);
                Layer { size, bitrate, peers: g.iter().map(|n| n.peer.clone()).collect() }
            })
            .collect()
    }
}

/// 解像度の段階(元の大きさに対する倍率)
const SCALES: [f64; 5] = [1.0, 0.75, 0.5, 0.375, 0.25];
/// 最高画質のビットレートに対する割合が、これを下回ったらフレームレートを半分にする / 解像度を 1 段下げる
const HALF_FPS_BELOW: f64 = 0.5;
const SCALE_DOWN_BELOW: f64 = 0.5;
/// 戻すときは、この倍の余裕ができてから(行ったり来たりしない)
const HYSTERESIS: f64 = 1.4;

/// 映像チャネル 1 つの送り方(フレームレート・解像度)を決める
#[derive(Debug, Clone, Default)]
pub struct Planner {
    half_fps: bool,
    scale: usize,
}

/// 送り方
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Plan {
    /// 解像度の倍率
    pub scale: f64,
    /// フレームレートを半分にするか
    pub half_fps: bool,
}

impl Planner {
    /// `ratio` = 配られたビットレート ÷ 最高画質のビットレート
    pub fn plan(&mut self, ratio: f64) -> Plan {
        // フレームレートを先に下げる(1 フレームあたりのビットが倍になる)
        if ratio < HALF_FPS_BELOW {
            self.half_fps = true;
        }
        // 1 フレームあたりのビットの割合(フレームレートを半分にした分を戻す)
        let per_frame = if self.half_fps { ratio * 2.0 } else { ratio };
        // 解像度: 画素数は倍率の 2 乗なので、その段階で必要な割合と比べる
        while self.scale + 1 < SCALES.len() && per_frame < SCALE_DOWN_BELOW * SCALES[self.scale].powi(2) {
            self.scale += 1;
        }
        while self.scale > 0 && per_frame >= SCALE_DOWN_BELOW * SCALES[self.scale - 1].powi(2) * HYSTERESIS {
            self.scale -= 1;
        }
        // 戻すのは解像度が元に戻ってから
        if self.half_fps && self.scale == 0 && ratio >= HALF_FPS_BELOW * HYSTERESIS {
            self.half_fps = false;
        }
        Plan { scale: SCALES[self.scale], half_fps: self.half_fps }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn report(est: f64, loss: f32, rtt_ms: u64) -> NetReport {
        NetReport { estimate_bps: Some(est), loss: Some(loss), rtt: Some(Duration::from_millis(rtt_ms)) }
    }

    #[test]
    fn down_fast_up_slow() {
        let t0 = Instant::now();
        let mut l = LinkRate::new(2_000_000.0);
        // 推定が下がり、往復時間も増えた(詰まっている裏付けがある)ら、すぐ下がる
        l.update(t0, &report(3_000_000.0, 0.0, 20), f64::MAX);
        assert_eq!(l.update(t0 + Duration::from_secs(1), &report(500_000.0, 0.0, 60), f64::MAX), RateChange::Estimate);
        assert!((l.target() - 450_000.0).abs() < 1.0);
        // 推定が戻っても、しばらくは上げず、その後は上げる(推定に余裕があるあいだは速く、近づいたら 1 秒に 8%)
        let mut t = t0 + Duration::from_secs(1);
        for _ in 0..3 {
            t += Duration::from_secs(1);
            l.update(t, &report(3_000_000.0, 0.0, 20), f64::MAX);
        }
        assert!((l.target() - 450_000.0).abs() < 1.0, "{}", l.target());
        let mut secs = 0;
        while l.target() < 2_000_000.0 {
            t += Duration::from_secs(1);
            secs += 1;
            l.update(t, &report(3_000_000.0, 0.0, 20), f64::MAX);
        }
        assert!((7..15).contains(&secs), "{secs}");
        // 推定の 9 割より上には行かない
        for _ in 0..60 {
            t += Duration::from_secs(1);
            l.update(t, &report(3_000_000.0, 0.0, 20), f64::MAX);
        }
        assert!((l.target() - 2_700_000.0).abs() < 1.0);
    }

    #[test]
    fn unconfirmed_estimate_drop() {
        let t0 = Instant::now();
        let mut l = LinkRate::new(1_000_000.0);
        l.update(t0, &report(2_000_000.0, 0.0, 20), 1_000_000.0);
        assert_eq!(l.target(), 1_000_000.0);
        // ロスも往復時間の増えもない推定の下がり(時刻の揺れ)は、1 回目は様子を見る
        let mut t = t0 + Duration::from_secs(1);
        assert_eq!(l.update(t, &report(300_000.0, 0.0, 22), 1_000_000.0), RateChange::Doubt);
        assert_eq!(l.target(), 1_000_000.0);
        // 戻れば何もしない(数え直し)
        t += Duration::from_secs(1);
        assert_eq!(l.update(t, &report(1_500_000.0, 0.0, 20), 1_000_000.0), RateChange::Keep);
        t += Duration::from_secs(1);
        assert_eq!(l.update(t, &report(300_000.0, 0.0, 20), 1_000_000.0), RateChange::Doubt);
        // 2 秒続いたら合わせる
        t += Duration::from_secs(1);
        assert_eq!(l.update(t, &report(300_000.0, 0.0, 20), 1_000_000.0), RateChange::Estimate);
        assert!((l.target() - 270_000.0).abs() < 1.0);
        // ロスがあれば裏付けとみて、すぐ合わせる
        let mut l = LinkRate::new(1_000_000.0);
        l.update(t0, &report(2_000_000.0, 0.0, 20), 1_000_000.0);
        assert_eq!(
            l.update(t0 + Duration::from_secs(1), &report(300_000.0, 0.03, 20), 1_000_000.0),
            RateChange::Estimate
        );
        assert!((l.target() - 270_000.0).abs() < 1.0);
    }

    #[test]
    fn loss_and_rtt() {
        let t0 = Instant::now();
        let mut l = LinkRate::new(1_000_000.0);
        l.update(t0, &report(5_000_000.0, 0.0, 30), f64::MAX);
        let before = l.target();
        assert_eq!(l.update(t0 + Duration::from_secs(1), &report(5_000_000.0, 0.2, 30), f64::MAX), RateChange::Loss);
        assert!((l.target() - before * 0.9).abs() < 1.0);
        // 少しのロスなら下げないが上げもしない
        let b = l.target();
        l.update(t0 + Duration::from_secs(10), &report(5_000_000.0, 0.05, 30), f64::MAX);
        assert_eq!(l.target(), b);
        // 往復時間が基準から大きく増えたら下げる
        assert_eq!(l.update(t0 + Duration::from_secs(11), &report(5_000_000.0, 0.0, 300), f64::MAX), RateChange::Rtt);
        assert!((l.target() - b * 0.85).abs() < 1.0);
    }

    #[test]
    fn capped_by_demand() {
        let t0 = Instant::now();
        let mut l = LinkRate::new(1_000_000.0);
        // 送りたい量が少なければ、推定に余裕があってもそこまで
        l.update(t0, &report(5_000_000.0, 0.0, 20), 600_000.0);
        assert_eq!(l.target(), 600_000.0);
        // 推定が少し下がっても、送りたい量より上なら変わらない
        l.update(t0 + Duration::from_secs(1), &report(800_000.0, 0.0, 20), 600_000.0);
        assert_eq!(l.target(), 600_000.0);
        // 送りたい量が増えたら上げる(推定に十分な余裕があるので 1 秒に 2 割)
        l.update(t0 + Duration::from_secs(2), &report(5_000_000.0, 0.0, 20), 2_000_000.0);
        assert!((l.target() - 720_000.0).abs() < 1.0, "{}", l.target());
    }

    #[test]
    fn allocation() {
        // 音声 200k を引いた 1M を、欲しい量に比例して配る
        let a = allocate(1_200_000.0, 200_000.0, &[(1, 1_500_000.0), (2, 500_000.0)]);
        assert!((a[0].1 - 750_000.0).abs() < 1.0 && (a[1].1 - 250_000.0).abs() < 1.0, "{a:?}");
        // 余る分は欲しい量で止まる
        let a = allocate(5_000_000.0, 200_000.0, &[(1, 1_500_000.0), (2, 500_000.0)]);
        assert_eq!(a, vec![(1, 1_500_000.0), (2, 500_000.0)]);
        // 一方が上限に届いたら、残りはもう一方へ
        let a = allocate(1_700_000.0, 200_000.0, &[(1, 1_400_000.0), (2, 100_000.0)]);
        assert!((a[1].1 - 100_000.0).abs() < 1.0 && (a[0].1 - 1_400_000.0).abs() < 1.0, "{a:?}");
        // 足りなくても最低限は配る
        let a = allocate(100_000.0, 200_000.0, &[(1, 1_000_000.0)]);
        assert_eq!(a, vec![(1, MIN_VIDEO_BPS)]);
    }

    fn need(peer: &str, size: Option<(u32, u32)>, rate: Option<f64>) -> LayerNeed {
        LayerNeed { peer: peer.into(), size, rate }
    }

    fn peers(l: &Layer) -> Vec<&str> {
        l.peers.iter().map(|p| p.as_str()).collect()
    }

    const HD: (u32, u32) = (1280, 720);
    const FULL_HD: f64 = 1_474_560.0;

    #[test]
    fn one_layer_when_enough() {
        let mut p = LayerPlanner::default();
        // 全員の回線に余裕があり、同じ大きさで表示していれば 1 つ
        let l = p.plan(&[need("a", Some(HD), Some(FULL_HD)), need("b", None, Some(FULL_HD))], HD);
        assert_eq!(l, vec![Layer { size: HD, bitrate: FULL_HD, peers: vec!["a".into(), "b".into()] }]);
        // 少し細い相手がいても(6 割以上)、層は足さずに配分の最小に合わせる
        let l = p.plan(&[need("a", Some(HD), Some(FULL_HD)), need("b", Some(HD), Some(1_000_000.0))], HD);
        assert_eq!(l.len(), 1);
        assert_eq!(l[0].bitrate, 1_000_000.0);
        // 回線の報告がまだない相手は、最高画質を送れるものとみる
        let l = p.plan(&[need("a", Some(HD), None)], HD);
        assert_eq!(l[0].bitrate, FULL_HD);
        assert!(p.plan(&[], HD).is_empty());
    }

    #[test]
    fn thin_link_gets_own_layer() {
        let mut p = LayerPlanner::default();
        // 回線の細い相手 c だけを下の層にし、a・b には最高画質のまま送る
        let l = p.plan(
            &[
                need("a", Some(HD), Some(FULL_HD)),
                need("b", Some(HD), Some(FULL_HD)),
                need("c", Some(HD), Some(200_000.0)),
            ],
            HD,
        );
        assert_eq!(l.len(), 2);
        assert_eq!((peers(&l[0]), l[0].bitrate), (vec!["a", "b"], FULL_HD));
        assert_eq!((peers(&l[1]), l[1].size, l[1].bitrate), (vec!["c"], HD, 200_000.0));
    }

    #[test]
    fn small_display_gets_own_layer() {
        let mut p = LayerPlanner::default();
        // 小さく表示している相手には小さい層(回線に余裕があれば、その大きさの最高画質)
        let l = p.plan(&[need("a", Some(HD), Some(FULL_HD)), need("b", Some((320, 180)), Some(FULL_HD))], HD);
        assert_eq!(l.len(), 2);
        assert_eq!((l[1].size, l[1].bitrate), ((320, 180), 150_000.0));
        // 少しだけ小さい相手は同じ層のまま. 回線に余裕があるので、層のビットレートを下げない
        let l = LayerPlanner::default()
            .plan(&[need("a", Some(HD), Some(FULL_HD)), need("b", Some((1120, 630)), Some(FULL_HD))], HD);
        assert_eq!(l, vec![Layer { size: HD, bitrate: FULL_HD, peers: vec!["a".into(), "b".into()] }]);
    }

    #[test]
    fn layers_do_not_flap() {
        let mut p = LayerPlanner::default();
        let plan = |p: &mut LayerPlanner, rate: f64| {
            p.plan(&[need("a", Some(HD), Some(FULL_HD)), need("b", Some(HD), Some(rate))], HD).len()
        };
        assert_eq!(plan(&mut p, FULL_HD * 0.5), 2);
        // 分けた後は、7 割まで戻っても下の層のまま
        assert_eq!(plan(&mut p, FULL_HD * 0.7), 2);
        // 8 割を超えたら戻す. 戻した後は 6 割までは分けない
        assert_eq!(plan(&mut p, FULL_HD * 0.85), 1);
        assert_eq!(plan(&mut p, FULL_HD * 0.65), 1);
        assert_eq!(plan(&mut p, FULL_HD * 0.55), 2);
    }

    #[test]
    fn at_most_max_layers() {
        let mut p = LayerPlanner::default();
        let rates = [FULL_HD, 700_000.0, 300_000.0, 120_000.0];
        let needs: Vec<LayerNeed> =
            rates.iter().enumerate().map(|(i, r)| need(&format!("p{i}"), Some(HD), Some(*r))).collect();
        let l = p.plan(&needs, HD);
        assert_eq!(l.len(), MAX_LAYERS);
        // いちばん下の組は、配分の最小に合わせる
        assert_eq!((peers(&l[2]), l[2].bitrate), (vec!["p2", "p3"], 120_000.0));
    }

    #[test]
    fn planner() {
        let mut p = Planner::default();
        assert_eq!(p.plan(1.0), Plan { scale: 1.0, half_fps: false });
        assert_eq!(p.plan(0.6), Plan { scale: 1.0, half_fps: false });
        // 半分を切るとフレームレートを半分に
        assert_eq!(p.plan(0.4), Plan { scale: 1.0, half_fps: true });
        // さらに下がると解像度を下げる
        assert_eq!(p.plan(0.2), Plan { scale: 0.75, half_fps: true });
        assert_eq!(p.plan(0.05), Plan { scale: 0.375, half_fps: true });
        // 少し戻っただけでは上げない
        assert_eq!(p.plan(0.08), Plan { scale: 0.375, half_fps: true });
        // 十分戻れば元に
        assert_eq!(p.plan(1.0), Plan { scale: 1.0, half_fps: false });
    }
}
