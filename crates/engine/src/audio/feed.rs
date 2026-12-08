//! 外から届く音声(サーバーの配信を WHEP で受けたものなど)を自分のチャネルの入力にする.
//!
//! 受け取る側([`OpusFeed`])が Opus を復号してリングバッファに入れ、エンジンは 10ms ごとに [`pop_feed`] で取り出す.
//! 遅れを小さく保つため、溜めは少しだけにする: 始め(と足りなくなった後)は [`PREBUFFER`] まで溜めてから鳴らし、
//! [`MAX_BUFFER`] を超えたら(送り手の時計が速い・まとめて届いた)[`PREBUFFER`] まで古いものを捨てる.

use std::sync::Arc;

use anyhow::{Result, anyhow};

use super::io::Ring;
use super::{FRAME, RATE};

/// 鳴らし始める前に溜める量(サンプル数. 40ms)
pub const PREBUFFER: usize = FRAME * 4;
/// これより溜まったら捨てる(120ms)
pub const MAX_BUFFER: usize = FRAME * 12;
/// 欠けたとき PLC で埋める長さの上限(60ms. これより長い欠けは埋めずに詰める)
const MAX_GAP: u64 = 2880;

/// Opus のパケットを復号してリングバッファ(ステレオ)に入れる
pub struct OpusFeed {
    decoder: opus::Decoder,
    ring: Arc<Ring>,
    /// 次に届くはずの RTP 時刻(48kHz)
    next: Option<u64>,
    buf: Vec<f32>,
}

impl OpusFeed {
    pub fn new(ring: Arc<Ring>) -> Result<OpusFeed> {
        let decoder = opus::Decoder::new(RATE, opus::Channels::Stereo).map_err(|e| anyhow!("Opus: {e}"))?;
        // Opus の 1 パケットは最大 120ms
        Ok(OpusFeed { decoder, ring, next: None, buf: vec![0.0; 5760 * 2] })
    }

    /// 届いたパケット. `rtp` は 48kHz の RTP 時刻. 遅れて届いたもの(前のパケットより前)は捨てる
    pub fn push(&mut self, rtp: u64, data: &[u8]) {
        if let Some(next) = self.next {
            if rtp < next {
                return;
            }
            // 欠けた分を PLC で埋める(2.5ms の倍数)
            let gap = (rtp - next) / 120 * 120;
            if gap > 0 && gap <= MAX_GAP {
                let n = gap as usize * 2;
                if let Ok(k) = self.decoder.decode_float(&[], &mut self.buf[..n], false) {
                    self.ring.push(&self.buf[..k * 2]);
                }
            }
        }
        match self.decoder.decode_float(data, &mut self.buf, false) {
            Ok(n) => {
                self.ring.push(&self.buf[..n * 2]);
                self.next = Some(rtp + n as u64);
            }
            Err(e) => tracing::debug!("Opus を復号できません: {e}"),
        }
    }

    /// つなぎ直したとき(RTP 時刻が変わる)
    pub fn reset(&mut self) {
        self.next = None;
        self.ring.clear();
    }
}

/// 10ms 分を取り出す(エンジンのスレッドから). `primed` は鳴らしているか(チャネルごとに覚える). 鳴らすものがなければ false(out は無音)
pub fn pop_feed(ring: &Ring, out: &mut [f32], primed: &mut bool) -> bool {
    let have = ring.len_frames();
    if !*primed {
        if have < PREBUFFER {
            out.fill(0.0);
            return false;
        }
        *primed = true;
    }
    if have > MAX_BUFFER {
        ring.skip_frames(have - PREBUFFER);
    }
    if !ring.pop_into(out) {
        // 足りなくなった: 溜め直してから鳴らす
        *primed = false;
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    fn packet(enc: &mut opus::Encoder, ms: usize) -> Vec<u8> {
        let pcm = vec![0.1f32; RATE as usize / 1000 * ms * 2];
        let mut out = vec![0u8; 4000];
        let n = enc.encode_float(&pcm, &mut out).unwrap();
        out.truncate(n);
        out
    }

    #[test]
    fn decodes_fills_gaps_and_keeps_latency_low() {
        let ring = Ring::new(2);
        let mut feed = OpusFeed::new(ring.clone()).unwrap();
        let mut enc = opus::Encoder::new(RATE, opus::Channels::Stereo, opus::Application::LowDelay).unwrap();
        // 20ms のパケット(ブラウザの WebRTC と同じ)
        feed.push(0, &packet(&mut enc, 20));
        assert_eq!(ring.len_frames(), 960);
        // 1 つ欠けた: PLC で 20ms 埋める
        feed.push(1920, &packet(&mut enc, 20));
        assert_eq!(ring.len_frames(), 960 * 3);
        // 遅れて届いたものは捨てる
        feed.push(960, &packet(&mut enc, 20));
        assert_eq!(ring.len_frames(), 960 * 3);

        let mut out = vec![0f32; FRAME * 2];
        let mut primed = false;
        // 40ms 溜まるまでは鳴らさない
        let small = Ring::new(2);
        small.push(&vec![0.0; FRAME * 2 * 3]);
        assert!(!pop_feed(&small, &mut out, &mut primed) && !primed);
        // 溜まったら鳴らす. 溜まりすぎたら 40ms まで捨てる
        ring.push(&vec![0.0; FRAME * 2 * 20]);
        assert!(pop_feed(&ring, &mut out, &mut primed) && primed);
        assert_eq!(ring.len_frames(), PREBUFFER - FRAME);
        // 足りなくなったら溜め直す
        for _ in 0..3 {
            pop_feed(&ring, &mut out, &mut primed);
        }
        assert!(primed);
        pop_feed(&ring, &mut out, &mut primed);
        assert!(!primed);
        feed.reset();
        assert_eq!(ring.len_frames(), 0);
    }
}
