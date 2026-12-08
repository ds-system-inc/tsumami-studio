//! ミキサーのバスとチャネルにかける処理(デバイスを使わない部分. docs/03-media-engine.md の「配信バスの仕上げ」「ダッキング」).
//!
//! - [`LookaheadLimiter`]: 配信バスの最後のリミッター(先読み. 上限を超えるサンプルを出さない)
//! - [`LoudnessMeter`]: ITU-R BS.1770 のラウドネス(K 特性. モーメンタリ・ショートターム・積分)
//! - [`DuckSettings`] / [`Ducker`]: 話す側の音があるあいだ、下げられる側の音量を下げる
//! - [`InputPick`] は、オーディオインターフェイスの入力のうち、チャネルに使う端子

use std::collections::VecDeque;

use serde::{Deserialize, Serialize};

use super::effects::{db_to_gain, gain_to_db};
use super::{FRAME, RATE};

/// 配信バスのリミッターの先読み(5ms). 配信の音はこの分だけ遅れる
pub const LOOKAHEAD: usize = RATE as usize / 200;

/// 先読みのリミッター(ステレオ).
///
/// 各サンプルで「上限に収めるのに要るゲイン」を求め、先読みの幅の最小値を取り(min-hold)、戻りをゆっくりにしてから、
/// 同じ幅の移動平均でなめらかにする. 音は先読みの幅だけ遅らせて出す. min-hold と移動平均の幅を先読みと同じにすると、
/// 平均に入るどの値も、そのとき出すサンプルに要るゲイン以下になるので、上限を超えない(念のための切り詰めは数える).
pub struct LookaheadLimiter {
    ceiling: f32,
    release: f32,
    /// 遅らせている音(L, R)
    delay: VecDeque<(f32, f32)>,
    /// 要るゲインの min-hold(単調増加の列: (番号, 値))
    mins: VecDeque<(u64, f32)>,
    /// 戻りをゆっくりにしたゲインの直近の値(移動平均用)
    window: VecDeque<f32>,
    sum: f64,
    released: f32,
    n: u64,
    /// 直近のフレームで下げた量の最大(dB, 0 以下)
    pub reduction_db: f32,
    /// 念のための切り詰めをしたサンプルの数(試験用. 0 のはず)
    pub clipped: u64,
}

impl LookaheadLimiter {
    pub fn new(ceiling_db: f32) -> LookaheadLimiter {
        let mut l = LookaheadLimiter {
            ceiling: 1.0,
            release: (-1.0 / (0.15 * RATE as f32)).exp(),
            delay: VecDeque::with_capacity(LOOKAHEAD + 1),
            mins: VecDeque::new(),
            window: VecDeque::with_capacity(LOOKAHEAD + 1),
            sum: 0.0,
            released: 1.0,
            n: 0,
            reduction_db: 0.0,
            clipped: 0,
        };
        l.set_ceiling(ceiling_db);
        for _ in 0..LOOKAHEAD {
            l.delay.push_back((0.0, 0.0));
            l.window.push_back(1.0);
            l.sum += 1.0;
        }
        l
    }

    pub fn set_ceiling(&mut self, ceiling_db: f32) {
        self.ceiling = db_to_gain(ceiling_db.clamp(-20.0, 0.0));
    }

    /// buf はステレオ(interleaved)
    pub fn process(&mut self, buf: &mut [f32]) {
        let mut min_gain = 1f32;
        let w = (LOOKAHEAD + 1) as f64;
        for f in buf.chunks_exact_mut(2) {
            let peak = f[0].abs().max(f[1].abs());
            let need = if peak > self.ceiling { self.ceiling / peak } else { 1.0 };
            // min-hold(直近 LOOKAHEAD + 1 サンプル)
            while self.mins.back().is_some_and(|&(_, v)| v >= need) {
                self.mins.pop_back();
            }
            self.mins.push_back((self.n, need));
            while self.mins.front().is_some_and(|&(i, _)| i + (LOOKAHEAD as u64) < self.n) {
                self.mins.pop_front();
            }
            let held = self.mins.front().map(|&(_, v)| v).unwrap_or(1.0);
            // 下げるのはすぐ(この後の移動平均で先読みの幅をかけて下がる)、戻すのはゆっくり
            self.released =
                if held < self.released { held } else { self.released * self.release + held * (1.0 - self.release) };
            self.window.push_back(self.released);
            self.sum += self.released as f64;
            if self.window.len() > LOOKAHEAD + 1 {
                self.sum -= self.window.pop_front().unwrap_or(1.0) as f64;
            }
            // 足し引きの誤差がたまらないように、ときどき数え直す
            if self.n.is_multiple_of(48_000) {
                self.sum = self.window.iter().map(|v| *v as f64).sum();
            }
            let gain = (self.sum / w) as f32;
            self.n += 1;
            self.delay.push_back((f[0], f[1]));
            let (l, r) = self.delay.pop_front().unwrap_or((0.0, 0.0));
            let (mut l, mut r) = (l * gain, r * gain);
            if l.abs() > self.ceiling || r.abs() > self.ceiling {
                self.clipped += 1;
                l = l.clamp(-self.ceiling, self.ceiling);
                r = r.clamp(-self.ceiling, self.ceiling);
            }
            f[0] = l;
            f[1] = r;
            min_gain = min_gain.min(gain);
        }
        self.reduction_db = gain_to_db(min_gain).min(0.0);
    }
}

/// K 特性(BS.1770 の 48kHz の係数)の 2 段のフィルター. 1 チャネル分
#[derive(Clone, Copy, Default)]
struct KWeight {
    s: [[f64; 2]; 2],
}

impl KWeight {
    // 1 段目: 頭の影響を表す高域のシェルフ. 2 段目: RLB 特性のハイパス
    const B: [[f64; 3]; 2] = [[1.535_124_859_586_97, -2.691_696_189_406_38, 1.198_392_810_852_85], [1.0, -2.0, 1.0]];
    const A: [[f64; 2]; 2] =
        [[-1.690_659_293_182_41, 0.732_480_774_215_85], [-1.990_047_454_833_98, 0.990_072_250_366_21]];

    fn run(&mut self, x: f64) -> f64 {
        let mut v = x;
        for k in 0..2 {
            let y = Self::B[k][0] * v + self.s[k][0];
            self.s[k][0] = Self::B[k][1] * v - Self::A[k][0] * y + self.s[k][1];
            self.s[k][1] = Self::B[k][2] * v - Self::A[k][1] * y;
            v = y;
        }
        v
    }
}

/// 100ms のブロックの数
const BLOCKS_MOMENTARY: usize = 4;
const BLOCKS_SHORT: usize = 30;
/// 積分の値の表(-70〜+10 LUFS を 0.05 LU ごと)
const HIST_MIN: f64 = -70.0;
const HIST_STEP: f64 = 0.05;
const HIST_BINS: usize = 1600;

fn energy_to_lufs(e: f64) -> f64 {
    -0.691 + 10.0 * e.max(1e-20).log10()
}

/// BS.1770 のラウドネス. 10ms(1 フレーム)ずつ入れる. 値は 100ms ごとに更新する
pub struct LoudnessMeter {
    k: [KWeight; 2],
    /// 今の 100ms の二乗和と、入れたフレーム数
    acc: f64,
    frames: usize,
    /// 直近の 100ms ごとの平均の二乗(左右の和)
    blocks: VecDeque<f64>,
    /// 積分: 400ms のブロック(75% 重ねる)の値の表. (数, 平均の二乗の和)
    hist: Vec<(u32, f64)>,
    /// モーメンタリ(400ms)・ショートターム(3 秒). -70 LUFS 以下は None
    pub momentary: Option<f32>,
    pub short_term: Option<f32>,
}

impl Default for LoudnessMeter {
    fn default() -> Self {
        LoudnessMeter {
            k: [KWeight::default(); 2],
            acc: 0.0,
            frames: 0,
            blocks: VecDeque::with_capacity(BLOCKS_SHORT + 1),
            hist: vec![(0, 0.0); HIST_BINS],
            momentary: None,
            short_term: None,
        }
    }
}

impl LoudnessMeter {
    /// buf はステレオ(interleaved)
    pub fn push(&mut self, buf: &[f32]) {
        for f in buf.chunks_exact(2) {
            let l = self.k[0].run(f[0] as f64);
            let r = self.k[1].run(f[1] as f64);
            self.acc += l * l + r * r;
        }
        self.frames += buf.len() / 2 / FRAME;
        if self.frames < 10 {
            return;
        }
        let ms = self.acc / (self.frames * FRAME) as f64;
        self.acc = 0.0;
        self.frames = 0;
        self.blocks.push_back(ms);
        if self.blocks.len() > BLOCKS_SHORT {
            self.blocks.pop_front();
        }
        let mean = |n: usize| -> Option<f64> {
            (self.blocks.len() >= n).then(|| self.blocks.iter().rev().take(n).sum::<f64>() / n as f64)
        };
        let shown = |e: f64| {
            let v = energy_to_lufs(e);
            (v > HIST_MIN).then_some(v as f32)
        };
        self.momentary = mean(BLOCKS_MOMENTARY).and_then(shown);
        self.short_term = mean(BLOCKS_SHORT).and_then(shown);
        // 積分のブロック(400ms, 100ms ずつずらす). 絶対ゲート(-70 LUFS)
        if let Some(e) = mean(BLOCKS_MOMENTARY) {
            let v = energy_to_lufs(e);
            if v > HIST_MIN {
                let i = (((v - HIST_MIN) / HIST_STEP) as usize).min(HIST_BINS - 1);
                self.hist[i].0 += 1;
                self.hist[i].1 += e;
            }
        }
    }

    /// 積分ラウドネス(最後に [`LoudnessMeter::reset_integrated`] してから). 相対ゲートは -10 LU
    pub fn integrated(&self) -> Option<f32> {
        let (n, sum) = self.hist.iter().fold((0u64, 0.0), |(n, s), &(c, e)| (n + c as u64, s + e));
        if n == 0 {
            return None;
        }
        let gate = energy_to_lufs(sum / n as f64) - 10.0;
        let (n, sum) = self
            .hist
            .iter()
            .enumerate()
            .filter(|(i, _)| HIST_MIN + (*i as f64 + 0.5) * HIST_STEP > gate)
            .fold((0u64, 0.0), |(n, s), (_, &(c, e))| (n + c as u64, s + e));
        (n > 0).then(|| energy_to_lufs(sum / n as f64) as f32)
    }

    pub fn reset_integrated(&mut self) {
        self.hist.iter_mut().for_each(|b| *b = (0, 0.0));
    }
}

/// ダッキング(下げられる側のチャネルの設定)
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct DuckSettings {
    pub on: bool,
    /// 下げる量(dB, 0 以下)
    pub depth_db: f32,
    /// 話す側の音(ピーク)がこれを超えたら下げる
    pub threshold_db: f32,
    pub attack_ms: f32,
    pub release_ms: f32,
}

impl Default for DuckSettings {
    fn default() -> Self {
        DuckSettings { on: false, depth_db: -15.0, threshold_db: -40.0, attack_ms: 50.0, release_ms: 600.0 }
    }
}

/// ダッキングの今のゲイン. 10ms ごとに [`Ducker::step`] で進める
#[derive(Debug, Clone, Copy)]
pub struct Ducker {
    pub gain: f32,
    /// 話し終わってから戻り始めるまでの残り(フレーム). 言葉の切れ目で戻らないように
    hold: u32,
}

impl Default for Ducker {
    fn default() -> Self {
        Ducker { gain: 1.0, hold: 0 }
    }
}

/// 話し終わってから戻り始めるまで(200ms)
const DUCK_HOLD_FRAMES: u32 = 20;

impl Ducker {
    /// key_db: 話す側の今のフレームのピーク(dB). 戻り値は (フレームの始めのゲイン, 終わりのゲイン)
    pub fn step(&mut self, s: &DuckSettings, key_db: f32) -> (f32, f32) {
        let from = self.gain;
        let target = if !s.on {
            1.0
        } else if key_db > s.threshold_db {
            self.hold = DUCK_HOLD_FRAMES;
            db_to_gain(s.depth_db.clamp(-60.0, 0.0))
        } else if self.hold > 0 {
            self.hold -= 1;
            self.gain
        } else {
            1.0
        };
        // 時定数(ms)から 10ms あたりの係数. dB の上で動かす(下がり方・戻り方が耳に自然)
        let ms = if target < self.gain { s.attack_ms } else { s.release_ms };
        let k = (-10.0 / ms.max(1.0)).exp();
        let (g, t) = (gain_to_db(self.gain), gain_to_db(target));
        let next = t + (g - t) * k;
        self.gain = if (next - t).abs() < 0.05 { target } else { db_to_gain(next) };
        (from, self.gain)
    }
}

/// オーディオインターフェイスの入力のうち、チャネルに使う端子(0 始まり)
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum InputPick {
    /// すべての端子の平均(モノラル)
    #[default]
    Mix,
    /// 1 本(モノラル)
    Mono { ch: u16 },
    /// 2 本(ステレオ)
    Stereo { l: u16, r: u16 },
}

impl InputPick {
    /// チャネルの数(1 か 2)
    pub fn channels(self) -> usize {
        if matches!(self, InputPick::Stereo { .. }) { 2 } else { 1 }
    }

    /// デバイスの端子の数に収まるか
    pub fn fits(self, device_channels: usize) -> bool {
        match self {
            InputPick::Mix => true,
            InputPick::Mono { ch } => (ch as usize) < device_channels,
            InputPick::Stereo { l, r } => (l.max(r) as usize) < device_channels,
        }
    }

    /// 表示と保存用(1 始まり): 全端子は空、`1`、`1-2`
    pub fn label(self) -> String {
        match self {
            InputPick::Mix => String::new(),
            InputPick::Mono { ch } => format!("{}", ch + 1),
            InputPick::Stereo { l, r } => format!("{}-{}", l + 1, r + 1),
        }
    }

    /// デバイスの入力(interleaved, in_ch 本)から、この端子の分を out に足す
    pub fn extract(self, frames: &[f32], in_ch: usize, out: &mut Vec<f32>) {
        let in_ch = in_ch.max(1);
        let at = |ch: u16| (ch as usize).min(in_ch - 1);
        for f in frames.chunks_exact(in_ch) {
            match self {
                InputPick::Mix => out.push(f.iter().sum::<f32>() / in_ch as f32),
                InputPick::Mono { ch } => out.push(f[at(ch)]),
                InputPick::Stereo { l, r } => {
                    out.push(f[at(l)]);
                    out.push(f[at(r)]);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sine(amp: f32, hz: f32, n: usize, phase: &mut f32) -> Vec<f32> {
        let mut v = Vec::with_capacity(n * 2);
        for _ in 0..n {
            let s = (*phase * std::f32::consts::TAU).sin() * amp;
            *phase = (*phase + hz / RATE as f32) % 1.0;
            v.push(s);
            v.push(s);
        }
        v
    }

    #[test]
    fn limiter_keeps_ceiling_without_clipping() {
        let mut lim = LookaheadLimiter::new(-1.0);
        let ceiling = db_to_gain(-1.0);
        let mut ph = 0.0;
        let mut max = 0f32;
        // 小さい音 → 急に +6dBFS → 小さい音
        for k in 0..300 {
            let amp = if (100..200).contains(&k) { 2.0 } else { 0.1 };
            let mut b = sine(amp, 997.0, FRAME, &mut ph);
            lim.process(&mut b);
            max = b.iter().fold(max, |m, v| m.max(v.abs()));
            if (150..200).contains(&k) {
                assert!(lim.reduction_db < -6.0, "{}", lim.reduction_db);
            }
        }
        assert!(max <= ceiling + 1e-6, "{max}");
        assert_eq!(lim.clipped, 0, "移動平均だけで上限に収まる");
        // 戻ったあとは小さい音をそのまま通す
        let mut b = vec![];
        for _ in 0..100 {
            b = sine(0.1, 997.0, FRAME, &mut ph);
            lim.process(&mut b);
        }
        let peak = b.iter().fold(0f32, |m, v| m.max(v.abs()));
        assert!((peak - 0.1).abs() < 0.002, "{peak}");
        assert!(lim.reduction_db > -0.1);
    }

    #[test]
    fn limiter_delays_by_lookahead() {
        let mut lim = LookaheadLimiter::new(0.0);
        let mut b = vec![0f32; FRAME * 2];
        b[0] = 0.5;
        b[1] = 0.5;
        lim.process(&mut b);
        assert_eq!(b[LOOKAHEAD * 2], 0.5);
        assert_eq!(b[0], 0.0);
    }

    /// 1kHz 付近の正弦波(-20dBFS を左右に)は -20 LUFS(BS.1770 の 997Hz の基準)
    #[test]
    fn loudness_of_known_sine() {
        let mut m = LoudnessMeter::default();
        let mut ph = 0.0;
        for _ in 0..500 {
            m.push(&sine(db_to_gain(-20.0), 997.0, FRAME, &mut ph));
        }
        let mo = m.momentary.unwrap();
        let st = m.short_term.unwrap();
        let it = m.integrated().unwrap();
        for v in [mo, st, it] {
            assert!((v + 20.0).abs() < 0.1, "{mo} {st} {it}");
        }
        // 片方だけなら 3dB 小さい
        let mut m = LoudnessMeter::default();
        for _ in 0..100 {
            let mut b = sine(1.0, 997.0, FRAME, &mut ph);
            for f in b.chunks_exact_mut(2) {
                f[1] = 0.0;
            }
            m.push(&b);
        }
        assert!((m.momentary.unwrap() + 3.01).abs() < 0.1, "{:?}", m.momentary);
    }

    #[test]
    fn loudness_gates() {
        let mut m = LoudnessMeter::default();
        let mut ph = 0.0;
        // -20 を 10 秒、無音を 10 秒(絶対ゲートで無視)、-40 を 10 秒(相対ゲートで無視)
        for k in 0..3000 {
            let amp = match k / 1000 {
                0 => db_to_gain(-20.0),
                1 => 0.0,
                _ => db_to_gain(-40.0),
            };
            m.push(&sine(amp, 997.0, FRAME, &mut ph));
        }
        let it = m.integrated().unwrap();
        assert!((it + 20.0).abs() < 0.3, "{it}");
        assert!((m.short_term.unwrap() + 40.0).abs() < 0.2);
        // 無音にして数え直すと、値はない
        for _ in 0..100 {
            m.push(&sine(0.0, 997.0, FRAME, &mut ph));
        }
        m.reset_integrated();
        assert!(m.integrated().is_none());
        for _ in 0..100 {
            m.push(&sine(0.0, 997.0, FRAME, &mut ph));
        }
        assert!(m.momentary.is_none() && m.integrated().is_none());
    }

    #[test]
    fn ducking_follows_key() {
        let s = DuckSettings { on: true, depth_db: -20.0, threshold_db: -40.0, attack_ms: 50.0, release_ms: 500.0 };
        let mut d = Ducker::default();
        // 話している(-20dB)あいだ: 150ms(時定数の 3 倍)でほぼ -20dB まで下がる
        for _ in 0..15 {
            d.step(&s, -20.0);
        }
        let db = gain_to_db(d.gain);
        assert!((-20.0..-17.5).contains(&db), "{db}");
        for _ in 0..30 {
            d.step(&s, -20.0);
        }
        assert!((gain_to_db(d.gain) + 20.0).abs() < 0.1);
        // しきい値より小さい音は話していない. 200ms は下げたまま、その後ゆっくり戻る
        for _ in 0..20 {
            d.step(&s, -50.0);
        }
        assert!((gain_to_db(d.gain) + 20.0).abs() < 0.1);
        for _ in 0..50 {
            d.step(&s, -50.0);
        }
        let db = gain_to_db(d.gain);
        assert!((-15.0..-5.0).contains(&db), "500ms で途中まで戻る: {db}");
        for _ in 0..300 {
            d.step(&s, -120.0);
        }
        assert_eq!(d.gain, 1.0);
        // off なら下げない
        let off = DuckSettings { on: false, ..s };
        let mut d = Ducker::default();
        assert_eq!(d.step(&off, 0.0), (1.0, 1.0));
    }

    #[test]
    fn input_pick_splits_terminals() {
        // 4 本の入力(端子ごとに 1, 2, 3, 4 の値)
        let frames: Vec<f32> = (0..3).flat_map(|_| [1.0, 2.0, 3.0, 4.0]).collect();
        let mut out = vec![];
        InputPick::Mono { ch: 2 }.extract(&frames, 4, &mut out);
        assert_eq!(out, vec![3.0; 3]);
        out.clear();
        InputPick::Stereo { l: 0, r: 3 }.extract(&frames, 4, &mut out);
        assert_eq!(out, vec![1.0, 4.0, 1.0, 4.0, 1.0, 4.0]);
        out.clear();
        InputPick::Mix.extract(&frames, 4, &mut out);
        assert_eq!(out, vec![2.5; 3]);
        assert!(InputPick::Stereo { l: 2, r: 3 }.fits(4) && !InputPick::Mono { ch: 4 }.fits(4));
        assert_eq!(InputPick::Stereo { l: 2, r: 3 }.label(), "3-4");
        assert_eq!(InputPick::Stereo { l: 0, r: 1 }.channels(), 2);
        let j = serde_json::to_string(&InputPick::Mono { ch: 1 }).unwrap();
        assert_eq!(serde_json::from_str::<InputPick>(&j).unwrap(), InputPick::Mono { ch: 1 });
    }
}
