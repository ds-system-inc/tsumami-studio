//! AAC → Opus(RTMP の音声を WebRTC の視聴で流すため).
//!
//! AAC-LC を Rust(symphonia)で PCM に戻し、48kHz に直して([`tsumami_engine::audio::resample`])Opus(20ms)にする.
//! 使う人(opus の Track の受け手)がいる間だけ動かす. いないときは何もせず、現れたら次の AAC のフレームから始める.
//! 時刻は始めた AAC のフレームの時刻からサンプル数で進め、AAC の時刻と 100ms 以上ずれたら合わせ直す(送る側の途切れなど).

use std::sync::Arc;
use std::time::Instant;

use anyhow::{Context, Result, anyhow, bail};
use bytes::Bytes;
use symphonia::core::audio::SampleBuffer;
use symphonia::core::codecs::{CODEC_TYPE_AAC, CodecParameters, Decoder, DecoderOptions};
use symphonia::core::formats::Packet;
use symphonia::default::codecs::AacDecoder;
use tsumami_engine::audio::resample::Resampler;

use super::AudioIn;
use crate::streams::{AudioCodec, Stream, TrackInfo};

const RATE: u32 = 48_000;
/// Opus の 1 フレーム(20ms)
const FRAME: usize = 960;

/// AudioSpecificConfig(FLV・MP4 の AAC の設定)
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AacConfig {
    /// 2 = AAC-LC
    pub object_type: u8,
    pub sample_rate: u32,
    pub channels: u16,
}

impl AacConfig {
    pub fn parse(b: &[u8]) -> Result<AacConfig> {
        if b.len() < 2 {
            bail!("AudioSpecificConfig が短すぎます");
        }
        const RATES: [u32; 13] =
            [96000, 88200, 64000, 48000, 44100, 32000, 24000, 22050, 16000, 12000, 11025, 8000, 7350];
        let object_type = b[0] >> 3;
        let idx = ((b[0] & 7) << 1) | (b[1] >> 7);
        let sample_rate = *RATES.get(idx as usize).context("AAC のサンプリングレートが不正です")?;
        let channels = ((b[1] >> 3) & 0xf) as u16;
        Ok(AacConfig { object_type, sample_rate, channels })
    }

    /// RFC 6381 の書き方
    pub fn codec(&self) -> String {
        format!("mp4a.40.{}", self.object_type)
    }
}

struct Running {
    decoder: AacDecoder,
    resampler: Resampler,
    encoder: opus::Encoder,
    /// 48kHz の PCM(interleaved)の残り
    pcm: Vec<f32>,
    /// 最初の出力の時刻と、それからのサンプル数
    base_us: i64,
    emitted: u64,
}

pub struct AacToOpus {
    asc: Box<[u8]>,
    cfg: AacConfig,
    out: AudioIn,
    run: Option<Running>,
    failed: bool,
}

impl AacToOpus {
    pub fn new(stream: &Arc<Stream>, asc: &[u8]) -> Result<AacToOpus> {
        let cfg = AacConfig::parse(asc)?;
        if cfg.object_type != 2 || !(1..=2).contains(&cfg.channels) {
            bail!("AAC-LC の 1〜2 チャネルだけ Opus に直せます({cfg:?})");
        }
        let info = TrackInfo { codec: "opus".into(), sample_rate: RATE, channels: cfg.channels, ..Default::default() };
        let out = AudioIn::new(stream, AudioCodec::Opus, info);
        Ok(AacToOpus { asc: asc.into(), cfg, out, run: None, failed: false })
    }

    fn start(&self) -> Result<Running> {
        let mut params = CodecParameters::new();
        params.for_codec(CODEC_TYPE_AAC).with_extra_data(self.asc.clone());
        let decoder = AacDecoder::try_new(&params, &DecoderOptions::default()).map_err(|e| anyhow!("AAC: {e}"))?;
        let ch = if self.cfg.channels == 1 { opus::Channels::Mono } else { opus::Channels::Stereo };
        let mut encoder = opus::Encoder::new(RATE, ch, opus::Application::Audio).map_err(|e| anyhow!("Opus: {e}"))?;
        let _ = encoder.set_bitrate(opus::Bitrate::Bits(if self.cfg.channels == 1 { 64_000 } else { 128_000 }));
        Ok(Running {
            decoder,
            resampler: Resampler::new(self.cfg.sample_rate, RATE, self.cfg.channels as usize),
            encoder,
            pcm: vec![],
            base_us: 0,
            emitted: 0,
        })
    }

    /// AAC のフレーム 1 つ(ADTS なし)
    pub fn push(&mut self, pts_us: i64, aac: &[u8], arrival: Instant) {
        if self.out.track.receivers() == 0 {
            self.run = None;
            return;
        }
        if self.run.is_none() && !self.failed {
            match self.start() {
                Ok(mut r) => {
                    r.base_us = pts_us;
                    self.run = Some(r);
                }
                Err(e) => {
                    tracing::warn!("AAC を Opus に直せません: {e:#}");
                    self.failed = true;
                }
            }
        }
        let ch = self.cfg.channels as usize;
        let Some(r) = self.run.as_mut() else { return };
        // 時刻が 100ms 以上ずれたら、この AAC のフレームの時刻に合わせ直す
        let pending_us = (r.pcm.len() / ch) as i64 * 1_000_000 / RATE as i64;
        let expected = r.base_us + (r.emitted as i64 * 1_000_000 / RATE as i64) + pending_us;
        if (expected - pts_us).abs() > 100_000 {
            r.base_us = pts_us - pending_us;
            r.emitted = 0;
        }
        let decoded = match r.decoder.decode(&Packet::new_from_slice(0, 0, 1024, aac)) {
            Ok(buf) => {
                let mut sb = SampleBuffer::<f32>::new(buf.capacity() as u64, *buf.spec());
                sb.copy_interleaved_ref(buf);
                sb.samples().to_vec()
            }
            Err(e) => {
                tracing::debug!("AAC を復号できません: {e}");
                return;
            }
        };
        r.resampler.process(&decoded, &mut r.pcm);
        let mut out = vec![0u8; 4000];
        while r.pcm.len() >= FRAME * ch {
            let frame: Vec<f32> = r.pcm.drain(..FRAME * ch).collect();
            let pts = r.base_us + (r.emitted as i64 * 1_000_000 / RATE as i64);
            r.emitted += FRAME as u64;
            match r.encoder.encode_float(&frame, &mut out) {
                Ok(n) => self.out.push(pts, 20_000, Bytes::copy_from_slice(&out[..n]), arrival),
                Err(e) => tracing::debug!("Opus に符号化できません: {e}"),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::streams::{Hub, Ingest};

    /// 48kHz ステレオの AAC-LC の設定と、無音のフレーム(FFmpeg で作ったもの)
    pub const ASC: [u8; 2] = [0x11, 0x90];
    pub const SILENT: [u8; 6] = [0x21, 0x10, 0x04, 0x60, 0x8c, 0x1c];

    #[test]
    fn audio_specific_config() {
        let c = AacConfig::parse(&ASC).unwrap();
        assert_eq!(c, AacConfig { object_type: 2, sample_rate: 48000, channels: 2 });
        assert_eq!(c.codec(), "mp4a.40.2");
        assert_eq!(AacConfig::parse(&[0x12, 0x10]).unwrap().sample_rate, 44100);
    }

    #[tokio::test]
    async fn converts_only_while_someone_listens() {
        let hub = Hub::new();
        let p = hub.publish("a", Ingest::Rtmp, None, Some(AudioCodec::Aac)).unwrap();
        let mut conv = AacToOpus::new(&p.stream, &ASC).unwrap();
        let now = Instant::now();
        // 受け手がいなければ何もしない
        conv.push(0, &SILENT, now);
        assert!(conv.run.is_none());
        let mut rx = p.stream.opus.subscribe();
        // 1024 サンプル × 30 = 640ms 分 → 20ms のフレームが 30 前後
        for i in 0..30i64 {
            conv.push(10_000 + i * 21_333, &SILENT, now);
        }
        let mut frames = vec![];
        while let Ok(f) = rx.try_recv() {
            frames.push(f);
        }
        assert!((28..=32).contains(&frames.len()), "{}", frames.len());
        assert_eq!(frames[0].pts_us, 10_000);
        assert_eq!(frames[1].pts_us - frames[0].pts_us, 20_000);
        assert_eq!(p.stream.opus.info().codec, "opus");
    }
}
