//! 配信する側が自分の配信の状態を読む `GET /whip/{stream}/status` の結合テスト: ストリームキーでの許可
//! (キーなし・違うキー・ほかのストリームのキー・配信していないとき)と、返す中身(数だけで、IP・ID は返さない)を確かめる.
//! アプリが使う読み手([`tsumami_broadcast::status`])で読めることも確かめる.

mod common;

use common::*;
use tsumami_broadcast::status;

async fn get(ctx: &tsumami_server::Ctx, stream: &str, key: Option<&str>) -> HttpResponse {
    let auth = key.map(|k| format!("Bearer {k}"));
    let headers: Vec<(&str, &str)> = auth.iter().map(|a| ("Authorization", a.as_str())).collect();
    http(ctx.ports.http, "GET", &format!("/whip/{stream}/status"), &headers, "").await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn publisher_status_by_stream_key() {
    let _ = tracing_subscriber::fmt().with_env_filter("info,str0m=warn").try_init();
    let (ctx, _stop) = start(config(None, "")).await;

    // 配信していないとき
    let r = get(&ctx, "main", None).await;
    assert_eq!(r.status, 401);
    assert_eq!(r.header("www-authenticate"), Some("Bearer"));
    assert_eq!(get(&ctx, "main", Some("wrong")).await.status, 403);
    assert_eq!(get(&ctx, "main", Some("k2")).await.status, 403, "ほかのストリームのキー");
    assert_eq!(get(&ctx, "nobody", Some("k1")).await.status, 404);
    assert_eq!(get(&ctx, "bad%20name", Some("k1")).await.status, 400);
    let r = get(&ctx, "main", Some("k1")).await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert_eq!(r.json()["live"], false);

    // 配信中
    let _p = publish(&ctx, 320, 240).await;
    wait_for("受け取りの測定", 15, || {
        let s = ctx.hub.get("main")?;
        (s.source().track.info().fps > 0.0).then_some(())
    })
    .await;
    let r = get(&ctx, "main", Some("k1")).await;
    assert_eq!(r.status, 200, "{}", r.body);
    let j = r.json();
    assert_eq!((j["live"].as_bool(), j["ingest"].as_str()), (Some(true), Some("whip")));
    assert_eq!((j["video"]["width"].as_u64(), j["video"]["height"].as_u64()), (Some(320), Some(240)));
    assert!(j["video"]["fps"].as_f64().unwrap() > 10.0, "{j}");
    assert!(j["stats"]["video_frames"].as_u64().unwrap() > 0, "{j}");
    assert!(j["server_time_ms"].as_u64().unwrap() > 1_600_000_000_000);
    assert_eq!((j["viewers"]["whep"].as_u64(), j["viewers"]["hls"].as_u64()), (Some(0), Some(0)));
    assert_eq!(j["recording"], false);
    // 配信する側・視聴者の IP、WHIP のリソースの ID は返さない
    let s = ctx.hub.get("main").unwrap();
    for secret in ["remote_addr", "127.0.0.1", s.id.as_str(), "k1"] {
        assert!(!r.body.contains(secret), "{secret} を返している: {}", r.body);
    }
    // 配信中でも、ほかのキーでは読めない
    assert_eq!(get(&ctx, "main", Some("k2")).await.status, 403);
    assert_eq!(get(&ctx, "main", None).await.status, 401);
    assert_eq!(get(&ctx, "cam", Some("k1")).await.status, 403);

    // アプリの読み手
    let url = status::status_url("whip", &format!("http://{}/whip/main", ctx.ports.http), "").unwrap();
    let (st, _rtt) = tokio::task::spawn_blocking({
        let url = url.clone();
        move || status::fetch(&url, Some("k1"))
    })
    .await
    .unwrap()
    .unwrap();
    assert!(st.live && st.video.width == 320 && st.stats.video_frames > 0, "{st:?}");
    let e = tokio::task::spawn_blocking(move || status::fetch(&url, Some("k2"))).await.unwrap().unwrap_err();
    assert_eq!(format!("{e:#}"), "HTTP 403");

    // 総当たり: 同じ IP から鍵の誤りが続くと、正しい鍵でもしばらく 429(WHIP の配信も同じ)
    let mut n = 0;
    while get(&ctx, "main", Some("guess")).await.status == 403 {
        n += 1;
        assert!(n <= tsumami_server::access::Failures::LIMIT, "429 にならない");
    }
    let r = get(&ctx, "main", Some("k1")).await;
    assert_eq!((r.status, r.header("retry-after")), (429, Some("60")));
}
