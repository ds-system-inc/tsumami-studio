//! 3 次エルミート補間のリサンプラー.
//! デバイスのサンプリングレートとエンジンの 48kHz の変換と、送信側との時計のずれの吸収(比率を少しずつ変える)に使う.
//! 音質より遅延と軽さを優先する(遅れは 2 サンプル). 品質が必要になったら帯域制限付きのものに置き換える.

pub struct Resampler {
    channels: usize,
    /// 出力 1 サンプルあたりに進む入力の位置(in_rate / out_rate)
    base: f64,
    /// 比率の補正(1.0 で補正なし). 時計のずれの吸収に使う
    adjust: f64,
    /// 比率を動かす使い方では、比率がちょうど 1 でも素通りにしない(切り替わりで位置が飛ばないように)
    adaptive: bool,
    /// 位置. 直前の入力の最後の 3 サンプル(hist)の先頭を 0 とした入力上の位置
    pos: f64,
    hist: Vec<f32>,
    scratch: Vec<f32>,
}

/// 補間に使う、前に残しておくサンプル数
const HIST: usize = 3;

impl Resampler {
    pub fn new(in_rate: u32, out_rate: u32, channels: usize) -> Resampler {
        Resampler {
            channels,
            base: in_rate as f64 / out_rate as f64,
            adjust: 1.0,
            adaptive: false,
            pos: 1.0,
            hist: vec![0.0; channels * HIST],
            scratch: vec![],
        }
    }

    /// 比率を少しずつ変える使い方(時計のずれの吸収)のリサンプラー. 初めは 1:1
    pub fn adaptive(channels: usize) -> Resampler {
        Resampler { adaptive: true, ..Resampler::new(1, 1, channels) }
    }

    /// 比率の補正を変える. 1.0 より大きいと入力を速く消費する(出力が短くなる)
    pub fn set_adjust(&mut self, adjust: f64) {
        self.adjust = adjust;
    }

    /// 最初の出力を、入力の位置 input_pos(サンプル単位. 小数可. -2 以上)から始める.
    /// 指定しないと、出力は入力より 2 サンプル遅れる(補間のための前の 3 サンプルの分)
    pub fn start_at(&mut self, input_pos: f64) {
        self.pos = HIST as f64 + input_pos.max(1.0 - HIST as f64);
    }

    pub fn is_passthrough(&self) -> bool {
        !self.adaptive && (self.base - 1.0).abs() < 1e-9
    }

    /// interleaved の input を変換して out に追加する
    pub fn process(&mut self, input: &[f32], out: &mut Vec<f32>) {
        let ch = self.channels;
        if self.is_passthrough() {
            out.extend_from_slice(input);
            return;
        }
        let frames = input.len() / ch;
        if frames == 0 {
            return;
        }
        // hist + input をつなげて、位置 i-1, i, i+1, i+2 の 4 点から補間する
        self.scratch.clear();
        self.scratch.extend_from_slice(&self.hist);
        self.scratch.extend_from_slice(&input[..frames * ch]);
        let total = HIST + frames;
        let s = &self.scratch;
        let step = self.base * self.adjust;
        while (self.pos as usize) + 2 < total {
            let i = self.pos as usize;
            let t = (self.pos - i as f64) as f32;
            for c in 0..ch {
                let p0 = s[(i - 1) * ch + c];
                let p1 = s[i * ch + c];
                let p2 = s[(i + 1) * ch + c];
                let p3 = s[(i + 2) * ch + c];
                out.push(hermite(p0, p1, p2, p3, t));
            }
            self.pos += step;
        }
        // 最後の HIST サンプルを残し、位置をずらす
        self.pos -= frames as f64;
        self.hist.copy_from_slice(&self.scratch[frames * ch..total * ch]);
    }
}

/// 4 点の 3 次エルミート(Catmull-Rom)補間. t は p1〜p2 の間の位置(0〜1)
fn hermite(p0: f32, p1: f32, p2: f32, p3: f32, t: f32) -> f32 {
    let c1 = 0.5 * (p2 - p0);
    let c2 = p0 - 2.5 * p1 + 2.0 * p2 - 0.5 * p3;
    let c3 = 0.5 * (p3 - p0) + 1.5 * (p1 - p2);
    ((c3 * t + c2) * t + c1) * t + p1
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ratio() {
        let mut r = Resampler::new(44_100, 48_000, 1);
        let mut out = vec![];
        for _ in 0..100 {
            r.process(&[0.5; 441], &mut out);
        }
        // 44100 → 48000 で 1 秒分
        assert!((out.len() as i64 - 48_000).abs() < 10, "{}", out.len());
        // 立ち上がり(最初の数サンプル)のあとは値が保たれる
        assert!(out[4..].iter().all(|v| (*v - 0.5).abs() < 1e-5));
    }

    #[test]
    fn adaptive_tracks_adjust() {
        let mut r = Resampler::adaptive(2);
        let mut out = vec![];
        r.set_adjust(1.01);
        let input: Vec<f32> = (0..960).map(|i| ((i / 2) as f32 * 0.01).sin()).collect();
        for _ in 0..100 {
            r.process(&input, &mut out);
        }
        // 1% 速く消費するので、出力は 1% 短い
        let want = 48_000.0 / 1.01;
        assert!(((out.len() / 2) as f64 - want).abs() < 4.0, "{}", out.len() / 2);
    }
}
