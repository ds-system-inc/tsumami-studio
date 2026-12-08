//! H.264 の符号化・復号(OpenH264, D9).

use std::ptr::addr_of_mut;

use anyhow::{Context, Result, bail};
use openh264::OpenH264API;
use openh264::decoder::{Decoder, DecoderConfig, Flush};
use openh264::encoder::{
    BitRate, Encoder, EncoderConfig, FrameRate, IntraFramePeriod, QpRange, RateControlMode, UsageType,
};
use openh264::formats::{RgbaSliceU8, YUVBuffer, YUVSlices, YUVSource};

pub struct H264Encoder {
    enc: Encoder,
    pub width: u32,
    pub height: u32,
    /// 使いたいビットレート・フレームレート / 符号化器に設定済みの値
    want: (u32, f32),
    applied: (u32, f32),
    /// 最初のフレームを符号化すると、符号化器ができて設定を変えられるようになる
    started: bool,
}

impl H264Encoder {
    /// screen: 画面共有向けの設定にする(文字をくっきり)
    pub fn new(width: u32, height: u32, bitrate_bps: u32, fps: f32, screen: bool) -> Result<H264Encoder> {
        let config = EncoderConfig::new()
            .bitrate(BitRate::from_bps(bitrate_bps))
            .max_frame_rate(FrameRate::from_hz(fps))
            .usage_type(if screen { UsageType::ScreenContentRealTime } else { UsageType::CameraVideoRealTime })
            .rate_control_mode(RateControlMode::Bitrate)
            .skip_frames(true);
        H264Encoder::with_config(width, height, bitrate_bps, fps, config)
    }

    /// 一定のフレームレートのファイルに書く用. フレームを捨てない(1 フレームが必ず 1 つの出力になる).
    /// ビットレートの制御はせず、量子化の値を 18〜22 に固定する(画質を一定にする). キーフレームは 2 秒ごと
    pub fn new_for_file(width: u32, height: u32, fps: f32) -> Result<H264Encoder> {
        let config = EncoderConfig::new()
            .max_frame_rate(FrameRate::from_hz(fps))
            .usage_type(UsageType::CameraVideoRealTime)
            .rate_control_mode(RateControlMode::Off)
            .qp(QpRange::new(18, 22))
            .intra_frame_period(IntraFramePeriod::from_num_frames((fps * 2.0) as u32))
            .skip_frames(false);
        H264Encoder::with_config(width, height, 0, fps, config)
    }

    fn with_config(width: u32, height: u32, bitrate_bps: u32, fps: f32, config: EncoderConfig) -> Result<H264Encoder> {
        let enc =
            Encoder::with_api_config(OpenH264API::from_source(), config).context("H.264 の符号化を始められません")?;
        Ok(H264Encoder { enc, width, height, want: (bitrate_bps, fps), applied: (bitrate_bps, fps), started: false })
    }

    /// ビットレート・フレームレートを変える(作り直さないので、キーフレームは入らない). 次のフレームから効く
    pub fn set_rate(&mut self, bitrate_bps: u32, fps: f32) {
        self.want = (bitrate_bps.max(10_000), fps.max(1.0));
    }

    pub fn bitrate(&self) -> u32 {
        self.want.0
    }

    fn apply_rate(&mut self) -> Result<()> {
        use openh264_sys2::{
            ENCODER_OPTION, ENCODER_OPTION_BITRATE, ENCODER_OPTION_FRAME_RATE, ENCODER_OPTION_MAX_BITRATE,
            SBitrateInfo, SPATIAL_LAYER_0, SPATIAL_LAYER_ALL,
        };
        if !self.started || self.want == self.applied {
            return Ok(());
        }
        let ((bps, mut fps), (old_bps, _)) = (self.want, self.applied);
        let mut target = SBitrateInfo { iLayer: SPATIAL_LAYER_ALL, iBitrate: bps as i32 };
        let mut max = SBitrateInfo { iLayer: SPATIAL_LAYER_0, iBitrate: bps as i32 };
        // 上げるときは上限を先に、下げるときは目標を先に変える(目標が上限を超えないように)
        let order: [(ENCODER_OPTION, *mut std::ffi::c_void); 2] = if bps > old_bps {
            [
                (ENCODER_OPTION_MAX_BITRATE, addr_of_mut!(max).cast()),
                (ENCODER_OPTION_BITRATE, addr_of_mut!(target).cast()),
            ]
        } else {
            [
                (ENCODER_OPTION_BITRATE, addr_of_mut!(target).cast()),
                (ENCODER_OPTION_MAX_BITRATE, addr_of_mut!(max).cast()),
            ]
        };
        // SAFETY: 符号化器は最初の encode で初期化済み. 渡す構造体はこの関数の中で生きている
        unsafe {
            let api = self.enc.raw_api();
            if api.set_option(ENCODER_OPTION_FRAME_RATE, addr_of_mut!(fps).cast()) != 0 {
                bail!("フレームレートを変えられません: {fps}");
            }
            for (opt, ptr) in order {
                if api.set_option(opt, ptr) != 0 {
                    bail!("ビットレートを変えられません: {bps}");
                }
            }
        }
        self.applied = self.want;
        Ok(())
    }

    pub fn force_keyframe(&mut self) {
        self.enc.force_intra_frame();
    }

    /// RGBA(width × height)を符号化する. 結果は Annex B(スタートコード付き)の NAL の並び. 捨てたフレームは空
    pub fn encode(&mut self, rgba: &[u8]) -> Result<Vec<u8>> {
        let yuv = YUVBuffer::from_rgb_source(RgbaSliceU8::new(rgba, (self.width as usize, self.height as usize)));
        self.encode_yuv(&yuv)
    }

    /// I420(Y・U・V の平面を続けたもの. 幅・高さは偶数)を符号化する
    pub fn encode_i420(&mut self, i420: &[u8]) -> Result<Vec<u8>> {
        let (w, h) = (self.width as usize, self.height as usize);
        let (ys, cs) = (w * h, (w / 2) * (h / 2));
        if i420.len() != ys + 2 * cs {
            bail!("I420 の大きさが違います({} バイト, {w}x{h})", i420.len());
        }
        let (y, uv) = i420.split_at(ys);
        let (u, v) = uv.split_at(cs);
        self.encode_yuv(&YUVSlices::new((y, u, v), (w, h), (w, w / 2, w / 2)))
    }

    fn encode_yuv(&mut self, yuv: &impl YUVSource) -> Result<Vec<u8>> {
        self.apply_rate()?;
        let data = self.enc.encode(yuv)?.to_vec();
        self.started = true;
        Ok(data)
    }
}

/// Annex B の NAL の並びに IDR(キーフレーム. NAL の種類 5)があるか.
/// サイマルキャストで、受け手の層を切り替えてよいフレームかを見る
pub fn is_keyframe(data: &[u8]) -> bool {
    let mut i = 0;
    while i + 3 < data.len() {
        // スタートコード 00 00 01(00 00 00 01 も末尾は同じ)の次のバイトが NAL のヘッダー
        if data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 1 {
            if data[i + 3] & 0x1f == 5 {
                return true;
            }
            i += 3;
        } else {
            i += 1;
        }
    }
    false
}

pub struct H264Decoder {
    dec: Decoder,
}

impl H264Decoder {
    pub fn new() -> Result<H264Decoder> {
        Ok(H264Decoder { dec: Decoder::new().context("H.264 の復号を始められません")? })
    }

    /// B フレームのある映像用. 表示の順に並べ替えて出す(出るのが 1 フレーム遅れる).
    /// [`H264Decoder::new`] は溜めずに出すが、B フレームがあると復号を誤る
    pub fn new_reordering() -> Result<H264Decoder> {
        let cfg = DecoderConfig::new().flush_after_decode(Flush::NoFlush);
        let dec = Decoder::with_api_config(OpenH264API::from_source(), cfg).context("H.264 の復号を始められません")?;
        Ok(H264Decoder { dec })
    }

    /// 1 フレーム分を復号する. 画像ができたら (幅, 高さ, RGBA)
    pub fn decode(&mut self, data: &[u8]) -> Result<Option<(u32, u32, Vec<u8>)>> {
        let Some(yuv) = self.dec.decode(data)? else { return Ok(None) };
        let (w, h) = yuv.dimensions();
        // 返す Vec に直接書く(作業用の領域に書いてから複製すると、1 フレームごとに画像全体の複製が 1 回増える)
        let mut rgba = vec![0u8; w * h * 4];
        yuv.write_rgba8(&mut rgba);
        Ok(Some((w as u32, h as u32, rgba)))
    }

    /// 1 フレーム分を復号する. 画像ができたら (幅, 高さ, I420)(Y・U・V の平面を詰めて続けたもの)
    pub fn decode_i420(&mut self, data: &[u8]) -> Result<Option<(u32, u32, Vec<u8>)>> {
        let Some(yuv) = self.dec.decode(data)? else { return Ok(None) };
        let (w, h) = yuv.dimensions();
        let (sy, su, sv) = yuv.strides();
        let (cw, ch) = (w.div_ceil(2), h.div_ceil(2));
        let mut out = Vec::with_capacity(w * h + 2 * cw * ch);
        for (plane, stride, pw, ph) in [(yuv.y(), sy, w, h), (yuv.u(), su, cw, ch), (yuv.v(), sv, cw, ch)] {
            for row in plane.chunks(stride).take(ph) {
                out.extend_from_slice(&row[..pw]);
            }
        }
        Ok(Some((w as u32, h as u32, out)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip() {
        let (w, h) = (320u32, 240u32);
        let mut enc = H264Encoder::new(w, h, 500_000, 30.0, false).unwrap();
        let mut dec = H264Decoder::new().unwrap();
        let mut got = None;
        for f in 0..5u32 {
            let rgba: Vec<u8> = (0..w * h).flat_map(|i| [((i + f * 7) % 255) as u8, 100, 200, 255]).collect();
            let data = enc.encode(&rgba).unwrap();
            if !data.is_empty()
                && let Some(img) = dec.decode(&data).unwrap()
            {
                got = Some(img);
            }
        }
        let (dw, dh, img) = got.expect("復号できませんでした");
        assert_eq!((dw, dh), (w, h));
        assert_eq!(img.len(), (w * h * 4) as usize);
    }

    /// I420 で復号して、そのまま符号化し直せる(補助サーバーの ABR の使い方). 復号はフレームを溜めない
    #[test]
    fn i420_roundtrip() {
        let (w, h) = (320u32, 240u32);
        let mut enc = H264Encoder::new_for_file(w, h, 30.0).unwrap();
        let mut dec = H264Decoder::new().unwrap();
        let mut re = H264Encoder::new(w, h, 300_000, 30.0, false).unwrap();
        let mut out = 0;
        for f in 0..10u32 {
            let rgba: Vec<u8> = (0..w * h).flat_map(|i| [((i + f * 7) % 255) as u8, 100, 200, 255]).collect();
            let data = enc.encode(&rgba).unwrap();
            let (dw, dh, i420) = dec.decode_i420(&data).unwrap().expect("溜めずにすぐ出る");
            assert_eq!((dw, dh, i420.len()), (w, h, (w * h * 3 / 2) as usize));
            if !re.encode_i420(&i420).unwrap().is_empty() {
                out += 1;
            }
        }
        assert!(out >= 5, "{out}");
    }

    /// サイマルキャストの受け手: 大きさの違う 2 つの符号化を、キーフレームで切り替えて 1 つの復号器に渡すと、
    /// 切り替えたところから新しい大きさで出る(同じトラックのまま解像度が変わる)
    #[test]
    fn switch_layers_at_keyframe() {
        let frame = |w: u32, h: u32, f: u32| -> Vec<u8> {
            (0..w * h).flat_map(|i| [((i + f * 7) % 255) as u8, 100, 200, 255]).collect()
        };
        let mut high = H264Encoder::new(320, 240, 500_000, 30.0, false).unwrap();
        let mut low = H264Encoder::new(160, 120, 100_000, 30.0, false).unwrap();
        let mut dec = H264Decoder::new().unwrap();
        let mut sizes = vec![];
        for f in 0..12u32 {
            // 両方の層を毎フレーム符号化し、受け手には 6 フレーム目から低い層を送る
            let h = high.encode(&frame(320, 240, f)).unwrap();
            if f == 6 {
                low.force_keyframe();
            }
            let l = low.encode(&frame(160, 120, f)).unwrap();
            assert_eq!(is_keyframe(&h), f == 0, "高い層 {f}");
            let data = if f < 6 { h } else { l };
            if f == 6 {
                assert!(is_keyframe(&data));
            }
            if let Some((w, h, _)) = dec.decode(&data).unwrap() {
                sizes.push((w, h));
            }
        }
        assert_eq!(sizes.first(), Some(&(320, 240)));
        assert_eq!(sizes.last(), Some(&(160, 120)));
        assert_eq!(sizes.iter().filter(|s| **s == (160, 120)).count(), 6);
    }

    /// 途中でビットレートを変えると、出てくる量が変わる
    #[test]
    fn change_rate() {
        let (w, h) = (320u32, 240u32);
        let mut enc = H264Encoder::new(w, h, 1_000_000, 30.0, false).unwrap();
        let bytes = |enc: &mut H264Encoder, from: u32| -> usize {
            (from..from + 60)
                .map(|f| {
                    let rgba: Vec<u8> = (0..w * h)
                        .flat_map(|i| [((i * 31 + f * 97) % 251) as u8, ((i * 7 + f * 13) % 241) as u8, 200, 255])
                        .collect();
                    enc.encode(&rgba).unwrap().len()
                })
                .sum()
        };
        let high = bytes(&mut enc, 0);
        enc.set_rate(100_000, 15.0);
        bytes(&mut enc, 60);
        let low = bytes(&mut enc, 120);
        assert!(low * 3 < high, "high={high} low={low}");
    }
}
