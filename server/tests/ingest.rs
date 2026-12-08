//! 配信の受け取りの結合テスト: アプリの WHIP クライアント・テスト内の最小の RTMP クライアント・FFmpeg(あれば)から送り、
//! Hub と API で受け取れたことを確かめる. ストリームキー・Webhook の許可と期限・API の `DELETE` で切れることも確かめる.

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use tokio::io::{AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;
use tsumami_broadcast::whip::Whip;
use tsumami_server::ingest::h264;
use tsumami_server::ingest::rtmp::{self, Amf, ChunkReader, ChunkWriter, Message};
use tsumami_server::streams::{Ingest, Stream};

mod common;

use common::*;

/// source の映像の数え上げ(フレーム・キーフレーム・キーフレームに SPS が付いているか)
#[derive(Default, Debug)]
struct Seen {
    frames: usize,
    keyframes: usize,
    keyframes_with_sps: usize,
    last_pts: i64,
}

fn watch_source(s: &Arc<Stream>) -> Arc<Mutex<Seen>> {
    let seen = Arc::new(Mutex::new(Seen::default()));
    let mut rx = s.source().track.subscribe();
    let st = seen.clone();
    tokio::spawn(async move {
        while let Ok(f) = rx.recv().await {
            let mut g = st.lock();
            g.frames += 1;
            g.last_pts = f.pts_us;
            if f.keyframe {
                g.keyframes += 1;
                let nals = h264::split_annexb(&f.data);
                if nals.first().map(|n| h264::nal_type(n)) == Some(h264::NAL_SPS) {
                    g.keyframes_with_sps += 1;
                }
            }
        }
    });
    seen
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn whip_ingest() {
    let _ = tracing_subscriber::fmt().with_env_filter("info,str0m=warn").try_init();
    let (ctx, _stop) = start(config(None, "")).await;
    let url = format!("http://{}/whip/main", ctx.ports.http);

    // キーがない・違う
    let e = Whip::connect(&url, None).await.err().unwrap();
    assert!(format!("{e:#}").contains("401"), "{e:#}");
    let e = Whip::connect(&url, Some("wrong".into())).await.err().unwrap();
    assert!(format!("{e:#}").contains("403"), "{e:#}");
    assert!(ctx.hub.get("main").is_none());

    let whip = Whip::connect(&url, Some("k1".into())).await.unwrap();
    let s = ctx.hub.get("main").expect("登録されている");
    assert_eq!(s.ingest, Ingest::Whip);
    // 同じ名前は断る
    let e = Whip::connect(&url, Some("k1".into())).await.err().unwrap();
    assert!(format!("{e:#}").contains("409"), "{e:#}");

    let seen = watch_source(&s);
    let mut opus_rx = s.opus.subscribe();
    let mut enc = opus::Encoder::new(48_000, opus::Channels::Stereo, opus::Application::Audio).unwrap();
    let mut video = TestVideo::new(320, 240);
    let mut buf = vec![0u8; 1500];
    // つながるまでは送れない
    wait_for("WHIP の接続", 10, || (whip.status.lock().as_str() == "live").then_some(())).await;
    let start = Instant::now();
    // 3 秒分(音声は 20ms ごと、映像は 2 回に 1 回 = 25fps)
    for i in 0..150u64 {
        let n = enc.encode_float(&[0.0f32; 1920], &mut buf).unwrap();
        whip.send_audio(i * 960, Arc::from(&buf[..n]));
        if i % 2 == 0 {
            let t = start.elapsed().as_micros() as u64 * 90 / 1000;
            whip.send_video(t, Arc::from(video.next()));
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let g = wait_for("映像", 5, || {
        let g = seen.lock();
        (g.frames >= 60).then(|| (g.frames, g.keyframes, g.keyframes_with_sps, g.last_pts))
    })
    .await;
    assert!(g.1 >= 2 && g.2 == g.1, "キーフレームに SPS・PPS が付く: {g:?}");
    assert!(g.3 > 1_000_000, "時刻はマイクロ秒: {g:?}");
    let a = opus_rx.recv().await.unwrap();
    assert_eq!(a.duration_us, 20_000);

    // API: 受け取り中の情報
    let (code, v) = api(ctx.ports.http, "GET", "/api/v1/streams/main").await;
    assert_eq!(code, 200, "{v}");
    assert_eq!(v["ingest"], "whip");
    assert_eq!(v["audio"], "opus");
    let src = &v["renditions"][0];
    assert_eq!(
        (src["id"].as_str(), src["width"].as_u64(), src["height"].as_u64()),
        (Some("source"), Some(320), Some(240))
    );
    assert!(src["codec"].as_str().unwrap().starts_with("avc1.42"), "{v}");
    assert!(src["fps"].as_f64().unwrap() > 10.0, "{v}");
    assert!(src["bitrate_kbps"].as_u64().unwrap() > 0, "{v}");
    assert_eq!(v["audio_tracks"][0]["codec"], "opus");
    assert!(v["stats"]["video_frames"].as_u64().unwrap() >= 60);
    assert!(v["remote_addr"].as_str().is_some());

    // キーフレームの要求(PLI)を何度出しても止まらない
    for _ in 0..5 {
        s.source().track.request_keyframe();
    }

    // API で切る → ストリームが消える
    let (code, v) = api(ctx.ports.http, "DELETE", "/api/v1/streams/main").await;
    assert_eq!((code, v["stopped"].as_bool()), (200, Some(true)), "{v}");
    assert!(ctx.hub.get("main").is_none());
    let (code, _) = api(ctx.ports.http, "DELETE", "/api/v1/streams/main").await;
    assert_eq!(code, 404);
    drop(whip);

    // WHIP の DELETE(Location)で終える
    let whip = Whip::connect(&url, Some("k1".into())).await.unwrap();
    let s = ctx.hub.get("main").unwrap();
    drop(whip);
    tokio::time::timeout(Duration::from_secs(5), s.closed()).await.expect("DELETE で終わる");
}

// ---------------------------------------------------------------- 最小の RTMP クライアント

struct RtmpClient {
    rd: BufReader<tokio::net::tcp::OwnedReadHalf>,
    wr: tokio::net::tcp::OwnedWriteHalf,
    reader: ChunkReader,
    writer: ChunkWriter,
}

impl RtmpClient {
    async fn connect(addr: SocketAddr, app: &str) -> RtmpClient {
        let s = TcpStream::connect(addr).await.unwrap();
        let (rd, mut wr) = s.into_split();
        let mut rd = BufReader::new(rd);
        let mut c0c1 = vec![3u8];
        c0c1.extend(vec![7u8; rtmp::HANDSHAKE_SIZE]);
        wr.write_all(&c0c1).await.unwrap();
        let mut s0s1s2 = vec![0u8; 1 + 2 * rtmp::HANDSHAKE_SIZE];
        rd.read_exact(&mut s0s1s2).await.unwrap();
        assert_eq!(s0s1s2[0], 3);
        assert_eq!(&s0s1s2[1 + rtmp::HANDSHAKE_SIZE..], &c0c1[1..], "S2 は C1 を返す");
        wr.write_all(&s0s1s2[1..1 + rtmp::HANDSHAKE_SIZE]).await.unwrap();
        let mut c = RtmpClient { rd, wr, reader: ChunkReader::default(), writer: ChunkWriter::default() };
        let obj =
            Amf::object(&[("app", Amf::String(app.into())), ("tcUrl", Amf::String(format!("rtmp://{addr}/{app}")))]);
        c.command(0, &[Amf::String("connect".into()), Amf::Number(1.0), obj]).await;
        c.expect_result().await;
        c
    }

    async fn send(&mut self, m: Message) {
        self.wr.write_all(&self.writer.encode(&m)).await.unwrap();
    }

    async fn command(&mut self, stream_id: u32, v: &[Amf]) {
        let m =
            Message { csid: 3, timestamp: 0, type_id: rtmp::MSG_COMMAND_AMF0, stream_id, payload: rtmp::command(v) };
        self.send(m).await;
    }

    /// 次のコマンド(_result・onStatus)
    async fn next_command(&mut self) -> Vec<Amf> {
        loop {
            let m =
                tokio::time::timeout(Duration::from_secs(5), self.reader.read(&mut self.rd)).await.unwrap().unwrap();
            if m.type_id == rtmp::MSG_COMMAND_AMF0 {
                return Amf::decode_all(&m.payload).unwrap();
            }
        }
    }

    async fn expect_result(&mut self) -> Vec<Amf> {
        let v = self.next_command().await;
        assert_eq!(v[0].str(), Some("_result"), "{v:?}");
        v
    }

    /// createStream と publish. onStatus の code を返す
    async fn publish(&mut self, name: &str) -> String {
        // 送るチャンクを大きくする(FFmpeg・OBS と同じ)
        self.send(rtmp::control(rtmp::MSG_SET_CHUNK_SIZE, 60000u32.to_be_bytes().to_vec())).await;
        self.writer.chunk_size = 60000;
        self.command(0, &[Amf::String("releaseStream".into()), Amf::Number(2.0), Amf::Null, Amf::String(name.into())])
            .await;
        self.command(0, &[Amf::String("FCPublish".into()), Amf::Number(3.0), Amf::Null, Amf::String(name.into())])
            .await;
        self.command(0, &[Amf::String("createStream".into()), Amf::Number(4.0), Amf::Null]).await;
        loop {
            let v = self.expect_result().await;
            if v[1].num() == Some(4.0) {
                assert_eq!(v[3].num(), Some(1.0));
                break;
            }
        }
        let args = [
            Amf::String("publish".into()),
            Amf::Number(5.0),
            Amf::Null,
            Amf::String(name.into()),
            Amf::String("live".into()),
        ];
        self.command(1, &args).await;
        let v = self.next_command().await;
        assert_eq!(v[0].str(), Some("onStatus"), "{v:?}");
        v[3].get("code").and_then(Amf::str).unwrap().to_string()
    }

    async fn media(&mut self, type_id: u8, timestamp: u32, payload: Vec<u8>) {
        self.send(Message {
            csid: if type_id == rtmp::MSG_VIDEO { 6 } else { 4 },
            timestamp,
            type_id,
            stream_id: 1,
            payload,
        })
        .await;
    }

    /// テスト映像 1 秒分(30 フレーム)と AAC(無音)を、t0 ミリ秒から送る
    async fn send_second(&mut self, video: &mut TestVideo, t0: u32, with_headers: bool) {
        const ASC: [u8; 2] = [0x11, 0x90];
        const SILENT: [u8; 6] = [0x21, 0x10, 0x04, 0x60, 0x8c, 0x1c];
        let mut aac_t = t0 as f64;
        for i in 0..30u32 {
            let au = video.next();
            let nals = h264::split_annexb(&au);
            let t = t0 + i * 33;
            if with_headers && i == 0 {
                let sps = nals.iter().find(|n| h264::nal_type(n) == h264::NAL_SPS).unwrap();
                let pps = nals.iter().find(|n| h264::nal_type(n) == h264::NAL_PPS).unwrap();
                let mut rec = vec![1, sps[1], sps[2], sps[3], 0xff, 0xe1];
                rec.extend((sps.len() as u16).to_be_bytes());
                rec.extend_from_slice(sps);
                rec.push(1);
                rec.extend((pps.len() as u16).to_be_bytes());
                rec.extend_from_slice(pps);
                let mut p = vec![0x17, 0, 0, 0, 0];
                p.extend(rec);
                self.media(rtmp::MSG_VIDEO, t, p).await;
                self.media(rtmp::MSG_AUDIO, t, [&[0xaf, 0][..], &ASC].concat()).await;
            }
            // AVCC(SPS・PPS は sequence header で送ったので、映像のメッセージからは外す. OBS と同じ)
            let key = nals.iter().any(|n| h264::nal_type(n) == h264::NAL_IDR);
            let mut p = vec![if key { 0x17 } else { 0x27 }, 1, 0, 0, 0];
            for n in nals.iter().filter(|n| !matches!(h264::nal_type(n), h264::NAL_SPS | h264::NAL_PPS)) {
                p.extend((n.len() as u32).to_be_bytes());
                p.extend_from_slice(n);
            }
            self.media(rtmp::MSG_VIDEO, t, p).await;
            while aac_t < (t + 33) as f64 {
                self.media(rtmp::MSG_AUDIO, aac_t as u32, [&[0xaf, 1][..], &SILENT].concat()).await;
                aac_t += 1024.0 / 48.0;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn rtmp_ingest_and_webhook() {
    let _ = tracing_subscriber::fmt().with_env_filter("info").try_init();
    // Webhook: `hook` は 2 秒だけ許可、ほかは断る. 届いたできごとを覚える
    let (hook_addr, events) = webhook(|v| {
        let allow = v["stream"] == "hook";
        serde_json::json!({ "allow": allow, "reason": "テスト", "expires_in_sec": 2 })
    })
    .await;
    let (ctx, _stop) = start(config(Some(hook_addr), "")).await;
    let addr = ctx.ports.rtmp.unwrap();

    // キーが違う → 断る
    let mut c = RtmpClient::connect(addr, "live").await;
    assert_eq!(c.publish("main?key=bad").await, "NetStream.Publish.Unauthorized");
    // Webhook が断る
    let mut c = RtmpClient::connect(addr, "live").await;
    assert_eq!(c.publish("other").await, "NetStream.Publish.Unauthorized");

    // `{stream}?key=<キー>` で配信
    let mut c = RtmpClient::connect(addr, "live").await;
    assert_eq!(c.publish("main?key=k1").await, "NetStream.Publish.Start");
    let s = ctx.hub.get("main").unwrap();
    assert_eq!(s.ingest, Ingest::Rtmp);
    let seen = watch_source(&s);
    let mut opus_rx = s.opus.subscribe();
    let mut aac_rx = s.aac.subscribe();
    let mut video = TestVideo::new(320, 240);
    c.send_second(&mut video, 0, true).await;
    c.send_second(&mut video, 1000, false).await;
    let g = wait_for("映像", 5, || {
        let g = seen.lock();
        (g.frames >= 60).then(|| (g.keyframes, g.keyframes_with_sps, g.last_pts))
    })
    .await;
    assert_eq!(g.0, 2);
    assert_eq!(g.1, 2, "キーフレームに sequence header の SPS・PPS を付ける");
    assert_eq!(g.2, 1_957_000, "FLV のミリ秒 → マイクロ秒(最後は 1000 + 29 × 33)");
    let a = aac_rx.recv().await.unwrap();
    assert_eq!((a.pts_us, a.duration_us), (0, 21_333));
    let o = tokio::time::timeout(Duration::from_secs(2), opus_rx.recv()).await.unwrap().unwrap();
    assert_eq!(o.duration_us, 20_000);

    let (code, v) = api(ctx.ports.http, "GET", "/api/v1/streams").await;
    assert_eq!(code, 200);
    let st = &v["streams"][0];
    assert_eq!((st["ingest"].as_str(), st["audio"].as_str()), (Some("rtmp"), Some("aac")));
    assert_eq!((st["renditions"][0]["width"].as_u64(), st["renditions"][0]["height"].as_u64()), (Some(320), Some(240)));
    let aac = st["audio_tracks"].as_array().unwrap().iter().find(|a| a["format"] == "aac").unwrap();
    assert_eq!(
        (aac["codec"].as_str(), aac["sample_rate"].as_u64(), aac["source"].as_bool()),
        (Some("mp4a.40.2"), Some(48000), Some(true))
    );
    let opus = st["audio_tracks"].as_array().unwrap().iter().find(|a| a["format"] == "opus").unwrap();
    assert_eq!((opus["source"].as_bool(), opus["viewers"].as_u64()), (Some(false), Some(1)));
    assert_eq!(st["stats"]["keyframes"], 2);

    // 配信する側が deleteStream で終える
    c.command(0, &[Amf::String("deleteStream".into()), Amf::Number(6.0), Amf::Null, Amf::Number(1.0)]).await;
    tokio::time::timeout(Duration::from_secs(3), s.closed()).await.unwrap();

    // キーだけを送る(`?key=` なし)と [[streams]] から探す
    let mut c = RtmpClient::connect(addr, "live").await;
    assert_eq!(c.publish("k2").await, "NetStream.Publish.Start");
    assert!(ctx.hub.get("cam").is_some());
    drop(c);
    wait_for("接続を閉じたら終わる", 3, || ctx.hub.get("cam").is_none().then_some(())).await;

    // Webhook の許可は 2 秒で切れる
    let mut c = RtmpClient::connect(addr, "live").await;
    assert_eq!(c.publish("hook").await, "NetStream.Publish.Start");
    let s = ctx.hub.get("hook").unwrap();
    c.send_second(&mut TestVideo::new(320, 240), 0, true).await;
    tokio::time::timeout(Duration::from_secs(4), s.closed()).await.expect("期限で切れる");
    let v = c.next_command().await;
    assert_eq!(v[3].get("code").and_then(Amf::str), Some("NetStream.Unpublish.Success"));
    wait_for("publish_done", 3, || {
        events.lock().iter().any(|e| e["event"] == "publish_done" && e["stream"] == "hook").then_some(())
    })
    .await;
    let e = events.lock();
    let p = e.iter().find(|e| e["event"] == "publish" && e["stream"] == "hook").unwrap();
    assert_eq!(p["protocol"], "rtmp");
}

/// RTMP のキーだけの名前(`?key=` なし)での当て推量も鍵の誤りとして数え、上限を超えたら正しいキーも断る.
/// 数える単位が違う `{stream}?key=` の配信(同じ NAT の後ろの別の人)は断らない
#[tokio::test]
async fn rtmp_key_guessing_is_limited() {
    let (ctx, _stop) = start(config(None, "")).await;
    let addr = ctx.ports.rtmp.unwrap();
    for i in 0..tsumami_server::access::Failures::LIMIT {
        let mut c = RtmpClient::connect(addr, "live").await;
        // ストリーム名に使えない文字(base64 の `/`)を含むものも数える
        let guess = if i % 2 == 0 { format!("guess{i}") } else { format!("gu/ess{i}") };
        let code = c.publish(&guess).await;
        assert!(code.starts_with("NetStream.Publish."), "{code}");
    }
    let mut c = RtmpClient::connect(addr, "live").await;
    assert_eq!(c.publish("k2").await, "NetStream.Publish.Unauthorized", "上限を超えたら正しいキーも断る");
    assert!(ctx.hub.get("cam").is_none());
    let mut c = RtmpClient::connect(addr, "live").await;
    assert_eq!(c.publish("main?key=k1").await, "NetStream.Publish.Start");
}

/// FFmpeg(libx264 と aac があれば)から RTMP で送る. OBS の代わり
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn rtmp_from_ffmpeg() {
    let Some(ff) = tsumami_deps::ffmpeg() else {
        eprintln!("FFmpeg がないので飛ばします");
        return;
    };
    let enc = std::process::Command::new(&ff).args(["-hide_banner", "-encoders"]).output().unwrap();
    if !String::from_utf8_lossy(&enc.stdout).contains("libx264") {
        eprintln!("FFmpeg に libx264 がないので飛ばします");
        return;
    }
    let _ = tracing_subscriber::fmt().with_env_filter("info").try_init();
    let (ctx, _stop) = start(config(None, "")).await;
    let url = format!("rtmp://{}/live/cam?key=k2", ctx.ports.rtmp.unwrap());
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
        .args([
            "-t",
            "4",
            "-c:v",
            "libx264",
            "-preset",
            "ultrafast",
            "-tune",
            "zerolatency",
            "-g",
            "30",
            "-pix_fmt",
            "yuv420p",
        ])
        .args(["-c:a", "aac", "-ac", "2", "-f", "flv"])
        .arg(&url)
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let s = wait_for("FFmpeg からの配信", 10, || ctx.hub.get("cam")).await;
    let seen = watch_source(&s);
    let mut opus_rx = s.opus.subscribe();
    // 44.1kHz の AAC(440Hz)も 48kHz の Opus にする. 復号すると音がある
    let mut dec = opus::Decoder::new(48_000, opus::Channels::Stereo).unwrap();
    let mut pcm = vec![0f32; 5760 * 2];
    let mut peak = 0f32;
    for _ in 0..25 {
        let o = tokio::time::timeout(Duration::from_secs(5), opus_rx.recv()).await.unwrap().unwrap();
        assert_eq!(o.duration_us, 20_000);
        let n = dec.decode_float(&o.data, &mut pcm, false).unwrap();
        assert_eq!(n, 960);
        peak = pcm[..n * 2].iter().fold(peak, |a, v| a.max(v.abs()));
    }
    assert!(peak > 0.05, "音がありません: {peak}");
    let status = tokio::time::timeout(Duration::from_secs(15), child.wait()).await.unwrap().unwrap();
    assert!(status.success());
    tokio::time::timeout(Duration::from_secs(5), s.closed()).await.unwrap();
    let g = seen.lock();
    assert!(g.frames >= 60, "{g:?}");
    assert!(g.keyframes >= 2 && g.keyframes == g.keyframes_with_sps, "{g:?}");
    let info = s.source().track.info();
    assert_eq!((info.width, info.height), (640, 360));
    assert_eq!(s.aac.info().sample_rate, 44100);
}
