//! 一時的なテロップ(視聴者コメントなど). 配信の合成で、今のシーンの重ねる要素の上に、決めた時間だけ出す(設定には保存しない).
//! 見た目と表示・非表示のフェードは、シーンの重ねる要素(`tsumami_renderer::Overlay` のテロップ)と同じ仕組みを使う.
//! 出せるのは 1 つずつ. 新しいものを出すと、前のものはフェードして消える.

use std::time::{Duration, Instant};

use parking_lot::Mutex;
use tsumami_renderer::{Overlay, OverlayContent};

/// 消すときのフェードの長さ(過ぎたら一覧から外す)
pub const FADE: Duration = Duration::from_millis(400);
/// 1 行に出す文字数の上限(長いものは「…」で切る)
const MAX_CHARS: usize = 60;

struct Shown {
    overlay: Overlay,
    until: Instant,
}

#[derive(Default)]
pub struct Telops {
    list: Mutex<Vec<Shown>>,
    seq: Mutex<u64>,
}

impl Telops {
    /// テロップを出す. line1 は大きい文字(本文)、line2 は小さい文字(名前など)
    pub fn show(&self, line1: &str, line2: &str, dur: Duration, now: Instant) {
        let id = {
            let mut s = self.seq.lock();
            *s += 1;
            format!("telop-{s}")
        };
        let content = OverlayContent::Text { line1: clip(line1), line2: clip(line2) };
        let mut o = Overlay::new(&id, content);
        o.y = 0.72;
        let mut g = self.list.lock();
        // 配信していない(overlays が呼ばれない)ときも溜めない
        g.retain(|s| now < s.until + FADE);
        for s in g.iter_mut() {
            s.until = s.until.min(now);
        }
        g.push(Shown { overlay: o, until: now + dur });
    }

    /// 今重ねるもの. 時間が過ぎたものは見えない(フェードで消える)にし、フェードが終わったら外す
    pub fn overlays(&self, now: Instant) -> Vec<Overlay> {
        let mut g = self.list.lock();
        g.retain(|s| now < s.until + FADE);
        g.iter().map(|s| Overlay { visible: now < s.until, ..s.overlay.clone() }).collect()
    }

    /// 今出しているものを消す
    pub fn clear(&self, now: Instant) {
        for s in self.list.lock().iter_mut() {
            s.until = s.until.min(now);
        }
    }
}

/// 改行を空白にし、長いものを切る
fn clip(s: &str) -> String {
    let s: String = s.chars().map(|c| if c.is_control() { ' ' } else { c }).collect();
    let s = s.trim();
    if s.chars().count() > MAX_CHARS {
        format!("{}…", s.chars().take(MAX_CHARS - 1).collect::<String>())
    } else {
        s.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 決めた時間だけ出す() {
        let t = Telops::default();
        let now = Instant::now();
        assert!(t.overlays(now).is_empty());
        t.show("こんにちは\nみなさん", "たろう", Duration::from_secs(5), now);
        let o = t.overlays(now + Duration::from_secs(1));
        assert_eq!(o.len(), 1);
        assert!(o[0].visible);
        assert_eq!(o[0].content, OverlayContent::Text { line1: "こんにちは みなさん".into(), line2: "たろう".into() });
        // 新しいものを出すと、前のものは消える(フェード中は残る)
        let later = now + Duration::from_secs(2);
        t.show(&"あ".repeat(100), "はなこ", Duration::from_secs(5), later);
        let o = t.overlays(later);
        assert_eq!(o.len(), 2);
        assert!(!o[0].visible && o[1].visible && o[0].id != o[1].id);
        match &o[1].content {
            OverlayContent::Text { line1, .. } => assert_eq!(line1.chars().count(), MAX_CHARS),
            c => panic!("{c:?}"),
        }
        let o = t.overlays(later + FADE + Duration::from_millis(1));
        assert_eq!(o.len(), 1);
        // 時間が過ぎたら見えなくし、フェードの後に外す
        assert!(!t.overlays(later + Duration::from_secs(5)).iter().any(|o| o.visible));
        assert!(t.overlays(later + Duration::from_secs(6)).is_empty());
        t.show("x", "y", Duration::from_secs(5), later);
        t.clear(later);
        assert!(!t.overlays(later).iter().any(|o| o.visible));
    }
}
