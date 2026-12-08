//! 配信の映像のドラッグ操作(docs/06-broadcast.md の「配信の映像の直接の編集」).
//!
//! 合成のスレッドは、本番のシーンで描いた映像・重ねる要素の位置を [`LayoutView`] に残す. UI はこれで選ぶものを決め、
//! ドラッグ中は [`transform`] で位置・大きさ・回転・切り抜きを送る(合成は次のフレームから反映する).
//! 決まった配置(グリッドなど)のシーンの映像を動かすと、今の配置のまま「自由な配置」にしてから動かす.

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use tsumami_renderer::{Layer, Placement, SceneLayout};

use super::{BroadcastConfig, apply_config};
use crate::SharedApp;

/// 描いた 1 つ(合成の画素)
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct LayoutItem {
    /// `video` / `overlay`
    pub kind: &'static str,
    /// 映像は入力元、重ねる要素は要素の ID
    pub id: String,
    pub x: i32,
    pub y: i32,
    pub w: u32,
    pub h: u32,
    pub rotation: f32,
    /// 映像の元の大きさと切り抜き(左・上・右・下の割合). 重ねる要素は 0
    pub fw: u32,
    pub fh: u32,
    pub crop: [f32; 4],
    /// 重ねる要素の大きさ(設定の size)
    pub size: f32,
}

/// 本番のシーンで描いたもの(奥から順)
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct LayoutView {
    pub scene: String,
    pub custom: bool,
    pub width: u32,
    pub height: u32,
    pub items: Vec<LayoutItem>,
}

impl LayoutView {
    /// 合成の結果から作る. sizes は映像の元の大きさ
    pub fn new(
        scene: &tsumami_renderer::Scene,
        (width, height): (u32, u32),
        placed: &[Placement],
        sizes: &dyn Fn(&str) -> (u32, u32),
        overlays: &[(String, [i32; 4])],
    ) -> LayoutView {
        let mut items: Vec<LayoutItem> = placed
            .iter()
            .map(|p| {
                let (fw, fh) = sizes(&p.source);
                let (w, h) = (fw.max(1) as f32, fh.max(1) as f32);
                let crop =
                    [p.crop.x / w, p.crop.y / h, 1.0 - (p.crop.x + p.crop.w) / w, 1.0 - (p.crop.y + p.crop.h) / h];
                LayoutItem {
                    kind: "video",
                    id: p.source.clone(),
                    x: p.x,
                    y: p.y,
                    w: p.w,
                    h: p.h,
                    rotation: p.rotation,
                    fw,
                    fh,
                    crop: crop.map(|v| v.clamp(0.0, 1.0)),
                    size: 0.0,
                }
            })
            .collect();
        for (id, [x, y, w, h]) in overlays {
            let size = scene.overlays.iter().find(|o| &o.id == id).map(|o| o.size).unwrap_or(0.0);
            items.push(LayoutItem {
                kind: "overlay",
                id: id.clone(),
                x: *x,
                y: *y,
                w: *w as u32,
                h: *h as u32,
                rotation: 0.0,
                fw: 0,
                fh: 0,
                crop: [0.0; 4],
                size,
            });
        }
        LayoutView { scene: scene.id.clone(), custom: scene.layout == SceneLayout::Custom, width, height, items }
    }
}

/// ドラッグで変えるもの
#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Transform {
    /// 映像: 枠(合成の画素)・回転(度)・切り抜き(左・上・右・下の割合)
    Video { source: String, x: i32, y: i32, w: u32, h: u32, rotation: f32, crop: [f32; 4] },
    /// 重ねる要素: 左上(合成に対する割合)と大きさ
    Overlay { id: String, x: f32, y: f32, size: f32 },
}

/// 今の配置(決まった配置で描いたもの)を、自由な配置の映像の一覧にする. 重なり順は描いた順
pub fn layers_from(view: &LayoutView) -> Vec<Layer> {
    view.items
        .iter()
        .filter(|i| i.kind == "video")
        .enumerate()
        .map(|(z, i)| Layer {
            source: i.id.clone(),
            x: i.x,
            y: i.y,
            w: i.w,
            h: i.h,
            z: z as i32,
            crop: i.crop,
            rotation: i.rotation,
        })
        .collect()
}

/// シーン scene の映像・重ねる要素を変える. view は本番のシーンで描いたもの(決まった配置を自由な配置にするのに使う)
pub fn apply(c: &mut BroadcastConfig, scene: &str, t: Transform, view: Option<&LayoutView>) -> Result<()> {
    let s = c.scenes.iter_mut().find(|s| s.id == scene).context("シーンがありません")?;
    match t {
        Transform::Video { source, x, y, w, h, rotation, crop } => {
            if s.layout != SceneLayout::Custom {
                let v = view.filter(|v| v.scene == scene).context("配信の映像を合成していません")?;
                s.layers = layers_from(v);
                s.layout = SceneLayout::Custom;
            }
            let z = s.layers.iter().map(|l| l.z + 1).max().unwrap_or(0);
            let l = match s.layers.iter_mut().find(|l| l.source == source) {
                Some(l) => l,
                None => {
                    s.layers.push(Layer { source, x, y, w, h, z, crop, rotation });
                    return Ok(());
                }
            };
            (l.x, l.y, l.w, l.h, l.rotation, l.crop) = (x, y, w, h, rotation, crop);
        }
        Transform::Overlay { id, x, y, size } => {
            let o = s.overlays.iter_mut().find(|o| o.id == id).context("重ねる要素がありません")?;
            if !(x.is_finite() && y.is_finite() && size.is_finite()) {
                bail!("位置か大きさが不正です");
            }
            (o.x, o.y, o.size) = (x, y, size);
        }
    }
    Ok(())
}

/// 本番のシーンで描いたもの(合成していなければ None)
pub fn layout(state: &SharedApp) -> Option<LayoutView> {
    state.broadcast.layout.lock().as_deref().cloned()
}

/// シーン scene の映像・重ねる要素を変える. save なら保存する(ドラッグ中は保存せず、離したときに保存する)
pub fn transform(state: &SharedApp, scene: &str, t: Transform, save: bool) -> Result<()> {
    let mut c = super::config(state);
    let view = layout(state);
    apply(&mut c, scene, t, view.as_ref())?;
    apply_config(state, c, save)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tsumami_renderer::{Rect, Scene};

    fn view() -> LayoutView {
        let p = |s: &str, x| Placement {
            source: s.into(),
            x,
            y: 0,
            w: 100,
            h: 50,
            z: 0,
            crop: Rect { x: 0.0, y: 0.0, w: 200.0, h: 100.0 },
            rotation: 0.0,
        };
        let s = Scene::new("grid", "g", SceneLayout::Grid);
        LayoutView::new(&s, (1280, 720), &[p("local:1", 0), p("peer:a:1", 200)], &|_| (200, 100), &[])
    }

    #[test]
    fn 決まった配置を自由な配置にして動かす() {
        let mut c = BroadcastConfig::default();
        let id = c.scenes[0].id.clone();
        let v = view();
        assert_eq!(v.scene, id);
        assert!(!v.custom && v.items[1].crop == [0.0; 4]);
        let t = Transform::Video {
            source: "peer:a:1".into(),
            x: 10,
            y: 20,
            w: 300,
            h: 150,
            rotation: 15.0,
            crop: [0.1, 0.0, 0.0, 0.0],
        };
        apply(&mut c, &id, t.clone(), Some(&v)).unwrap();
        let s = &c.scenes[0];
        assert_eq!(s.layout, SceneLayout::Custom);
        // もう 1 つの映像は今の位置のまま、重なり順は描いた順
        assert_eq!((s.layers[0].source.as_str(), s.layers[0].x, s.layers[0].z), ("local:1", 0, 0));
        let l = &s.layers[1];
        assert_eq!((l.x, l.y, l.w, l.h, l.rotation, l.crop[0], l.z), (10, 20, 300, 150, 15.0, 0.1, 1));
        // 合成していなければ、決まった配置のシーンは変えられない
        let mut c = BroadcastConfig::default();
        assert!(apply(&mut c, &id, t, None).is_err());
    }
}
