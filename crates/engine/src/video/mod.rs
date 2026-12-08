//! 映像: キャプチャ(カメラ・画面・ウィンドウ・テストパターン)と H.264 の符号化・復号.
//! 画面・ウィンドウは OS のストリーミング API で取り込む([`screen`]).
//!
//! フレームはすべて RGBA(1 画素 4 バイト)で扱う.

#[cfg(feature = "devices")]
pub mod capture;
pub mod codec;
pub mod rate;
#[cfg(feature = "devices")]
mod screen;

#[cfg(feature = "devices")]
pub use capture::{CaptureSource, Capturer, EndFn, FrameFn, list_cameras, list_screens, list_windows};
pub use codec::{H264Decoder, H264Encoder, is_keyframe};
#[cfg(feature = "devices")]
pub use screen::screen_capture_allowed;

/// RGBA の画像を (w, h) に縮小・拡大する(最近傍. プレビューと送信の解像度合わせ用)
pub fn scale_rgba(src: &[u8], sw: u32, sh: u32, dw: u32, dh: u32) -> Vec<u8> {
    if sw == dw && sh == dh {
        return src.to_vec();
    }
    let mut out = vec![0u8; (dw * dh * 4) as usize];
    for y in 0..dh {
        let sy = (y as u64 * sh as u64 / dh as u64) as u32;
        for x in 0..dw {
            let sx = (x as u64 * sw as u64 / dw as u64) as u32;
            let si = ((sy * sw + sx) * 4) as usize;
            let di = ((y * dw + x) * 4) as usize;
            out[di..di + 4].copy_from_slice(&src[si..si + 4]);
        }
    }
    out
}

/// (w, h) を、縦横比を保って max_w × max_h に収まる偶数の大きさにする(H.264 は偶数が必要)
pub fn fit_even(w: u32, h: u32, max_w: u32, max_h: u32) -> (u32, u32) {
    let s = (max_w as f64 / w as f64).min(max_h as f64 / h as f64).min(1.0);
    let ew = ((w as f64 * s) as u32).max(2) & !1;
    let eh = ((h as f64 * s) as u32).max(2) & !1;
    (ew, eh)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fit() {
        assert_eq!(fit_even(1920, 1080, 1280, 720), (1280, 720));
        assert_eq!(fit_even(641, 481, 1280, 720), (640, 480));
        assert_eq!(fit_even(3000, 1000, 1280, 720), (1280, 426));
    }
}
