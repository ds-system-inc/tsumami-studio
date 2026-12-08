//! 配信の映像に名前のラベルを描く. フォントは OS に入っているもの(日本語を含むもの)を探して使う.
//! 見つからなければラベルは描かない.

use std::collections::HashMap;

use ab_glyph::{Font, FontVec, PxScale, ScaleFont};

use crate::compose::Canvas;

/// 探すフォント(先にあるものを使う). `TSUMAMI_FONT` で指定もできる
const CANDIDATES: &[&str] = &[
    // macOS
    "/System/Library/Fonts/ヒラギノ角ゴシック W6.ttc",
    "/System/Library/Fonts/ヒラギノ角ゴシック W3.ttc",
    "/System/Library/Fonts/Hiragino Sans GB.ttc",
    "/System/Library/Fonts/Helvetica.ttc",
    // Linux
    "/usr/share/fonts/opentype/noto/NotoSansCJK-Bold.ttc",
    "/usr/share/fonts/opentype/noto/NotoSansCJK-Regular.ttc",
    "/usr/share/fonts/noto-cjk/NotoSansCJK-Regular.ttc",
    "/usr/share/fonts/google-noto-cjk/NotoSansCJK-Regular.ttc",
    "/usr/share/fonts/truetype/dejavu/DejaVuSans-Bold.ttf",
    "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf",
    // Windows
    "C:\\Windows\\Fonts\\YuGothB.ttc",
    "C:\\Windows\\Fonts\\meiryob.ttc",
    "C:\\Windows\\Fonts\\meiryo.ttc",
    "C:\\Windows\\Fonts\\msgothic.ttc",
    "C:\\Windows\\Fonts\\segoeui.ttf",
];

/// 文字の型(不透明度)
struct Mask {
    w: u32,
    h: u32,
    a: Vec<u8>,
}

/// ラベルを描く. 描いた文字の型は覚えておく
pub struct LabelPainter {
    font: Option<FontVec>,
    cache: HashMap<(String, u32), Mask>,
}

impl Default for LabelPainter {
    fn default() -> Self {
        Self::new()
    }
}

impl LabelPainter {
    pub fn new() -> LabelPainter {
        let env = std::env::var("TSUMAMI_FONT").ok();
        let font = env.iter().map(String::as_str).chain(CANDIDATES.iter().copied()).find_map(|p| {
            let data = std::fs::read(p).ok()?;
            let f = FontVec::try_from_vec_and_index(data, 0).ok()?;
            tracing::debug!("配信のラベルのフォント: {p}");
            Some(f)
        });
        if font.is_none() {
            tracing::warn!("配信のラベルに使えるフォントが見つかりません(ラベルは描きません)");
        }
        LabelPainter { font, cache: HashMap::new() }
    }

    /// フォントが見つかったか
    pub fn has_font(&self) -> bool {
        self.font.is_some()
    }

    /// 文字の型(幅・高さ・不透明度). フォントがなければ None
    pub(crate) fn mask(&mut self, text: &str, px: u32) -> Option<(u32, u32, Vec<u8>)> {
        self.cached(text, px).map(|m| (m.w, m.h, m.a.clone()))
    }

    fn cached(&mut self, text: &str, px: u32) -> Option<&Mask> {
        let font = self.font.as_ref()?;
        let key = (text.to_string(), px);
        if !self.cache.contains_key(&key) {
            if self.cache.len() > 256 {
                self.cache.clear();
            }
            let sf = font.as_scaled(PxScale::from(px as f32));
            let mut glyphs = vec![];
            let mut x = 0.0f32;
            let mut prev = None;
            for ch in text.chars() {
                let id = sf.glyph_id(ch);
                if let Some(p) = prev {
                    x += sf.kern(p, id);
                }
                glyphs.push(id.with_scale_and_position(sf.scale(), ab_glyph::point(x, sf.ascent())));
                x += sf.h_advance(id);
                prev = Some(id);
            }
            let (w, h) = (x.ceil().max(1.0) as u32, (sf.ascent() - sf.descent()).ceil().max(1.0) as u32);
            let mut a = vec![0u8; (w * h) as usize];
            for g in glyphs {
                let Some(o) = font.outline_glyph(g) else { continue };
                let b = o.px_bounds();
                o.draw(|gx, gy, c| {
                    let (px, py) = (b.min.x as i32 + gx as i32, b.min.y as i32 + gy as i32);
                    if px >= 0 && py >= 0 && (px as u32) < w && (py as u32) < h {
                        let i = (py as u32 * w + px as u32) as usize;
                        a[i] = a[i].max((c * 255.0) as u8);
                    }
                });
            }
            self.cache.insert(key.clone(), Mask { w, h, a });
        }
        self.cache.get(&key)
    }

    /// 矩形の左下に、半透明の黒い帯と白い文字でラベルを描く. px は文字の大きさ
    pub fn draw(&mut self, c: &mut Canvas, text: &str, x: i32, bottom: i32, px: u32) {
        if text.is_empty() {
            return;
        }
        let pad = (px / 3).max(2) as i32;
        let Some(m) = self.cached(text, px) else { return };
        let (bx, by) = (x + pad, bottom - pad - m.h as i32 - pad);
        c.fill_rect(bx, by, m.w + pad as u32 * 2, m.h + pad as u32, [0, 0, 0, 160]);
        c.fill_mask(&m.a, m.w, m.h, bx + pad, by + pad / 2, [255, 255, 255]);
    }
}
