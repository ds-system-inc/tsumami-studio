//! 配信のシーン: 映像の入力元の配置(グリッド・話者・1 人・ピクチャーインピクチャー・自由)、背景、名前のラベル、重ねる要素.

use serde::{Deserialize, Serialize};

use crate::Frame;
use crate::compose::{Canvas, Layer, Rect, contain};
use crate::overlay::Overlay;
use crate::text::LabelPainter;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SceneLayout {
    /// 格子状に並べる
    #[default]
    Grid,
    /// 話している人を大きく、ほかを下に小さく
    Speaker,
    /// 1 人だけ
    Solo,
    /// 1 人を全体に、もう 1 人を右下に小さく
    Pip,
    /// 位置・大きさを指定する(layers)
    Custom,
}

fn default_color() -> [u8; 3] {
    [23, 25, 30]
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Background {
    #[serde(default = "default_color")]
    pub color: [u8; 3],
    /// 背景画像(PNG / JPEG)のパス. 空なら単色
    #[serde(default)]
    pub image: String,
}

impl Default for Background {
    fn default() -> Self {
        Background { color: default_color(), image: String::new() }
    }
}

fn yes() -> bool {
    true
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Scene {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub layout: SceneLayout,
    /// 使う入力元. 空ならすべて
    #[serde(default)]
    pub sources: Vec<String>,
    /// 1 人・ピクチャーインピクチャーで大きく出す入力元. 空なら話している人
    #[serde(default)]
    pub main: String,
    #[serde(default)]
    pub background: Background,
    /// 名前のラベルを出すか
    #[serde(default = "yes")]
    pub labels: bool,
    /// 自由な配置(Custom のとき)
    #[serde(default)]
    pub layers: Vec<Layer>,
    /// 重ねる要素(テロップ・画像・時計). 後ろのものほど手前
    #[serde(default)]
    pub overlays: Vec<Overlay>,
    /// このシーンに切り替えたときに一緒に呼び出すミキサーの設定(プリセットの名前. 空なら呼ばない)
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub mixer_preset: String,
}

impl Scene {
    pub fn new(id: &str, name: &str, layout: SceneLayout) -> Scene {
        Scene {
            id: id.into(),
            name: name.into(),
            layout,
            sources: vec![],
            main: String::new(),
            background: Background::default(),
            labels: true,
            layers: vec![],
            overlays: vec![],
            mixer_preset: String::new(),
        }
    }
}

/// 合成に使う入力元
pub struct SceneSource<'a> {
    pub key: &'a str,
    pub frame: &'a Frame,
    /// ラベルの文字(空なら出さない)
    pub label: &'a str,
}

/// 配置した 1 枚(出力画像の画素). 元の画像の crop の部分を、枠 (x, y, w, h) に描き、中心を軸に rotation 度回す
#[derive(Debug, Clone, PartialEq)]
pub struct Placement {
    pub source: String,
    pub x: i32,
    pub y: i32,
    pub w: u32,
    pub h: u32,
    pub z: i32,
    pub crop: Rect,
    pub rotation: f32,
}

fn full(f: &Frame) -> Rect {
    Rect { x: 0.0, y: 0.0, w: f.width as f32, h: f.height as f32 }
}

/// 枠に縦横比を保って収めた配置
fn fit(key: &str, f: &Frame, (x, y, w, h): (i32, i32, u32, u32), z: i32) -> Placement {
    let (x, y, w, h) = contain(f.width, f.height, x, y, w, h);
    Placement { source: key.into(), x, y, w, h, z, crop: full(f), rotation: 0.0 }
}

/// 格子状に並べる(枠のすき間は高さの 1/90)
fn grid(srcs: &[&SceneSource], (x, y, w, h): (i32, i32, u32, u32), z: i32) -> Vec<Placement> {
    let n = srcs.len() as u32;
    if n == 0 {
        return vec![];
    }
    let cols = (n as f64).sqrt().ceil() as u32;
    let rows = n.div_ceil(cols);
    let gap = (h / 90).max(1);
    let cw = (w.saturating_sub(gap * (cols + 1))) / cols;
    let ch = (h.saturating_sub(gap * (rows + 1))) / rows;
    srcs.iter()
        .enumerate()
        .map(|(i, s)| {
            let (c, r) = (i as u32 % cols, i as u32 / cols);
            // 最後の行が埋まらないときは中央に寄せる
            let in_row = if r == rows - 1 { n - r * cols } else { cols };
            let off = (cols - in_row) * (cw + gap) / 2;
            let cx = x + (gap + off + c * (cw + gap)) as i32;
            let cy = y + (gap + r * (ch + gap)) as i32;
            fit(s.key, s.frame, (cx, cy, cw, ch), z)
        })
        .collect()
}

/// シーンに従って入力元を配置する. speaker は話している人の入力元(わからなければ None)
pub fn place(scene: &Scene, all: &[SceneSource], speaker: Option<&str>, w: u32, h: u32) -> Vec<Placement> {
    let srcs: Vec<&SceneSource> =
        all.iter().filter(|s| scene.sources.is_empty() || scene.sources.iter().any(|k| k == s.key)).collect();
    if scene.layout == SceneLayout::Custom {
        return scene
            .layers
            .iter()
            .filter_map(|l| {
                let s = all.iter().find(|s| s.key == l.source)?;
                Some(Placement {
                    source: s.key.into(),
                    x: l.x,
                    y: l.y,
                    w: l.w,
                    h: l.h,
                    z: l.z,
                    crop: l.crop_rect(s.frame.width, s.frame.height),
                    rotation: l.rotation,
                })
            })
            .collect();
    }
    if srcs.is_empty() {
        return vec![];
    }
    let by_key = |k: &str| srcs.iter().position(|s| s.key == k);
    // 大きく出す入力元: 指定 → 話している人 → 最初
    let main = Some(scene.main.as_str())
        .filter(|m| !m.is_empty())
        .and_then(by_key)
        .or_else(|| speaker.and_then(by_key))
        .unwrap_or(0);
    let full = (0, 0, w, h);
    match scene.layout {
        SceneLayout::Grid | SceneLayout::Custom => grid(&srcs, full, 0),
        SceneLayout::Solo => vec![fit(srcs[main].key, srcs[main].frame, full, 0)],
        SceneLayout::Speaker => {
            // 話している人がわからないときは、最初の人を大きくする
            let main = speaker.and_then(by_key).unwrap_or(main);
            if srcs.len() == 1 {
                return vec![fit(srcs[main].key, srcs[main].frame, full, 0)];
            }
            let gap = (h / 90).max(1);
            let strip = h * 22 / 100;
            let mut v = vec![fit(srcs[main].key, srcs[main].frame, (0, gap as i32, w, h - strip - gap * 2), 0)];
            let others: Vec<&SceneSource> =
                srcs.iter().enumerate().filter(|(i, _)| *i != main).map(|(_, s)| *s).collect();
            let n = others.len() as u32;
            let cw = (strip * 16 / 9).min((w - gap * (n + 1)) / n);
            let x0 = (w - (cw * n + gap * (n - 1))) / 2;
            for (i, s) in others.iter().enumerate() {
                let cx = (x0 + i as u32 * (cw + gap)) as i32;
                v.push(fit(s.key, s.frame, (cx, (h - strip) as i32, cw, strip - gap), 1));
            }
            v
        }
        SceneLayout::Pip => {
            let mut v = vec![fit(srcs[main].key, srcs[main].frame, full, 0)];
            if let Some(s) = srcs.iter().enumerate().find(|(i, _)| *i != main).map(|(_, s)| s) {
                let (pw, ph) = (w * 28 / 100, h * 28 / 100);
                let m = (h * 4 / 100) as i32;
                let p = fit(s.key, s.frame, (w as i32 - pw as i32 - m, h as i32 - ph as i32 - m, pw, ph), 1);
                // 枠の右下に寄せる
                let (dx, dy) = (pw - p.w, ph - p.h);
                v.push(Placement { x: p.x + dx as i32 / 2, y: p.y + dy as i32 / 2, ..p });
            }
            v
        }
    }
}

/// シーンを 1 枚に合成する. background は背景画像(読み込み済み). 戻り値は合成と、描いた配置(奥から順)
pub fn compose_scene(
    scene: &Scene,
    all: &[SceneSource],
    speaker: Option<&str>,
    background: Option<&Frame>,
    painter: &mut LabelPainter,
    w: u32,
    h: u32,
) -> (Canvas, Vec<Placement>) {
    let [r, g, b] = scene.background.color;
    let mut c = Canvas::new(w, h, [r, g, b, 255]);
    if let Some(bg) = background {
        c.draw_cover(bg);
    }
    let mut ps = place(scene, all, speaker, w, h);
    ps.sort_by_key(|p| p.z);
    for p in &ps {
        let Some(s) = all.iter().find(|s| s.key == p.source) else { continue };
        c.draw_rotated(s.frame, p.crop, p.x, p.y, p.w, p.h, p.rotation);
        // 決まった配置で縮めて置いたものの周りに枠を描く(背景と区別しやすいように. 自由な配置では描かない)
        if p.z > 0 && scene.layout != SceneLayout::Custom {
            outline(&mut c, p);
        }
        if scene.labels {
            // 文字の大きさは枠の高さに合わせる(出力の高さの 1/40〜1/24)
            let px = (p.h / 14).clamp(h / 40, h / 24).max(10);
            painter.draw(&mut c, s.label, p.x, p.y + p.h as i32, px);
        }
    }
    (c, ps)
}

fn outline(c: &mut Canvas, p: &Placement) {
    let t = 2;
    let col = [255, 255, 255, 140];
    c.fill_rect(p.x - t, p.y - t, p.w + 2 * t as u32, t as u32, col);
    c.fill_rect(p.x - t, p.y + p.h as i32, p.w + 2 * t as u32, t as u32, col);
    c.fill_rect(p.x - t, p.y, t as u32, p.h, col);
    c.fill_rect(p.x + p.w as i32, p.y, t as u32, p.h, col);
}

/// 背景画像(PNG / JPEG)を読み込む
pub fn load_image(path: &std::path::Path) -> anyhow::Result<Frame> {
    let img = image::open(path)?.to_rgba8();
    let (width, height) = img.dimensions();
    Ok(Frame { width, height, rgba: std::sync::Arc::new(img.into_raw()), seq: 1 })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    fn frame(w: u32, h: u32) -> Frame {
        Frame { width: w, height: h, rgba: Arc::new(vec![255; (w * h * 4) as usize]), seq: 1 }
    }

    #[test]
    fn layouts() {
        let f = frame(640, 360);
        let all: Vec<SceneSource> =
            ["local:1", "peer:a:1", "peer:b:1"].iter().map(|k| SceneSource { key: k, frame: &f, label: k }).collect();
        let mut s = Scene::new("s", "s", SceneLayout::Grid);
        let p = place(&s, &all, None, 1280, 720);
        assert_eq!(p.len(), 3);
        // 2 列 2 行. 最後の行の 1 枚は中央
        assert!(p[2].x > 300 && p[2].y > 360, "{p:?}");

        s.layout = SceneLayout::Speaker;
        let p = place(&s, &all, Some("peer:a:1"), 1280, 720);
        assert_eq!(p[0].source, "peer:a:1");
        assert!(p[0].h > 500 && p[1].h < 160, "{p:?}");

        s.layout = SceneLayout::Solo;
        s.main = "peer:b:1".into();
        let p = place(&s, &all, Some("peer:a:1"), 1280, 720);
        assert_eq!((p.len(), p[0].source.as_str(), p[0].w), (1, "peer:b:1", 1280));

        s.layout = SceneLayout::Pip;
        s.main.clear();
        s.sources = vec!["local:1".into(), "peer:b:1".into()];
        let p = place(&s, &all, Some("peer:b:1"), 1280, 720);
        assert_eq!(p[0].source, "peer:b:1");
        assert_eq!(p[1].source, "local:1");
        assert!(p[1].x > 800 && p[1].y > 400 && p[1].z == 1, "{p:?}");
    }

    #[test]
    fn background_and_layers() {
        let red = Frame { width: 2, height: 2, rgba: Arc::new([255, 0, 0, 255].repeat(4)), seq: 1 };
        let blue = Frame { width: 16, height: 9, rgba: Arc::new([0, 0, 255, 255].repeat(144)), seq: 1 };
        let mut s = Scene::new("s", "s", SceneLayout::Solo);
        s.labels = false;
        let all = [SceneSource { key: "local:1", frame: &blue, label: "" }];
        // 正方形の出力に 16:9 の映像を置くと、上下に背景(赤い画像)が見える
        let (c, _) = compose_scene(&s, &all, None, Some(&red), &mut LabelPainter::new(), 32, 32);
        assert_eq!(&c.rgba[0..4], &[255, 0, 0, 255]);
        let mid = ((16 * 32 + 16) * 4) as usize;
        assert_eq!(&c.rgba[mid..mid + 4], &[0, 0, 255, 255]);
        // 背景画像がなければ単色
        s.background.color = [0, 255, 0];
        let (c, ps) = compose_scene(&s, &all, None, None, &mut LabelPainter::new(), 32, 32);
        assert_eq!(&c.rgba[0..4], &[0, 255, 0, 255]);
        assert_eq!((ps[0].y, ps[0].h), (7, 18));
        // 自由な配置: 縦横比を保たずに枠いっぱいに描く(上の端まで青)
        s.layout = SceneLayout::Custom;
        s.layers =
            vec![Layer { source: "local:1".into(), x: 0, y: 0, w: 32, h: 32, z: 0, crop: [0.0; 4], rotation: 0.0 }];
        let (c, ps) = compose_scene(&s, &all, None, None, &mut LabelPainter::new(), 32, 32);
        assert_eq!(&c.rgba[0..4], &[0, 0, 255, 255]);
        assert_eq!((ps[0].w, ps[0].h), (32, 32));
    }
}
