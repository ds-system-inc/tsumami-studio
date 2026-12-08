//! fMP4(CMAF)を組み立てる(純 Rust). LL-HLS の部分セグメントと録画のファイルで共有する.
//!
//! - 初期化セグメント [`init_segment`]: `ftyp` + `moov`(トラックごとの `trak` と `mvex`). 映像は H.264(`avc1`・`avcC`)、
//!   音声は AAC(`mp4a`・`esds`)か Opus(`Opus`・`dOps`)
//! - フラグメント [`fragment`]: `moof`(`mfhd`・トラックごとの `traf`: `tfhd`・`tfdt`・`trun`)+ `mdat`
//! - [`Fragmenter`] は映像と音声のフレーム(ストリームの時間軸のマイクロ秒)を溜めて、好きな時刻でフラグメントにする.
//!   映像の 1 フレームの長さは次のフレームが来て分かるので、最後のフレームは次のフラグメントに回す

use std::collections::VecDeque;
use std::time::Instant;

use bytes::Bytes;

use crate::ingest::h264;
use crate::streams::{AudioFrame, VideoFrame};

/// 映像の時間の単位(90kHz)
pub const VIDEO_TIMESCALE: u32 = 90_000;
pub const VIDEO_TRACK: u32 = 1;
pub const AUDIO_TRACK: u32 = 2;

/// トラックの形式
#[derive(Debug, Clone, PartialEq)]
pub enum Codec {
    H264 {
        sps: Vec<u8>,
        pps: Vec<u8>,
        width: u32,
        height: u32,
    },
    /// `config` は AudioSpecificConfig
    Aac {
        config: Vec<u8>,
        sample_rate: u32,
        channels: u16,
    },
    Opus {
        channels: u16,
    },
}

#[derive(Debug, Clone, PartialEq)]
pub struct TrackDesc {
    pub id: u32,
    pub timescale: u32,
    pub codec: Codec,
}

impl TrackDesc {
    /// キーフレーム(SPS・PPS 付き)から映像のトラックを作る
    pub fn video(key: &[u8]) -> Option<TrackDesc> {
        let nals = h264::split_annexb(key);
        let sps = nals.iter().find(|n| h264::nal_type(n) == h264::NAL_SPS)?;
        let pps = nals.iter().find(|n| h264::nal_type(n) == h264::NAL_PPS)?;
        let info = h264::parse_sps(sps).ok()?;
        Some(TrackDesc {
            id: VIDEO_TRACK,
            timescale: VIDEO_TIMESCALE,
            codec: Codec::H264 { sps: sps.to_vec(), pps: pps.to_vec(), width: info.width, height: info.height },
        })
    }

    pub fn aac(config: &[u8], sample_rate: u32, channels: u16) -> TrackDesc {
        TrackDesc {
            id: AUDIO_TRACK,
            timescale: sample_rate,
            codec: Codec::Aac { config: config.to_vec(), sample_rate, channels },
        }
    }

    pub fn opus(channels: u16) -> TrackDesc {
        TrackDesc { id: AUDIO_TRACK, timescale: 48_000, codec: Codec::Opus { channels: channels.clamp(1, 2) } }
    }
}

/// 箱を書く(大きさは書き終えてから埋める)
fn bx(out: &mut Vec<u8>, kind: &[u8; 4], f: impl FnOnce(&mut Vec<u8>)) {
    let start = out.len();
    out.extend_from_slice(&[0; 4]);
    out.extend_from_slice(kind);
    f(out);
    let size = (out.len() - start) as u32;
    out[start..start + 4].copy_from_slice(&size.to_be_bytes());
}

/// FullBox(版とフラグ付き)
fn full(out: &mut Vec<u8>, kind: &[u8; 4], version: u8, flags: u32, f: impl FnOnce(&mut Vec<u8>)) {
    bx(out, kind, |o| {
        o.push(version);
        o.extend_from_slice(&flags.to_be_bytes()[1..]);
        f(o)
    })
}

fn u16b(o: &mut Vec<u8>, v: u16) {
    o.extend_from_slice(&v.to_be_bytes());
}

fn u32b(o: &mut Vec<u8>, v: u32) {
    o.extend_from_slice(&v.to_be_bytes());
}

fn u64b(o: &mut Vec<u8>, v: u64) {
    o.extend_from_slice(&v.to_be_bytes());
}

const MATRIX: [u32; 9] = [0x0001_0000, 0, 0, 0, 0x0001_0000, 0, 0, 0, 0x4000_0000];

/// 初期化セグメント. `mehd` なら全体の長さ(ミリ秒)の欄を置き、その位置を返す(録画が閉じるときに書き込む)
pub fn init_segment(tracks: &[TrackDesc], mehd: bool) -> (Vec<u8>, Option<usize>) {
    let mut o = vec![];
    bx(&mut o, b"ftyp", |o| {
        o.extend_from_slice(b"iso6");
        u32b(o, 0);
        for b in [b"iso6", b"cmfc", b"isom", b"mp41"] {
            o.extend_from_slice(b);
        }
    });
    let mut mehd_pos = None;
    bx(&mut o, b"moov", |o| {
        full(o, b"mvhd", 0, 0, |o| {
            u32b(o, 0);
            u32b(o, 0);
            u32b(o, 1000);
            u32b(o, 0);
            u32b(o, 0x0001_0000);
            u16b(o, 0x0100);
            o.extend_from_slice(&[0; 10]);
            MATRIX.iter().for_each(|v| u32b(o, *v));
            o.extend_from_slice(&[0; 24]);
            u32b(o, tracks.iter().map(|t| t.id).max().unwrap_or(0) + 1);
        });
        for t in tracks {
            trak(o, t);
        }
        bx(o, b"mvex", |o| {
            if mehd {
                full(o, b"mehd", 1, 0, |o| {
                    mehd_pos = Some(o.len());
                    u64b(o, 0);
                });
            }
            for t in tracks {
                full(o, b"trex", 0, 0, |o| {
                    u32b(o, t.id);
                    u32b(o, 1);
                    u32b(o, 0);
                    u32b(o, 0);
                    u32b(o, 0);
                });
            }
        });
    });
    (o, mehd_pos)
}

fn trak(o: &mut Vec<u8>, t: &TrackDesc) {
    let video = matches!(t.codec, Codec::H264 { .. });
    bx(o, b"trak", |o| {
        full(o, b"tkhd", 0, 3, |o| {
            u32b(o, 0);
            u32b(o, 0);
            u32b(o, t.id);
            u32b(o, 0);
            u32b(o, 0);
            o.extend_from_slice(&[0; 8]);
            u16b(o, 0);
            u16b(o, 0);
            u16b(o, if video { 0 } else { 0x0100 });
            u16b(o, 0);
            MATRIX.iter().for_each(|v| u32b(o, *v));
            let (w, h) = match &t.codec {
                Codec::H264 { width, height, .. } => (*width, *height),
                _ => (0, 0),
            };
            u32b(o, w << 16);
            u32b(o, h << 16);
        });
        bx(o, b"mdia", |o| {
            full(o, b"mdhd", 0, 0, |o| {
                u32b(o, 0);
                u32b(o, 0);
                u32b(o, t.timescale);
                u32b(o, 0);
                u16b(o, 0x55c4); // und
                u16b(o, 0);
            });
            full(o, b"hdlr", 0, 0, |o| {
                u32b(o, 0);
                o.extend_from_slice(if video { b"vide" } else { b"soun" });
                o.extend_from_slice(&[0; 12]);
                o.extend_from_slice(if video { b"VideoHandler\0" } else { b"SoundHandler\0" });
            });
            bx(o, b"minf", |o| {
                if video {
                    full(o, b"vmhd", 0, 1, |o| o.extend_from_slice(&[0; 8]));
                } else {
                    full(o, b"smhd", 0, 0, |o| o.extend_from_slice(&[0; 4]));
                }
                bx(o, b"dinf", |o| {
                    full(o, b"dref", 0, 0, |o| {
                        u32b(o, 1);
                        full(o, b"url ", 0, 1, |_| {});
                    })
                });
                bx(o, b"stbl", |o| {
                    full(o, b"stsd", 0, 0, |o| {
                        u32b(o, 1);
                        sample_entry(o, &t.codec);
                    });
                    full(o, b"stts", 0, 0, |o| u32b(o, 0));
                    full(o, b"stsc", 0, 0, |o| u32b(o, 0));
                    full(o, b"stsz", 0, 0, |o| {
                        u32b(o, 0);
                        u32b(o, 0)
                    });
                    full(o, b"stco", 0, 0, |o| u32b(o, 0));
                });
            });
        });
    });
}

fn audio_entry_head(o: &mut Vec<u8>, channels: u16, rate: u32) {
    o.extend_from_slice(&[0; 6]);
    u16b(o, 1); // data_reference_index
    o.extend_from_slice(&[0; 8]);
    u16b(o, channels);
    u16b(o, 16);
    u32b(o, 0);
    u32b(o, (rate.min(65535)) << 16);
}

/// MPEG-4 の記述子. 長さは 7 ビットずつ(続きがあれば最上位ビットを立てる. 128 未満なら 1 バイト)
fn descriptor(o: &mut Vec<u8>, tag: u8, body: &[u8]) {
    o.push(tag);
    let n = body.len();
    let groups = (1..4).take_while(|i| n >> (7 * i) != 0).count();
    for i in (1..=groups).rev() {
        o.push(0x80 | ((n >> (7 * i)) & 0x7f) as u8);
    }
    o.push((n & 0x7f) as u8);
    o.extend_from_slice(body);
}

fn sample_entry(o: &mut Vec<u8>, c: &Codec) {
    match c {
        Codec::H264 { sps, pps, width, height } => bx(o, b"avc1", |o| {
            o.extend_from_slice(&[0; 6]);
            u16b(o, 1);
            o.extend_from_slice(&[0; 16]);
            u16b(o, *width as u16);
            u16b(o, *height as u16);
            u32b(o, 0x0048_0000);
            u32b(o, 0x0048_0000);
            u32b(o, 0);
            u16b(o, 1);
            o.extend_from_slice(&[0; 32]);
            u16b(o, 0x0018);
            u16b(o, 0xffff);
            bx(o, b"avcC", |o| o.extend_from_slice(&h264::AvcConfig::write(sps, pps)));
        }),
        Codec::Aac { config, sample_rate, channels } => bx(o, b"mp4a", |o| {
            audio_entry_head(o, *channels, *sample_rate);
            full(o, b"esds", 0, 0, |o| {
                let mut dec = vec![0x40, 0x15, 0, 0, 0];
                dec.extend_from_slice(&[0; 8]); // maxBitrate・avgBitrate
                descriptor(&mut dec, 5, config);
                let mut es = vec![0, 0, 0]; // ES_ID・flags
                descriptor(&mut es, 4, &dec);
                descriptor(&mut es, 6, &[2]);
                descriptor(o, 3, &es);
            });
        }),
        Codec::Opus { channels } => bx(o, b"Opus", |o| {
            audio_entry_head(o, *channels, 48_000);
            bx(o, b"dOps", |o| {
                o.push(0);
                o.push(*channels as u8);
                u16b(o, 0); // PreSkip(WebRTC の Opus にはない)
                u32b(o, 48_000);
                u16b(o, 0);
                o.push(0);
            });
        }),
    }
}

/// フラグメントの 1 サンプル
#[derive(Debug, Clone)]
pub struct Sample {
    pub duration: u32,
    /// 表示時刻 − 復号時刻(映像の B フレーム)
    pub cto: u32,
    pub key: bool,
    pub data: Bytes,
}

/// フラグメントの中の 1 トラック分
pub struct Run<'a> {
    pub track: u32,
    /// このフラグメントの最初のサンプルの復号時刻(トラックの時間の単位)
    pub base_time: u64,
    pub samples: &'a [Sample],
    /// サンプルごとのフラグと表示時刻のずれを書く(映像)
    pub video: bool,
}

/// `moof` + `mdat`. サンプルのないトラックは書かない
pub fn fragment(seq: u32, runs: &[Run]) -> Vec<u8> {
    let runs: Vec<&Run> = runs.iter().filter(|r| !r.samples.is_empty()).collect();
    // 1 回で確保する(サンプルの中身と、サンプルごとの欄 16 バイト・箱の分)
    let size: usize = runs.iter().flat_map(|r| r.samples.iter()).map(|s| s.data.len() + 16).sum();
    let mut o = Vec::with_capacity(size + 64 + 64 * runs.len());
    let mut offsets = vec![];
    bx(&mut o, b"moof", |o| {
        full(o, b"mfhd", 0, 0, |o| u32b(o, seq));
        for r in &runs {
            bx(o, b"traf", |o| {
                full(o, b"tfhd", 0, 0x02_0000, |o| u32b(o, r.track)); // default-base-is-moof
                full(o, b"tfdt", 1, 0, |o| u64b(o, r.base_time));
                let flags = if r.video { 0x0f01 } else { 0x0301 };
                full(o, b"trun", 0, flags, |o| {
                    u32b(o, r.samples.len() as u32);
                    offsets.push(o.len());
                    u32b(o, 0);
                    for s in r.samples {
                        u32b(o, s.duration);
                        u32b(o, s.data.len() as u32);
                        if r.video {
                            // キーフレームは「ほかに依存しない」、それ以外は「依存する・同期点でない」
                            u32b(o, if s.key { 0x0200_0000 } else { 0x0101_0000 });
                            u32b(o, s.cto);
                        }
                    }
                });
            });
        }
    });
    // mdat の中身の位置(moof の先頭から)
    let mut pos = o.len() + 8;
    for (r, at) in runs.iter().zip(offsets) {
        o[at..at + 4].copy_from_slice(&(pos as u32).to_be_bytes());
        pos += r.samples.iter().map(|s| s.data.len()).sum::<usize>();
    }
    bx(&mut o, b"mdat", |o| {
        for r in &runs {
            for s in r.samples {
                o.extend_from_slice(&s.data);
            }
        }
    });
    o
}

/// Annex B を MP4 のサンプル(4 バイトの長さ付き)にする. AUD は落とす(SPS・PPS はそのまま残す. 途中で変わっても復号できるように)
pub fn avcc(annexb: &[u8]) -> Bytes {
    let mut out = Vec::with_capacity(annexb.len() + 16);
    for n in h264::split_annexb(annexb) {
        if h264::nal_type(n) == 9 || n.is_empty() {
            continue;
        }
        out.extend_from_slice(&(n.len() as u32).to_be_bytes());
        out.extend_from_slice(n);
    }
    Bytes::from(out)
}

/// マイクロ秒をトラックの時間の単位にする
pub fn ticks(us: i64, timescale: u32) -> i64 {
    (us as i128 * timescale as i128).div_euclid(1_000_000) as i64
}

/// できあがったフラグメント
pub struct Fragment {
    pub data: Vec<u8>,
    /// 映像の最初のフレームの復号時刻・表示時刻と、終わり(次のフレームの復号時刻)(マイクロ秒. ストリームの時間軸)
    pub start_dts_us: i64,
    pub start_pts_us: i64,
    pub end_dts_us: i64,
    /// 映像のサンプルの長さの合計(マイクロ秒. 長すぎるフレームを詰めたときは終わり − 始まりより短い)
    pub duration_us: i64,
    /// キーフレームから始まる
    pub independent: bool,
    /// 最初のフレームがサーバーに届いた時刻
    pub arrival: Instant,
}

struct Held {
    dts_us: i64,
    pts_us: i64,
    key: bool,
    data: Bytes,
    arrival: Instant,
}

/// 映像と音声を溜めて、指定した時刻でフラグメントにする(LL-HLS の部分セグメント・録画)
pub struct Fragmenter {
    /// 時間軸の 0(録画は最初のキーフレーム. LL-HLS はストリームの時間軸のまま 0)
    origin_us: i64,
    seq: u32,
    /// 長さが分かるのを待っている最後の映像のフレーム
    pending: Option<Held>,
    video: Vec<(Held, u32)>,
    last_duration: u32,
    audio_scale: u32,
    audio_queue: VecDeque<std::sync::Arc<AudioFrame>>,
    /// 次の音声のサンプルの復号時刻(トラックの単位. 続けて並べる)
    audio_next: Option<i64>,
}

impl Fragmenter {
    /// `audio_scale` は音声のトラックの時間の単位(音声がなければ 0)
    pub fn new(origin_us: i64, audio_scale: u32) -> Fragmenter {
        Fragmenter {
            origin_us,
            seq: 0,
            pending: None,
            video: vec![],
            last_duration: VIDEO_TIMESCALE / 30,
            audio_scale,
            audio_queue: VecDeque::new(),
            audio_next: None,
        }
    }

    /// 長さの分かった映像が `end_us` で終わるよう、最後のサンプルを短くする(LL-HLS の部分セグメントが `PART-TARGET` を超えないように.
    /// 次のフラグメントとの間は少し空く)
    pub fn clamp_end(&mut self, end_us: i64) {
        let origin = self.origin_us;
        if let Some((h, d)) = self.video.last_mut() {
            let end = ticks(end_us - origin, VIDEO_TIMESCALE) - ticks(h.dts_us - origin, VIDEO_TIMESCALE);
            if end < *d as i64 {
                *d = end.max(1) as u32;
            }
        }
    }

    /// 溜まっている映像(長さの分かったもの)の、最初のフレームの復号時刻
    pub fn first_dts_us(&self) -> Option<i64> {
        self.video.first().map(|(h, _)| h.dts_us)
    }

    /// 映像のフレームを足す. 前のフレームの長さがこれで決まる.
    /// フラグメントを切るときは、`push_video` の前に [`Fragmenter::flush`] を呼ぶ(このフレームから次のフラグメントになる)
    pub fn advance(&mut self, dts_us: i64) {
        if let Some(p) = self.pending.take() {
            let d = ticks(dts_us - self.origin_us, VIDEO_TIMESCALE) - ticks(p.dts_us - self.origin_us, VIDEO_TIMESCALE);
            let d = if d > 0 { d as u32 } else { self.last_duration };
            self.last_duration = d;
            self.video.push((p, d));
        }
    }

    pub fn hold(&mut self, f: &VideoFrame) {
        self.pending =
            Some(Held { dts_us: f.dts_us, pts_us: f.pts_us, key: f.keyframe, data: avcc(&f.data), arrival: f.arrival });
    }

    /// 最後のフレームの長さを前のフレームと同じとみなして確定する(終わるとき)
    pub fn finish(&mut self) -> Option<i64> {
        let p = self.pending.as_ref()?;
        let end = p.dts_us + self.last_duration as i64 * 1_000_000 / VIDEO_TIMESCALE as i64;
        self.advance(end);
        Some(end)
    }

    pub fn push_audio(&mut self, a: std::sync::Arc<AudioFrame>) {
        if self.audio_scale > 0 {
            self.audio_queue.push_back(a);
        }
    }

    /// 溜まっている映像と、`end_us` より前の音声をフラグメントにする. 映像がなければ何もしない
    pub fn flush(&mut self, end_us: i64) -> Option<Fragment> {
        let (first, _) = self.video.first()?;
        let start_dts_us = first.dts_us;
        let video_base = ticks(start_dts_us - self.origin_us, VIDEO_TIMESCALE).max(0) as u64;
        let (start_pts_us, independent, arrival) = (first.pts_us, first.key, first.arrival);
        let total: u64 = self.video.iter().map(|(_, d)| *d as u64).sum();
        let duration_us = (total * 1_000_000 / VIDEO_TIMESCALE as u64) as i64;
        let vs: Vec<Sample> = self
            .video
            .drain(..)
            .map(|(h, duration)| Sample {
                duration,
                cto: ticks(h.pts_us - h.dts_us, VIDEO_TIMESCALE).max(0) as u32,
                key: h.key,
                data: h.data,
            })
            .collect();
        // 音声: 映像の始まりより前のもの(録画の最初)は捨て、終わりより前のものを入れる
        let mut audio = vec![];
        let mut audio_base = 0u64;
        while let Some(a) = self.audio_queue.front() {
            if a.pts_us >= end_us {
                break;
            }
            let a = self.audio_queue.pop_front().expect("ある");
            if self.audio_next.is_none() && a.pts_us < self.origin_us.max(start_dts_us.min(start_pts_us)) {
                continue;
            }
            let t = ticks(a.pts_us - self.origin_us, self.audio_scale);
            let duration = ticks(a.duration_us, self.audio_scale).max(1);
            let next = self.audio_next.get_or_insert(t);
            if audio.is_empty() {
                // フラグメントの頭でだけ、時刻のずれ(送る側の途切れなど)を直せる
                if (t - *next).abs() > duration * 2 {
                    *next = t;
                }
                audio_base = (*next).max(0) as u64;
            }
            *next += duration;
            audio.push(Sample { duration: duration as u32, cto: 0, key: true, data: a.data.clone() });
        }
        self.seq += 1;
        let mut runs = vec![Run { track: VIDEO_TRACK, base_time: video_base, samples: &vs, video: true }];
        if !audio.is_empty() {
            runs.push(Run { track: AUDIO_TRACK, base_time: audio_base, samples: &audio, video: false });
        }
        let data = fragment(self.seq, &runs);
        Some(Fragment { data, start_dts_us, start_pts_us, end_dts_us: end_us, duration_us, independent, arrival })
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;

    #[test]
    fn descriptor_length() {
        let mut o = vec![];
        descriptor(&mut o, 5, &[1, 2]);
        assert_eq!(o, [5, 2, 1, 2]);
        // 128 バイト以上(長い AudioSpecificConfig)は長さを 2 バイト以上で書く
        let mut o = vec![];
        descriptor(&mut o, 5, &[0; 200]);
        assert_eq!(&o[..3], &[5, 0x81, 200 - 128]);
        assert_eq!(o.len(), 3 + 200);
    }

    /// 箱を読む(試験用): (種類, 中身) の並び
    pub fn boxes(b: &[u8]) -> Vec<(String, &[u8])> {
        let mut out = vec![];
        let mut i = 0;
        while i + 8 <= b.len() {
            let size = u32::from_be_bytes(b[i..i + 4].try_into().unwrap()) as usize;
            assert!(size >= 8 && i + size <= b.len(), "箱の大きさが不正: {size}");
            out.push((String::from_utf8_lossy(&b[i + 4..i + 8]).to_string(), &b[i + 8..i + size]));
            i += size;
        }
        assert_eq!(i, b.len());
        out
    }

    pub fn find<'a>(b: &'a [u8], path: &[&str]) -> Option<&'a [u8]> {
        let (first, rest) = path.split_first()?;
        let (_, body) = boxes(b).into_iter().find(|(k, _)| k == first)?;
        if rest.is_empty() { Some(body) } else { find(body, rest) }
    }

    const SPS: [u8; 10] = [0x67, 0x42, 0xc0, 0x1e, 0xda, 0x02, 0x80, 0xbf, 0xe5, 0x84];

    #[test]
    fn init_and_fragment_boxes() {
        let sps = h264::parse_sps(&SPS);
        let v = TrackDesc {
            id: VIDEO_TRACK,
            timescale: VIDEO_TIMESCALE,
            codec: Codec::H264 { sps: SPS.to_vec(), pps: vec![0x68, 0xce, 0x3c, 0x80], width: 640, height: 360 },
        };
        let a = TrackDesc::aac(&[0x11, 0x90], 48_000, 2);
        let (init, mehd) = init_segment(&[v, a], true);
        let top: Vec<String> = boxes(&init).into_iter().map(|(k, _)| k).collect();
        assert_eq!(top, ["ftyp", "moov"]);
        let moov = find(&init, &["moov"]).unwrap();
        let traks = boxes(moov).into_iter().filter(|(k, _)| k == "trak").count();
        assert_eq!(traks, 2);
        assert!(mehd.is_some());
        let avcc = find(&init, &["moov", "trak", "mdia", "minf", "stbl", "stsd"]).unwrap();
        // stsd: 版・フラグ・数の後に avc1
        assert_eq!(&avcc[12..16], b"avc1");
        assert!(sps.is_ok());

        let s = |d: u32, key| Sample { duration: d, cto: 0, key, data: Bytes::from_static(&[0, 0, 0, 1, 0x65]) };
        let vs = [s(3000, true), s(3000, false)];
        let au = [Sample { duration: 1024, cto: 0, key: true, data: Bytes::from_static(&[1, 2, 3]) }];
        let f = fragment(
            7,
            &[
                Run { track: 1, base_time: 90_000, samples: &vs, video: true },
                Run { track: 2, base_time: 48_000, samples: &au, video: false },
            ],
        );
        let top: Vec<String> = boxes(&f).into_iter().map(|(k, _)| k).collect();
        assert_eq!(top, ["moof", "mdat"]);
        let mfhd = find(&f, &["moof", "mfhd"]).unwrap();
        assert_eq!(u32::from_be_bytes(mfhd[4..8].try_into().unwrap()), 7);
        let tfdt = find(&f, &["moof", "traf", "tfdt"]).unwrap();
        assert_eq!(u64::from_be_bytes(tfdt[4..12].try_into().unwrap()), 90_000);
        // 映像の trun の data_offset は mdat の中身の先頭を指す
        let trun = find(&f, &["moof", "traf", "trun"]).unwrap();
        let off = u32::from_be_bytes(trun[8..12].try_into().unwrap()) as usize;
        let moof_len = boxes(&f)[0].1.len() + 8;
        assert_eq!(off, moof_len + 8);
        assert_eq!(&f[off..off + 5], &[0, 0, 0, 1, 0x65]);
        assert_eq!(&f[off + 10..off + 13], &[1, 2, 3], "音声は映像の後");
    }

    #[test]
    fn fragmenter_durations_and_audio() {
        let mut fr = Fragmenter::new(0, 48_000);
        let now = Instant::now();
        let vf = |t: i64, key| {
            VideoFrame::new(t, t, key, Bytes::from_static(&[0, 0, 0, 1, 9, 0x10, 0, 0, 0, 1, 0x65, 1]), now)
        };
        let af = |t: i64| {
            std::sync::Arc::new(AudioFrame {
                pts_us: t,
                duration_us: 21_333,
                data: Bytes::from_static(&[7]),
                arrival: now,
            })
        };
        for i in 0..10 {
            fr.push_audio(af(1_000_000 - 30_000 + i * 21_333));
        }
        for (i, t) in [1_000_000i64, 1_033_333, 1_066_667].iter().enumerate() {
            fr.advance(*t);
            fr.hold(&vf(*t, i == 0));
        }
        fr.advance(1_100_000);
        let f = fr.flush(1_100_000).unwrap();
        assert!(f.independent);
        assert_eq!((f.start_dts_us, f.end_dts_us, f.duration_us), (1_000_000, 1_100_000, 100_000));
        let trun = find(&f.data, &["moof", "traf", "trun"]).unwrap();
        assert_eq!(u32::from_be_bytes(trun[4..8].try_into().unwrap()), 3);
        // 長さの合計は 0.1 秒(9000)
        let durs: u32 = (0..3).map(|i| u32::from_be_bytes(trun[12 + i * 16..16 + i * 16].try_into().unwrap())).sum();
        assert_eq!(durs, 9000);
        // AUD は落ちる
        let mdat = find(&f.data, &["mdat"]).unwrap();
        assert_eq!(&mdat[..6], &[0, 0, 0, 2, 0x65, 1]);
        // 音声は映像の始まりより前を捨て、終わりより前だけ入る(1.0〜1.1 秒の 5 つ)
        let trafs: Vec<_> = boxes(find(&f.data, &["moof"]).unwrap()).into_iter().filter(|(k, _)| k == "traf").collect();
        assert_eq!(trafs.len(), 2);
        let atrun = find(trafs[1].1, &["trun"]).unwrap();
        assert_eq!(u32::from_be_bytes(atrun[4..8].try_into().unwrap()), 5);
        let atfdt = find(trafs[1].1, &["tfdt"]).unwrap();
        let base = u64::from_be_bytes(atfdt[4..12].try_into().unwrap());
        assert_eq!(base, ticks(1_000_000 - 30_000 + 2 * 21_333, 48_000) as u64);
    }
}
