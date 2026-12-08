//! Opus → AAC(LL-HLS の音声. WHIP の配信の音声は Opus なので).
//!
//! ```text
//! opus の Track → Opus を復号(Rust. 48kHz ステレオ)→ FFmpeg の標準入力(f32le)→ AAC-LC(FLV)を標準出力から読む → aac の Track
//! ```
//!
//! - FFmpeg は別プロセス(crates/deps と同じ探し方. 内蔵の `aac` エンコーダー). アプリが配る LGPL の最小構成の FFmpeg
//!   (tools/deps/build-ffmpeg.sh)にある形式だけを使う: 入力は `f32le`、出力は `flv`(ADTS の muxer は入っていない)
//! - aac の Track の受け手(LL-HLS の視聴)がいる間だけ動かす. いなくなって 3 秒たったら FFmpeg を止める
//! - 時刻: FFmpeg に入れたサンプル数から決める(AAC の 1 フレーム目は符号化の先読みの 1024 サンプル分前). Opus の時刻が飛んだら、
//!   1 秒までは無音で埋め、それより大きければ時刻を合わせ直す

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow};
use bytes::Bytes;
use parking_lot::Mutex;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::{Child, ChildStdout, Command};
use tokio::sync::broadcast::error::RecvError;

use crate::streams::{AudioFrame, Stream, TrackInfo};

const RATE: u32 = 48_000;
/// AAC の 1 フレームのサンプル数
const AAC_FRAME: i64 = 1024;
/// 48kHz・ステレオの AAC-LC の AudioSpecificConfig
pub const ASC_48K_STEREO: [u8; 2] = [0x11, 0x90];
/// 受け手がいなくなってから止めるまで
const IDLE_STOP: Duration = Duration::from_secs(3);
/// 受け手を確かめる間隔
const CHECK: Duration = Duration::from_millis(100);

/// FFmpeg の場所(設定 `[hls] ffmpeg`、なければ crates/deps の探し方)
pub fn find_ffmpeg(configured: &str) -> Option<PathBuf> {
    if !configured.is_empty() {
        return Some(PathBuf::from(configured)).filter(|p| p.is_file());
    }
    tsumami_deps::ffmpeg()
}

/// aac の Track の情報(Opus から作るもの)
pub fn aac_info(kbps: u32) -> TrackInfo {
    TrackInfo {
        codec: "mp4a.40.2".into(),
        sample_rate: RATE,
        channels: 2,
        bitrate_kbps: kbps,
        config: Some(Bytes::from_static(&ASC_48K_STEREO)),
        ..Default::default()
    }
}

/// 配信が終わるまで、aac の Track の受け手がいる間だけ Opus → AAC を動かす
pub async fn run(stream: Arc<Stream>, ffmpeg: PathBuf, kbps: u32) {
    stream.aac.set_info(aac_info(kbps));
    let mut tick = tokio::time::interval(CHECK);
    loop {
        tokio::select! {
            _ = tick.tick() => {}
            _ = stream.closed() => return,
        }
        if stream.aac.receivers() == 0 {
            continue;
        }
        tracing::info!("LL-HLS {}: Opus を AAC にします({})", stream.name, ffmpeg.display());
        match convert(&stream, &ffmpeg, kbps).await {
            Ok(()) => tracing::info!("LL-HLS {}: AAC にするのをやめました", stream.name),
            Err(e) => {
                tracing::warn!("LL-HLS {}: Opus を AAC にできません: {e:#}", stream.name);
                // すぐやり直さない
                tokio::select! {
                    _ = tokio::time::sleep(Duration::from_secs(5)) => {}
                    _ = stream.closed() => return,
                }
            }
        }
    }
}

/// FFmpeg に入れたサンプルと時刻の対応
#[derive(Default)]
struct Timing {
    /// 入れた最初のサンプルの時刻(マイクロ秒)
    base_us: i64,
    /// 入れたサンプルの数(1 チャネルあたり)
    fed: i64,
}

impl Timing {
    fn expected_us(&self) -> i64 {
        self.base_us + self.fed * 1_000_000 / RATE as i64
    }
}

async fn convert(stream: &Arc<Stream>, ffmpeg: &PathBuf, kbps: u32) -> Result<()> {
    let mut rx = stream.opus.subscribe();
    let mut child: Child = Command::new(ffmpeg)
        .args(["-hide_banner", "-loglevel", "error", "-nostdin"])
        .args(["-probesize", "32", "-analyzeduration", "0", "-fflags", "nobuffer"])
        .args(["-f", "f32le", "-ar", "48000", "-ac", "2", "-i", "pipe:0"])
        .args(["-c:a", "aac", "-b:a", &format!("{kbps}k"), "-f", "flv", "-flush_packets", "1", "pipe:1"])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::inherit())
        .kill_on_drop(true)
        .spawn()
        .with_context(|| format!("{} を起動できません", ffmpeg.display()))?;
    let mut stdin = child.stdin.take().context("FFmpeg の標準入力")?;
    let stdout = child.stdout.take().context("FFmpeg の標準出力")?;
    let timing = Arc::new(Mutex::new(None::<Timing>));
    let reader = tokio::spawn(read_flv(stdout, stream.clone(), timing.clone()));

    let mut dec = opus::Decoder::new(RATE, opus::Channels::Stereo).map_err(|e| anyhow!("Opus: {e}"))?;
    let mut pcm = vec![0f32; 5760 * 2];
    let mut idle_since: Option<Instant> = None;
    let mut check = tokio::time::interval(CHECK);
    let result = loop {
        let f: Arc<AudioFrame> = tokio::select! {
            r = rx.recv() => match r {
                Ok(f) => f,
                Err(RecvError::Lagged(n)) => {
                    tracing::debug!("LL-HLS {}: Opus を {n} フレーム取りこぼしました", stream.name);
                    continue;
                }
                Err(RecvError::Closed) => break Ok(()),
            },
            _ = check.tick() => {
                if stream.aac.receivers() == 0 {
                    let since = *idle_since.get_or_insert_with(Instant::now);
                    if since.elapsed() >= IDLE_STOP {
                        break Ok(());
                    }
                } else {
                    idle_since = None;
                }
                continue;
            }
            _ = stream.closed() => break Ok(()),
        };
        let n = match dec.decode_float(&f.data, &mut pcm, false) {
            Ok(n) => n,
            Err(e) => {
                tracing::debug!("Opus を復号できません: {e}");
                continue;
            }
        };
        // 時刻: 飛んだら 1 秒までは無音で埋め、それより大きい・戻ったら合わせ直す
        let mut silence = 0i64;
        {
            let mut t = timing.lock();
            let t = t.get_or_insert(Timing { base_us: f.pts_us, fed: 0 });
            let gap = f.pts_us - t.expected_us();
            if gap > 30_000 && gap <= 1_000_000 {
                silence = gap * RATE as i64 / 1_000_000;
            } else if !(-100_000..=1_000_000).contains(&gap) {
                t.base_us = f.pts_us - t.fed * 1_000_000 / RATE as i64;
            }
            t.fed += silence + n as i64;
        }
        let mut bytes = Vec::with_capacity((silence as usize + n) * 8);
        bytes.resize(silence as usize * 8, 0);
        for s in &pcm[..n * 2] {
            bytes.extend_from_slice(&s.to_le_bytes());
        }
        if let Err(e) = stdin.write_all(&bytes).await {
            break Err(anyhow!("FFmpeg に書けません: {e}"));
        }
    };
    drop(stdin);
    let _ = tokio::time::timeout(Duration::from_secs(1), reader).await;
    let _ = child.kill().await;
    result
}

/// FLV の音声タグから AAC のフレームを取り出して aac の Track に流す
async fn read_flv(mut out: ChildStdout, stream: Arc<Stream>, timing: Arc<Mutex<Option<Timing>>>) {
    let mut buf: Vec<u8> = Vec::with_capacity(8192);
    let mut chunk = vec![0u8; 4096];
    let mut index: i64 = 0;
    let mut header = false;
    loop {
        let n = match out.read(&mut chunk).await {
            Ok(0) | Err(_) => return,
            Ok(n) => n,
        };
        buf.extend_from_slice(&chunk[..n]);
        if !header {
            // FLV のヘッダー(9 バイト)と、最初のタグの前の大きさ(4 バイト)
            if buf.len() < 13 {
                continue;
            }
            if &buf[..3] != b"FLV" {
                tracing::warn!("LL-HLS {}: FFmpeg の出力が FLV ではありません", stream.name);
                return;
            }
            buf.drain(..13);
            header = true;
        }
        while let Some((kind, body, len)) = flv_tag(&buf) {
            // 音声のタグで、AAC の生のフレーム(1. 0 は AudioSpecificConfig)
            if kind == 8 && body.len() > 2 && body[0] >> 4 == 10 && body[1] == 1 {
                let frame = Bytes::copy_from_slice(&body[2..]);
                // 1 フレーム目は先読み(1024 サンプル)の分、入れたサンプルより前
                let base = timing.lock().as_ref().map(|t| t.base_us).unwrap_or(0);
                let pts_us = base + (index - 1) * AAC_FRAME * 1_000_000 / RATE as i64;
                index += 1;
                stream.aac.send(AudioFrame {
                    pts_us,
                    duration_us: AAC_FRAME * 1_000_000 / RATE as i64,
                    data: frame,
                    arrival: Instant::now(),
                });
            }
            buf.drain(..len);
        }
    }
}

/// FLV のタグ 1 つ: (種類, 中身, 後ろの大きさの欄までの長さ). 足りなければ None
pub fn flv_tag(b: &[u8]) -> Option<(u8, &[u8], usize)> {
    if b.len() < 11 {
        return None;
    }
    let size = ((b[1] as usize) << 16) | ((b[2] as usize) << 8) | b[3] as usize;
    let len = 11 + size + 4;
    (b.len() >= len).then(|| (b[0], &b[11..11 + size], len))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::streams::{AudioCodec, Hub, Ingest};

    #[test]
    fn flv_tags() {
        // 音声のタグ(中身 4 バイト: AAC の生のフレーム 2 バイト)と後ろの大きさ
        let mut t = vec![8, 0, 0, 4, 0, 0, 0, 0, 0, 0, 0, 0xaf, 1, 0x21, 0x10];
        t.extend_from_slice(&15u32.to_be_bytes());
        assert_eq!(flv_tag(&t), Some((8, &[0xaf, 1, 0x21, 0x10][..], 19)));
        assert_eq!(flv_tag(&t[..18]), None);
    }

    /// FFmpeg があれば、Opus(440Hz)が受け手のいる間だけ AAC になり、時刻が Opus と合うこと
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn opus_to_aac_while_someone_listens() {
        let Some(ff) = find_ffmpeg("") else {
            eprintln!("FFmpeg がないので飛ばします");
            return;
        };
        let hub = Hub::new();
        let p = hub.publish("a", Ingest::Whip, None, Some(AudioCodec::Opus)).unwrap();
        let s = p.stream.clone();
        tokio::spawn(run(s.clone(), ff, 128));
        // 受け手がいなければ動かない
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(s.aac.info().codec, "mp4a.40.2");
        let mut rx = s.aac.subscribe();
        let mut enc = opus::Encoder::new(48_000, opus::Channels::Stereo, opus::Application::Audio).unwrap();
        let mut out = vec![0u8; 1500];
        let start_pts = 5_000_000i64;
        let sender = {
            let s = s.clone();
            tokio::spawn(async move {
                for i in 0..100i64 {
                    let pcm: Vec<f32> = (0..960)
                        .flat_map(|k| {
                            let v = ((i * 960 + k) as f32 * 440.0 * std::f32::consts::TAU / 48_000.0).sin() * 0.5;
                            [v, v]
                        })
                        .collect();
                    let n = enc.encode_float(&pcm, &mut out).unwrap();
                    s.opus.send(AudioFrame {
                        pts_us: start_pts + i * 20_000,
                        duration_us: 20_000,
                        data: Bytes::copy_from_slice(&out[..n]),
                        arrival: Instant::now(),
                    });
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            })
        };
        let first = tokio::time::timeout(Duration::from_secs(5), rx.recv()).await.unwrap().unwrap();
        // 1 フレーム目は先読みの分(1024 サンプル)、入れた最初の Opus より前(受け手を見つけるまでの Opus は使わない)
        let lead = first.pts_us - (start_pts - 21_333);
        assert!(lead % 20_000 == 0 && (0..=400_000).contains(&lead), "{}", first.pts_us);
        let second = rx.recv().await.unwrap();
        assert_eq!(second.pts_us - first.pts_us, 21_333);
        sender.await.unwrap();
        drop(rx);
        drop(p);
    }
}
