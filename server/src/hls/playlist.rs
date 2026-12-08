//! LL-HLS のプレイリスト(マスターと画質ごとのメディアプレイリスト)の文字列を作る.

use std::fmt::Write;
use std::time::{SystemTime, UNIX_EPOCH};

use super::segmenter::{State, init_name};
use crate::streams::TrackInfo;

/// 部分セグメントを載せる、完成したセグメントの数(作っている途中のものに加えて)
const PARTS_OF_COMPLETE: u64 = 2;
/// プレイリストに載せる、完成したセグメントの数
const LIST_SEGMENTS: usize = 6;

/// マスタープレイリストの 1 画質
pub struct Variant<'a> {
    pub id: &'a str,
    pub video: TrackInfo,
}

/// マスタープレイリスト. `audio` は AAC の codec(なければ映像だけ). `q` は URI に付けるクエリ(`?token=…` か空)
pub fn master(variants: &[Variant], audio: Option<&TrackInfo>, q: &str) -> String {
    let mut o = String::from("#EXTM3U\n#EXT-X-VERSION:6\n#EXT-X-INDEPENDENT-SEGMENTS\n");
    for v in variants {
        let i = &v.video;
        // source の測る前・ABR の目標. 揺れの分 1 割増し
        let video_kbps = if i.bitrate_kbps > 0 { i.bitrate_kbps } else { 3000 };
        let audio_kbps = audio.map(|a| a.bitrate_kbps.max(64)).unwrap_or(0);
        let bandwidth = (video_kbps as u64 * 1100) + audio_kbps as u64 * 1000;
        let codecs = match audio {
            Some(a) => format!("{},{}", i.codec, a.codec),
            None => i.codec.clone(),
        };
        let _ = write!(o, "#EXT-X-STREAM-INF:BANDWIDTH={bandwidth},CODECS=\"{codecs}\"");
        if i.width > 0 && i.height > 0 {
            let _ = write!(o, ",RESOLUTION={}x{}", i.width, i.height);
        }
        if i.fps > 0.0 {
            let _ = write!(o, ",FRAME-RATE={:.3}", i.fps);
        }
        let _ = write!(o, "\n{}/index.m3u8{q}\n", v.id);
    }
    o
}

/// メディアプレイリスト
pub fn media(s: &State, part_target: f64, q: &str) -> String {
    let mut o = String::from("#EXTM3U\n#EXT-X-VERSION:6\n");
    let _ = writeln!(o, "#EXT-X-TARGETDURATION:{}", s.target);
    let _ = writeln!(o, "#EXT-X-SERVER-CONTROL:CAN-BLOCK-RELOAD=YES,PART-HOLD-BACK={:.3}", part_target * 3.0);
    let _ = writeln!(o, "#EXT-X-PART-INF:PART-TARGET={part_target:.3}");
    let complete: Vec<_> = s.segments.iter().filter(|x| x.complete).collect();
    let skip = complete.len().saturating_sub(LIST_SEGMENTS);
    let shown: Vec<_> = s.segments.iter().skip(skip).filter(|x| x.complete || !x.parts.is_empty()).collect();
    let (edge, edge_parts) = s.live_edge();
    let first = shown.first().map(|x| x.msn).unwrap_or(edge);
    let _ = writeln!(o, "#EXT-X-MEDIA-SEQUENCE:{first}");
    // 載せないセグメントの間の不連続も数える
    let first_init = shown.first().map(|x| x.init).or(s.latest_init()).unwrap_or(0);
    let mut prev_init = s.segments.front().map(|x| x.init);
    let mut disc = s.dropped_discontinuities;
    for x in s.segments.iter().take_while(|x| x.msn < first) {
        if prev_init != Some(x.init) {
            disc += 1;
        }
        prev_init = Some(x.init);
    }
    if prev_init.is_some_and(|p| p != first_init) {
        disc += 1;
    }
    if disc > 0 {
        let _ = writeln!(o, "#EXT-X-DISCONTINUITY-SEQUENCE:{disc}");
    }
    let _ = writeln!(o, "#EXT-X-MAP:URI=\"{}{q}\"", init_name(first_init));
    let mut prev_init = first_init;
    let last_complete = complete.last().map(|x| x.msn);
    for seg in shown {
        if seg.init != prev_init {
            let _ = writeln!(o, "#EXT-X-DISCONTINUITY\n#EXT-X-MAP:URI=\"{}{q}\"", init_name(seg.init));
            prev_init = seg.init;
        }
        let _ = writeln!(o, "#EXT-X-PROGRAM-DATE-TIME:{}", rfc3339(seg.pdt));
        let with_parts = !seg.complete || last_complete.is_some_and(|l| seg.msn + PARTS_OF_COMPLETE > l);
        if with_parts {
            for (i, p) in seg.parts.iter().enumerate() {
                let _ = write!(o, "#EXT-X-PART:DURATION={:.5},URI=\"{}.{i}.m4s{q}\"", p.duration, seg.msn);
                o.push_str(if p.independent { ",INDEPENDENT=YES\n" } else { "\n" });
            }
        }
        if seg.complete {
            let _ = write!(o, "#EXTINF:{:.5},\n{}.m4s{q}\n", seg.duration, seg.msn);
        }
    }
    if s.ended {
        o.push_str("#EXT-X-ENDLIST\n");
    } else {
        let _ = writeln!(o, "#EXT-X-PRELOAD-HINT:TYPE=PART,URI=\"{edge}.{edge_parts}.m4s{q}\"");
    }
    o
}

/// `2026-11-26T02:20:00.123Z`
pub fn rfc3339(t: SystemTime) -> String {
    let d = t.duration_since(UNIX_EPOCH).unwrap_or_default();
    let secs = d.as_secs() as i64;
    let (days, rem) = (secs.div_euclid(86_400), secs.rem_euclid(86_400));
    // 日数から年月日(Howard Hinnant の civil_from_days)
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + if month <= 2 { 1 } else { 0 };
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}.{:03}Z",
        rem / 3600,
        rem % 3600 / 60,
        rem % 60,
        d.subsec_millis()
    )
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use bytes::Bytes;

    use super::super::segmenter::{Part, Segment};
    use super::*;

    #[test]
    fn dates() {
        assert_eq!(rfc3339(UNIX_EPOCH), "1970-01-01T00:00:00.000Z");
        assert_eq!(rfc3339(UNIX_EPOCH + Duration::from_millis(1_795_659_600_123)), "2026-11-26T02:20:00.123Z");
        assert_eq!(rfc3339(UNIX_EPOCH + Duration::from_secs(951_782_400)), "2000-02-29T00:00:00.000Z");
    }

    #[test]
    fn master_and_media() {
        let v = TrackInfo {
            codec: "avc1.64001f".into(),
            width: 1280,
            height: 720,
            fps: 30.0,
            bitrate_kbps: 2000,
            ..Default::default()
        };
        let a = TrackInfo { codec: "mp4a.40.2".into(), bitrate_kbps: 128, ..Default::default() };
        let m = master(&[Variant { id: "source", video: v }], Some(&a), "?token=t");
        assert!(m.contains("BANDWIDTH=2328000,CODECS=\"avc1.64001f,mp4a.40.2\",RESOLUTION=1280x720,FRAME-RATE=30.000\nsource/index.m3u8?token=t\n"), "{m}");

        let part = |i: bool| Part { data: Bytes::new(), duration: 0.2, independent: i };
        let seg = |msn, n: usize, complete| Segment {
            msn,
            parts: (0..n).map(|i| part(i == 0)).collect(),
            duration: n as f64 * 0.2,
            complete,
            pdt: UNIX_EPOCH,
            init: 0,
            joined: Default::default(),
        };
        let mut s = State::new(2);
        for msn in 0..9 {
            s.segments.push_back(seg(msn, 10, true));
        }
        s.segments.push_back(seg(9, 3, false));
        let p = media(&s, 0.2, "");
        assert!(p.contains("#EXT-X-MAP:URI=\"init.mp4\"\n") && !p.contains("DISCONTINUITY"), "{p}");
        assert!(p.contains("#EXT-X-MEDIA-SEQUENCE:3\n"), "{p}");
        assert!(p.contains("#EXT-X-SERVER-CONTROL:CAN-BLOCK-RELOAD=YES,PART-HOLD-BACK=0.600\n"));
        assert!(p.contains("#EXT-X-PART-INF:PART-TARGET=0.200\n"));
        assert!(!p.contains("\"6.0.m4s\""), "古いセグメントの部分セグメントは載せない: {p}");
        assert!(p.contains("#EXT-X-PART:DURATION=0.20000,URI=\"7.0.m4s\",INDEPENDENT=YES\n"), "{p}");
        assert!(p.contains("#EXTINF:2.00000,\n8.m4s\n"));
        assert!(p.contains("\"9.2.m4s\"\n#EXT-X-PRELOAD-HINT:TYPE=PART,URI=\"9.3.m4s\"\n"), "{p}");

        // 初期化セグメントの替わり目: 載せないところ(1→2)と載せるところ(7→8)
        for x in s.segments.iter_mut() {
            x.init = match x.msn {
                0 => 0,
                1..=2 => 1,
                3..=7 => 2,
                _ => 3,
            };
        }
        s.dropped_discontinuities = 3;
        let p = media(&s, 0.2, "?token=t");
        assert!(p.contains("#EXT-X-DISCONTINUITY-SEQUENCE:5\n#EXT-X-MAP:URI=\"init-2.mp4?token=t\"\n"), "{p}");
        assert!(p.contains("7.m4s?token=t\n#EXT-X-DISCONTINUITY\n#EXT-X-MAP:URI=\"init-3.mp4?token=t\"\n"), "{p}");
    }
}
