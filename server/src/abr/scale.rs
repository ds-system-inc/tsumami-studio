//! I420 の縮小(面積平均). 復号した I420 をそのまま縮めて符号化に渡す(RGBA に直さない).
//!
//! 横 → 縦の順に、出力の 1 画素が覆う入力の範囲を、重なる割合で平均する. 重みは固定小数点(合計 256).
//! 縮小の倍率ごとの重みは [`Scaler`] に持っておき、フレームごとに作り直さない.

/// 出力の 1 画素の重み(入力の始まりの位置と、続く画素ごとの重み. 合計 256)
#[derive(Debug, Clone)]
struct Taps {
    start: Vec<u32>,
    weights: Vec<Vec<u16>>,
}

impl Taps {
    fn new(src: u32, dst: u32) -> Taps {
        let r = src as f64 / dst as f64;
        let mut start = Vec::with_capacity(dst as usize);
        let mut weights = Vec::with_capacity(dst as usize);
        for i in 0..dst {
            let (a, b) = (i as f64 * r, ((i + 1) as f64 * r).min(src as f64));
            let first = (a.floor() as u32).min(src - 1);
            let last = ((b.ceil() as u32).max(first + 1)).min(src);
            let span = (b - a).max(1e-9);
            let mut w: Vec<f64> =
                (first..last).map(|j| ((j + 1) as f64).min(b) - (j as f64).max(a)).map(|o| o.max(0.0) / span).collect();
            if w.iter().sum::<f64>() <= 0.0 {
                w = vec![1.0];
            }
            // 丸めた重みの合計を 256 にそろえる(いちばん大きい重みで調整)
            let mut q: Vec<i32> = w.iter().map(|x| (x * 256.0).round() as i32).collect();
            let diff = 256 - q.iter().sum::<i32>();
            let big = (0..q.len()).max_by(|&x, &y| w[x].total_cmp(&w[y])).unwrap_or(0);
            q[big] += diff;
            start.push(first);
            weights.push(q.into_iter().map(|v| v.clamp(0, 256) as u16).collect());
        }
        Taps { start, weights }
    }
}

/// 1 つの平面(幅 sw・高さ sh)を (dw, dh) に縮める仕組み
#[derive(Debug, Clone)]
struct PlaneScaler {
    sw: u32,
    sh: u32,
    dw: u32,
    dh: u32,
    h: Taps,
    v: Taps,
    /// 横だけ縮めた途中の結果(値は 256 倍)
    tmp: Vec<u16>,
    /// 縦の足し合わせ(1 行分)
    acc: Vec<u32>,
}

impl PlaneScaler {
    fn new(sw: u32, sh: u32, dw: u32, dh: u32) -> PlaneScaler {
        PlaneScaler {
            sw,
            sh,
            dw,
            dh,
            h: Taps::new(sw, dw),
            v: Taps::new(sh, dh),
            tmp: vec![0; (dw * sh) as usize],
            acc: vec![0; dw as usize],
        }
    }

    fn scale(&mut self, src: &[u8], dst: &mut [u8]) {
        let (sw, dw) = (self.sw as usize, self.dw as usize);
        for y in 0..self.sh as usize {
            let row = &src[y * sw..(y + 1) * sw];
            let out = &mut self.tmp[y * dw..(y + 1) * dw];
            for (x, o) in out.iter_mut().enumerate() {
                let s = self.h.start[x] as usize;
                let acc: u32 = self.h.weights[x].iter().enumerate().map(|(k, &w)| row[s + k] as u32 * w as u32).sum();
                *o = acc as u16;
            }
        }
        for y in 0..self.dh as usize {
            let s = self.v.start[y] as usize;
            let out = &mut dst[y * dw..(y + 1) * dw];
            self.acc.fill(0);
            for (k, &w) in self.v.weights[y].iter().enumerate() {
                let row = &self.tmp[(s + k) * dw..(s + k + 1) * dw];
                for (a, &v) in self.acc.iter_mut().zip(row) {
                    *a += v as u32 * w as u32;
                }
            }
            for (o, &a) in out.iter_mut().zip(&self.acc) {
                *o = ((a + (1 << 15)) >> 16).min(255) as u8;
            }
        }
    }
}

/// I420 を縮める. 入力の大きさが変わったら作り直す
pub struct Scaler {
    dw: u32,
    dh: u32,
    planes: Option<(u32, u32, [PlaneScaler; 3])>,
}

impl Scaler {
    /// 出力の大きさ(偶数)
    pub fn new(dw: u32, dh: u32) -> Scaler {
        Scaler { dw, dh, planes: None }
    }

    /// I420(sw × sh. 色差は切り上げの半分)を出力の大きさの I420 にする
    pub fn scale(&mut self, src: &[u8], sw: u32, sh: u32, out: &mut Vec<u8>) {
        let (dw, dh) = (self.dw, self.dh);
        let (scw, sch, dcw, dch) = (sw.div_ceil(2), sh.div_ceil(2), dw / 2, dh / 2);
        if !matches!(&self.planes, Some((w, h, _)) if (*w, *h) == (sw, sh)) {
            self.planes = Some((
                sw,
                sh,
                [
                    PlaneScaler::new(sw, sh, dw, dh),
                    PlaneScaler::new(scw, sch, dcw, dch),
                    PlaneScaler::new(scw, sch, dcw, dch),
                ],
            ));
        }
        let (ys, cs) = ((sw * sh) as usize, (scw * sch) as usize);
        let (dys, dcs) = ((dw * dh) as usize, (dcw * dch) as usize);
        out.resize(dys + 2 * dcs, 0);
        let Some((_, _, [py, pu, pv])) = &mut self.planes else { unreachable!() };
        let (oy, ouv) = out.split_at_mut(dys);
        let (ou, ov) = ouv.split_at_mut(dcs);
        py.scale(&src[..ys], oy);
        pu.scale(&src[ys..ys + cs], ou);
        pv.scale(&src[ys + cs..ys + 2 * cs], ov);
    }
}

/// 元の縦横比を保って高さ `h` にしたときの (幅, 高さ)(どちらも偶数)
pub fn size_for_height(sw: u32, sh: u32, h: u32) -> (u32, u32) {
    let w = ((sw as f64 * h as f64 / sh as f64 / 2.0).round() as u32 * 2).max(2);
    (w, h & !1)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes() {
        assert_eq!(size_for_height(1280, 720, 480), (854, 480));
        assert_eq!(size_for_height(1920, 1080, 360), (640, 360));
        assert_eq!(size_for_height(640, 480, 360), (480, 360));
    }

    #[test]
    fn weights_sum_to_256() {
        for (s, d) in [(1280, 854), (720, 480), (640, 427), (100, 100), (7, 3)] {
            let t = Taps::new(s, d);
            for (i, w) in t.weights.iter().enumerate() {
                assert_eq!(w.iter().map(|&x| x as u32).sum::<u32>(), 256, "{s}->{d} の {i}");
                assert!(t.start[i] as usize + w.len() <= s as usize);
            }
        }
    }

    /// 一様な色は一様なまま、縞は平均になる
    #[test]
    fn scales_planes() {
        let (sw, sh, dw, dh) = (64u32, 48u32, 32u32, 24u32);
        let (ys, cs) = ((sw * sh) as usize, (sw / 2 * sh / 2) as usize);
        let mut src = vec![0u8; ys + 2 * cs];
        // Y は 1 列ごとに 0 と 200 の縞、U・V は一様
        for y in 0..sh as usize {
            for x in 0..sw as usize {
                src[y * sw as usize + x] = if x % 2 == 0 { 0 } else { 200 };
            }
        }
        src[ys..ys + cs].fill(90);
        src[ys + cs..].fill(160);
        let mut sc = Scaler::new(dw, dh);
        let mut out = vec![];
        sc.scale(&src, sw, sh, &mut out);
        let dys = (dw * dh) as usize;
        assert_eq!(out.len(), dys + 2 * (dw / 2 * dh / 2) as usize);
        assert!(out[..dys].iter().all(|&v| v == 100), "縞は平均になる");
        assert!(out[dys..dys + dys / 4].iter().all(|&v| v == 90));
        assert!(out[dys + dys / 4..].iter().all(|&v| v == 160));
        // 1.5 倍の縮小でも、一様な色は変わらない
        let mut sc = Scaler::new(42, 32);
        src[..ys].fill(77);
        sc.scale(&src, sw, sh, &mut out);
        assert!(out[..42 * 32].iter().all(|&v| v == 77));
    }
}
