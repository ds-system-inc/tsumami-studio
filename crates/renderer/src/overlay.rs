//! 配信の映像に重ねる要素(テロップ・画像・時計とタイマー).
//!
//! 要素ごとに見た目の画像(スプライト. 透過あり)を作って覚えておき、毎フレームは不透明度を掛けて重ねるだけにする.
//! 内容・合成の大きさ・時計の文字が変わったときだけ作り直す(時計は 1 秒ごと).
//! 表示・非表示を切り替えると、指定の長さでフェードする.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::Frame;
use crate::compose::{Canvas, Rect};
use crate::text::LabelPainter;

/// 重ねる要素の中身
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum OverlayContent {
    /// テロップ(1〜2 行. 2 行目は小さめ)
    Text {
        #[serde(default)]
        line1: String,
        #[serde(default)]
        line2: String,
    },
    /// 画像(PNG は透過を使う・JPEG). データフォルダに複製したパス
    Image {
        #[serde(default)]
        path: String,
    },
    /// 時計(今の時刻)か、タイマー(配信の経過時間)
    Clock {
        #[serde(default)]
        timer: bool,
    },
}

fn yes() -> bool {
    true
}
fn one() -> f32 {
    1.0
}
fn default_x() -> f32 {
    0.05
}
fn default_y() -> f32 {
    0.75
}
fn default_size() -> f32 {
    0.055
}
fn white() -> [u8; 3] {
    [255, 255, 255]
}
fn default_band() -> [u8; 4] {
    [0, 0, 0, 170]
}

/// シーンに重ねる 1 つの要素
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Overlay {
    /// 設定の中で一意な ID(フェードの状態・作った画像の対応に使う)
    #[serde(default)]
    pub id: String,
    #[serde(default = "yes")]
    pub visible: bool,
    #[serde(flatten)]
    pub content: OverlayContent,
    /// 左上の位置(合成の幅・高さに対する割合)
    #[serde(default = "default_x")]
    pub x: f32,
    #[serde(default = "default_y")]
    pub y: f32,
    /// 大きさ. 文字: 1 行目の文字の高さ(合成の高さに対する割合). 画像: 幅(合成の幅に対する割合)
    #[serde(default = "default_size")]
    pub size: f32,
    /// 不透明度(0〜1)
    #[serde(default = "one")]
    pub opacity: f32,
    /// 文字の色
    #[serde(default = "white")]
    pub color: [u8; 3],
    /// 文字の後ろに帯を敷くか
    #[serde(default = "yes")]
    pub band: bool,
    /// 帯の色(4 番目は不透明度)
    #[serde(default = "default_band")]
    pub band_color: [u8; 4],
}

impl Overlay {
    pub fn new(id: &str, content: OverlayContent) -> Overlay {
        Overlay {
            id: id.into(),
            visible: true,
            content,
            x: default_x(),
            y: default_y(),
            size: default_size(),
            opacity: 1.0,
            color: white(),
            band: true,
            band_color: default_band(),
        }
    }
}

/// タイマーの文字(1 時間未満は `MM:SS`、それ以上は `H:MM:SS`)
pub fn format_elapsed(d: Duration) -> String {
    let s = d.as_secs();
    if s >= 3600 {
        format!("{}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60)
    } else {
        format!("{:02}:{:02}", s / 60, s % 60)
    }
}

/// 表示・非表示のフェードの進み具合(0 = 見えない、1 = 見える)
#[derive(Debug, Clone, Copy)]
pub struct Fade {
    pub value: f32,
    at: Instant,
}

/// この間更新されなかったフェード(ほかのシーンの要素)は、続きからではなく今の状態に合わせる
const STALE: Duration = Duration::from_secs(1);

impl Fade {
    pub fn new(target: f32, now: Instant) -> Fade {
        Fade { value: target, at: now }
    }

    /// target に向けて、全体で dur かかる速さで進める
    pub fn step(&mut self, target: f32, now: Instant, dur: Duration) -> f32 {
        let dt = now.saturating_duration_since(self.at);
        self.at = now;
        if dur.is_zero() || dt > STALE {
            self.value = target;
        } else {
            let d = dt.as_secs_f32() / dur.as_secs_f32();
            self.value = if target > self.value { (self.value + d).min(target) } else { (self.value - d).max(target) };
        }
        self.value
    }
}

/// 画像のファイル(パスごとに 1 回だけ読む. 読めなければ None)
#[derive(Default)]
pub struct ImageCache(HashMap<String, Option<Frame>>);

impl ImageCache {
    pub fn get(&mut self, path: &str) -> Option<&Frame> {
        if path.is_empty() {
            return None;
        }
        if self.0.len() > 64 {
            self.0.clear();
        }
        self.0
            .entry(path.to_string())
            .or_insert_with(|| match crate::load_image(std::path::Path::new(path)) {
                Ok(f) => Some(f),
                Err(e) => {
                    tracing::warn!("画像を読めません: {path}: {e:#}");
                    None
                }
            })
            .as_ref()
    }
}

/// 作った画像が今の設定のものかを見分ける
#[derive(PartialEq)]
struct SpriteKey {
    overlay: Overlay,
    width: u32,
    height: u32,
    text: String,
}

/// 重ねる要素を描く. 要素ごとの画像とフェードの状態を覚えておく
#[derive(Default)]
pub struct OverlayPainter {
    sprites: HashMap<String, (SpriteKey, Option<Canvas>)>,
    fades: HashMap<String, Fade>,
    images: ImageCache,
    /// 画像を作り直した回数(テスト用)
    pub rebuilt: u64,
}

/// 時計とタイマーの文字
pub struct OverlayClock<'a> {
    /// 今の時刻(`12:34:56`)
    pub time: &'a str,
    /// 配信の経過時間
    pub elapsed: Duration,
}

impl OverlayPainter {
    /// 要素を c に重ねる. fade は表示・非表示を切り替えるときのフェードの長さ
    pub fn draw(
        &mut self,
        c: &mut Canvas,
        overlays: &[Overlay],
        clock: &OverlayClock,
        painter: &mut LabelPainter,
        now: Instant,
        fade: Duration,
    ) -> Vec<(String, [i32; 4])> {
        let mut drawn = vec![];
        if self.sprites.len() > 128 {
            self.sprites.clear();
            self.fades.clear();
        }
        for o in overlays {
            let target = if o.visible { 1.0 } else { 0.0 };
            let f = self.fades.entry(o.id.clone()).or_insert_with(|| Fade::new(target, now)).step(target, now, fade);
            let alpha = (f * o.opacity.clamp(0.0, 1.0) * 255.0).round() as u32;
            if alpha == 0 {
                continue;
            }
            let text = match &o.content {
                OverlayContent::Clock { timer: true } => format_elapsed(clock.elapsed),
                OverlayContent::Clock { timer: false } => clock.time.to_string(),
                _ => String::new(),
            };
            // 位置・不透明度・表示は重ねるときに使うので、作り直しの判断には使わない
            let key = SpriteKey {
                overlay: Overlay { visible: true, opacity: 1.0, x: 0.0, y: 0.0, ..o.clone() },
                width: c.width,
                height: c.height,
                text,
            };
            let fresh = self.sprites.get(&o.id).is_some_and(|(k, _)| *k == key);
            if !fresh {
                let s = self.build(&key, painter);
                self.rebuilt += 1;
                self.sprites.insert(o.id.clone(), (key, s));
            }
            if let Some((_, Some(s))) = self.sprites.get(&o.id) {
                let x = (o.x * c.width as f32).round() as i32;
                let y = (o.y * c.height as f32).round() as i32;
                c.draw_sprite(s, x, y, alpha.min(255) as u8);
                drawn.push((o.id.clone(), [x, y, s.width as i32, s.height as i32]));
            }
        }
        drawn
    }

    fn build(&mut self, k: &SpriteKey, painter: &mut LabelPainter) -> Option<Canvas> {
        let o = &k.overlay;
        match &o.content {
            OverlayContent::Text { line1, line2 } => text_sprite(o, &[line1, line2], k.height, painter),
            OverlayContent::Clock { .. } => text_sprite(o, &[&k.text], k.height, painter),
            OverlayContent::Image { path } => {
                let f = self.images.get(path)?;
                let w = (o.size.clamp(0.0, 1.0) * k.width as f32).round() as u32;
                let h = (w as f64 * f.height as f64 / f.width.max(1) as f64).round() as u32;
                if w == 0 || h == 0 {
                    return None;
                }
                let mut s = Canvas::new(w, h, [0, 0, 0, 0]);
                s.draw(f, Rect { x: 0.0, y: 0.0, w: f.width as f32, h: f.height as f32 }, 0, 0, w, h);
                Some(s)
            }
        }
    }
}

/// 文字の画像(帯 + 1〜2 行). 2 行目は 1 行目の 65% の大きさ
fn text_sprite(o: &Overlay, lines: &[&String], height: u32, painter: &mut LabelPainter) -> Option<Canvas> {
    let px1 = (o.size.clamp(0.005, 0.5) * height as f32).round().max(8.0) as u32;
    let mut masks = vec![];
    for (i, l) in lines.iter().enumerate().filter(|(_, l)| !l.is_empty()) {
        let px = if i == 0 { px1 } else { (px1 * 65 / 100).max(8) };
        masks.push(painter.mask(l, px)?);
    }
    if masks.is_empty() {
        return None;
    }
    let (pad_x, pad_y, gap) = (px1 * 2 / 5, px1 / 4, px1 / 8);
    let w = masks.iter().map(|m| m.0).max().unwrap_or(0) + pad_x * 2;
    let h = masks.iter().map(|m| m.1).sum::<u32>() + gap * (masks.len() as u32 - 1) + pad_y * 2;
    let mut s = Canvas::new(w, h, if o.band { o.band_color } else { [0, 0, 0, 0] });
    let mut y = pad_y;
    for (mw, mh, a) in &masks {
        over_mask(&mut s, a, *mw, *mh, pad_x, y, o.color);
        y += mh + gap;
    }
    Some(s)
}

/// 透過のある画像に、文字の型(不透明度)を色で重ねる(ふつうのアルファ合成)
fn over_mask(s: &mut Canvas, mask: &[u8], mw: u32, mh: u32, x: u32, y: u32, color: [u8; 3]) {
    for my in 0..mh {
        for mx in 0..mw {
            let (ox, oy) = (x + mx, y + my);
            let sa = mask[(my * mw + mx) as usize] as f32 / 255.0;
            if sa == 0.0 || ox >= s.width || oy >= s.height {
                continue;
            }
            let i = ((oy * s.width + ox) * 4) as usize;
            let px = &mut s.rgba[i..i + 4];
            let da = px[3] as f32 / 255.0;
            let oa = sa + da * (1.0 - sa);
            for ch in 0..3 {
                let v = (color[ch] as f32 * sa + px[ch] as f32 * da * (1.0 - sa)) / oa;
                px[ch] = v.round() as u8;
            }
            px[3] = (oa * 255.0).round() as u8;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const CLOCK: OverlayClock = OverlayClock { time: "12:34:56", elapsed: Duration::from_secs(65) };

    fn at(c: &Canvas, x: u32, y: u32) -> [u8; 4] {
        let i = ((y * c.width + x) * 4) as usize;
        c.rgba[i..i + 4].try_into().unwrap()
    }

    #[test]
    fn fade_moves_toward_target() {
        let t = Instant::now();
        let d = Duration::from_millis(300);
        let mut f = Fade::new(0.0, t);
        assert!((f.step(1.0, t + Duration::from_millis(150), d) - 0.5).abs() < 0.01);
        assert_eq!(f.step(1.0, t + Duration::from_millis(400), d), 1.0);
        assert!((f.step(0.0, t + Duration::from_millis(475), d) - 0.75).abs() < 0.01);
        // 長く更新されなかったら(ほかのシーンにいた間)、今の状態に合わせる
        assert_eq!(f.step(1.0, t + Duration::from_secs(5), d), 1.0);
        assert_eq!(format_elapsed(Duration::from_secs(65)), "01:05");
        assert_eq!(format_elapsed(Duration::from_secs(3725)), "1:02:05");
    }

    /// 透過のある画像を、位置・大きさ・不透明度に従って重ねる
    #[test]
    fn image_with_alpha() {
        let dir = std::env::temp_dir().join(format!("tsumami-overlay-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("logo.png");
        // 左半分は不透明な赤、右半分は透明
        let mut img = image::RgbaImage::new(4, 2);
        for (x, _, p) in img.enumerate_pixels_mut() {
            *p = if x < 2 { image::Rgba([255, 0, 0, 255]) } else { image::Rgba([255, 0, 0, 0]) };
        }
        img.save(&path).unwrap();
        let mut o = Overlay::new("i", OverlayContent::Image { path: path.display().to_string() });
        (o.x, o.y, o.size) = (0.5, 0.5, 0.5);
        let mut p = OverlayPainter::default();
        let mut lp = LabelPainter::new();
        let t = Instant::now();
        let mut c = Canvas::new(64, 32, [0, 0, 255, 255]);
        p.draw(&mut c, std::slice::from_ref(&o), &CLOCK, &mut lp, t, Duration::ZERO);
        // (32, 16) から幅 32・高さ 16. 左の部分は赤、右の部分は背景のまま、外も背景のまま
        assert_eq!(at(&c, 36, 20), [255, 0, 0, 255]);
        assert_eq!(at(&c, 60, 20), [0, 0, 255, 255]);
        assert_eq!(at(&c, 10, 5), [0, 0, 255, 255]);
        // 不透明度 50%
        o.opacity = 0.5;
        let mut c = Canvas::new(64, 32, [0, 0, 255, 255]);
        p.draw(&mut c, std::slice::from_ref(&o), &CLOCK, &mut lp, t, Duration::ZERO);
        let v = at(&c, 36, 20);
        assert!((126..=129).contains(&v[0]) && (126..=129).contains(&v[2]), "{v:?}");
        // 不透明度だけ変えても作り直さない
        assert_eq!(p.rebuilt, 1);
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// テロップの帯の位置と、表示を切り替えたときのフェード
    #[test]
    fn text_position_and_fade() {
        let mut lp = LabelPainter::new();
        if !lp.has_font() {
            eprintln!("フォントがないので飛ばします");
            return;
        }
        let mut o = Overlay::new("t", OverlayContent::Text { line1: "テロップ".into(), line2: "2 行目".into() });
        (o.x, o.y, o.size) = (0.1, 0.5, 0.1);
        o.band_color = [0, 255, 0, 255];
        let mut p = OverlayPainter::default();
        let t = Instant::now();
        let fade = Duration::from_millis(300);
        let bg = [0, 0, 0, 255];
        let mut c = Canvas::new(400, 200, bg);
        p.draw(&mut c, std::slice::from_ref(&o), &CLOCK, &mut lp, t, fade);
        // 帯の左上は (40, 100). 内側の余白は帯の色、外は背景のまま
        assert_eq!(at(&c, 41, 101), [0, 255, 0, 255]);
        assert_eq!(at(&c, 38, 101), bg);
        assert_eq!(at(&c, 41, 98), bg);
        // 2 行なので、1 行目の文字(20 画素)の 2 倍ほどの高さ
        let band_h = (100..200).take_while(|y| at(&c, 41, *y) == [0, 255, 0, 255]).count();
        assert!((38..=60).contains(&band_h), "{band_h}");
        // 文字は白
        let white = (40..300).flat_map(|x| (100..140).map(move |y| (x, y))).any(|(x, y)| at(&c, x, y)[0] > 200);
        assert!(white);

        // 隠すと 150ms で半分、300ms で消える
        o.visible = false;
        let mut c = Canvas::new(400, 200, bg);
        p.draw(&mut c, std::slice::from_ref(&o), &CLOCK, &mut lp, t + Duration::from_millis(150), fade);
        let g = at(&c, 41, 101)[1];
        assert!((120..=135).contains(&g), "{g}");
        let mut c = Canvas::new(400, 200, bg);
        p.draw(&mut c, std::slice::from_ref(&o), &CLOCK, &mut lp, t + Duration::from_millis(300), fade);
        assert_eq!(at(&c, 41, 101), bg);
        // 内容が変わらなければ文字を描き直さない
        assert_eq!(p.rebuilt, 1);
    }

    /// 時計は文字が変わったとき(1 秒ごと)だけ描き直す
    #[test]
    fn clock_rebuilds_when_text_changes() {
        let mut lp = LabelPainter::new();
        if !lp.has_font() {
            return;
        }
        let o = Overlay::new("c", OverlayContent::Clock { timer: true });
        let mut p = OverlayPainter::default();
        let t = Instant::now();
        for ms in [0u64, 300, 600, 900, 1200] {
            let clock = OverlayClock { time: "", elapsed: Duration::from_millis(ms) };
            let mut c = Canvas::new(320, 180, [0, 0, 0, 255]);
            p.draw(&mut c, std::slice::from_ref(&o), &clock, &mut lp, t, Duration::ZERO);
        }
        assert_eq!(p.rebuilt, 2);
    }
}
