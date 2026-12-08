//! wgpu による映像の描画.
//!
//! - [`FrameStore`]: 映像の入力元ごとの最新のフレーム(デコード済み RGBA)
//! - [`TileRenderer`]: 映像タイル(四角形)を描く. フレームがない入力元はテストパターンを描く
//! - [`compose_scene`]: 配信用に、シーン(配置・背景・名前のラベル)に従って CPU で 1 枚の画像に合成する
//! - シーンを切り替えるときに前後のシーンの画を混ぜる比率は [`mix_ratio`](カット・フェード)
//! - [`OverlayPainter`]: シーンに重ねる要素(テロップ・画像・時計とタイマー)を描く. 内容が変わったときだけ描き直す
//!
//! OS ごとの表示先(子ビュー・サブサーフェス・親ウィンドウ)はアプリ側にある(docs/09-video-display.md).

mod compose;
mod frames;
mod overlay;
mod scene;
mod text;
mod tiles;
mod transition;

pub use compose::{Canvas, Layer, Rect, contain, cover_crop};
pub use frames::{Frame, FrameStore};
pub use overlay::{Fade, ImageCache, Overlay, OverlayClock, OverlayContent, OverlayPainter, format_elapsed};
pub use scene::{Background, Placement, Scene, SceneLayout, SceneSource, compose_scene, load_image, place};
pub use text::LabelPainter;
pub use tiles::{Gpu, Quad, TileRenderer};
pub use transition::{TransitionKind, mix_ratio};

/// UI から送られる映像タイルの矩形(CSS ピクセル)
#[derive(Debug, Clone, PartialEq, serde::Deserialize, serde::Serialize)]
pub struct Tile {
    /// タイルの ID(表示先との対応に使う)
    pub id: u32,
    /// 映像の入力元のキー(例: `local:1`、`peer:tsm_xxx:2`、`test`)
    pub source: String,
    // 枠全体
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
    // スクロール領域で切り取った、見えている部分
    pub cx: f32,
    pub cy: f32,
    pub cw: f32,
    pub ch: f32,
}

impl Tile {
    /// スクロール領域の外に出ていて見えないか
    pub fn hidden(&self) -> bool {
        self.cw <= 0.0 || self.ch <= 0.0
    }

    /// 見えている部分に対応する、映像上の位置(0〜1)
    pub fn uv(&self) -> (f32, f32, f32, f32) {
        (
            (self.cx - self.x) / self.w,
            (self.cy - self.y) / self.h,
            (self.cx + self.cw - self.x) / self.w,
            (self.cy + self.ch - self.y) / self.h,
        )
    }
}
