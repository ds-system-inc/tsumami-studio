//! 配信用の合成(CPU). 背景の上に映像チャネルを拡大縮小して重ね、送り先ごとの解像度に縮小する.
//!
//! 拡大縮小は双線形. 半分以下に縮めるときは、先に 2×2 の平均で半分にしてから双線形にする(ちらつきを抑える).

use crate::Frame;

/// 合成する 1 枚(出力画像の画素で指定). シーンの「自由な配置」で使う.
/// 映像の切り抜いた部分を、枠 (x, y, w, h) いっぱいに描く(縦横比は枠に合わせる)
#[derive(Debug, Clone, PartialEq, serde::Deserialize, serde::Serialize)]
pub struct Layer {
    pub source: String,
    pub x: i32,
    pub y: i32,
    pub w: u32,
    pub h: u32,
    /// 重なり順(小さいほど奥)
    pub z: i32,
    /// 映像の切り抜き. 左・上・右・下から切る量(元の幅・高さに対する割合)
    #[serde(default)]
    pub crop: [f32; 4],
    /// 回転(度. 時計回り. 枠の中心が軸)
    #[serde(default)]
    pub rotation: f32,
}

impl Layer {
    /// 元の画像の大きさ (fw, fh) での切り抜き. 切りすぎ(残りが 5% 未満)にならないように抑える
    pub fn crop_rect(&self, fw: u32, fh: u32) -> Rect {
        let c = |v: f32| if v.is_finite() { v.clamp(0.0, 0.95) } else { 0.0 };
        let [mut l, mut t, mut r, mut b] = self.crop.map(c);
        if l + r > 0.95 {
            let k = 0.95 / (l + r);
            (l, r) = (l * k, r * k);
        }
        if t + b > 0.95 {
            let k = 0.95 / (t + b);
            (t, b) = (t * k, b * k);
        }
        let (fw, fh) = (fw as f32, fh as f32);
        Rect { x: l * fw, y: t * fh, w: (1.0 - l - r) * fw, h: (1.0 - t - b) * fh }
    }
}

/// RGBA の画像(合成の途中と結果)
#[derive(Debug, Clone, PartialEq)]
pub struct Canvas {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

/// 元の画像の切り抜き(画素)
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Rect {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

impl Canvas {
    pub fn new(width: u32, height: u32, color: [u8; 4]) -> Canvas {
        let mut rgba = vec![0u8; (width * height * 4) as usize];
        for px in rgba.chunks_exact_mut(4) {
            px.copy_from_slice(&color);
        }
        Canvas { width, height, rgba }
    }

    /// 画像を、縦横比を保ったまま全体を覆うように描く(はみ出す分は切る). 背景画像に使う
    pub fn draw_cover(&mut self, f: &Frame) {
        let crop = cover_crop(f.width, f.height, self.width, self.height);
        self.draw(f, crop, 0, 0, self.width, self.height);
    }

    /// 元の画像の crop の部分を、矩形 (x, y, w, h) に拡大縮小して描く. 外にはみ出す分は描かない
    pub fn draw(&mut self, f: &Frame, crop: Rect, x: i32, y: i32, w: u32, h: u32) {
        self.draw_src(
            Src { width: f.width, height: f.height, rgba: std::borrow::Cow::Borrowed(&f.rgba[..]) },
            crop,
            x,
            y,
            w,
            h,
        );
    }

    /// draw に回転を足したもの. 枠 (x, y, w, h) の中心を軸に、rotation 度だけ時計回りに回して描く
    #[allow(clippy::too_many_arguments)]
    pub fn draw_rotated(&mut self, f: &Frame, crop: Rect, x: i32, y: i32, w: u32, h: u32, rotation: f32) {
        let deg = if rotation.is_finite() { rotation.rem_euclid(360.0) } else { 0.0 };
        if !(0.01..=359.99).contains(&deg) {
            return self.draw(f, crop, x, y, w, h);
        }
        let src = Src { width: f.width, height: f.height, rgba: std::borrow::Cow::Borrowed(&f.rgba[..]) };
        let Some((src, crop)) = shrink(src, crop, w, h) else { return };
        let (hw, hh) = (w as f32 / 2.0, h as f32 / 2.0);
        let (cx, cy) = (x as f32 + hw, y as f32 + hh);
        let (s, c) = deg.to_radians().sin_cos();
        // 回した枠を囲む範囲だけを調べる
        let (ex, ey) = (hw * c.abs() + hh * s.abs(), hw * s.abs() + hh * c.abs());
        let x0 = ((cx - ex).floor() as i32).max(0);
        let x1 = ((cx + ex).ceil() as i32).min(self.width as i32);
        let y0 = ((cy - ey).floor() as i32).max(0);
        let y1 = ((cy + ey).ceil() as i32).min(self.height as i32);
        let (sx, sy) = (crop.w / w as f32, crop.h / h as f32);
        let (sw, shh) = (src.width as usize, src.height as usize);
        let at = |px: usize, py: usize, ch: usize| src.rgba[(py * sw + px) * 4 + ch] as f32;
        for oy in y0..y1 {
            for ox in x0..x1 {
                // 出力の画素の中心を、枠の中の位置に戻す(逆に回す)
                let (dx, dy) = (ox as f32 + 0.5 - cx, oy as f32 + 0.5 - cy);
                let (lx, ly) = (dx * c + dy * s + hw, -dx * s + dy * c + hh);
                if lx < 0.0 || ly < 0.0 || lx >= w as f32 || ly >= h as f32 {
                    continue;
                }
                let px = (crop.x + lx * sx - 0.5).clamp(0.0, (sw - 1) as f32);
                let py = (crop.y + ly * sy - 0.5).clamp(0.0, (shh - 1) as f32);
                let (ix, iy) = (px.floor() as usize, py.floor() as usize);
                let (jx, jy) = ((ix + 1).min(sw - 1), (iy + 1).min(shh - 1));
                let (fx, fy) = (px - ix as f32, py - iy as f32);
                let i = ((oy as u32 * self.width + ox as u32) * 4) as usize;
                for ch in 0..4 {
                    let a = at(ix, iy, ch) * (1.0 - fx) + at(jx, iy, ch) * fx;
                    let b = at(ix, jy, ch) * (1.0 - fx) + at(jx, jy, ch) * fx;
                    self.rgba[i + ch] = (a * (1.0 - fy) + b * fy).round() as u8;
                }
            }
        }
    }

    fn draw_src(&mut self, src: Src, crop: Rect, x: i32, y: i32, w: u32, h: u32) {
        let Some((src, crop)) = shrink(src, crop, w, h) else { return };
        let (x0, x1) = (x.max(0), (x + w as i32).min(self.width as i32));
        let (y0, y1) = (y.max(0), (y + h as i32).min(self.height as i32));
        if x0 >= x1 || y0 >= y1 {
            return;
        }
        // 出力の画素の中心に対応する、元の画像の位置(固定小数点 8 ビット)
        let sx = crop.w / w as f32;
        let sy = crop.h / h as f32;
        let table = |d: i32, start: f32, scale: f32, max: u32| -> (usize, usize, u32) {
            let p = (start + (d as f32 + 0.5) * scale - 0.5).clamp(0.0, (max - 1) as f32);
            let i = p.floor() as u32;
            let fr = ((p - i as f32) * 256.0) as u32;
            (i as usize, (i + 1).min(max - 1) as usize, fr)
        };
        let xs: Vec<(usize, usize, u32)> = (x0..x1).map(|ox| table(ox - x, crop.x, sx, src.width)).collect();
        let sw = src.width as usize;
        for oy in y0..y1 {
            let (r0, r1, fy) = table(oy - y, crop.y, sy, src.height);
            let row0 = &src.rgba[r0 * sw * 4..(r0 + 1) * sw * 4];
            let row1 = &src.rgba[r1 * sw * 4..(r1 + 1) * sw * 4];
            let out = &mut self.rgba[((oy as u32 * self.width + x0 as u32) * 4) as usize..];
            for (i, &(c0, c1, fx)) in xs.iter().enumerate() {
                for ch in 0..4 {
                    let a = row0[c0 * 4 + ch] as u32 * (256 - fx) + row0[c1 * 4 + ch] as u32 * fx;
                    let b = row1[c0 * 4 + ch] as u32 * (256 - fx) + row1[c1 * 4 + ch] as u32 * fx;
                    out[i * 4 + ch] = ((a * (256 - fy) + b * fy) >> 16) as u8;
                }
            }
        }
    }

    /// 矩形を色で塗る. color の 4 番目は不透明度
    pub fn fill_rect(&mut self, x: i32, y: i32, w: u32, h: u32, color: [u8; 4]) {
        let (x0, x1) = (x.max(0) as usize, (x + w as i32).clamp(0, self.width as i32) as usize);
        if x0 >= x1 {
            return;
        }
        let stride = self.width as usize * 4;
        for oy in y.max(0)..(y + h as i32).min(self.height as i32) {
            let row = &mut self.rgba[oy as usize * stride..][x0 * 4..x1 * 4];
            for px in row.chunks_exact_mut(4) {
                mix(px, &color[..3], color[3] as u32);
            }
        }
    }

    /// 8 ビットの不透明度の型(文字など)を、色で塗る. (x, y) は型の左上
    pub fn fill_mask(&mut self, mask: &[u8], mw: u32, mh: u32, x: i32, y: i32, color: [u8; 3]) {
        for my in 0..mh as i32 {
            let oy = y + my;
            if oy < 0 || oy >= self.height as i32 {
                continue;
            }
            for mx in 0..mw as i32 {
                let ox = x + mx;
                if ox < 0 || ox >= self.width as i32 {
                    continue;
                }
                let a = mask[(my as u32 * mw + mx as u32) as usize] as u32;
                if a == 0 {
                    continue;
                }
                let i = ((oy as u32 * self.width + ox as u32) * 4) as usize;
                mix(&mut self.rgba[i..i + 3], &color, a);
            }
        }
    }

    /// 透過のある画像(重ねる要素)を、左上 (x, y) にそのままの大きさで重ねる. alpha は全体に掛ける不透明度
    pub fn draw_sprite(&mut self, s: &Canvas, x: i32, y: i32, alpha: u8) {
        let (x0, x1) = (x.max(0), (x + s.width as i32).min(self.width as i32));
        let (y0, y1) = (y.max(0), (y + s.height as i32).min(self.height as i32));
        if x0 >= x1 || y0 >= y1 || alpha == 0 {
            return;
        }
        let stride = self.width as usize * 4;
        let sstride = s.width as usize * 4;
        for oy in y0..y1 {
            let row = &mut self.rgba[oy as usize * stride..][x0 as usize * 4..x1 as usize * 4];
            let src = &s.rgba[(oy - y) as usize * sstride..][(x0 - x) as usize * 4..(x1 - x) as usize * 4];
            for (d, p) in row.chunks_exact_mut(4).zip(src.chunks_exact(4)) {
                let a = p[3] as u32 * alpha as u32 / 255;
                if a > 0 {
                    mix(d, &p[..3], a);
                }
            }
        }
    }

    /// 別の合成と混ぜる(クロスフェード). t = 0 で self のまま、1 で other. 大きさが違えば other に合わせる
    pub fn blend(&mut self, other: &Canvas, t: f32) {
        if (self.width, self.height) != (other.width, other.height) {
            *self = other.resized(self.width, self.height);
            return;
        }
        let k = (t.clamp(0.0, 1.0) * 256.0) as u32;
        for (a, b) in self.rgba.iter_mut().zip(other.rgba.iter()) {
            *a = ((*a as u32 * (256 - k) + *b as u32 * k) >> 8) as u8;
        }
    }

    /// 縮小・拡大した複製(送り先ごとの解像度に合わせる). 縦横比が違うときは全体を引き伸ばす
    pub fn resized(&self, width: u32, height: u32) -> Canvas {
        if (width, height) == (self.width, self.height) {
            return self.clone();
        }
        // 自分の画像をそのまま元にする(複製しない)
        let src = Src { width: self.width, height: self.height, rgba: std::borrow::Cow::Borrowed(&self.rgba[..]) };
        let mut c = Canvas::new(width, height, [0, 0, 0, 255]);
        c.draw_src(src, Rect { x: 0.0, y: 0.0, w: self.width as f32, h: self.height as f32 }, 0, 0, width, height);
        c
    }
}

struct Src<'a> {
    width: u32,
    height: u32,
    rgba: std::borrow::Cow<'a, [u8]>,
}

/// 描く前の確かめと縮小: 大きさの合わない画像は描かない(範囲の外を読まないように).
/// (w, h) に縮める量が大きいときは、先に半分ずつ縮める
fn shrink(src: Src, crop: Rect, w: u32, h: u32) -> Option<(Src, Rect)> {
    let size = src.width as usize * src.height as usize * 4;
    if w == 0 || h == 0 || src.width == 0 || src.height == 0 || !(crop.w > 0.0 && crop.h > 0.0) || src.rgba.len() < size
    {
        return None;
    }
    let (mut src, mut crop) = (src, crop);
    while crop.w >= 2.0 * w as f32 && crop.h >= 2.0 * h as f32 && src.width >= 2 && src.height >= 2 {
        src = halve(&src);
        crop = Rect { x: crop.x / 2.0, y: crop.y / 2.0, w: crop.w / 2.0, h: crop.h / 2.0 };
    }
    Some((src, crop))
}

/// 2×2 の平均で半分の大きさにする
fn halve(s: &Src) -> Src<'static> {
    let (w, h) = (s.width / 2, s.height / 2);
    let sw = s.width as usize;
    let mut out = vec![0u8; (w * h * 4) as usize];
    for y in 0..h as usize {
        for x in 0..w as usize {
            for ch in 0..4 {
                let p = |yy: usize, xx: usize| s.rgba[(yy * sw + xx) * 4 + ch] as u32;
                let v = p(2 * y, 2 * x) + p(2 * y, 2 * x + 1) + p(2 * y + 1, 2 * x) + p(2 * y + 1, 2 * x + 1);
                out[(y * w as usize + x) * 4 + ch] = ((v + 2) / 4) as u8;
            }
        }
    }
    Src { width: w, height: h, rgba: std::borrow::Cow::Owned(out) }
}

/// 縦横比を保って (w, h) の枠を覆うための、元の画像の切り抜き
pub fn cover_crop(sw: u32, sh: u32, w: u32, h: u32) -> Rect {
    let (sw, sh, w, h) = (sw as f32, sh as f32, w.max(1) as f32, h.max(1) as f32);
    if sw / sh > w / h {
        let cw = sh * w / h;
        Rect { x: (sw - cw) / 2.0, y: 0.0, w: cw, h: sh }
    } else {
        let ch = sw * h / w;
        Rect { x: 0.0, y: (sh - ch) / 2.0, w: sw, h: ch }
    }
}

/// 縦横比を保って枠 (x, y, w, h) に収めた矩形(中央寄せ)
pub fn contain(sw: u32, sh: u32, x: i32, y: i32, w: u32, h: u32) -> (i32, i32, u32, u32) {
    if sw == 0 || sh == 0 {
        return (x, y, w, h);
    }
    let s = (w as f64 / sw as f64).min(h as f64 / sh as f64);
    let (lw, lh) = ((sw as f64 * s).round() as u32, (sh as f64 * s).round() as u32);
    (x + (w as i32 - lw as i32) / 2, y + (h as i32 - lh as i32) / 2, lw, lh)
}

/// 画素の色(RGB)を、不透明度 a(0〜255)の色と混ぜる
#[inline]
fn mix(dst: &mut [u8], color: &[u8], a: u32) {
    for (d, &c) in dst.iter_mut().zip(color) {
        *d = ((c as u32 * a + *d as u32 * (255 - a)) / 255) as u8;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    fn solid(w: u32, h: u32, c: [u8; 4]) -> Frame {
        Frame { width: w, height: h, rgba: Arc::new(c.repeat((w * h) as usize)), seq: 1 }
    }

    #[test]
    fn draws_scaled_and_clipped() {
        let mut c = Canvas::new(8, 4, [0, 0, 0, 255]);
        let red = solid(2, 2, [255, 0, 0, 255]);
        c.draw(&red, Rect { x: 0.0, y: 0.0, w: 2.0, h: 2.0 }, 6, 2, 4, 4);
        assert_eq!(&c.rgba[(2 * 8 + 6) * 4..(2 * 8 + 7) * 4], &[255, 0, 0, 255]);
        assert_eq!(&c.rgba[0..4], &[0, 0, 0, 255]);
    }

    #[test]
    fn downscale_averages() {
        // 白黒の縞(1 画素ごと)を 1/4 に縮めると灰色になる(ちらつかない)
        let mut rgba = vec![];
        for _y in 0..8 {
            for x in 0..8 {
                let v = if x % 2 == 0 { 255 } else { 0 };
                rgba.extend_from_slice(&[v, v, v, 255]);
            }
        }
        let f = Frame { width: 8, height: 8, rgba: Arc::new(rgba), seq: 1 };
        let mut c = Canvas::new(2, 2, [0, 0, 0, 255]);
        c.draw(&f, Rect { x: 0.0, y: 0.0, w: 8.0, h: 8.0 }, 0, 0, 2, 2);
        assert!((120..=135).contains(&c.rgba[0]), "{}", c.rgba[0]);
    }

    #[test]
    fn blend_and_cover() {
        let mut a = Canvas::new(2, 1, [0, 0, 0, 255]);
        let b = Canvas::new(2, 1, [200, 100, 0, 255]);
        a.blend(&b, 0.5);
        assert_eq!(&a.rgba[0..4], &[100, 50, 0, 255]);
        let mut c = Canvas::new(2, 1, [0, 0, 0, 255]);
        c.blend(&b, 1.0);
        assert_eq!(c.rgba, b.rgba);
        let r = cover_crop(1920, 1080, 100, 100);
        assert_eq!((r.x, r.w, r.h), (420.0, 1080.0, 1080.0));
        assert_eq!(contain(1920, 1080, 0, 0, 100, 100), (0, 22, 100, 56));
    }

    #[test]
    fn rotate_and_crop() {
        // 左半分が赤、右半分が青の画像を 180 度回すと、左右が入れ替わる
        let mut rgba = vec![];
        for _y in 0..4 {
            for x in 0..4 {
                rgba.extend_from_slice(if x < 2 { &[255, 0, 0, 255] } else { &[0, 0, 255, 255] });
            }
        }
        let f = Frame { width: 4, height: 4, rgba: Arc::new(rgba), seq: 1 };
        let full = Rect { x: 0.0, y: 0.0, w: 4.0, h: 4.0 };
        let mut c = Canvas::new(8, 8, [0, 0, 0, 255]);
        c.draw_rotated(&f, full, 0, 0, 8, 8, 180.0);
        assert_eq!(&c.rgba[(4 * 8) * 4..(4 * 8) * 4 + 3], &[0, 0, 255]);
        assert_eq!(&c.rgba[(4 * 8 + 7) * 4..(4 * 8 + 7) * 4 + 3], &[255, 0, 0]);
        // 90 度回すと、横長の枠は縦長に描かれる(枠の外の左右の端は背景のまま)
        let mut c = Canvas::new(8, 8, [0, 0, 0, 255]);
        c.draw_rotated(&f, full, 0, 2, 8, 4, 90.0);
        assert_eq!(&c.rgba[(4 * 8) * 4..(4 * 8) * 4 + 3], &[0, 0, 0]);
        assert_ne!(&c.rgba[4 * 4..4 * 4 + 3], &[0, 0, 0]);
        // 切り抜き: 左を 50% 切ると青だけ. 切りすぎは 95% までに抑える
        let l =
            Layer { source: String::new(), x: 0, y: 0, w: 4, h: 4, z: 0, crop: [0.5, 0.0, 0.0, 0.0], rotation: 0.0 };
        assert_eq!(l.crop_rect(4, 4), Rect { x: 2.0, y: 0.0, w: 2.0, h: 4.0 });
        let l = Layer { crop: [0.9, 0.0, 0.9, f32::NAN], ..l };
        let r = l.crop_rect(100, 100);
        assert!((r.w - 5.0).abs() < 1e-3 && r.h == 100.0);
    }
}
