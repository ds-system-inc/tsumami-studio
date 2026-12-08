//! ゲストの配信用トークン(`[guest]`)の結合テスト: API での発行・取り消しと、WHIP での許可
//! (接頭辞の外・別のストリーム・期限切れ・取り消し・発行し直し・視聴トークンとの取り違え・同時の本数).

mod common;

use std::net::SocketAddr;
use std::time::Duration;

use common::*;
use tsumami_broadcast::whip::Whip;

const GUEST: &str = "[viewer]\ntoken_secret = \"viewer-secret\"\n[guest]\nenabled = true\nmax_streams = 1\n";

/// 管理用の API に JSON を送る
async fn post(addr: SocketAddr, path: &str, body: &str) -> (u16, serde_json::Value) {
    let auth = format!("Bearer {ADMIN}");
    let json = [("Authorization", auth.as_str()), ("Content-Type", "application/json")];
    // 本文がなければ Content-Type も付けない(本文は省略できる)
    let headers = if body.is_empty() { &json[..1] } else { &json[..] };
    let r = http(addr, "POST", path, headers, body).await;
    (r.status, r.json())
}

/// 配信用トークンを発行する
async fn issue(addr: SocketAddr, stream: &str, body: &str) -> String {
    let (code, v) = post(addr, &format!("/api/v1/streams/{stream}/publish-tokens"), body).await;
    assert_eq!(code, 201, "{v}");
    v["token"].as_str().unwrap().to_string()
}

/// WHIP でつなぎ、断られたら状態の番号を返す
async fn connect(addr: SocketAddr, stream: &str, token: Option<&str>) -> Result<Whip, String> {
    Whip::connect(&format!("http://{addr}/whip/{stream}"), token.map(str::to_string))
        .await
        .map_err(|e| format!("{e:#}"))
}

fn rejected(r: Result<Whip, String>, code: &str) {
    match r {
        Ok(_) => panic!("{code} で断られるはず"),
        Err(e) => assert!(e.contains(code), "{code} のはず: {e}"),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn guest_publish_tokens() {
    let _ = tracing_subscriber::fmt().with_env_filter("info,str0m=warn").try_init();
    let (ctx, _stop) = start(config(None, GUEST)).await;
    let addr = ctx.ports.http;

    // 発行: 管理トークンが要る・接頭辞の外は断る
    let r = http(addr, "POST", "/api/v1/streams/guest-a/publish-tokens", &[], "").await;
    assert_eq!(r.status, 401);
    let (code, _) = post(addr, "/api/v1/streams/main/publish-tokens", "").await;
    assert_eq!(code, 400, "接頭辞の外");
    let (code, _) = post(addr, "/api/v1/streams/guest-a%2Fx/publish-tokens", "").await;
    assert!(code == 400 || code == 404, "不正な名前: {code}");
    let (code, v) = post(addr, "/api/v1/streams/guest-a/publish-tokens", r#"{"ttl_sec": 600, "sub": "guest:1"}"#).await;
    assert_eq!(code, 201, "{v}");
    assert_eq!(v["stream"], "guest-a");
    assert_eq!(v["whip_url"], format!("http://localhost/whip/guest-a"));
    assert!(v["expires_at"].as_u64().unwrap() > tsumami_server::token::unix(std::time::SystemTime::now()) + 500);
    assert!(v["ice_servers"].as_array().unwrap().is_empty(), "TURN なし");
    let token = v["token"].as_str().unwrap().to_string();

    // トークンなし・別のストリーム・接頭辞の外(固定のキーのストリーム)
    rejected(connect(addr, "guest-a", None).await, "401");
    rejected(connect(addr, "guest-b", Some(&token)).await, "403");
    rejected(connect(addr, "main", Some(&token)).await, "403");
    // 視聴トークンでは配信できない(配信用トークンで視聴できないことは access.rs の単体テスト)
    let (code, v) = post(addr, "/api/v1/streams/guest-a/viewer-tokens", "").await;
    assert_eq!(code, 200, "{v}");
    rejected(connect(addr, "guest-a", v["token"].as_str()).await, "403");

    // 発行し直すと、前のトークンは使えない(同時に 1 本だけ)
    let token2 = issue(addr, "guest-a", "").await;
    rejected(connect(addr, "guest-a", Some(&token)).await, "403");
    let whip = connect(addr, "guest-a", Some(&token2)).await.expect("新しいトークンで配信できる");
    let s = ctx.hub.get("guest-a").expect("登録されている");

    // 同時に配信できるゲストは 1 本まで
    let other = issue(addr, "guest-b", "").await;
    rejected(connect(addr, "guest-b", Some(&other)).await, "409");

    // 取り消すと今の配信も切る. その後はトークンを使えない
    let (code, v) = api(addr, "DELETE", "/api/v1/streams/guest-a/publish-tokens").await;
    assert_eq!((code, v["stopped"].as_bool()), (200, Some(true)), "{v}");
    tokio::time::timeout(Duration::from_secs(5), s.closed()).await.expect("取り消しで切れる");
    drop(whip);
    rejected(connect(addr, "guest-a", Some(&token2)).await, "403");
    // 配信していなくても取り消せる
    let (code, v) = api(addr, "DELETE", "/api/v1/streams/guest-c/publish-tokens").await;
    assert_eq!((code, v["stopped"].as_bool()), (200, Some(false)), "{v}");
    let (code, _) = api(addr, "DELETE", "/api/v1/streams/main/publish-tokens").await;
    assert_eq!(code, 400);

    // 上限が空いたので guest-b は配信できる. 発行し直すと今の配信を切る
    let whip_b = connect(addr, "guest-b", Some(&other)).await.expect("上限が空いた");
    let sb = ctx.hub.get("guest-b").unwrap();
    let _ = issue(addr, "guest-b", "").await;
    tokio::time::timeout(Duration::from_secs(5), sb.closed()).await.expect("発行し直すと切れる");
    drop(whip_b);

    // 期限切れ(期限は秒なので、過ぎるまで待つ)
    let short = issue(addr, "guest-d", r#"{"ttl_sec": 1}"#).await;
    tokio::time::sleep(Duration::from_millis(2100)).await;
    rejected(connect(addr, "guest-d", Some(&short)).await, "403");
}

#[tokio::test]
async fn guest_disabled() {
    let (ctx, _stop) = start(config(None, "[viewer]\ntoken_secret = \"viewer-secret\"\n")).await;
    let (code, v) = post(ctx.ports.http, "/api/v1/streams/guest-a/publish-tokens", "").await;
    assert_eq!(code, 503, "{v}");
    // 無効なら接頭辞に意味はない(登録されていないストリームとして断る)
    rejected(connect(ctx.ports.http, "guest-a", Some("x.y")).await, "403");
}

/// ゲストが WHIP で送ったものを、主催者のアプリの WHEP クライアントで(視聴トークンで)受ける
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn host_receives_guest_by_whep() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Instant;
    use tsumami_broadcast::whep::{Media, Whep, parse_target};

    let _ = tracing_subscriber::fmt().with_env_filter("info,str0m=warn").try_init();
    let (ctx, _stop) = start(config(None, GUEST)).await;
    let addr = ctx.ports.http;
    let token = issue(addr, "guest-a", "").await;
    let whip = connect(addr, "guest-a", Some(&token)).await.unwrap();
    wait_for("WHIP の接続", 10, || (whip.status.lock().as_str() == "live").then_some(())).await;

    // 主催者: 視聴トークンの API の応答をそのまま貼る
    let (code, v) = post(addr, "/api/v1/streams/guest-a/viewer-tokens", "").await;
    assert_eq!(code, 200, "{v}");
    let pasted = v.to_string().replace("http://localhost", &format!("http://{addr}"));
    let (url, tk) = parse_target(&pasted, "").unwrap();
    assert_eq!(url, format!("http://{addr}/whep/guest-a"));
    let counts = Arc::new([AtomicUsize::new(0), AtomicUsize::new(0), AtomicUsize::new(0)]);
    let c = counts.clone();
    let whep = Whep::start(url, tk, move |m| {
        let i = match m {
            Media::Connected => 0,
            Media::Audio { .. } => 1,
            Media::Video { .. } => 2,
        };
        c[i].fetch_add(1, Ordering::Relaxed);
    });

    let mut enc = opus::Encoder::new(48_000, opus::Channels::Stereo, opus::Application::Audio).unwrap();
    let mut video = TestVideo::new(320, 240);
    let mut buf = vec![0u8; 1500];
    let t0 = Instant::now();
    for i in 0..200u64 {
        let n = enc.encode_float(&[0.0f32; 1920], &mut buf).unwrap();
        whip.send_audio(i * 960, Arc::from(&buf[..n]));
        if i % 2 == 0 {
            // 受け手がつながったらキーフレームから見られるように、ときどきキーフレームにする
            let key = i % 20 == 0 || whip.take_keyframe_request();
            whip.send_video(t0.elapsed().as_micros() as u64 * 90 / 1000, Arc::from(video.next_with(key)));
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
        if counts[2].load(Ordering::Relaxed) >= 20 && counts[1].load(Ordering::Relaxed) >= 20 {
            break;
        }
    }
    assert_eq!(counts[0].load(Ordering::Relaxed), 1, "つながった");
    assert!(counts[1].load(Ordering::Relaxed) >= 20 && counts[2].load(Ordering::Relaxed) >= 20, "音声と映像が届く");
    assert!(whep.live.load(Ordering::Relaxed));
    assert_eq!(*whep.status.lock(), "受信しています");
    assert_eq!(ctx.viewers.count_for("guest-a"), 1);
    // 止めると、サーバーにも終わりを知らせる
    drop(whep);
    wait_for("視聴の終わり", 5, || (ctx.viewers.count_for("guest-a") == 0).then_some(())).await;
}
