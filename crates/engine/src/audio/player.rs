//! SE・BGM のプレイヤー.
//!
//! 登録した音声ファイルを 48kHz のステレオに変換してメモリに持ち、指示に従って鳴らす.
//! エンジンから 10ms ごとに `fill` で読まれる(プレイヤー 1 つが音声チャネル 1 つ).

use std::path::Path;
use std::sync::Arc;

use anyhow::{Context, Result, anyhow};
use parking_lot::Mutex;
use serde::Serialize;

use super::RATE;
use super::resample::Resampler;

/// 読み込んだ音(48kHz・ステレオ・interleaved)
pub struct Clip {
    pub name: String,
    pub samples: Arc<Vec<f32>>,
}

impl Clip {
    pub fn duration_sec(&self) -> f64 {
        self.samples.len() as f64 / 2.0 / RATE as f64
    }
}

/// 音声ファイルを読む(WAV・FLAC・MP3・Ogg Vorbis・AAC)
pub fn load(path: &Path) -> Result<Clip> {
    use symphonia::core::audio::SampleBuffer;
    use symphonia::core::codecs::DecoderOptions;
    use symphonia::core::formats::FormatOptions;
    use symphonia::core::io::MediaSourceStream;
    use symphonia::core::meta::MetadataOptions;
    use symphonia::core::probe::Hint;

    let file = std::fs::File::open(path).with_context(|| format!("{} を開けません", path.display()))?;
    let mss = MediaSourceStream::new(Box::new(file), Default::default());
    let mut hint = Hint::new();
    if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
        hint.with_extension(ext);
    }
    let probed = symphonia::default::get_probe()
        .format(&hint, mss, &FormatOptions::default(), &MetadataOptions::default())
        .context("対応していない形式です")?;
    let mut format = probed.format;
    let track = format.default_track().ok_or_else(|| anyhow!("音声がありません"))?;
    let track_id = track.id;
    let rate = track.codec_params.sample_rate.unwrap_or(RATE);
    let mut decoder = symphonia::default::get_codecs().make(&track.codec_params, &DecoderOptions::default())?;
    let mut stereo: Vec<f32> = vec![];
    let mut buf: Option<SampleBuffer<f32>> = None;
    loop {
        let packet = match format.next_packet() {
            Ok(p) => p,
            Err(symphonia::core::errors::Error::IoError(_)) => break,
            Err(e) => return Err(e.into()),
        };
        if packet.track_id() != track_id {
            continue;
        }
        let decoded = match decoder.decode(&packet) {
            Ok(d) => d,
            Err(symphonia::core::errors::Error::DecodeError(_)) => continue,
            Err(e) => return Err(e.into()),
        };
        let spec = *decoded.spec();
        let b = buf.get_or_insert_with(|| SampleBuffer::new(decoded.capacity() as u64, spec));
        if b.capacity() < decoded.capacity() {
            *b = SampleBuffer::new(decoded.capacity() as u64, spec);
        }
        b.copy_interleaved_ref(decoded);
        let ch = spec.channels.count();
        for f in b.samples().chunks_exact(ch) {
            stereo.push(f[0]);
            stereo.push(if ch > 1 { f[1] } else { f[0] });
        }
    }
    let samples = if rate != RATE {
        let mut rs = Resampler::new(rate, RATE, 2);
        let mut out = Vec::with_capacity(stereo.len() * RATE as usize / rate as usize + 16);
        rs.process(&stereo, &mut out);
        out
    } else {
        stereo
    };
    let name = path.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
    Ok(Clip { name, samples: Arc::new(samples) })
}

struct Voice {
    clip: usize,
    pos: usize,
    looped: bool,
    gain: f32,
    /// 1 サンプルごとの音量の変化(フェード)
    fade: f32,
    /// フェードアウトが終わったら消す
    stopping: bool,
}

/// 再生中の状態(UI 用)
#[derive(Debug, Clone, Serialize)]
pub struct Playing {
    pub clip: usize,
    pub position_sec: f64,
    pub looped: bool,
}

#[derive(Default)]
struct State {
    clips: Vec<Clip>,
    voices: Vec<Voice>,
    /// 同時に鳴らすのを 1 つだけにする(BGM 向け)
    exclusive: bool,
}

/// プレイヤー: エンジンから 10ms ごとに `fill` で読まれる
#[derive(Default)]
pub struct Player {
    state: Mutex<State>,
}

impl Player {
    pub fn new(exclusive: bool) -> Player {
        Player { state: Mutex::new(State { exclusive, ..Default::default() }) }
    }

    pub fn add_clip(&self, clip: Clip) -> usize {
        let mut g = self.state.lock();
        g.clips.push(clip);
        g.clips.len() - 1
    }

    pub fn remove_clip(&self, i: usize) {
        let mut g = self.state.lock();
        if i < g.clips.len() {
            g.clips.remove(i);
            g.voices.retain(|v| v.clip != i);
            for v in g.voices.iter_mut() {
                if v.clip > i {
                    v.clip -= 1;
                }
            }
        }
    }

    pub fn clips(&self) -> Vec<(String, f64)> {
        self.state.lock().clips.iter().map(|c| (c.name.clone(), c.duration_sec())).collect()
    }

    /// 鳴らす. fade_ms > 0 ならフェードイン
    pub fn play(&self, clip: usize, looped: bool, fade_ms: f32) {
        let mut g = self.state.lock();
        if clip >= g.clips.len() {
            return;
        }
        if g.exclusive {
            // ほかの音はフェードアウトして止める
            let f = fade_step(fade_ms.max(300.0));
            for v in g.voices.iter_mut() {
                v.stopping = true;
                v.fade = -f;
            }
        }
        let (gain, fade) = if fade_ms > 0.0 { (0.0, fade_step(fade_ms)) } else { (1.0, 0.0) };
        g.voices.push(Voice { clip, pos: 0, looped, gain, fade, stopping: false });
    }

    /// 止める(clip が None ならすべて). fade_ms > 0 ならフェードアウト
    pub fn stop(&self, clip: Option<usize>, fade_ms: f32) {
        let mut g = self.state.lock();
        for v in g.voices.iter_mut().filter(|v| clip.is_none_or(|c| c == v.clip)) {
            v.stopping = true;
            v.fade = if fade_ms > 0.0 { -fade_step(fade_ms) } else { -1.0 };
        }
    }

    pub fn playing(&self) -> Vec<Playing> {
        self.state
            .lock()
            .voices
            .iter()
            .filter(|v| !v.stopping)
            .map(|v| Playing { clip: v.clip, position_sec: v.pos as f64 / 2.0 / RATE as f64, looped: v.looped })
            .collect()
    }

    /// 1 フレーム分(ステレオ)を埋める
    pub fn fill(&self, out: &mut [f32]) {
        out.fill(0.0);
        let mut g = self.state.lock();
        let g = &mut *g;
        for v in g.voices.iter_mut() {
            let s = &g.clips[v.clip].samples;
            if s.is_empty() {
                v.stopping = true;
                v.gain = 0.0;
                continue;
            }
            for f in out.chunks_exact_mut(2) {
                if v.pos + 1 >= s.len() {
                    if v.looped {
                        v.pos = 0;
                    } else {
                        v.stopping = true;
                        v.gain = 0.0;
                        break;
                    }
                }
                v.gain = (v.gain + v.fade).clamp(0.0, 1.0);
                f[0] += s[v.pos] * v.gain;
                f[1] += s[v.pos + 1] * v.gain;
                v.pos += 2;
            }
        }
        g.voices.retain(|v| !(v.stopping && v.gain <= 0.0));
    }
}

fn fade_step(ms: f32) -> f32 {
    1.0 / (ms.max(1.0) * 0.001 * RATE as f32)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn clip(n: usize) -> Clip {
        Clip { name: "t".into(), samples: Arc::new(vec![0.5; n * 2]) }
    }

    #[test]
    fn plays_once_and_loops() {
        let p = Player::new(false);
        let a = p.add_clip(clip(100));
        p.play(a, false, 0.0);
        let mut out = vec![0f32; 960];
        p.fill(&mut out);
        assert_eq!(out[0], 0.5);
        assert_eq!(out[400], 0.0);
        assert!(p.playing().is_empty());
        p.play(a, true, 0.0);
        p.fill(&mut out);
        assert_eq!(out[900], 0.5);
        assert_eq!(p.playing().len(), 1);
        p.stop(None, 0.0);
        p.fill(&mut out);
        assert!(p.playing().is_empty());
    }

    #[test]
    fn exclusive_crossfades() {
        let p = Player::new(true);
        let a = p.add_clip(clip(48_000));
        let b = p.add_clip(clip(48_000));
        p.play(a, true, 0.0);
        p.play(b, true, 0.0);
        assert_eq!(p.playing().len(), 1);
    }
}
