//! ABR と WHEP の結合テスト: アプリの WHIP クライアントで 640x360 を送り、テスト内の WHEP クライアント(str0m)で受けて、
//! 画質ごとの解像度・切り替えがキーフレームから始まること・見ている人がいる画質だけ変換すること・帯域が足りないときの自動の切り替えを確かめる.
//! 配信する側が PLI に答えること(アプリの WHIP クライアントがキーフレームを入れる)も確かめる.
//! answer の映像と音声が同じ MediaStream(`a=msid`)であること、視聴の取り消し(API)も確かめる.

mod common;

use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use common::*;
use parking_lot::Mutex;
use str0m::change::SdpAnswer;
use str0m::media::{Direction, MediaKind};
use str0m::net::{Protocol, Receive};
use str0m::{Candidate, Event, Input, Output, RtcConfig};
use tokio::net::UdpSocket;
use tsumami_engine::video::H264Decoder;
use tsumami_server::ingest::h264;

const LADDER: &str = "[abr]\nrenditions = [{ height = 240, kbps = 400 }, { height = 180, kbps = 250 }]";

/// 受け取った映像の 1 フレーム
#[derive(Debug, Clone, Copy)]
struct Got {
    width: u32,
    height: u32,
    key: bool,
}

/// テスト内の WHEP クライアント
struct Viewer {
    location: String,
    frames: Arc<Mutex<Vec<Got>>>,
    audio: Arc<AtomicUsize>,
    /// 送信者レポートの「時計 − RTP の時刻」(マイクロ秒. 映像・音声). 同じなら映像と音声を同期できる
    clocks: Arc<Mutex<[Option<i64>; 2]>>,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for Viewer {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl Viewer {
    async fn connect(addr: SocketAddr, path: &str) -> Result<Viewer, u16> {
        let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let local = socket.local_addr().unwrap();
        let mut rtc = RtcConfig::new().clear_codecs().enable_opus(true, false).enable_h264(true).build(Instant::now());
        rtc.add_local_candidate(Candidate::host(local, "udp").unwrap());
        let mut ch = rtc.sdp_api();
        let video = ch.add_media(MediaKind::Video, Direction::RecvOnly, None, None, None);
        ch.add_media(MediaKind::Audio, Direction::RecvOnly, None, None, None);
        let (offer, pending) = ch.apply().unwrap();
        let r = http(addr, "POST", path, &[("Content-Type", "application/sdp")], &offer.to_sdp_string()).await;
        if r.status != 201 {
            return Err(r.status);
        }
        assert_eq!(r.header("content-type"), Some("application/sdp"));
        let location = r.header("location").expect("Location").to_string();
        assert!(location.ends_with(r.header("x-tsumami-session").unwrap()));
        // 映像と音声は同じ MediaStream(ブラウザが同期する)
        let msids: Vec<&str> = r.body.lines().filter_map(|l| l.strip_prefix("a=msid:")).collect();
        assert_eq!(msids.len(), 2, "{}", r.body);
        let streams: std::collections::HashSet<_> = msids.iter().map(|m| m.split(' ').next().unwrap()).collect();
        assert_eq!(streams.len(), 1, "a=msid の stream id は 1 つ: {}", r.body);
        rtc.sdp_api().accept_answer(pending, SdpAnswer::from_sdp_string(&r.body).unwrap()).unwrap();

        let frames: Arc<Mutex<Vec<Got>>> = Arc::default();
        let audio = Arc::new(AtomicUsize::new(0));
        let clocks: Arc<Mutex<[Option<i64>; 2]>> = Arc::default();
        let (fr, au, cl) = (frames.clone(), audio.clone(), clocks.clone());
        let task = tokio::spawn(async move {
            let mut dec = H264Decoder::new().unwrap();
            let mut buf = vec![0u8; 2000];
            loop {
                let timeout = loop {
                    match rtc.poll_output().unwrap() {
                        Output::Timeout(t) => break t,
                        Output::Transmit(t) => {
                            let _ = socket.send_to(&t.contents, t.destination).await;
                        }
                        Output::Event(Event::MediaData(d)) => {
                            if let Some(sr) = &d.last_sender_info {
                                let (i, rate) = if d.mid == video { (0, 90_000) } else { (1, 48_000) };
                                let ntp = sr.ntp_time.duration_since(std::time::UNIX_EPOCH).unwrap().as_micros() as i64;
                                cl.lock()[i] = Some(ntp - sr.rtp_time.numer() as i64 * 1_000_000 / rate);
                            }
                            if d.mid != video {
                                au.fetch_add(1, Ordering::Relaxed);
                                continue;
                            }
                            let key = h264::split_annexb(&d.data).iter().any(|n| h264::nal_type(n) == h264::NAL_IDR);
                            if let Ok(Some((width, height, _))) = dec.decode_i420(&d.data) {
                                fr.lock().push(Got { width, height, key });
                            }
                        }
                        Output::Event(_) => {}
                    }
                };
                let wait = timeout.saturating_duration_since(Instant::now());
                tokio::select! {
                    r = socket.recv_from(&mut buf) => {
                        let Ok((n, source)) = r else { return };
                        let Ok(contents) = buf[..n].try_into() else { continue };
                        let _ = rtc.handle_input(Input::Receive(
                            Instant::now(),
                            Receive { proto: Protocol::Udp, source, destination: local, contents },
                        ));
                    }
                    _ = tokio::time::sleep(wait) => {
                        let _ = rtc.handle_input(Input::Timeout(Instant::now()));
                    }
                }
            }
        });
        Ok(Viewer { location, frames, audio, clocks, task })
    }

    /// 解像度が変わったフレーム(切り替え)がすべてキーフレームであること. 切り替えの数を返す
    fn assert_switches_on_keyframes(&self) -> usize {
        let g = self.frames.lock();
        let mut n = 0;
        for w in g.windows(2) {
            if (w[0].width, w[0].height) != (w[1].width, w[1].height) {
                assert!(w[1].key, "切り替えはキーフレームから: {:?} → {:?}", w[0], w[1]);
                n += 1;
            }
        }
        n
    }

    /// 受け取ったフレームの数
    fn count(&self) -> usize {
        self.frames.lock().len()
    }

    /// `from` 番目より後で、初めて (w, h) になったフレーム
    async fn wait_size(&self, from: usize, w: u32, h: u32) -> (usize, Got) {
        wait_for(&format!("{w}x{h} の映像"), 10, || {
            let g = self.frames.lock();
            g.iter().enumerate().skip(from).find(|(_, f)| (f.width, f.height) == (w, h)).map(|(i, f)| (i, *f))
        })
        .await
    }
}

async fn layer(addr: SocketAddr, location: &str, rendition: Option<&str>) -> serde_json::Value {
    let path = format!("{location}/layer");
    let r = match rendition {
        Some(id) => {
            let body = format!(r#"{{"rendition":"{id}"}}"#);
            http(addr, "POST", &path, &[("Content-Type", "application/json")], &body).await
        }
        None => http(addr, "GET", &path, &[], "").await,
    };
    assert_eq!(r.status, 200, "{}", r.body);
    r.json()
}

fn rendition<'a>(v: &'a serde_json::Value, id: &str) -> &'a serde_json::Value {
    v["renditions"].as_array().unwrap().iter().find(|r| r["id"] == id).unwrap_or(&serde_json::Value::Null)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn abr_and_whep() {
    let _ = tracing_subscriber::fmt().with_env_filter("info,str0m=warn").try_init();
    let (ctx, _stop) = start(config(None, LADDER)).await;
    let addr = ctx.ports.http;

    // 配信していないストリーム
    assert_eq!(Viewer::connect(addr, "/whep/none").await.err(), Some(404));

    let publisher = publish(&ctx, 640, 360).await;
    let s = ctx.hub.get("main").unwrap();
    // source の解像度が分かると、それより小さい段だけ足される
    wait_for("画質", 5, || (s.renditions().len() == 3).then_some(())).await;
    let ids: Vec<String> = s.renditions().iter().map(|r| r.id.clone()).collect();
    assert_eq!(ids, ["source", "240p", "180p"]);
    assert_eq!(assert_size(&s, "240p"), (426, 240));
    assert_eq!(assert_size(&s, "180p"), (320, 180));
    assert_eq!(Viewer::connect(addr, "/whep/main?rendition=999p").await.err(), Some(400));

    // 240p を固定で見る. 初めのフレームはキーフレーム
    let v = Viewer::connect(addr, "/whep/main?rendition=240p").await.unwrap();
    let (i, f) = v.wait_size(0, 426, 240).await;
    assert!(i == 0 && f.key, "初めのフレームはキーフレーム: {i} {f:?}");
    wait_for("音声", 5, || (v.audio.load(Ordering::Relaxed) > 10).then_some(())).await;
    let st = layer(addr, &v.location, None).await;
    assert_eq!((st["mode"].as_str(), st["current"].as_str()), (Some("240p"), Some("240p")), "{st}");
    // 送信者レポート: 映像と音声で「時計 ↔ RTP の時刻」の対応が同じ(ブラウザが同期に使う)
    let [cv, ca] = wait_for("送信者レポート", 10, || match *v.clocks.lock() {
        [Some(a), Some(b)] => Some([a, b]),
        _ => None,
    })
    .await;
    assert!((cv - ca).abs() < 2_000, "映像と音声の時計の差 {}us", cv - ca);

    // API: 見ている画質だけ変換している. 変換の遅れが出る
    tokio::time::sleep(Duration::from_millis(2500)).await;
    let (_, j) = api(addr, "GET", "/api/v1/streams/main").await;
    let r240 = rendition(&j, "240p");
    assert_eq!(r240["viewers"], 1, "{j}");
    assert_eq!((j["viewers"]["whep"].as_u64(), j["viewers"]["hls"].as_u64()), (Some(1), Some(0)), "視聴者の数: {j}");
    assert_eq!(r240["transcode"]["active"], true, "{j}");
    let delay = r240["transcode"]["delay_ms"].as_f64().unwrap();
    assert!(delay > 0.0 && delay < 500.0, "変換の遅れ {delay}ms: {j}");
    assert!(r240["transcode"]["fps"].as_f64().unwrap() > 15.0, "{j}");
    assert_eq!(rendition(&j, "180p")["transcode"]["active"], false, "見ていない画質は変換しない: {j}");
    assert!(rendition(&j, "240p")["codec"].as_str().unwrap().starts_with("avc1.42"), "{j}");

    // 180p に切り替える. 切り替えはキーフレームから、その後は前の画質に戻らない
    let before = publisher.asked.load(Ordering::Relaxed);
    let n = v.count();
    layer(addr, &v.location, Some("180p")).await;
    let (i, f) = v.wait_size(n, 320, 180).await;
    assert!(f.key, "切り替えはキーフレームから: {f:?}");
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(v.frames.lock()[i..].iter().all(|f| (f.width, f.height) == (320, 180)));

    // source に切り替える. 配信する側に PLI が届き、キーフレームが入る
    let n = v.count();
    layer(addr, &v.location, Some("source")).await;
    let (_, f) = v.wait_size(n, 640, 360).await;
    assert!(f.key, "{f:?}");
    assert!(publisher.asked.load(Ordering::Relaxed) > before, "配信する側が PLI に答えてキーフレームを入れる");
    assert_eq!(v.assert_switches_on_keyframes(), 2);

    // 見ている人がいなくなった画質は止まり、少し後に復号も止まる(source の受け手は視聴者だけになる)
    tokio::time::sleep(Duration::from_millis(1000)).await;
    let (_, j) = api(addr, "GET", "/api/v1/streams/main").await;
    assert_eq!(rendition(&j, "240p")["viewers"], 0, "{j}");
    assert_eq!(rendition(&j, "240p")["transcode"]["active"], false, "{j}");
    wait_for("復号の終わり", 6, || (s.source().track.receivers() == 1).then_some(())).await;

    // 不正な画質・PATCH・DELETE
    let path = format!("{}/layer", v.location);
    let r = http(addr, "POST", &path, &[("Content-Type", "application/json")], r#"{"rendition":"1p"}"#).await;
    assert_eq!(r.status, 400);
    assert_eq!(http(addr, "PATCH", &v.location, &[], "").await.status, 405);
    assert_eq!(ctx.viewers.count(), 1);
    assert_eq!(http(addr, "DELETE", &v.location, &[], "").await.status, 200);
    wait_for("視聴の終わり", 3, || (ctx.viewers.count() == 0).then_some(())).await;
    assert_eq!(http(addr, "DELETE", &v.location, &[], "").await.status, 404);

    // 視聴ページ
    let r = http(addr, "GET", "/watch/main?token=x", &[], "").await;
    assert_eq!(r.status, 200);
    assert!(r.body.contains(r#""whep":"/whep/main""#) && r.body.contains("/web/watch.js"), "{}", r.body);
    let r = http(addr, "GET", "/web/watch.js", &[], "").await;
    assert!(r.status == 200 && r.body.contains("RTCPeerConnection"));
    assert_eq!(http(addr, "GET", "/watch/a%2Fb", &[], "").await.status, 400);
    drop(publisher);
}

fn assert_size(s: &tsumami_server::streams::Stream, id: &str) -> (u32, u32) {
    let i = s.rendition(id).unwrap().track.info();
    (i.width, i.height)
}

/// 帯域が足りないと、自動の視聴者はすぐ下の画質に下がり、足りるようになるとゆっくり上がる(確認用の送信の制限 `[webrtc] send_limit`)
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn auto_switches_with_bandwidth() {
    let _ = tracing_subscriber::fmt().with_env_filter("info,str0m=warn").try_init();
    let mut cfg = config(None, LADDER);
    cfg.webrtc.send_limit = "300,from=4,to=14".into();
    let (ctx, _stop) = start(cfg).await;
    let addr = ctx.ports.http;
    let _publisher = publish(&ctx, 640, 360).await;
    let s = ctx.hub.get("main").unwrap();
    wait_for("画質", 5, || (s.renditions().len() == 3).then_some(())).await;
    let v = Viewer::connect(addr, "/whep/main").await.unwrap();
    wait_for("映像", 10, || (v.count() > 0).then_some(())).await;
    let st = layer(addr, &v.location, None).await;
    assert_eq!(st["mode"], "auto", "{st}");
    // 4 秒後から 300kbps に絞られる → 推定が下がり、いちばん下の画質になる
    let deadline = Instant::now() + Duration::from_secs(25);
    loop {
        let st = layer(addr, &v.location, None).await;
        if st["current"] == "180p" {
            assert!(st["estimate_kbps"].as_u64().unwrap() < 700, "{st}");
            break;
        }
        assert!(Instant::now() < deadline, "下がりませんでした: {st}");
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    let n = v.count();
    v.wait_size(n.saturating_sub(30), 320, 180).await;
    // 14 秒後に制限が外れる → 推定が上がり、5 秒続いてから 1 段ずつ上がる
    let deadline = Instant::now() + Duration::from_secs(40);
    loop {
        let st = layer(addr, &v.location, None).await;
        if st["current"] != "180p" {
            eprintln!("上がった: {st}");
            break;
        }
        assert!(Instant::now() < deadline, "上がりませんでした: {st}");
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    let n = v.count();
    v.wait_size(n.saturating_sub(30), 426, 240).await;
    assert!(v.assert_switches_on_keyframes() >= 2);
}

/// 視聴トークンを発行する(API)
async fn issue(addr: SocketAddr, sub: &str) -> String {
    let auth = format!("Bearer {ADMIN}");
    let body = format!(r#"{{"ttl_sec":300,"sub":"{sub}"}}"#);
    let h = [("Authorization", auth.as_str()), ("Content-Type", "application/json")];
    let r = http(addr, "POST", "/api/v1/streams/main/viewer-tokens", &h, &body).await;
    assert_eq!(r.status, 200, "{}", r.body);
    r.json()["token"].as_str().unwrap().to_string()
}

/// 視聴の取り消し: 発行 → 視聴 → 取り消し → 今の視聴が切れ、同じトークンではつなげず、新しく発行したトークンではつなげる.
/// `sub` を指定したときは、ほかの `sub` の視聴とトークンは残る
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn revoke_viewers() {
    let _ = tracing_subscriber::fmt().with_env_filter("info,str0m=warn").try_init();
    let (ctx, _stop) = start(config(None, "[viewer]\ntoken_secret = \"v\"\nrequire_token = true")).await;
    let addr = ctx.ports.http;
    let _publisher = publish(&ctx, 320, 180).await;
    let (ta, tb) = (issue(addr, "a").await, issue(addr, "b").await);
    let whep = |t: &str| format!("/whep/main?token={t}");
    let hls = |t: &str| format!("/hls/main/master.m3u8?token={t}");
    let va = Viewer::connect(addr, &whep(&ta)).await.unwrap();
    let vb = Viewer::connect(addr, &whep(&tb)).await.unwrap();
    wait_for("映像", 10, || (va.count() > 0 && vb.count() > 0).then_some(())).await;
    assert_eq!(http(addr, "GET", &hls(&ta), &[], "").await.status, 200);
    assert_eq!(http(addr, "GET", &hls(&tb), &[], "").await.status, 200);

    // 管理トークンが要る. ストリーム名が不正なら 400
    assert_eq!(http(addr, "DELETE", "/api/v1/streams/main/viewers", &[], "").await.status, 401);
    assert_eq!(api(addr, "DELETE", "/api/v1/streams/a%2Fb/viewers").await.0, 400);

    // sub = a だけ取り消す
    let (s, j) = api(addr, "DELETE", "/api/v1/streams/main/viewers?sub=a").await;
    assert_eq!(s, 200, "{j}");
    assert_eq!((j["whep"].as_u64(), j["hls"].as_u64()), (Some(1), Some(1)), "{j}");
    assert!(j["revoked_before_ms"].as_u64().unwrap() > 0, "{j}");
    wait_for("a の視聴の終わり", 3, || (whep_count(&ctx) == 1).then_some(())).await;
    assert_eq!(http(addr, "GET", &format!("{}/layer", va.location), &[], "").await.status, 404);
    assert_eq!(http(addr, "GET", &format!("{}/layer", vb.location), &[], "").await.status, 200);
    assert_eq!(Viewer::connect(addr, &whep(&ta)).await.err(), Some(403));
    assert_eq!(http(addr, "GET", &hls(&ta), &[], "").await.status, 403);
    // ほかの sub は残る(今の視聴も、同じトークンでの新しい接続も)
    let n = vb.count();
    wait_for("b の映像が続く", 5, || (vb.count() > n + 5).then_some(())).await;
    assert_eq!(http(addr, "GET", &hls(&tb), &[], "").await.status, 200);
    let vb2 = Viewer::connect(addr, &whep(&tb)).await.unwrap();
    // 新しく発行したトークンではつなげる
    let ta2 = issue(addr, "a").await;
    let va2 = Viewer::connect(addr, &whep(&ta2)).await.unwrap();
    wait_for("新しいトークンの映像", 10, || (va2.count() > 0).then_some(())).await;
    assert_eq!(http(addr, "GET", &hls(&ta2), &[], "").await.status, 200);

    // ストリーム全体を取り消す
    let (s, j) = api(addr, "DELETE", "/api/v1/streams/main/viewers").await;
    assert_eq!(s, 200, "{j}");
    assert_eq!((j["whep"].as_u64(), j["hls"].as_u64()), (Some(3), Some(2)), "{j}");
    wait_for("すべての視聴の終わり", 3, || (whep_count(&ctx) == 0).then_some(())).await;
    for t in [&ta, &tb, &ta2] {
        assert_eq!(Viewer::connect(addr, &whep(t)).await.err(), Some(403));
        assert_eq!(http(addr, "GET", &hls(t), &[], "").await.status, 403);
    }
    let tb2 = issue(addr, "b").await;
    let v = Viewer::connect(addr, &whep(&tb2)).await.unwrap();
    wait_for("取り消しの後に発行したトークンの映像", 10, || (v.count() > 0).then_some(())).await;
    // 配信していないストリームも取り消せる(視聴は 0)
    let (s, j) = api(addr, "DELETE", "/api/v1/streams/cam/viewers").await;
    assert_eq!((s, j["whep"].as_u64()), (200, Some(0)), "{j}");
    drop((va, vb, vb2, va2));
}

/// WHEP の視聴中の数
fn whep_count(ctx: &tsumami_server::Ctx) -> usize {
    ctx.viewers.count_for("main")
}

/// 配信の途中で解像度が変わる: ABR の段を作り直し(要らなくなった段は除く)、その段を見ていた WHEP の視聴者は別の画質に移り、
/// LL-HLS は新しい初期化セグメントを作って `EXT-X-DISCONTINUITY` を入れる
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn source_size_change() {
    let _ = tracing_subscriber::fmt().with_env_filter("info,str0m=warn").try_init();
    let (ctx, _stop) = start(config(None, LADDER)).await;
    let addr = ctx.ports.http;
    let publisher = publish(&ctx, 640, 360).await;
    let s = ctx.hub.get("main").unwrap();
    wait_for("画質", 5, || (s.renditions().len() == 3).then_some(())).await;

    // 240p を固定で、もう 1 人は 180p を固定で見る. LL-HLS で source も見る
    let v240 = Viewer::connect(addr, "/whep/main?rendition=240p").await.unwrap();
    v240.wait_size(0, 426, 240).await;
    let v180 = Viewer::connect(addr, "/whep/main?rendition=180p").await.unwrap();
    v180.wait_size(0, 320, 180).await;
    assert_eq!(http(addr, "GET", "/hls/main/source/index.m3u8", &[], "").await.status, 200);

    // 4:3 の 320x240 にする: 240p は除かれ、180p は 240x180 に作り直される
    let (n240, n180) = (v240.count(), v180.count());
    *publisher.size.lock() = (320, 240);
    wait_for("段の作り直し", 10, || {
        let ids: Vec<String> = s.renditions().iter().map(|r| r.id.clone()).collect();
        (ids == ["source", "180p"] && s.rendition("180p").unwrap().track.info().width == 240).then_some(())
    })
    .await;
    // 240p を見ていた人は残っている画質(推定に収まるもの)に移り、180p を見ていた人は新しい大きさで受ける
    let (_, f) = v240.wait_size(n240, 320, 240).await;
    assert!(f.key, "{f:?}");
    let (_, f) = v180.wait_size(n180, 240, 180).await;
    assert!(f.key, "{f:?}");

    // LL-HLS: 不連続の後に新しい初期化セグメント
    let pl = wait_for_async_playlist(addr).await;
    assert!(pl.contains("#EXT-X-DISCONTINUITY\n#EXT-X-MAP:URI=\"init-1.mp4\"\n"), "{pl}");
    let r = http(addr, "GET", "/hls/main/source/init-1.mp4", &[], "").await;
    assert_eq!(r.status, 200);
    assert_eq!(http(addr, "GET", "/hls/main/source/init-9.mp4", &[], "").await.status, 503);
    drop(publisher);
}

/// 初期化セグメントの替わり目が載るまでプレイリストを読む
async fn wait_for_async_playlist(addr: SocketAddr) -> String {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let pl = http(addr, "GET", "/hls/main/source/index.m3u8", &[], "").await.body;
        if pl.contains("init-1.mp4") || Instant::now() > deadline {
            return pl;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

/// 配信する側が黙って止まる: 同じ名前の新しい配信が [`TAKEOVER_IDLE`] の後に引き継ぎ、
/// 引き継ぐ配信がなくても [`MEDIA_TIMEOUT`] で古い配信を切る
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn silent_publisher() {
    use tsumami_server::ingest::MEDIA_TIMEOUT;
    use tsumami_server::streams::TAKEOVER_IDLE;
    let _ = tracing_subscriber::fmt().with_env_filter("info,str0m=warn").try_init();
    let (ctx, _stop) = start(config(None, "")).await;
    let old = publish(&ctx, 320, 180).await;
    let first = ctx.hub.get("main").unwrap();
    wait_for("映像", 5, || (first.stats.video_frames.load(Ordering::Relaxed) > 5).then_some(())).await;

    // 届いている間は、同じ名前の配信を断る
    let url = format!("http://{}/whip/main", ctx.ports.http);
    assert!(tsumami_broadcast::whip::Whip::connect(&url, Some("k1".into())).await.is_err());

    // 止まって TAKEOVER_IDLE が過ぎると、新しい配信に替わる
    old.paused.store(true, Ordering::Relaxed);
    let t = Instant::now();
    let new = loop {
        tokio::time::sleep(Duration::from_millis(300)).await;
        if first.media_idle() >= TAKEOVER_IDLE {
            break publish(&ctx, 320, 180).await;
        }
    };
    tokio::time::timeout(Duration::from_secs(3), first.closed()).await.expect("古い配信が終わる");
    let second = ctx.hub.get("main").unwrap();
    assert!(!Arc::ptr_eq(&first, &second));
    eprintln!("止まってから引き継ぐまで {:?}", t.elapsed());

    // 新しい配信も止まると、MEDIA_TIMEOUT で切られる
    new.paused.store(true, Ordering::Relaxed);
    tokio::time::timeout(MEDIA_TIMEOUT + Duration::from_secs(3), second.closed())
        .await
        .expect("届かなくなった配信を切る");
    assert!(ctx.hub.get("main").is_none());
    drop((old, new));
}

/// WebRTC のセッションの数の上限(WHIP・WHEP は 503)、不正なストリーム名(Webhook・ログに渡す前に 400)、`nosniff`
#[tokio::test]
async fn session_limit_and_names() {
    let mut cfg = config(None, "");
    cfg.webrtc.max_sessions = 0;
    let (ctx, _stop) = start(cfg).await;
    let addr = ctx.ports.http;
    let sdp = [("Content-Type", "application/sdp")];
    let r = http(addr, "POST", "/whep/main", &sdp, "v=0\r\n").await;
    assert_eq!(r.status, 503, "{}", r.body);
    assert_eq!(r.header("x-content-type-options"), Some("nosniff"));
    let r = http(addr, "POST", "/whip/main", &[("Authorization", "Bearer k1"), sdp[0]], "v=0\r\n").await;
    assert_eq!(r.status, 503, "{}", r.body);
    let r = http(addr, "POST", "/whep/a%0Ab", &sdp, "v=0\r\n").await;
    assert_eq!(r.status, 400, "{}", r.body);
}
