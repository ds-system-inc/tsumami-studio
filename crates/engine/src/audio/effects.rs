//! 内蔵エフェクト(D6). チャネルごとに挿入順のチェーンで使う. 先読みのあるものは作らない(低遅延のため).

use serde::{Deserialize, Serialize};

use super::{FRAME, RATE};

/// エフェクトの設定(UI から送られる)
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum EffectSpec {
    /// ノイズ抑制(RNNoise)
    Denoise,
    /// ノイズゲート
    Gate {
        threshold_db: f32,
    },
    /// 3 バンドの EQ(低域シェルフ 120Hz、中域ピーク、高域シェルフ 8kHz)
    Eq {
        low_db: f32,
        mid_db: f32,
        mid_hz: f32,
        high_db: f32,
    },
    Compressor {
        threshold_db: f32,
        ratio: f32,
        attack_ms: f32,
        release_ms: f32,
        makeup_db: f32,
    },
    /// ピークリミッター(先読みなし)
    Limiter {
        ceiling_db: f32,
    },
    /// 簡単なリバーブ(Freeverb を小さくしたもの)
    Reverb {
        mix: f32,
        room: f32,
    },
}

trait Effect: Send {
    /// buf は interleaved、1 フレーム(10ms)分
    fn process(&mut self, buf: &mut [f32], ch: usize);
}

pub fn db_to_gain(db: f32) -> f32 {
    10f32.powf(db / 20.0)
}

pub fn gain_to_db(g: f32) -> f32 {
    20.0 * g.max(1e-9).log10()
}

/// 設定どおりに並んだエフェクト. 設定が変わったら作り直す
pub struct EffectChain {
    specs: Vec<EffectSpec>,
    procs: Vec<Box<dyn Effect>>,
    channels: usize,
}

impl EffectChain {
    pub fn new(channels: usize) -> EffectChain {
        EffectChain { specs: vec![], procs: vec![], channels }
    }

    pub fn set(&mut self, specs: &[EffectSpec]) {
        if self.specs == specs {
            return;
        }
        // 同じ種類・同じ位置のエフェクトは状態を引き継ぎたいが、まずは作り直す
        self.procs = specs.iter().map(|s| make(s, self.channels)).collect();
        self.specs = specs.to_vec();
    }

    pub fn process(&mut self, buf: &mut [f32]) {
        for p in &mut self.procs {
            p.process(buf, self.channels);
        }
    }
}

fn make(s: &EffectSpec, ch: usize) -> Box<dyn Effect> {
    match *s {
        EffectSpec::Denoise => Box::new(Denoise::new(ch)),
        EffectSpec::Gate { threshold_db } => {
            Box::new(Gate { threshold: db_to_gain(threshold_db), env: 0.0, gain: 1.0 })
        }
        EffectSpec::Eq { low_db, mid_db, mid_hz, high_db } => Box::new(Eq::new(ch, low_db, mid_db, mid_hz, high_db)),
        EffectSpec::Compressor { threshold_db, ratio, attack_ms, release_ms, makeup_db } => Box::new(Compressor {
            threshold_db,
            ratio: ratio.max(1.0),
            attack: coef(attack_ms),
            release: coef(release_ms),
            makeup: db_to_gain(makeup_db),
            env_db: -120.0,
        }),
        EffectSpec::Limiter { ceiling_db } => {
            Box::new(Limiter { ceiling: db_to_gain(ceiling_db), gain: 1.0, release: coef(50.0) })
        }
        EffectSpec::Reverb { mix, room } => Box::new(Reverb::new(ch, mix.clamp(0.0, 1.0), room.clamp(0.0, 1.0))),
    }
}

/// 時定数(ミリ秒)から 1 サンプルあたりの係数
fn coef(ms: f32) -> f32 {
    (-1.0 / (ms.max(0.1) * 0.001 * RATE as f32)).exp()
}

struct Denoise {
    states: Vec<Box<nnnoiseless::DenoiseState<'static>>>,
    inb: Vec<f32>,
    outb: Vec<f32>,
}

impl Denoise {
    fn new(ch: usize) -> Denoise {
        Denoise {
            states: (0..ch).map(|_| nnnoiseless::DenoiseState::new()).collect(),
            inb: vec![0.0; FRAME],
            outb: vec![0.0; FRAME],
        }
    }
}

impl Effect for Denoise {
    fn process(&mut self, buf: &mut [f32], ch: usize) {
        for c in 0..ch {
            // RNNoise は 16 ビットの値の範囲を前提にしている
            for i in 0..FRAME {
                self.inb[i] = buf[i * ch + c] * 32768.0;
            }
            self.states[c].process_frame(&mut self.outb, &self.inb);
            for i in 0..FRAME {
                buf[i * ch + c] = self.outb[i] / 32768.0;
            }
        }
    }
}

struct Gate {
    threshold: f32,
    env: f32,
    gain: f32,
}

impl Effect for Gate {
    fn process(&mut self, buf: &mut [f32], ch: usize) {
        let (atk, rel) = (coef(1.0), coef(100.0));
        for f in buf.chunks_exact_mut(ch) {
            let peak = f.iter().fold(0f32, |m, v| m.max(v.abs()));
            self.env = if peak > self.env { peak } else { self.env * coef(50.0) + peak * (1.0 - coef(50.0)) };
            let target = if self.env >= self.threshold { 1.0 } else { 0.0 };
            let k = if target > self.gain { atk } else { rel };
            self.gain = self.gain * k + target * (1.0 - k);
            for s in f.iter_mut() {
                *s *= self.gain;
            }
        }
    }
}

#[derive(Clone, Copy, Default)]
struct Biquad {
    b0: f32,
    b1: f32,
    b2: f32,
    a1: f32,
    a2: f32,
    z1: f32,
    z2: f32,
}

impl Biquad {
    /// RBJ の Audio EQ Cookbook. kind: 0 = ローシェルフ、1 = ピーク、2 = ハイシェルフ
    fn new(kind: u8, freq: f32, db: f32, q: f32) -> Biquad {
        let a = 10f32.powf(db / 40.0);
        let w0 = 2.0 * std::f32::consts::PI * freq / RATE as f32;
        let (cw, sw) = (w0.cos(), w0.sin());
        let alpha = sw / (2.0 * q);
        let (b0, b1, b2, a0, a1, a2) = match kind {
            0 => {
                let s = 2.0 * a.sqrt() * alpha;
                (
                    a * ((a + 1.0) - (a - 1.0) * cw + s),
                    2.0 * a * ((a - 1.0) - (a + 1.0) * cw),
                    a * ((a + 1.0) - (a - 1.0) * cw - s),
                    (a + 1.0) + (a - 1.0) * cw + s,
                    -2.0 * ((a - 1.0) + (a + 1.0) * cw),
                    (a + 1.0) + (a - 1.0) * cw - s,
                )
            }
            2 => {
                let s = 2.0 * a.sqrt() * alpha;
                (
                    a * ((a + 1.0) + (a - 1.0) * cw + s),
                    -2.0 * a * ((a - 1.0) + (a + 1.0) * cw),
                    a * ((a + 1.0) + (a - 1.0) * cw - s),
                    (a + 1.0) - (a - 1.0) * cw + s,
                    2.0 * ((a - 1.0) - (a + 1.0) * cw),
                    (a + 1.0) - (a - 1.0) * cw - s,
                )
            }
            _ => (1.0 + alpha * a, -2.0 * cw, 1.0 - alpha * a, 1.0 + alpha / a, -2.0 * cw, 1.0 - alpha / a),
        };
        Biquad { b0: b0 / a0, b1: b1 / a0, b2: b2 / a0, a1: a1 / a0, a2: a2 / a0, z1: 0.0, z2: 0.0 }
    }

    fn run(&mut self, x: f32) -> f32 {
        let y = self.b0 * x + self.z1;
        self.z1 = self.b1 * x - self.a1 * y + self.z2;
        self.z2 = self.b2 * x - self.a2 * y;
        y
    }
}

struct Eq {
    bands: Vec<[Biquad; 3]>,
}

impl Eq {
    fn new(ch: usize, low: f32, mid: f32, mid_hz: f32, high: f32) -> Eq {
        let b = [
            Biquad::new(0, 120.0, low, 0.707),
            Biquad::new(1, mid_hz.clamp(100.0, 12_000.0), mid, 1.0),
            Biquad::new(2, 8000.0, high, 0.707),
        ];
        Eq { bands: vec![b; ch] }
    }
}

impl Effect for Eq {
    fn process(&mut self, buf: &mut [f32], ch: usize) {
        for f in buf.chunks_exact_mut(ch) {
            for (c, s) in f.iter_mut().enumerate() {
                for b in self.bands[c].iter_mut() {
                    *s = b.run(*s);
                }
            }
        }
    }
}

struct Compressor {
    threshold_db: f32,
    ratio: f32,
    attack: f32,
    release: f32,
    makeup: f32,
    env_db: f32,
}

impl Effect for Compressor {
    fn process(&mut self, buf: &mut [f32], ch: usize) {
        for f in buf.chunks_exact_mut(ch) {
            let peak_db = gain_to_db(f.iter().fold(0f32, |m, v| m.max(v.abs())));
            let k = if peak_db > self.env_db { self.attack } else { self.release };
            self.env_db = self.env_db * k + peak_db * (1.0 - k);
            let over = self.env_db - self.threshold_db;
            let reduce_db = if over > 0.0 { over - over / self.ratio } else { 0.0 };
            let g = db_to_gain(-reduce_db) * self.makeup;
            for s in f.iter_mut() {
                *s *= g;
            }
        }
    }
}

struct Limiter {
    ceiling: f32,
    gain: f32,
    release: f32,
}

impl Effect for Limiter {
    fn process(&mut self, buf: &mut [f32], ch: usize) {
        for f in buf.chunks_exact_mut(ch) {
            let peak = f.iter().fold(0f32, |m, v| m.max(v.abs()));
            let want = if peak * self.gain > self.ceiling { self.ceiling / peak } else { 1.0 };
            // 下げるのはすぐ、戻すのはゆっくり
            self.gain = if want < self.gain { want } else { self.gain * self.release + want * (1.0 - self.release) };
            for s in f.iter_mut() {
                *s = (*s * self.gain).clamp(-self.ceiling, self.ceiling);
            }
        }
    }
}

struct Comb {
    buf: Vec<f32>,
    i: usize,
    feedback: f32,
    damp: f32,
    store: f32,
}

impl Comb {
    fn run(&mut self, x: f32) -> f32 {
        let y = self.buf[self.i];
        self.store = y * (1.0 - self.damp) + self.store * self.damp;
        self.buf[self.i] = x + self.store * self.feedback;
        self.i = (self.i + 1) % self.buf.len();
        y
    }
}

struct Allpass {
    buf: Vec<f32>,
    i: usize,
}

impl Allpass {
    fn run(&mut self, x: f32) -> f32 {
        let b = self.buf[self.i];
        let y = -x + b;
        self.buf[self.i] = x + b * 0.5;
        self.i = (self.i + 1) % self.buf.len();
        y
    }
}

struct Reverb {
    mix: f32,
    combs: Vec<Vec<Comb>>,
    alls: Vec<Vec<Allpass>>,
}

impl Reverb {
    fn new(ch: usize, mix: f32, room: f32) -> Reverb {
        // Freeverb の遅延(44.1kHz のサンプル数)を 48kHz に合わせる
        let combs_len = [1116, 1188, 1277, 1356];
        let all_len = [556, 441];
        let scale = |n: usize, c: usize| ((n + c * 23) as f32 * RATE as f32 / 44_100.0) as usize;
        Reverb {
            mix,
            combs: (0..ch)
                .map(|c| {
                    combs_len
                        .iter()
                        .map(|&n| Comb {
                            buf: vec![0.0; scale(n, c)],
                            i: 0,
                            feedback: 0.7 + room * 0.28,
                            damp: 0.2,
                            store: 0.0,
                        })
                        .collect()
                })
                .collect(),
            alls: (0..ch)
                .map(|c| all_len.iter().map(|&n| Allpass { buf: vec![0.0; scale(n, c)], i: 0 }).collect())
                .collect(),
        }
    }
}

impl Effect for Reverb {
    fn process(&mut self, buf: &mut [f32], ch: usize) {
        for f in buf.chunks_exact_mut(ch) {
            for (c, s) in f.iter_mut().enumerate() {
                let x = *s * 0.015;
                let mut wet: f32 = self.combs[c].iter_mut().map(|cb| cb.run(x)).sum();
                for a in self.alls[c].iter_mut() {
                    wet = a.run(wet);
                }
                *s = *s * (1.0 - self.mix) + wet * self.mix * 3.0;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn limiter_caps_peaks() {
        let mut c = EffectChain::new(1);
        c.set(&[EffectSpec::Limiter { ceiling_db: -6.0 }]);
        let mut b = vec![1.0f32; FRAME];
        c.process(&mut b);
        assert!(b.iter().all(|v| *v <= db_to_gain(-6.0) + 1e-6));
    }

    #[test]
    fn eq_flat_is_transparent() {
        let mut c = EffectChain::new(1);
        c.set(&[EffectSpec::Eq { low_db: 0.0, mid_db: 0.0, mid_hz: 1000.0, high_db: 0.0 }]);
        let mut b: Vec<f32> = (0..FRAME).map(|i| (i as f32 * 0.05).sin() * 0.5).collect();
        let orig = b.clone();
        c.process(&mut b);
        for (a, o) in b.iter().zip(orig) {
            assert!((a - o).abs() < 1e-3);
        }
    }

    #[test]
    fn denoise_runs() {
        let mut c = EffectChain::new(1);
        c.set(&[EffectSpec::Denoise]);
        let mut b = vec![0.01f32; FRAME];
        c.process(&mut b);
    }
}
