//! LL-HLS と録画の結合テスト.
//! アプリの WHIP クライアント(Opus)とFFmpeg の RTMP(AAC. libx264 があるとき)から送り、プレイリストの形・部分セグメントの長さ・
//! ブロッキングの更新・初期化セグメントと moof の中身・画質の間でセグメントがそろうこと・見ている画質だけ変換すること・
//! 視聴トークン・録画(API で開始・停止・一覧・ダウンロード・削除、配信の終わりで閉じること、Webhook、ffprobe で読めること)を確かめる.

mod common;

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use common::*;

const LADDER: &str = "[abr]\nrenditions = [{ height = 240, kbps = 400 }, { height = 180, kbps = 250 }]";

/// 箱を読む: (種類, 中身) の並び
fn boxes(b: &[u8]) -> Vec<(String, &[u8])> {
    let mut out = vec![];
    let mut i = 0;
    while i + 8 <= b.len() {
        let size = u32::from_be_bytes(b[i..i + 4].try_into().unwrap()) as usize;
        assert!(size >= 8 && i + size <= b.len(), "箱の大きさが不正: {size}");
        out.push((String::from_utf8_lossy(&b[i + 4..i + 8]).to_string(), &b[i + 8..i + size]));
        i += size;
    }
    assert_eq!(i, b.len(), "箱の後ろに余り");
    out
}

fn find<'a>(b: &'a [u8], path: &[&str]) -> Vec<&'a [u8]> {
    let Some((first, rest)) = path.split_first() else { return vec![b] };
    boxes(b).into_iter().filter(|(k, _)| k == first).flat_map(|(_, body)| find(body, rest)).collect()
}

fn u32_at(b: &[u8], i: usize) -> u32 {
    u32::from_be_bytes(b[i..i + 4].try_into().unwrap())
}

/// 部分セグメント(moof + mdat)の中身: トラックごとの (track_id, 最初の復号時刻, サンプルの数, 最初のサンプルがキーフレームか)
fn parse_part(b: &[u8]) -> Vec<(u32, u64, u32, bool)> {
    let top: Vec<String> = boxes(b).into_iter().map(|(k, _)| k).collect();
    assert_eq!(top, ["moof", "mdat"], "部分セグメントは moof + mdat");
    find(b, &["moof", "traf"])
        .into_iter()
        .map(|traf| {
            let tfhd = find(traf, &["tfhd"])[0];
            let tfdt = find(traf, &["tfdt"])[0];
            let trun = find(traf, &["trun"])[0];
            let flags = u32_at(trun, 0) & 0xffffff;
            let key = flags & 0x400 != 0 && u32_at(trun, 12 + 8) == 0x0200_0000;
            (u32_at(tfhd, 4), u64::from_be_bytes(tfdt[4..12].try_into().unwrap()), u32_at(trun, 4), key)
        })
        .collect()
}

/// 初期化セグメントのトラックの形式(`avc1`・`mp4a` など)と映像の大きさ
fn parse_init(b: &[u8]) -> (Vec<String>, (u16, u16)) {
    let top: Vec<String> = boxes(b).into_iter().map(|(k, _)| k).collect();
    assert_eq!(top, ["ftyp", "moov"]);
    let mut kinds = vec![];
    let mut size = (0, 0);
    for stsd in find(b, &["moov", "trak", "mdia", "minf", "stbl", "stsd"]) {
        let kind = String::from_utf8_lossy(&stsd[12..16]).to_string();
        if kind == "avc1" {
            // stsd の頭 8 + 箱の頭 8 + 予約・参照 8 + 16 の後に幅・高さ
            size = (u16::from_be_bytes([stsd[40], stsd[41]]), u16::from_be_bytes([stsd[42], stsd[43]]));
        }
        kinds.push(kind);
    }
    assert!(!find(b, &["moov", "mvex", "trex"]).is_empty());
    (kinds, size)
}

/// メディアプレイリストの部分セグメント (URI, 長さ, INDEPENDENT)
fn parts(pl: &str) -> Vec<(String, f64, bool)> {
    pl.lines()
        .filter_map(|l| l.strip_prefix("#EXT-X-PART:"))
        .map(|l| {
            let d = l.split("DURATION=").nth(1).unwrap().split(',').next().unwrap().parse().unwrap();
            let uri = l.split("URI=\"").nth(1).unwrap().split('"').next().unwrap().to_string();
            (uri, d, l.contains("INDEPENDENT=YES"))
        })
        .collect()
}

/// 完成したセグメントの (EXT-X-PROGRAM-DATE-TIME, 長さ)
fn segments(pl: &str) -> Vec<(String, f64)> {
    let mut out = vec![];
    let mut pdt = String::new();
    for l in pl.lines() {
        if let Some(v) = l.strip_prefix("#EXT-X-PROGRAM-DATE-TIME:") {
            pdt = v.to_string();
        }
        if let Some(v) = l.strip_prefix("#EXTINF:") {
            out.push((pdt.clone(), v.trim_end_matches(',').parse().unwrap()));
        }
    }
    out
}

/// 部分セグメントは PART-TARGET 以下で、セグメントの最後のもの以外は PART-TARGET の 85% 以上(Safari はそうでないと再生しない).
/// PART-HOLD-BACK は PART-TARGET の 3 倍. PART-TARGET を返す
fn check_parts(pl: &str) -> f64 {
    let attr = |key: &str| -> f64 { pl.split(key).nth(1).unwrap().split(['\n', ',']).next().unwrap().parse().unwrap() };
    let part_target = attr("PART-TARGET=");
    assert!(pl.contains("#EXT-X-SERVER-CONTROL:CAN-BLOCK-RELOAD=YES,PART-HOLD-BACK="), "{pl}");
    assert!((attr("PART-HOLD-BACK=") - part_target * 3.0).abs() < 0.002, "{pl}");
    let lines: Vec<&str> = pl.lines().collect();
    for (i, line) in lines.iter().enumerate() {
        let Some(l) = line.strip_prefix("#EXT-X-PART:DURATION=") else { continue };
        let d: f64 = l.split(',').next().unwrap().parse().unwrap();
        assert!(d <= part_target, "{line} > {part_target}: {pl}");
        if lines.get(i + 1).is_some_and(|n| n.starts_with("#EXT-X-PART:")) {
            assert!(d >= part_target * 0.85, "{line} < 85%: {pl}");
        }
    }
    part_target
}

fn preload_hint(pl: &str) -> (u64, usize) {
    let l = pl.lines().find(|l| l.starts_with("#EXT-X-PRELOAD-HINT:")).expect("PRELOAD-HINT");
    let uri = l.split("URI=\"").nth(1).unwrap().split(".m4s").next().unwrap();
    let (m, p) = uri.split_once('.').unwrap();
    (m.parse().unwrap(), p.parse().unwrap())
}

async fn get(addr: std::net::SocketAddr, path: &str) -> HttpResponse {
    http(addr, "GET", path, &[], "").await
}

fn ffprobe() -> Option<PathBuf> {
    let ff = tsumami_deps::ffmpeg()?;
    let p = ff.with_file_name(if cfg!(windows) { "ffprobe.exe" } else { "ffprobe" });
    p.is_file().then_some(p)
}

/// ffprobe でストリームの (codec_name, start_time, duration) を読む
fn probe(file: &Path) -> Option<Vec<(String, f64, f64, serde_json::Value)>> {
    let p = ffprobe()?;
    let out = std::process::Command::new(p)
        .args(["-v", "error", "-show_streams", "-show_format", "-of", "json"])
        .arg(file)
        .output()
        .unwrap();
    assert!(out.status.success(), "ffprobe: {}", String::from_utf8_lossy(&out.stderr));
    let j: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    let fdur: f64 = j["format"]["duration"].as_str().and_then(|s| s.parse().ok()).unwrap_or(0.0);
    Some(
        j["streams"]
            .as_array()
            .unwrap()
            .iter()
            .map(|s| {
                let f = |k: &str| s[k].as_str().and_then(|v| v.parse().ok()).unwrap_or(fdur);
                (s["codec_name"].as_str().unwrap_or("").to_string(), f("start_time"), f("duration"), s.clone())
            })
            .collect(),
    )
}

/// ffmpeg(ffprobe と同じ場所のもの)でファイルを最後まで復号して、誤りがないこと
fn decode_ok(file: &Path) {
    let Some(ff) = ffprobe().map(|p| p.with_file_name(if cfg!(windows) { "ffmpeg.exe" } else { "ffmpeg" })) else {
        return;
    };
    let out = std::process::Command::new(ff)
        .args(["-v", "error", "-i"])
        .arg(file)
        .args(["-f", "null", "-"])
        .output()
        .unwrap();
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success() && err.trim().is_empty(), "復号の誤り: {err}");
}

fn temp_dir(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("tsumami-hls-test-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    d
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn ll_hls_and_recording_from_whip() {
    let _ = tracing_subscriber::fmt().with_env_filter("info,str0m=warn").try_init();
    let dir = temp_dir("whip");
    let extra = format!(
        "{LADDER}\n[viewer]\ntoken_secret = \"v\"\nrequire_token = true\n[recording]\nenabled = true\ndir = \"{}\"\nmax_files = 2",
        dir.display()
    );
    let (ctx, _stop) = start(config(None, &extra)).await;
    let addr = ctx.ports.http;
    let _publisher = publish(&ctx, 640, 360).await;
    let s = ctx.hub.get("main").unwrap();
    wait_for("画質", 5, || (s.renditions().len() == 3).then_some(())).await;
    let audio = tsumami_server::hls::aac::find_ffmpeg("").is_some();

    // 視聴トークン: なければ 401、違えば 403
    assert_eq!(get(addr, "/hls/main/master.m3u8").await.status, 401);
    assert_eq!(get(addr, "/hls/main/master.m3u8?token=bad").await.status, 403);
    assert_eq!(get(addr, "/hls/main/source/index.m3u8").await.status, 401);
    let auth = format!("Bearer {ADMIN}");
    let r = http(addr, "POST", "/api/v1/streams/main/viewer-tokens", &[("Authorization", &auth)], "").await;
    let token = r.json()["token"].as_str().unwrap().to_string();
    assert!(r.json()["urls"]["hls"].as_str().unwrap().ends_with(&format!("/hls/main/master.m3u8?token={token}")));
    let q = format!("?token={token}");

    // マスタープレイリスト: 画質ごとに CODECS・RESOLUTION・BANDWIDTH. URI にトークンを付ける
    let r = get(addr, &format!("/hls/main/master.m3u8{q}")).await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert_eq!(r.header("content-type"), Some("application/vnd.apple.mpegurl"));
    let m = r.body;
    assert_eq!(m.matches("#EXT-X-STREAM-INF:").count(), 3, "{m}");
    assert!(
        m.contains("RESOLUTION=640x360") && m.contains("RESOLUTION=426x240") && m.contains("RESOLUTION=320x180"),
        "{m}"
    );
    assert!(m.contains(&format!("\nsource/index.m3u8{q}\n")) && m.contains(&format!("\n240p/index.m3u8{q}\n")), "{m}");
    assert!(m.contains("BANDWIDTH=") && m.contains("CODECS=\"avc1."), "{m}");
    assert_eq!(m.contains(",mp4a.40.2\""), audio, "AAC は FFmpeg があるとき: {m}");

    // メディアプレイリスト(source). 初めは部分セグメントができるまで待つ
    let t0 = Instant::now();
    let r = get(addr, &format!("/hls/main/source/index.m3u8{q}")).await;
    assert_eq!(r.status, 200, "{}", r.body);
    eprintln!("初めのプレイリストまで {:?}", t0.elapsed());
    // セグメントがいくつかできるまで待つ(キーフレームは 1.2 秒ごと)
    tokio::time::sleep(Duration::from_secs(5)).await;
    let pl = get(addr, &format!("/hls/main/source/index.m3u8{q}")).await.body;
    eprintln!("{pl}");
    assert!(pl.starts_with("#EXTM3U\n"));
    // PART-TARGET は 5 フレーム(25fps)× 1.06 前後
    let part_target = check_parts(&pl);
    assert!((0.2..=0.22).contains(&part_target), "{pl}");
    assert!(pl.contains(&format!("#EXT-X-MAP:URI=\"init.mp4{q}\"")), "{pl}");
    assert!(pl.contains("#EXT-X-PROGRAM-DATE-TIME:"));
    let ps = parts(&pl);
    assert!(ps.len() >= 10, "{pl}");
    assert!(ps.iter().all(|(u, _, _)| u.ends_with(&format!(".m4s{q}"))));
    // セグメント(キーフレームごと)とその最初の部分セグメントは INDEPENDENT
    let segs = segments(&pl);
    assert!(segs.len() >= 2, "{pl}");
    // 最初のセグメントは途中のキーフレームから始まるので短いことがある
    assert!(segs.iter().skip(1).all(|(_, d)| (1.0..=2.5).contains(d)), "{segs:?}");
    let target: u32 = pl.lines().find_map(|l| l.strip_prefix("#EXT-X-TARGETDURATION:")).unwrap().parse().unwrap();
    assert!(segs.iter().all(|(_, d)| *d <= target as f64), "TARGETDURATION {target} {segs:?}");
    assert!(ps.iter().any(|p| p.2));

    // 初期化セグメント
    let r = get(addr, &format!("/hls/main/source/init.mp4{q}")).await;
    assert_eq!((r.status, r.header("content-type")), (200, Some("video/mp4")));
    let (kinds, size) = parse_init(&r.bytes);
    assert_eq!(kinds[0], "avc1");
    assert_eq!(size, (640, 360));
    assert_eq!(kinds.len() == 2 && kinds[1] == "mp4a", audio, "{kinds:?}");

    // ブロッキングの更新: 次の部分セグメント(PRELOAD-HINT)を求めると、できるまで待って、それを含むプレイリストを返す
    let (msn, part) = preload_hint(&pl);
    let pl = get(addr, &format!("/hls/main/source/index.m3u8{q}")).await.body;
    let (msn, part) = {
        let (m2, p2) = preload_hint(&pl);
        if (m2, p2) > (msn, part) { (m2, p2) } else { (msn, part) }
    };
    let t = Instant::now();
    let r = get(addr, &format!("/hls/main/source/index.m3u8{q}&_HLS_msn={msn}&_HLS_part={part}")).await;
    let waited = t.elapsed();
    assert_eq!(r.status, 200);
    assert!(r.body.contains(&format!("URI=\"{msn}.{part}.m4s{q}\"")), "{msn}.{part}: {}", r.body);
    assert!(waited < Duration::from_millis(1500), "{waited:?}");
    eprintln!("ブロッキングの更新: {msn}.{part} を {waited:?} 待った");
    // 先すぎる _HLS_msn は 400、_HLS_part だけも 400
    assert_eq!(get(addr, &format!("/hls/main/source/index.m3u8{q}&_HLS_msn={}", msn + 10)).await.status, 400);
    assert_eq!(get(addr, &format!("/hls/main/source/index.m3u8{q}&_HLS_part=1")).await.status, 400);

    // 部分セグメントの中身: 次の部分セグメントを先に求める(できるまで待つ)
    let (msn, part) = preload_hint(&r.body);
    let t = Instant::now();
    let r = get(addr, &format!("/hls/main/source/{msn}.{part}.m4s{q}")).await;
    assert_eq!(r.status, 200, "{}", r.body);
    eprintln!("部分セグメント {msn}.{part} を {:?} 待った", t.elapsed());
    let tracks = parse_part(&r.bytes);
    assert_eq!(tracks[0].0, 1);
    assert!((4..=6).contains(&tracks[0].2), "映像は 5 フレーム前後: {tracks:?}");
    if audio {
        assert!(tracks.len() == 2 && tracks[1].0 == 2 && tracks[1].2 >= 5, "音声(AAC 21.3ms)も入る: {tracks:?}");
        // 映像と音声の時刻がそろっている(映像 90kHz、音声 48kHz. 0.5 秒以内)
        let (v, a) = (tracks[0].1 as f64 / 90_000.0, tracks[1].1 as f64 / 48_000.0);
        assert!((v - a).abs() < 0.5, "映像 {v} 音声 {a}");
    }
    // セグメントの最初の部分セグメントはキーフレームから
    let pl = get(addr, &format!("/hls/main/source/index.m3u8{q}")).await.body;
    let first_indep = parts(&pl).into_iter().find(|p| p.2).unwrap();
    let r = get(addr, &format!("/hls/main/source/{}", first_indep.0)).await;
    assert!(parse_part(&r.bytes)[0].3, "INDEPENDENT の部分セグメントはキーフレームから");
    // セグメントそのもの(部分セグメントをつないだもの)
    let seg_uri = pl.lines().rfind(|l| !l.starts_with('#') && l.contains(".m4s")).unwrap();
    let r = get(addr, &format!("/hls/main/source/{seg_uri}")).await;
    assert_eq!(r.status, 200);
    assert!(boxes(&r.bytes).len() >= 10);
    // ない部分セグメント・画質
    assert_eq!(get(addr, &format!("/hls/main/source/{}.0.m4s{q}", msn + 50)).await.status, 404);
    assert_eq!(get(addr, &format!("/hls/main/999p/index.m3u8{q}")).await.status, 404);

    // 下の画質: LL-HLS で見ている 240p だけ変換する. セグメントの境目が source とそろう
    let r = get(addr, &format!("/hls/main/240p/index.m3u8{q}")).await;
    assert_eq!(r.status, 200);
    tokio::time::sleep(Duration::from_secs(5)).await;
    let (_, j) = api(addr, "GET", "/api/v1/streams/main").await;
    let rend = |id: &str| j["renditions"].as_array().unwrap().iter().find(|r| r["id"] == id).unwrap().clone();
    assert_eq!(rend("240p")["transcode"]["active"], true, "{j}");
    assert_eq!(rend("180p")["transcode"]["active"], false, "見ていない画質は変換しない: {j}");
    assert_eq!((j["viewers"]["whep"].as_u64(), j["viewers"]["hls"].as_u64()), (Some(0), Some(1)), "視聴者の数: {j}");
    let pl240 = get(addr, &format!("/hls/main/240p/index.m3u8{q}")).await.body;
    let pls = get(addr, &format!("/hls/main/source/index.m3u8{q}")).await.body;
    let (a, b) = (segments(&pl240), segments(&pls));
    let common: Vec<_> = a.iter().filter(|x| b.iter().any(|y| y.0 == x.0)).collect();
    assert!(common.len() >= 2, "セグメントの境目がそろう: 240p {a:?} source {b:?}");
    let r = get(addr, &format!("/hls/main/240p/init.mp4{q}")).await;
    assert_eq!(parse_init(&r.bytes).1, (426, 240));
    if audio {
        let (_, j) = api(addr, "GET", "/api/v1/streams/main").await;
        let aac = j["audio_tracks"].as_array().unwrap().iter().find(|t| t["format"] == "aac").cloned().unwrap();
        assert!(aac["source"] == false && aac["viewers"].as_u64().unwrap() >= 2, "{aac}");
    }

    // 録画: 開始・同じストリームは 409・停止・一覧・ダウンロード・削除
    let (code, j) = api(addr, "POST", "/api/v1/streams/main/recordings").await;
    assert_eq!(code, 201, "{j}");
    let id = j["id"].as_str().unwrap().to_string();
    assert_eq!(j["state"], "recording");
    assert_eq!(api(addr, "POST", "/api/v1/streams/main/recordings").await.0, 409);
    assert_eq!(api(addr, "POST", "/api/v1/streams/none/recordings").await.0, 404);
    tokio::time::sleep(Duration::from_secs(4)).await;
    let (code, j) = api(addr, "POST", &format!("/api/v1/streams/main/recordings/{id}/stop")).await;
    assert_eq!(code, 200, "{j}");
    assert_eq!(j["state"], "done", "{j}");
    let dur = j["duration_sec"].as_f64().unwrap();
    assert!((2.5..=5.0).contains(&dur), "{j}");
    assert_eq!(j["audio"], "opus");
    let (_, list) = api(addr, "GET", "/api/v1/recordings").await;
    assert_eq!(list["recordings"].as_array().unwrap().len(), 1);
    let r = http(addr, "GET", &format!("/api/v1/recordings/{id}/file"), &[("Authorization", &auth)], "").await;
    assert_eq!(r.status, 200);
    assert_eq!(r.bytes.len() as u64, j["size"].as_u64().unwrap());
    let file = dir.join(format!("{id}-download.mp4"));
    std::fs::write(&file, &r.bytes).unwrap();
    if let Some(streams) = probe(&file) {
        eprintln!("ffprobe: {:?}", streams.iter().map(|s| (&s.0, s.1, s.2)).collect::<Vec<_>>());
        let v = streams.iter().find(|s| s.0 == "h264").expect("h264");
        let a = streams.iter().find(|s| s.0 == "opus").expect("opus");
        assert_eq!((v.3["width"].as_u64(), v.3["height"].as_u64()), (Some(640), Some(360)));
        assert!((v.2 - dur).abs() < 0.2, "映像の長さ {} 録画 {dur}", v.2);
        assert!((a.2 - v.2).abs() < 0.3 && (a.1 - v.1).abs() < 0.1, "映像と音声の時間がそろう: {v:?} {a:?}");
        decode_ok(&file);
    }
    std::fs::remove_file(&file).unwrap();
    // 本数の上限(2)
    let (code, j2) = api(addr, "POST", "/api/v1/streams/main/recordings").await;
    assert_eq!(code, 201);
    let id2 = j2["id"].as_str().unwrap().to_string();
    assert_eq!(api(addr, "POST", &format!("/api/v1/streams/main/recordings/{id2}/stop")).await.0, 200);
    assert_eq!(api(addr, "POST", "/api/v1/streams/main/recordings").await.0, 507);
    let (code, _) = api(addr, "DELETE", &format!("/api/v1/recordings/{id2}")).await;
    assert_eq!(code, 200);
    assert!(!dir.join(format!("{id2}.mp4")).exists());
    let (code, _) = api(addr, "DELETE", &format!("/api/v1/recordings/{id}")).await;
    assert_eq!(code, 200);
    assert_eq!(api(addr, "GET", &format!("/api/v1/recordings/{id}")).await.0, 404);
    let _ = std::fs::remove_dir_all(&dir);
}

/// FFmpeg(libx264)から RTMP(AAC)で送る. AAC はそのまま LL-HLS と録画に入る. 配信が終わると録画も閉じて Webhook が届く
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn ll_hls_and_recording_from_rtmp() {
    let Some(ff) = tsumami_deps::ffmpeg() else {
        eprintln!("FFmpeg がないので飛ばします");
        return;
    };
    let enc = std::process::Command::new(&ff).args(["-hide_banner", "-encoders"]).output().unwrap();
    if !String::from_utf8_lossy(&enc.stdout).contains("libx264") {
        eprintln!("FFmpeg に libx264 がないので飛ばします");
        return;
    }
    let _ = tracing_subscriber::fmt().with_env_filter("info,str0m=warn").try_init();
    let dir = temp_dir("rtmp");
    let (hook, events) = webhook(|_| serde_json::json!({ "allow": true })).await;
    let extra = format!("[recording]\nenabled = true\ndir = \"{}\"", dir.display());
    let (ctx, _stop) = start(config(Some(hook), &extra)).await;
    let url = format!("rtmp://{}/live/cam?key=k2", ctx.ports.rtmp.unwrap());
    // B フレームあり(OBS の既定に近い)・キーフレームは 1 秒ごと
    let mut child = tokio::process::Command::new(&ff)
        .args(["-hide_banner", "-loglevel", "error", "-re"])
        .args([
            "-f",
            "lavfi",
            "-i",
            "testsrc=size=640x360:rate=30",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:sample_rate=44100",
        ])
        .args(["-t", "8", "-c:v", "libx264", "-preset", "veryfast", "-g", "30", "-bf", "2", "-pix_fmt", "yuv420p"])
        .args(["-c:a", "aac", "-ac", "2", "-f", "flv"])
        .arg(&url)
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let s = wait_for("FFmpeg からの配信", 10, || ctx.hub.get("cam")).await;
    let addr = ctx.ports.http;
    let (code, j) = api(addr, "POST", "/api/v1/streams/cam/recordings").await;
    assert_eq!(code, 201, "{j}");
    let id = j["id"].as_str().unwrap().to_string();

    let m = get(addr, "/hls/cam/master.m3u8").await.body;
    assert!(m.contains("CODECS=\"avc1.64") && m.contains(",mp4a.40.2\""), "{m}");
    let r = get(addr, "/hls/cam/source/index.m3u8").await;
    assert_eq!(r.status, 200, "{}", r.body);
    let r = get(addr, "/hls/cam/source/init.mp4").await;
    let (kinds, size) = parse_init(&r.bytes);
    assert_eq!((kinds, size), (vec!["avc1".to_string(), "mp4a".to_string()], (640, 360)));
    tokio::time::sleep(Duration::from_secs(3)).await;
    let pl = get(addr, "/hls/cam/source/index.m3u8").await.body;
    let segs = segments(&pl);
    assert!(!segs.is_empty() && segs.iter().all(|(_, d)| (0.9..=2.1).contains(d)), "{pl}");
    // 30fps(B フレームあり)→ 6 フレーム
    let part_target = check_parts(&pl);
    assert!((0.2..=0.22).contains(&part_target), "{pl}");
    let (msn, part) = preload_hint(&pl);
    let r = get(addr, &format!("/hls/cam/source/{msn}.{part}.m4s")).await;
    let tracks = parse_part(&r.bytes);
    assert!(tracks.len() == 2 && tracks[1].2 >= 5, "AAC(44.1kHz)が入る: {tracks:?}");

    // 配信が終わると録画も閉じる. Webhook `recording_done`
    let status = tokio::time::timeout(Duration::from_secs(20), child.wait()).await.unwrap().unwrap();
    assert!(status.success());
    tokio::time::timeout(Duration::from_secs(5), s.closed()).await.unwrap();
    let ev =
        wait_for("recording_done", 10, || events.lock().iter().find(|e| e["event"] == "recording_done").cloned()).await;
    assert_eq!((ev["stream"].as_str(), ev["recording"].as_str()), (Some("cam"), Some(id.as_str())), "{ev}");
    let (_, j) = api(addr, "GET", &format!("/api/v1/recordings/{id}")).await;
    assert_eq!(j["state"], "done", "{j}");
    assert_eq!(j["audio"], "mp4a.40.2");
    let dur = j["duration_sec"].as_f64().unwrap();
    assert!(dur > 5.0, "{j}");
    assert!((ev["duration_sec"].as_f64().unwrap() - dur).abs() < 0.01);
    let file = dir.join(j["file"].as_str().unwrap());
    if let Some(streams) = probe(&file) {
        eprintln!("ffprobe: {:?}", streams.iter().map(|s| (&s.0, s.1, s.2)).collect::<Vec<_>>());
        let v = streams.iter().find(|s| s.0 == "h264").expect("h264");
        let a = streams.iter().find(|s| s.0 == "aac").expect("aac");
        assert_eq!(a.3["sample_rate"], "44100");
        assert!((v.2 - dur).abs() < 0.2, "映像の長さ {} 録画 {dur}", v.2);
        assert!((a.2 - v.2).abs() < 0.3 && (a.1 - v.1).abs() < 0.15, "映像と音声の時間がそろう: {v:?} {a:?}");
        decode_ok(&file);
    }
    // 終わった配信のプレイリストは 404
    assert_eq!(get(addr, "/hls/cam/source/index.m3u8").await.status, 404);
    let _ = std::fs::remove_dir_all(&dir);
}
