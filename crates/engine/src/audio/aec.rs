//! エコーキャンセラー(AEC. D7). スピーカーで聞くときに、マイクに回り込んだ相手の声を消す.
//!
//! - 参照信号は自分のモニター出力(スピーカーに出している音. `EchoReference` に溜める)
//! - マイクと参照信号のずれ(出力・入力のバッファとデバイスの遅れ)を GCC-PHAT で推定し、変わったら追従する
//! - 推定したずれの位置から、周波数領域の適応フィルター(PBFDAF. 10ms のブロックを 12 個 = 120ms)でエコーを予測して引く.
//!   ステップの大きさは、残ったエコーの量の推定(leak)から周波数ごとに決める(Valin の方法. ダブルトークで乱れにくい)
//! - 残ったエコーと、フィルターより長い残響を、ポストフィルター(周波数ごとのゲイン)で抑える(5ms 遅れる)

use std::sync::Arc;

use realfft::num_complex::Complex32 as C;
use realfft::{ComplexToReal, RealFftPlanner, RealToComplex};

use super::{FRAME, RATE};

/// 適応フィルターのブロック(1 フレーム)
const B: usize = FRAME;
const N: usize = B * 2;
const BINS: usize = B + 1;
/// フィルターのブロック数(120ms)
const PARTS: usize = 12;
/// 推定したずれより、この分だけ前からフィルターを始める(スピーカーの応答などで前に広がる分)
const PRE: usize = 480;
/// フィルターの始まりの最小値. マイクのフレームを処理する時点で、参照信号は 1 フレーム前までしかない
const MIN_START: usize = FRAME;
/// 参照信号を残しておく長さ(1 秒)
const REF_LEN: usize = RATE as usize;

/// ずれの推定: 1/16 に間引いた信号で、0.68 秒の窓を最大 0.5 秒ずらして相関をとる
const DEC: usize = 16;
const EST_WIN: usize = 2048;
const EST_LAG: usize = 1536;
const EST_FFT: usize = 4096;
const DEC_LEN: usize = EST_FFT;
/// ずれの推定の間隔(フレーム)
const EST_EVERY: usize = 50;
/// 相関のピークの鋭さ(平均との比)がこれ以上なら信じる
const EST_CONF: f32 = 8.0;
/// これ以上ずれが変わったら、フィルターをずらす(サンプル)
const EST_MOVE: usize = 96;

/// 残ったエコーの推定(leak)の平滑化
const SPEC_AVG: f32 = 0.01;
const BETA0: f32 = 0.02;
const BETA_MAX: f32 = 0.005;
const MIN_LEAK: f32 = 0.005;

/// ポストフィルター: 1 フレームを 2 回に分けて処理する(窓 10ms、進み 5ms)
const PF_HOP: usize = B / 2;
const PF_N: usize = B;
const PF_BINS: usize = PF_N / 2 + 1;
/// 残ったエコーの見積もりを何倍にして引くか
const PF_OVER: f32 = 1.0;
/// ゲインの下限(-26dB)
const PF_FLOOR: f32 = 0.05;
/// 残響の減り方(5ms あたりのパワーの比. 約 140ms で -60dB)
const PF_DECAY: f32 = 0.6;

/// 無音とみなすパワー(サンプルあたり. -80dBFS)
const SILENT: f32 = 1e-8;

/// 参照信号(モニター出力をモノラルにしたもの)の履歴. エンジンが 10ms ごとに足す
pub struct EchoReference {
    buf: Vec<f32>,
    dec: Vec<f32>,
    /// これまでに足したサンプル数
    end: u64,
}

impl Default for EchoReference {
    fn default() -> Self {
        Self::new()
    }
}

impl EchoReference {
    pub fn new() -> EchoReference {
        EchoReference { buf: vec![0.0; REF_LEN], dec: vec![0.0; DEC_LEN], end: 0 }
    }

    /// ステレオ(interleaved)のモニター出力を足す
    pub fn push_stereo(&mut self, stereo: &[f32]) {
        for f in stereo.chunks_exact(2) {
            self.push_one((f[0] + f[1]) * 0.5);
        }
    }

    pub fn push_mono(&mut self, mono: &[f32]) {
        for &v in mono {
            self.push_one(v);
        }
    }

    fn push_one(&mut self, v: f32) {
        self.buf[(self.end % REF_LEN as u64) as usize] = v;
        self.end += 1;
        if self.end.is_multiple_of(DEC as u64) {
            let s: f32 = (1..=DEC).map(|i| self.buf[((self.end - i as u64) % REF_LEN as u64) as usize]).sum();
            self.dec[((self.end / DEC as u64 - 1) % DEC_LEN as u64) as usize] = s;
        }
    }

    fn end(&self) -> i64 {
        self.end as i64
    }

    /// start 番目からのサンプル. 範囲の外は 0
    fn read(&self, start: i64, out: &mut [f32]) {
        read_ring(&self.buf, self.end as i64, start, out);
    }

    fn read_dec(&self, start: i64, out: &mut [f32]) {
        read_ring(&self.dec, self.end as i64 / DEC as i64, start, out);
    }
}

fn read_ring(ring: &[f32], end: i64, start: i64, out: &mut [f32]) {
    let len = ring.len() as i64;
    for (i, o) in out.iter_mut().enumerate() {
        let idx = start + i as i64;
        *o = if idx < 0 || idx >= end || idx < end - len { 0.0 } else { ring[(idx % len) as usize] };
    }
}

/// 実数の FFT(正規化なし)と、使い回す作業領域
struct Fft {
    fwd: Arc<dyn RealToComplex<f32>>,
    inv: Arc<dyn ComplexToReal<f32>>,
    scratch: Vec<C>,
}

impl Fft {
    fn new(n: usize) -> Fft {
        let mut planner = RealFftPlanner::<f32>::new();
        let fwd = planner.plan_fft_forward(n);
        let inv = planner.plan_fft_inverse(n);
        let len = fwd.get_scratch_len().max(inv.get_scratch_len());
        Fft { fwd, inv, scratch: vec![C::default(); len] }
    }

    /// input は作業に使われて壊れる
    fn forward(&mut self, input: &mut [f32], out: &mut [C]) {
        let _ = self.fwd.process_with_scratch(input, out, &mut self.scratch);
    }

    /// spec は作業に使われて壊れる. 1/n はかけない
    fn inverse(&mut self, spec: &mut [C], out: &mut [f32]) {
        spec[0].im = 0.0;
        let last = spec.len() - 1;
        spec[last].im = 0.0;
        let _ = self.inv.process_with_scratch(spec, out, &mut self.scratch);
    }
}

#[derive(Debug, Default, Clone, Copy, serde::Serialize)]
pub struct AecStats {
    /// 推定したマイクと参照信号のずれ(ミリ秒)
    pub delay_ms: Option<f32>,
    /// エコーの除去量の目安(マイクと適応フィルターの出力のパワーの比. dB)
    pub erle_db: f32,
    /// 残ったエコーの割合の推定
    pub leak: f32,
}

pub struct EchoCanceller {
    fft: Fft,
    /// フィルター(周波数領域. ブロックごと)
    w: Vec<Vec<C>>,
    /// 参照信号のスペクトルの履歴. xh[(head + p) % PARTS] が p ブロック前
    xh: Vec<Vec<C>>,
    head: usize,
    /// フィルターの始まり(参照信号の何サンプル前から)
    start: usize,
    tbuf: Vec<f32>,
    spec: Vec<C>,
    ef: Vec<C>,
    yf: Vec<C>,
    y: Vec<f32>,
    e: Vec<f32>,
    xblk: Vec<f32>,
    eh: Vec<f32>,
    yh: Vec<f32>,
    pey: f32,
    pyy: f32,
    leak: f32,
    adapted: bool,
    sum_adapt: f32,
    constrain_next: usize,
    erle: f32,
    // ずれの推定
    est_fft: Fft,
    /// 間引いたマイクの信号(リング. mic_dec_end % EST_WIN が次に書く位置)
    mic_dec: Vec<f32>,
    mic_dec_end: i64,
    mic_acc: f32,
    since_est: usize,
    delay: Option<usize>,
    pending: Option<usize>,
    post: PostFilter,
}

impl Default for EchoCanceller {
    fn default() -> Self {
        Self::new()
    }
}

impl EchoCanceller {
    pub fn new() -> EchoCanceller {
        EchoCanceller {
            fft: Fft::new(N),
            w: vec![vec![C::default(); BINS]; PARTS],
            xh: vec![vec![C::default(); BINS]; PARTS],
            head: 0,
            start: MIN_START,
            tbuf: vec![0.0; N],
            spec: vec![C::default(); BINS],
            ef: vec![C::default(); BINS],
            yf: vec![C::default(); BINS],
            y: vec![0.0; B],
            e: vec![0.0; B],
            xblk: vec![0.0; B],
            eh: vec![0.0; BINS],
            yh: vec![0.0; BINS],
            pey: 1e-12,
            pyy: 1e-12,
            leak: 1.0,
            adapted: false,
            sum_adapt: 0.0,
            constrain_next: 0,
            erle: 0.0,
            est_fft: Fft::new(EST_FFT),
            mic_dec: vec![0.0; EST_WIN],
            mic_dec_end: 0,
            mic_acc: 0.0,
            since_est: 0,
            delay: None,
            pending: None,
            post: PostFilter::new(),
        }
    }

    pub fn stats(&self) -> AecStats {
        AecStats {
            delay_ms: self.delay.map(|d| d as f32 * 1000.0 / RATE as f32),
            erle_db: 10.0 * self.erle.max(1e-3).log10(),
            leak: self.leak,
        }
    }

    /// マイクの 1 フレーム(モノラル FRAME サンプル)からエコーを消す.
    /// reference には、このフレームより前のモニター出力までが入っていること
    pub fn process(&mut self, mic: &mut [f32], reference: &EchoReference) {
        debug_assert_eq!(mic.len(), B);
        // マイクのこのフレームの先頭は、参照信号の end 番目と同じ時刻とみなす
        let now = reference.end();
        self.push_mic_dec(mic, now);
        self.since_est += 1;
        if self.since_est >= EST_EVERY {
            self.since_est = 0;
            if let Some(d) = self.estimate_delay(reference) {
                self.track_delay(d, reference, now);
            }
        }

        // 参照信号の新しいブロック(前のブロックとつなげて 2B)
        self.head = (self.head + PARTS - 1) % PARTS;
        let head = self.head;
        self.ref_spectrum(reference, now - self.start as i64, head);

        // エコーの予測: Y = Σ W_p X_p
        let mut norm = [0f32; BINS];
        self.spec.fill(C::default());
        for p in 0..PARTS {
            let x = &self.xh[(head + p) % PARTS];
            let w = &self.w[p];
            for k in 0..BINS {
                self.spec[k] += w[k] * x[k];
                norm[k] += x[k].norm_sqr();
            }
        }
        self.fft.inverse(&mut self.spec, &mut self.tbuf);
        let scale = 1.0 / N as f32;
        let (mut sdd, mut see, mut syy, mut sey) = (0f32, 0f32, 0f32, 0f32);
        for (i, &d) in mic.iter().enumerate() {
            let y = self.tbuf[B + i] * scale;
            let e = d - y;
            self.y[i] = y;
            self.e[i] = e;
            sdd += d * d;
            see += e * e;
            syy += y * y;
            sey += e * y;
        }
        reference.read(now - self.start as i64, &mut self.xblk);
        let sxx: f32 = self.xblk.iter().map(|v| v * v).sum();

        // 誤差と予測のスペクトル(後半だけの信号)
        self.tbuf[..B].fill(0.0);
        self.tbuf[B..].copy_from_slice(&self.e);
        self.fft.forward(&mut self.tbuf, &mut self.ef);
        self.tbuf[..B].fill(0.0);
        self.tbuf[B..].copy_from_slice(&self.y);
        self.fft.forward(&mut self.tbuf, &mut self.yf);

        // 残ったエコーの割合(leak)の推定: 誤差のパワーと予測のパワーの、周波数ごとの変動の相関
        let (mut pey_cur, mut pyy_cur) = (0f32, 0f32);
        for k in 0..BINS {
            let rf = self.ef[k].norm_sqr();
            let yf = self.yf[k].norm_sqr();
            let (de, dy) = (rf - self.eh[k], yf - self.yh[k]);
            pey_cur += de * dy;
            pyy_cur += dy * dy;
            self.eh[k] += (rf - self.eh[k]) * SPEC_AVG;
            self.yh[k] += (yf - self.yh[k]) * SPEC_AVG;
        }
        let floor = B as f32 * SILENT;
        let alpha = (BETA0 * syy).min(BETA_MAX * see) / (see + floor);
        self.pey += (pey_cur - self.pey) * alpha;
        self.pyy += (pyy_cur - self.pyy) * alpha;
        self.pyy = self.pyy.max(1e-20);
        self.pey = self.pey.clamp(MIN_LEAK * self.pyy, self.pyy);
        self.leak = self.pey / self.pyy;

        // ステップの大きさ(周波数ごと)
        let mut mu = [0f32; BINS];
        if sxx > floor {
            let mut rer = (1e-4 * sxx + 3.0 * self.leak * syy) / (see + floor);
            rer = rer.max(sey * sey / (see * syy + floor * floor)).min(0.5);
            if !self.adapted && self.sum_adapt > PARTS as f32 && self.leak > 0.03 {
                self.adapted = true;
            }
            if self.adapted {
                for (k, m) in mu.iter_mut().enumerate() {
                    let rf = self.ef[k].norm_sqr() + 1e-12;
                    let r = (self.leak * self.yf[k].norm_sqr()).min(0.5 * rf);
                    *m = 0.7 * r / rf + 0.3 * rer;
                }
            } else {
                let rate = (0.25 * sxx).min(0.25 * see) / (see + floor);
                self.sum_adapt += rate;
                mu.fill(rate);
            }
            // 更新: W_p += μ conj(X_p) E / Σ|X|²
            let reg = N as f32 * PARTS as f32 * SILENT;
            for (k, m) in mu.iter_mut().enumerate() {
                *m /= norm[k] + reg;
            }
            for p in 0..PARTS {
                let x = &self.xh[(head + p) % PARTS];
                let w = &mut self.w[p];
                for k in 0..BINS {
                    w[k] += x[k].conj() * self.ef[k] * mu[k];
                }
            }
            // 制約(循環畳み込みにならないよう、後半を 0 にする)は 1 フレームに 1 ブロックずつ
            let p = self.constrain_next;
            self.constrain_next = (p + 1) % PARTS;
            self.constrain(p);
        }

        // 発散したら(誤差がマイクより大きい)やり直す
        if see > sdd * 4.0 + floor {
            self.reset_filter();
        }
        let out_e = if see > sdd { &mic[..] } else { &self.e[..] };
        self.erle += ((sdd + floor) / (see.min(sdd) + floor) - self.erle) * 0.05;
        let mut out = [0f32; B];
        self.post.process(out_e, &self.y, self.leak, &mut out);
        mic.copy_from_slice(&out);
    }

    fn reset_filter(&mut self) {
        for w in &mut self.w {
            w.fill(C::default());
        }
        self.adapted = false;
        self.sum_adapt = 0.0;
    }

    /// 参照信号の [start - B, start + B) のスペクトルを xh[slot] に入れる
    fn ref_spectrum(&mut self, reference: &EchoReference, start: i64, slot: usize) {
        reference.read(start - B as i64, &mut self.tbuf);
        self.fft.forward(&mut self.tbuf, &mut self.xh[slot]);
    }

    fn constrain(&mut self, p: usize) {
        self.spec.copy_from_slice(&self.w[p]);
        self.fft.inverse(&mut self.spec, &mut self.tbuf);
        let scale = 1.0 / N as f32;
        for v in &mut self.tbuf[..B] {
            *v *= scale;
        }
        self.tbuf[B..].fill(0.0);
        self.fft.forward(&mut self.tbuf, &mut self.w[p]);
    }

    fn push_mic_dec(&mut self, mic: &[f32], now: i64) {
        self.mic_dec_end = now / DEC as i64;
        for (i, &v) in mic.iter().enumerate() {
            self.mic_acc += v;
            if (i + 1) % DEC == 0 {
                self.mic_dec[(self.mic_dec_end as usize) % EST_WIN] = self.mic_acc;
                self.mic_dec_end += 1;
                self.mic_acc = 0.0;
            }
        }
    }

    /// GCC-PHAT でマイクと参照信号のずれ(サンプル)を推定する. 自信がなければ None
    fn estimate_delay(&mut self, reference: &EchoReference) -> Option<usize> {
        let mut m = vec![0f32; EST_FFT];
        let mut r = vec![0f32; EST_FFT];
        let split = self.mic_dec_end as usize % EST_WIN;
        m[..EST_WIN - split].copy_from_slice(&self.mic_dec[split..]);
        m[EST_WIN - split..EST_WIN].copy_from_slice(&self.mic_dec[..split]);
        let rend = reference.end() / DEC as i64;
        reference.read_dec(rend - (EST_WIN + EST_LAG) as i64, &mut r[..EST_WIN + EST_LAG]);
        let em: f32 = m.iter().map(|v| v * v).sum();
        let er: f32 = r.iter().map(|v| v * v).sum();
        let floor = (EST_WIN * DEC * DEC) as f32 * SILENT * 100.0;
        if em < floor || er < floor {
            return None;
        }
        let mut mf = vec![C::default(); EST_FFT / 2 + 1];
        let mut rf = vec![C::default(); EST_FFT / 2 + 1];
        self.est_fft.forward(&mut m, &mut mf);
        self.est_fft.forward(&mut r, &mut rf);
        for (a, b) in mf.iter_mut().zip(&rf) {
            let c = a.conj() * b;
            *a = c / (c.norm() + 1e-20);
        }
        self.est_fft.inverse(&mut mf, &mut m);
        let c = &m[..=EST_LAG];
        let (k, peak) = c.iter().enumerate().fold((0, f32::MIN), |b, (i, &v)| if v > b.1 { (i, v) } else { b });
        let mean = c.iter().map(|v| v.abs()).sum::<f32>() / c.len() as f32;
        if peak < mean * EST_CONF {
            return None;
        }
        // マイクの位置 a は参照信号の a - D に対応する: k = LAG + (mic_end - ref_end) - D
        let d = EST_LAG as i64 + (self.mic_dec_end - rend) - k as i64;
        (d >= 0).then_some(d as usize * DEC)
    }

    /// 推定したずれが続けて同じように変わったら、フィルターをずらす
    fn track_delay(&mut self, d: usize, reference: &EchoReference, now: i64) {
        if let Some(cur) = self.delay {
            if cur.abs_diff(d) <= EST_MOVE {
                self.pending = None;
                return;
            }
            if self.pending.is_none_or(|p| p.abs_diff(d) > EST_MOVE) {
                self.pending = Some(d);
                return;
            }
        }
        self.pending = None;
        self.delay = Some(d);
        let start = d.saturating_sub(PRE).max(MIN_START);
        if start != self.start {
            tracing::debug!("AEC: ずれ {:.1}ms", d as f32 * 1000.0 / RATE as f32);
            self.shift(start, reference, now);
        }
    }

    /// フィルターの始まりを変える. 覚えたフィルターは時間軸でずらして引き継ぐ
    fn shift(&mut self, start: usize, reference: &EchoReference, now: i64) {
        let delta = start as i64 - self.start as i64;
        let mut h = vec![0f32; PARTS * B];
        let scale = 1.0 / N as f32;
        for p in 0..PARTS {
            self.spec.copy_from_slice(&self.w[p]);
            self.fft.inverse(&mut self.spec, &mut self.tbuf);
            for i in 0..B {
                h[p * B + i] = self.tbuf[i] * scale;
            }
        }
        for p in 0..PARTS {
            self.tbuf.fill(0.0);
            for i in 0..B {
                let j = (p * B + i) as i64 + delta;
                if j >= 0 && (j as usize) < h.len() {
                    self.tbuf[i] = h[j as usize];
                }
            }
            self.fft.forward(&mut self.tbuf, &mut self.w[p]);
        }
        self.start = start;
        // 参照信号の履歴も新しい位置で作り直す(p ブロック前 = 1 フレーム前から)
        for p in 0..PARTS {
            let slot = (self.head + p) % PARTS;
            self.ref_spectrum(reference, now - self.start as i64 - (B * (p + 1)) as i64, slot);
        }
        // 次のフレームで head が 1 つ戻るので、今の head が 1 ブロック前になる
    }
}

/// 残ったエコーと残響を、周波数ごとのゲインで抑える
struct PostFilter {
    fft: Fft,
    win: Vec<f32>,
    ein: Vec<f32>,
    yin: Vec<f32>,
    ola: Vec<f32>,
    resid: Vec<f32>,
    gain: Vec<f32>,
    tbuf: Vec<f32>,
    es: Vec<C>,
    ys: Vec<C>,
}

impl PostFilter {
    fn new() -> PostFilter {
        PostFilter {
            fft: Fft::new(PF_N),
            // sqrt-Hann. 分析と合成の両方にかけ、半分ずつ重ねると元に戻る
            win: (0..PF_N).map(|i| (std::f32::consts::PI * i as f32 / PF_N as f32).sin()).collect(),
            ein: vec![0.0; PF_N],
            yin: vec![0.0; PF_N],
            ola: vec![0.0; PF_HOP],
            resid: vec![0.0; PF_BINS],
            gain: vec![1.0; PF_BINS],
            tbuf: vec![0.0; PF_N],
            es: vec![C::default(); PF_BINS],
            ys: vec![C::default(); PF_BINS],
        }
    }

    fn process(&mut self, e: &[f32], y: &[f32], leak: f32, out: &mut [f32]) {
        for h in 0..B / PF_HOP {
            let r = h * PF_HOP..(h + 1) * PF_HOP;
            self.ein.copy_within(PF_HOP.., 0);
            self.ein[PF_N - PF_HOP..].copy_from_slice(&e[r.clone()]);
            self.yin.copy_within(PF_HOP.., 0);
            self.yin[PF_N - PF_HOP..].copy_from_slice(&y[r.clone()]);
            for i in 0..PF_N {
                self.tbuf[i] = self.ein[i] * self.win[i];
            }
            self.fft.forward(&mut self.tbuf, &mut self.es);
            for i in 0..PF_N {
                self.tbuf[i] = self.yin[i] * self.win[i];
            }
            self.fft.forward(&mut self.tbuf, &mut self.ys);
            for k in 0..PF_BINS {
                // 残ったエコーの見積もり. 前のエコーの残り(残響)はゆっくり減る
                let echo = leak * self.ys[k].norm_sqr();
                self.resid[k] = echo.max(self.resid[k] * PF_DECAY);
                let ee = self.es[k].norm_sqr();
                let g = (1.0 - PF_OVER * self.resid[k] / (ee + 1e-12)).clamp(PF_FLOOR, 1.0);
                // 下げるのはすぐ、戻すのは少しゆっくり(ゲインの細かい揺れで音が濁らないように)
                self.gain[k] = if g < self.gain[k] { g } else { self.gain[k] + (g - self.gain[k]) * 0.5 };
                self.es[k] *= self.gain[k];
            }
            self.fft.inverse(&mut self.es, &mut self.tbuf);
            let scale = 1.0 / PF_N as f32;
            for i in 0..PF_HOP {
                out[r.start + i] = self.ola[i] + self.tbuf[i] * self.win[i] * scale;
                self.ola[i] = self.tbuf[PF_HOP + i] * self.win[PF_HOP + i] * scale;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 再現できる乱数
    struct Lcg(u32);
    impl Lcg {
        fn next(&mut self) -> f32 {
            self.0 = self.0.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            (self.0 >> 8) as f32 / (1u32 << 23) as f32 - 1.0
        }
    }

    /// 話し声に似た信号: 帯域を絞った雑音を、音節くらいの速さで強弱をつけ、ときどき途切れさせる
    fn speech_like(seed: u32, len: usize, syll_hz: f32) -> Vec<f32> {
        let mut rng = Lcg(seed);
        let (mut a, mut b) = (0f32, 0f32);
        (0..len)
            .map(|i| {
                let n = rng.next();
                a += (n - a) * 0.3;
                b += (a - b) * 0.3;
                let t = i as f32 / RATE as f32;
                let env = (t * syll_hz * std::f32::consts::PI).sin().abs().powf(0.7)
                    * if (t * 0.7 + seed as f32 * 0.13).fract() < 0.85 { 1.0 } else { 0.05 };
                (a - b * 0.5) * env * 0.6
            })
            .collect()
    }

    /// エコーの経路: delay の直接音と、まばらな反射・残響(300ms まで. フィルターの長さ 120ms を超える)
    fn echo_path(delay: usize) -> Vec<(usize, f32)> {
        let mut rng = Lcg(99);
        let mut taps = vec![(delay, 0.4), (delay + 1, 0.15), (delay + 2, -0.05)];
        for _ in 0..120 {
            let t = delay + 24 + (rng.next().abs() * 14_400.0) as usize;
            let amp = 0.1 * (-((t - delay) as f32) / 2400.0).exp() * rng.next();
            taps.push((t, amp));
        }
        taps
    }

    struct Run {
        echo: Vec<f32>,
        near: Vec<f32>,
        out: Vec<f32>,
        aec: EchoCanceller,
        /// 1 フレームの処理時間(平均・最大. ミリ秒)
        avg_ms: f64,
        max_ms: f64,
    }

    /// far(遠端)をモニターに出し、エコーと near(近端)をマイクに入れて AEC にかける.
    /// switch_at 以降はエコーの経路を path2 に変える
    fn run(far: &[f32], near: &[f32], path: &[(usize, f32)], path2: &[(usize, f32)], switch_at: usize) -> Run {
        let len = far.len();
        let mut rng = Lcg(7);
        let echo: Vec<f32> = (0..len)
            .map(|i| {
                let p = if i < switch_at { path } else { path2 };
                p.iter().map(|&(d, g)| if i >= d { far[i - d] * g } else { 0.0 }).sum()
            })
            .collect();
        let mut aec = EchoCanceller::new();
        let mut r = EchoReference::new();
        let mut out = vec![];
        let (mut max_ms, mut sum_ms) = (0f64, 0f64);
        for t in 0..len / B {
            let s = t * B..(t + 1) * B;
            let mut mic: Vec<f32> = s.clone().map(|i| echo[i] + near[i] + rng.next() * 1e-4).collect();
            let t0 = std::time::Instant::now();
            aec.process(&mut mic, &r);
            let ms = t0.elapsed().as_secs_f64() * 1000.0;
            max_ms = max_ms.max(ms);
            sum_ms += ms;
            out.extend_from_slice(&mic);
            // エンジンと同じく、マイクを処理した後にこのフレームのモニター出力を足す
            r.push_mono(&far[s]);
        }
        let avg_ms = sum_ms / (len / B) as f64;
        Run { echo, near: near.to_vec(), out, aec, avg_ms, max_ms }
    }

    fn energy(v: &[f32]) -> f64 {
        v.iter().map(|x| (*x as f64).powi(2)).sum::<f64>() + 1e-20
    }

    fn db(a: f64, b: f64) -> f64 {
        10.0 * (a / b).log10()
    }

    /// ポストフィルターの遅れ
    const LAT: usize = PF_HOP;

    /// 近端の信号がどれだけそのまま残ったか(dB. 大きいほどよい)
    fn near_snr(r: &Run, range: std::ops::Range<usize>) -> f64 {
        let near = &r.near[range.start - LAT..range.end - LAT];
        let diff: Vec<f32> = r.out[range].iter().zip(near).map(|(o, n)| o - n).collect();
        db(energy(near), energy(&diff))
    }

    #[test]
    fn cancels_echo_and_keeps_near_end() {
        let sec = RATE as usize;
        let len = 14 * sec;
        let far = speech_like(1, len, 4.0);
        // 近端は 8 秒から(8〜12 秒はダブルトーク、12 秒からは遠端なし)
        let mut near = speech_like(2, len, 3.3);
        near[..8 * sec].fill(0.0);
        let mut far = far;
        far[12 * sec..].fill(0.0);
        let path = echo_path(3000);
        let r = run(&far, &near, &path, &path, usize::MAX);

        // 遠端だけの区間(収束後の 4〜8 秒)の ERLE
        let w = 4 * sec..8 * sec;
        let erle = db(energy(&r.echo[w.clone()]), energy(&r.out[w.clone()]));
        // 近端だけの区間は、そのまま残る
        let solo = near_snr(&r, 12 * sec + 4800..14 * sec);
        // ダブルトークの区間も、近端が残る
        let dt = near_snr(&r, 9 * sec..12 * sec);
        let st = r.aec.stats();
        eprintln!(
            "ERLE {erle:.1}dB, 近端だけ {solo:.1}dB, ダブルトーク {dt:.1}dB, ずれ {:?}ms, 1 フレームの処理 平均 {:.3}ms 最大 {:.2}ms",
            st.delay_ms, r.avg_ms, r.max_ms
        );
        assert!(erle >= 20.0, "ERLE {erle}");
        assert!(solo >= 20.0, "近端だけ {solo}");
        assert!(dt >= 10.0, "ダブルトーク {dt}");
        let d = st.delay_ms.unwrap();
        assert!((d - 62.5).abs() < 1.0, "ずれ {d}");
    }

    #[test]
    fn follows_delay_change() {
        let sec = RATE as usize;
        let len = 16 * sec;
        let far = speech_like(3, len, 4.0);
        let near = vec![0f32; len];
        // 8 秒でずれが 40ms → 65ms に変わる(デバイスのバッファの量が変わったとき)
        let r = run(&far, &near, &echo_path(1920), &echo_path(3120), 8 * sec);
        let w = 4 * sec..8 * sec;
        let before = db(energy(&r.echo[w.clone()]), energy(&r.out[w]));
        let w = 13 * sec..16 * sec;
        let after = db(energy(&r.echo[w.clone()]), energy(&r.out[w]));
        let d = r.aec.stats().delay_ms.unwrap();
        eprintln!("変わる前 {before:.1}dB, 変わった後 {after:.1}dB, ずれ {d:.1}ms");
        assert!(before >= 20.0 && after >= 20.0, "{before} {after}");
        assert!((d - 65.0).abs() < 1.0, "ずれ {d}");
    }

    #[test]
    fn silent_reference_passes_mic() {
        // 参照信号が無音なら、マイクはそのまま(ポストフィルターの遅れだけ)
        let sec = RATE as usize;
        let near = speech_like(5, 2 * sec, 3.0);
        let r = run(&vec![0.0; 2 * sec], &near, &echo_path(1000), &echo_path(1000), usize::MAX);
        let snr = near_snr(&r, sec..2 * sec);
        assert!(snr > 30.0, "{snr}");
    }
}
