//! 相手のチャネルの再生: ジッターバッファ → Opus の復号 → 時計のずれを吸収するリサンプラー → 10ms ごとの出力.
//!
//! 送信側のオーディオの時計がこちらより速い(遅い)と、届くフレームが取り出すより多く(少なく)なり、
//! ジッターバッファの水位が上がり続ける(下がり続ける). 水位(ジッターバッファ + 復号済みの残り)と
//! 目標の待ち時間の差を見て、取り出す速さ(リサンプルの比率)を少しだけ変え、水位を目標に保つ.
//! 比率は PI 制御で決め、変化の速さを抑えて音程の揺れが聞こえないようにする.

use std::collections::VecDeque;

use super::jitter::{JitterBuffer, STEP};
use super::resample::Resampler;
use super::{FRAME, RATE};

/// 水位の平滑化の係数(10ms ごと. 時定数 0.5 秒)
const SMOOTH: f64 = 0.02;
/// 比例ゲイン: 水位の差 1 フレーム(10ms)あたりの比率の補正
const KP: f64 = 0.01;
/// 積分ゲイン(10ms ごと)
const KI: f64 = 0.000_1;
/// 比率の補正の上限(±1.5%)
const MAX_ADJUST: f64 = 0.015;
/// 10ms あたりの比率の変化の上限(1%/秒. ずれを覚えた後は、ほとんど動かない)
const SLEW: f64 = 0.000_1;

#[derive(Debug, Default, Clone, Copy, serde::Serialize)]
pub struct PlayoutStats {
    /// 鳴らしている途中で、出すものが足りなくなった回数
    pub underruns: u64,
    /// 今のリサンプルの補正(ppm. 正は送信側が速い)
    pub adjust_ppm: f64,
    /// 今の待ち時間(ミリ秒. ジッターバッファ + 復号済みの残り)
    pub delay_ms: f32,
}

pub struct Playout {
    pub jitter: JitterBuffer,
    decoder: opus::Decoder,
    rs: Resampler,
    /// リサンプル済みのステレオのサンプル(interleaved)
    fifo: VecDeque<f32>,
    dec: Vec<f32>,
    conv: Vec<f32>,
    /// 平滑化した水位と目標の差(フレーム)
    err: f64,
    integ: f64,
    adjust: f64,
    playing: bool,
    pub stats: PlayoutStats,
}

impl Playout {
    pub fn new() -> Option<Playout> {
        let decoder = opus::Decoder::new(RATE, opus::Channels::Stereo).ok()?;
        Some(Playout {
            jitter: JitterBuffer::new(),
            decoder,
            rs: Resampler::adaptive(2),
            fifo: VecDeque::with_capacity(FRAME * 8),
            // Opus の 1 パケットは最大 120ms
            dec: vec![0.0; 5760 * 2],
            conv: vec![],
            err: 0.0,
            integ: 0.0,
            adjust: 1.0,
            playing: false,
            stats: PlayoutStats::default(),
        })
    }

    /// 10ms 分(ステレオ FRAME サンプル)を out に書く. 鳴らすものがなければ false(out は無音)
    pub fn next(&mut self, out: &mut [f32]) -> bool {
        while self.fifo.len() < FRAME * 2 {
            let n = match self.jitter.pop() {
                None => break,
                Some(Some(data)) => self.decoder.decode_float(&data, &mut self.dec, false),
                // 欠けた: パケットロス補完
                Some(None) => self.decoder.decode_float(&[], &mut self.dec[..FRAME * 2], false),
            };
            let Ok(n) = n else { continue };
            self.conv.clear();
            self.rs.process(&self.dec[..n * 2], &mut self.conv);
            self.fifo.extend(self.conv.iter().copied());
        }
        let have = self.fifo.len().min(FRAME * 2);
        if have == 0 {
            out.fill(0.0);
            self.playing = false;
            self.err = 0.0;
            self.stats.delay_ms = 0.0;
            return false;
        }
        for (o, v) in out.iter_mut().zip(self.fifo.drain(..have)) {
            *o = v;
        }
        out[have..].fill(0.0);
        if have < FRAME * 2 && self.playing {
            self.stats.underruns += 1;
        }
        self.playing = !self.jitter.is_starving();
        if self.playing {
            self.control();
        }
        true
    }

    /// 水位を見て、リサンプルの比率を決める
    fn control(&mut self) {
        let level = (self.jitter.len() as u64 * STEP) as f64 + (self.fifo.len() / 2) as f64;
        // 取り出した直後の水位は、到着の位相によって目標の -1〜0 フレームの間にある. その中ほどを目標にする
        let setpoint = (self.jitter.target() as f64 - 0.5) * STEP as f64;
        let e = (level - setpoint) / STEP as f64;
        self.err += (e - self.err) * SMOOTH;
        self.integ = (self.integ + KI * self.err).clamp(-MAX_ADJUST, MAX_ADJUST);
        let want = (1.0 + KP * self.err + self.integ).clamp(1.0 - MAX_ADJUST, 1.0 + MAX_ADJUST);
        self.adjust += (want - self.adjust).clamp(-SLEW, SLEW);
        self.rs.set_adjust(self.adjust);
        self.stats.adjust_ppm = (self.adjust - 1.0) * 1e6;
        self.stats.delay_ms = (setpoint + self.err * STEP as f64) as f32 / (RATE as f32 / 1000.0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    /// 送信側の時計が drift だけずれたトーンを、0〜jitter_ms のばらつきを付けて流し、
    /// 破棄・不足が起きず、待ち時間が目標付近に収まることを確かめる.
    /// stall = (間隔, 長さ) ミリ秒: 送信側がときどき止まり、まとめて届く(VM の送信側で起きる)
    fn run_drift(drift: f64, jitter_ms: f64, stall: Option<(f64, f64)>) {
        let mut enc = opus::Encoder::new(RATE, opus::Channels::Mono, opus::Application::LowDelay).unwrap();
        let mut p = Playout::new().unwrap();
        let t0 = Instant::now();
        let ticks = 12_000u64; // 120 秒
        // 送信側の k 番目のフレームは、こちらの時計で k * 10ms / (1 + drift) + ばらつき に届く
        let mut seed = 1u32;
        let mut pkt = vec![0u8; 4000];
        let mut phase = 0f32;
        let mut arrivals: Vec<(f64, u64, Vec<u8>)> = (0..(ticks as f64 * (1.0 + drift)) as u64 + 10)
            .map(|k| {
                let pcm: Vec<f32> = (0..FRAME)
                    .map(|_| {
                        phase = (phase + 440.0 / RATE as f32) % 1.0;
                        (phase * std::f32::consts::TAU).sin() * 0.3
                    })
                    .collect();
                let n = enc.encode_float(&pcm, &mut pkt).unwrap();
                seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                let j = (seed >> 8) as f64 / (1u32 << 24) as f64 * jitter_ms;
                let mut at = k as f64 * 10.0 / (1.0 + drift) + j;
                if let Some((every, len)) = stall
                    && at % every < len
                {
                    at += len - at % every;
                }
                (at, k, pkt[..n].to_vec())
            })
            .collect();
        arrivals.sort_by(|a, b| a.0.total_cmp(&b.0));
        let mut arrivals = arrivals.into_iter().peekable();
        let mut out = vec![0f32; FRAME * 2];
        let mut errs = vec![];
        let mut adjs = vec![];
        // 初めの 10 秒(ジッターの推定・ずれの学習の途中. 止まるときは 30 秒)の後の破棄・欠け・不足を数える
        let mut warm = (p.jitter.stats, p.stats);
        let warm_tick = if stall.is_some() { 3000 } else { 1000 };
        for tick in 0..ticks {
            if tick == warm_tick {
                warm = (p.jitter.stats, p.stats);
            }
            let now = tick as f64 * 10.0;
            while let Some((at, k, data)) = arrivals.next_if(|a| a.0 <= now) {
                p.jitter.push_at(k * STEP, data, t0 + Duration::from_secs_f64(at / 1000.0));
            }
            p.next(&mut out);
            if tick > ticks / 2 {
                let level = p.jitter.len() as f64 + p.fifo.len() as f64 / 2.0 / STEP as f64;
                errs.push(level - (p.jitter.target() as f64 - 0.5));
                adjs.push(p.stats.adjust_ppm);
            }
        }
        let (st, w) = (p.jitter.stats, warm.0);
        assert_eq!(st.dropped, 0, "破棄 {st:?}");
        assert_eq!(st.lost + st.late + st.starved, w.lost + w.late + w.starved, "欠け {st:?} {w:?}");
        assert_eq!(p.stats.underruns, warm.1.underruns, "不足 {:?}", p.stats);
        // 後半の水位(1 秒ごとの平均)は目標から ±0.5 フレーム以内
        let worst = errs.chunks(100).map(|c| c.iter().sum::<f64>() / c.len() as f64).fold(0f64, |m, e| m.max(e.abs()));
        assert!(worst < 0.5, "水位のずれ {worst} フレーム");
        // 比率の補正(後半の平均)は送信側の時計のずれに近く、揺れは小さい(1500ppm は約 2.6 セント)
        let mean = adjs.iter().sum::<f64>() / adjs.len() as f64;
        let sd = (adjs.iter().map(|a| (a - mean).powi(2)).sum::<f64>() / adjs.len() as f64).sqrt();
        eprintln!(
            "drift={drift} jitter={jitter_ms}ms 補正 {mean:.0}±{sd:.0}ppm 水位のずれ {worst:.2} 目標 {}",
            p.jitter.target()
        );
        assert!((mean - drift * 1e6).abs() < 300.0 && sd < 1500.0, "{mean} {sd}");
    }

    #[test]
    fn absorbs_fast_sender() {
        run_drift(0.01, 0.0, None);
    }

    #[test]
    fn absorbs_slow_sender() {
        run_drift(-0.01, 0.0, None);
    }

    #[test]
    fn same_clock_stays_near_unity() {
        run_drift(0.0, 0.0, None);
    }

    #[test]
    fn absorbs_drift_with_network_jitter() {
        run_drift(0.01, 15.0, None);
        run_drift(-0.01, 15.0, None);
    }

    #[test]
    fn grows_target_when_sender_stalls() {
        // 3 秒ごとに 60ms 止まる. 初めは途切れるが、待つ量が増えて途切れなくなる
        run_drift(0.01, 2.0, Some((3000.0, 60.0)));
    }
}
