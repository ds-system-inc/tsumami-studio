//! H.264 の小さな道具: NAL の切り出し(Annex B・AVCC)、AVCDecoderConfigurationRecord、SPS の解像度とプロファイル.

use anyhow::{Context, Result, bail};

pub const NAL_IDR: u8 = 5;
pub const NAL_SPS: u8 = 7;
pub const NAL_PPS: u8 = 8;

pub fn nal_type(nal: &[u8]) -> u8 {
    nal.first().map(|b| b & 0x1f).unwrap_or(0)
}

/// Annex B(開始コード付き)を NAL ごとに切る(開始コードは含まない)
pub fn split_annexb(data: &[u8]) -> Vec<&[u8]> {
    let mut out = vec![];
    let mut i = 0;
    let mut start: Option<usize> = None;
    while i + 3 <= data.len() {
        if data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 1 {
            if let Some(s) = start {
                // 4 バイトの開始コードの先頭の 0 は前の NAL に含めない
                let mut end = i;
                while end > s && data[end - 1] == 0 {
                    end -= 1;
                }
                out.push(&data[s..end]);
            }
            i += 3;
            start = Some(i);
        } else {
            i += 1;
        }
    }
    if let Some(s) = start
        && s < data.len()
    {
        out.push(&data[s..]);
    }
    out
}

/// NAL を Annex B に並べる
pub fn annexb<'a>(nals: impl IntoIterator<Item = &'a [u8]>) -> Vec<u8> {
    let nals: Vec<&[u8]> = nals.into_iter().collect();
    // 1 回で確保する(キーフレームは大きいので、伸ばしながら写し直さない)
    let mut out = Vec::with_capacity(nals.iter().map(|n| n.len() + 4).sum());
    for n in nals {
        out.extend_from_slice(&[0, 0, 0, 1]);
        out.extend_from_slice(n);
    }
    out
}

/// AVCC(長さ付き. 長さは `len_size` バイト)の NAL を切り出す
pub fn split_avcc(data: &[u8], len_size: usize) -> Result<Vec<&[u8]>> {
    let mut out = vec![];
    let mut i = 0;
    while i < data.len() {
        if i + len_size > data.len() {
            bail!("NAL の長さが途中で切れています");
        }
        let n = data[i..i + len_size].iter().fold(0usize, |a, b| (a << 8) | *b as usize);
        i += len_size;
        if i + n > data.len() {
            bail!("NAL が途中で切れています");
        }
        out.push(&data[i..i + n]);
        i += n;
    }
    Ok(out)
}

/// AVCDecoderConfigurationRecord(FLV・MP4 の avcC)
#[derive(Debug, Clone, Default)]
pub struct AvcConfig {
    /// NAL の長さのバイト数(1・2・4)
    pub length_size: usize,
    pub sps: Vec<Vec<u8>>,
    pub pps: Vec<Vec<u8>>,
}

impl AvcConfig {
    pub fn parse(b: &[u8]) -> Result<AvcConfig> {
        let get = |i: usize| b.get(i).copied().context("avcC が短すぎます");
        if get(0)? != 1 {
            bail!("avcC の版が違います");
        }
        let length_size = (get(4)? & 3) as usize + 1;
        let mut i = 5;
        let read_list = |i: &mut usize, count: usize| -> Result<Vec<Vec<u8>>> {
            let mut v = vec![];
            for _ in 0..count {
                let n = ((get(*i)? as usize) << 8) | get(*i + 1)? as usize;
                *i += 2;
                v.push(b.get(*i..*i + n).context("avcC が短すぎます")?.to_vec());
                *i += n;
            }
            Ok(v)
        };
        let ns = (get(i)? & 0x1f) as usize;
        i += 1;
        let sps = read_list(&mut i, ns)?;
        let np = get(i)? as usize;
        i += 1;
        let pps = read_list(&mut i, np)?;
        Ok(AvcConfig { length_size, sps, pps })
    }
}

impl AvcConfig {
    /// avcC を書く(NAL の長さは 4 バイト). High 系のプロファイルは 4:2:0・8 ビットとして拡張の欄も書く
    pub fn write(sps: &[u8], pps: &[u8]) -> Vec<u8> {
        let mut b = vec![
            1,
            sps.get(1).copied().unwrap_or(66),
            sps.get(2).copied().unwrap_or(0),
            sps.get(3).copied().unwrap_or(31),
        ];
        b.push(0xfc | 3); // 長さは 4 バイト
        b.push(0xe0 | 1);
        b.extend_from_slice(&(sps.len() as u16).to_be_bytes());
        b.extend_from_slice(sps);
        b.push(1);
        b.extend_from_slice(&(pps.len() as u16).to_be_bytes());
        b.extend_from_slice(pps);
        if matches!(b[1], 100 | 110 | 122 | 144) {
            // chroma_format 1(4:2:0)、bit_depth 8、SPS の拡張なし
            b.extend_from_slice(&[0xfc | 1, 0xf8, 0xf8, 0]);
        }
        b
    }
}

/// SPS から分かること
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpsInfo {
    pub width: u32,
    pub height: u32,
    /// `avc1.PPCCLL`(RFC 6381)
    pub codec: String,
}

/// エミュレーション防止の 0x03 を取り除く
fn unescape(nal: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(nal.len());
    let mut zeros = 0;
    for &b in nal {
        if zeros >= 2 && b == 3 {
            zeros = 0;
            continue;
        }
        zeros = if b == 0 { zeros + 1 } else { 0 };
        out.push(b);
    }
    out
}

struct Bits<'a> {
    b: &'a [u8],
    pos: usize,
}

impl Bits<'_> {
    fn bit(&mut self) -> Result<u32> {
        let byte = *self.b.get(self.pos / 8).context("SPS が短すぎます")?;
        let v = (byte >> (7 - self.pos % 8)) & 1;
        self.pos += 1;
        Ok(v as u32)
    }

    fn bits(&mut self, n: u32) -> Result<u32> {
        (0..n).try_fold(0, |a, _| Ok((a << 1) | self.bit()?))
    }

    fn ue(&mut self) -> Result<u32> {
        let mut zeros = 0;
        while self.bit()? == 0 {
            zeros += 1;
            if zeros > 31 {
                bail!("SPS の値が不正です");
            }
        }
        Ok((1u32 << zeros) - 1 + self.bits(zeros)?)
    }

    fn se(&mut self) -> Result<i32> {
        let v = self.ue()?;
        Ok(if v % 2 == 1 { v.div_ceil(2) as i32 } else { -((v / 2) as i32) })
    }
}

/// SPS の幅・高さのマクロブロックの数の上限(8192 ピクセル)
const MAX_MBS: u32 = 8192 / 16;

/// SPS(NAL の頭のバイトを含む)を読む
pub fn parse_sps(nal: &[u8]) -> Result<SpsInfo> {
    if nal_type(nal) != NAL_SPS || nal.len() < 4 {
        bail!("SPS ではありません");
    }
    let (profile, constraints, level) = (nal[1], nal[2], nal[3]);
    let raw = unescape(&nal[4..]);
    let mut r = Bits { b: &raw, pos: 0 };
    r.ue()?; // seq_parameter_set_id
    let mut chroma = 1;
    if matches!(profile, 100 | 110 | 122 | 244 | 44 | 83 | 86 | 118 | 128 | 138 | 139 | 134 | 135) {
        chroma = r.ue()?;
        if chroma == 3 {
            r.bit()?; // separate_colour_plane_flag
        }
        r.ue()?; // bit_depth_luma_minus8
        r.ue()?; // bit_depth_chroma_minus8
        r.bit()?; // qpprime_y_zero_transform_bypass_flag
        if r.bit()? == 1 {
            for i in 0..if chroma == 3 { 12 } else { 8 } {
                if r.bit()? == 1 {
                    let size = if i < 6 { 16 } else { 64 };
                    let (mut last, mut next) = (8i32, 8i32);
                    for _ in 0..size {
                        if next != 0 {
                            next = (last + r.se()?.rem_euclid(256) + 256) % 256;
                        }
                        last = if next == 0 { last } else { next };
                    }
                }
            }
        }
    }
    r.ue()?; // log2_max_frame_num_minus4
    match r.ue()? {
        0 => {
            r.ue()?;
        }
        1 => {
            r.bit()?;
            r.se()?;
            r.se()?;
            for _ in 0..r.ue()? {
                r.se()?;
            }
        }
        _ => {}
    }
    r.ue()?; // max_num_ref_frames
    r.bit()?; // gaps_in_frame_num_value_allowed_flag
    let w_mbs = r.ue()? + 1;
    let h_units = r.ue()? + 1;
    // 8K(8192)を超える大きさは不正とみなす(掛け算のあふれも防ぐ)
    if w_mbs > MAX_MBS || h_units > MAX_MBS {
        bail!("SPS の解像度が大きすぎます");
    }
    let frame_mbs_only = r.bit()?;
    if frame_mbs_only == 0 {
        r.bit()?;
    }
    r.bit()?; // direct_8x8_inference_flag
    let (mut cl, mut cr, mut ct, mut cb) = (0, 0, 0, 0);
    if r.bit()? == 1 {
        let mut crop = || r.ue().map(|v| v.min(MAX_MBS * 16));
        (cl, cr, ct, cb) = (crop()?, crop()?, crop()?, crop()?);
    }
    let (sub_w, sub_h) = match chroma {
        1 => (2, 2),
        2 => (2, 1),
        _ => (1, 1),
    };
    let (unit_x, unit_y) = if chroma == 0 { (1, 2 - frame_mbs_only) } else { (sub_w, sub_h * (2 - frame_mbs_only)) };
    let width = (w_mbs * 16).saturating_sub((cl + cr) * unit_x);
    let height = ((2 - frame_mbs_only) * h_units * 16).saturating_sub((ct + cb) * unit_y);
    Ok(SpsInfo { width, height, codec: format!("avc1.{profile:02x}{constraints:02x}{level:02x}") })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn split_and_join() {
        let au = [0, 0, 0, 1, 0x67, 1, 2, 0, 0, 1, 0x68, 3, 0, 0, 0, 1, 0x65, 4, 5];
        let nals = split_annexb(&au);
        assert_eq!(nals, vec![&[0x67, 1, 2][..], &[0x68, 3], &[0x65, 4, 5]]);
        assert_eq!(nal_type(nals[2]), NAL_IDR);
        let avcc = [0, 0, 0, 2, 0x67, 1, 0, 0, 0, 1, 0x65];
        assert_eq!(split_avcc(&avcc, 4).unwrap(), vec![&[0x67, 1][..], &[0x65]]);
        assert!(split_avcc(&avcc[..8], 4).is_err());
        assert!(split_avcc(&avcc[..10], 4).is_err());
        assert_eq!(annexb([&[0x65u8][..]]), vec![0, 0, 0, 1, 0x65]);
    }

    #[test]
    fn sps_resolution() {
        // x264 の 1280x720 High 4:4:4、1920x1080 High(下 8 画素をクロップ)、640x360 High
        let cases: [(&[u8], u32, u32, &str); 3] = [
            (
                &[
                    0x67, 0xf4, 0x00, 0x1f, 0x91, 0x9b, 0x28, 0x0a, 0x00, 0xb7, 0x60, 0x22, 0x00, 0x00, 0x03, 0x00,
                    0x02, 0x00, 0x00, 0x03, 0x00, 0x78, 0x1e, 0x30, 0x63, 0x2c,
                ],
                1280,
                720,
                "avc1.f4001f",
            ),
            (
                &[
                    0x67, 0x64, 0x00, 0x28, 0xac, 0xd9, 0x40, 0x78, 0x02, 0x27, 0xe5, 0xc0, 0x44, 0x00, 0x00, 0x03,
                    0x00, 0x04, 0x00, 0x00, 0x03, 0x00, 0xf0, 0x3c, 0x60, 0xc6, 0x58,
                ],
                1920,
                1080,
                "avc1.640028",
            ),
            (
                &[
                    0x67, 0x64, 0x00, 0x1e, 0xac, 0xd9, 0x40, 0xa0, 0x2f, 0xf9, 0x70, 0x11, 0x00, 0x00, 0x03, 0x00,
                    0x01, 0x00, 0x00, 0x03, 0x00, 0x3c, 0x0f, 0x16, 0x2d, 0x96,
                ],
                640,
                360,
                "avc1.64001e",
            ),
        ];
        for (sps, w, h, codec) in cases {
            let i = parse_sps(sps).unwrap();
            assert_eq!((i.width, i.height, i.codec.as_str()), (w, h, codec));
        }
    }

    #[test]
    fn avc_config() {
        let rec = [1, 0x64, 0, 0x1f, 0xff, 0xe1, 0, 2, 0x67, 0x64, 1, 0, 1, 0x68];
        let c = AvcConfig::parse(&rec).unwrap();
        assert_eq!(c.length_size, 4);
        assert_eq!(c.sps, vec![vec![0x67, 0x64]]);
        assert_eq!(c.pps, vec![vec![0x68]]);
    }
}
