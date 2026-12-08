//! RTMP 配信. H.264(Annex B)を IVF に包んで FFmpeg の標準入力に、音声(48kHz ステレオの f32)をローカルの TCP で渡し、
//! FFmpeg が AAC に変換して FLV で RTMP サーバーに送る.
//!
//! 映像のタイムスタンプは、開始してからの時間(ミリ秒)を IVF のフレームに書く. 音声は途切れなく流れる前提で
//! サンプル数がタイムスタンプになるので、FFmpeg が音声の入力につないできたときに、それまでの時間分の無音を先に送ってそろえる.

use std::io::Write;
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::Arc;
use std::time::Instant;

use anyhow::{Context, Result};
use parking_lot::Mutex;

pub struct Rtmp {
    child: Mutex<Child>,
    video: Mutex<Option<ChildStdin>>,
    audio: Arc<Mutex<Option<TcpStream>>>,
    start: Instant,
}

impl Drop for Rtmp {
    fn drop(&mut self) {
        self.video.lock().take();
        self.audio.lock().take();
        let mut c = self.child.lock();
        // 入力を閉じると FFmpeg は書き終えて止まる. 止まらなければ強制終了
        for _ in 0..30 {
            if let Ok(Some(_)) = c.try_wait() {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        let _ = c.kill();
    }
}

/// IVF のファイルヘッダー(H.264、時間の単位は 1/1000 秒)
fn ivf_header(width: u32, height: u32) -> Vec<u8> {
    let mut h = Vec::with_capacity(32);
    h.extend_from_slice(b"DKIF");
    h.extend_from_slice(&0u16.to_le_bytes());
    h.extend_from_slice(&32u16.to_le_bytes());
    h.extend_from_slice(b"H264");
    h.extend_from_slice(&(width as u16).to_le_bytes());
    h.extend_from_slice(&(height as u16).to_le_bytes());
    h.extend_from_slice(&1000u32.to_le_bytes());
    h.extend_from_slice(&1u32.to_le_bytes());
    h.extend_from_slice(&0u32.to_le_bytes());
    h.extend_from_slice(&0u32.to_le_bytes());
    h
}

/// URL のうち、ログに出してはいけない部分(URL 全体、パスとクエリ、その中の長い部分). 長いものから順に
fn secrets_in(url: &str) -> Vec<(String, String)> {
    let shown = crate::redact_url(url);
    let mut v = vec![(url.to_string(), shown.clone())];
    if let Ok(u) = url::Url::parse(url) {
        let tail = match u.query() {
            Some(q) => format!("{}?{q}", u.path()),
            None => u.path().to_string(),
        };
        if tail.len() > 1 {
            v.push((tail.clone(), "/…".into()));
        }
        for part in tail.split(['/', '?', '&', '=']).filter(|p| p.len() >= 6) {
            v.push((part.to_string(), "…".into()));
        }
    }
    v.sort_by_key(|(s, _)| std::cmp::Reverse(s.len()));
    v
}

fn redact(line: &str, secrets: &[(String, String)]) -> String {
    secrets.iter().fold(line.to_string(), |l, (s, r)| l.replace(s.as_str(), r))
}

impl Rtmp {
    /// width・height は映像の大きさ、audio_kbps は AAC のビットレート
    pub fn start(ffmpeg: &Path, url: &str, width: u32, height: u32, audio_kbps: u32) -> Result<Rtmp> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let port = listener.local_addr()?.port();
        let mut child = Command::new(ffmpeg)
            .args(["-hide_banner", "-loglevel", "warning"])
            // 映像の中身を調べる時間を短くする(配信の遅れになる)
            .args(["-analyzeduration", "500000", "-f", "ivf", "-i", "pipe:0"])
            .args(["-f", "f32le", "-ar", "48000", "-ac", "2", "-i"])
            .arg(format!("tcp://127.0.0.1:{port}"))
            .args(["-map", "0:v", "-map", "1:a", "-c:v", "copy", "-c:a", "aac", "-b:a"])
            .arg(format!("{audio_kbps}k"))
            .args(["-f", "flv"])
            .arg(url)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .context("FFmpeg を起動できません")?;
        // FFmpeg のメッセージには URL(ストリームキー入り)がそのまま出るので、伏せてからログに出す
        if let Some(err) = child.stderr.take() {
            let secrets = secrets_in(url);
            std::thread::spawn(move || {
                use std::io::BufRead;
                for line in std::io::BufReader::new(err).lines().map_while(Result::ok) {
                    tracing::warn!("FFmpeg(RTMP): {}", redact(&line, &secrets));
                }
            });
        }
        let mut video = child.stdin.take();
        if let Some(v) = video.as_mut() {
            v.write_all(&ivf_header(width, height))?;
        }
        let start = Instant::now();
        // FFmpeg は映像の入力を調べ終わってから音声の TCP につないでくるので、待ち受けは別スレッドで.
        // つないできたら、開始からの時間分の無音を送ってから音声を流す
        let audio = Arc::new(Mutex::new(None));
        let a = audio.clone();
        std::thread::spawn(move || {
            if let Ok((mut s, _)) = listener.accept() {
                let _ = s.set_nodelay(true);
                let mut g = a.lock();
                let samples = (start.elapsed().as_secs_f64() * 48_000.0) as usize * 2;
                if s.write_all(&vec![0u8; samples * 4]).is_ok() {
                    *g = Some(s);
                }
            }
        });
        Ok(Rtmp { child: Mutex::new(child), video: Mutex::new(video), audio, start })
    }

    /// 動いているか(FFmpeg が終わっていないか)
    pub fn is_alive(&self) -> bool {
        matches!(self.child.lock().try_wait(), Ok(None))
    }

    /// 1 フレーム分の H.264. 時刻は呼んだ時刻にする
    pub fn send_video(&self, h264: &[u8]) {
        let pts = self.start.elapsed().as_millis() as u64;
        let mut g = self.video.lock();
        if let Some(w) = g.as_mut() {
            let mut b = Vec::with_capacity(h264.len() + 12);
            b.extend_from_slice(&(h264.len() as u32).to_le_bytes());
            b.extend_from_slice(&pts.to_le_bytes());
            b.extend_from_slice(h264);
            if w.write_all(&b).is_err() {
                g.take();
            }
        }
    }

    /// 48kHz ステレオ(interleaved)
    pub fn send_audio(&self, samples: &[f32]) {
        let mut g = self.audio.lock();
        if let Some(s) = g.as_mut() {
            let mut b = Vec::with_capacity(samples.len() * 4);
            for v in samples {
                b.extend_from_slice(&v.to_le_bytes());
            }
            if s.write_all(&b).is_err() {
                g.take();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ストリームキーを伏せる() {
        let url = "rtmp://live.example.com/app/sk_live_0123456789";
        let s = secrets_in(url);
        let line = format!("[flv @ 0x1] {url}: Input/output error (playpath sk_live_0123456789)");
        let r = redact(&line, &s);
        assert!(!r.contains("sk_live_0123456789"), "{r}");
        assert!(r.contains("rtmp://live.example.com/…"), "{r}");
    }
}
