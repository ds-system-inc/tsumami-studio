//! 配備の結合テスト: リバースプロキシの後ろでの相手のアドレス(`X-Forwarded-For`)と、API の自己診断を確かめる.

mod common;

use common::*;

/// LL-HLS をトークンなしで要求し、Webhook の `play` に載った相手のアドレスを返す
async fn play_remote(trusted: &[&str], xff: Option<&str>) -> String {
    let (hook, events) = webhook(|_| serde_json::json!({ "allow": true })).await;
    let mut cfg = config(Some(hook), "");
    cfg.http.trusted_proxies = trusted.iter().map(|s| s.to_string()).collect();
    let (ctx, _stop) = start(cfg).await;
    // 配信していなければ Webhook に問い合わせない
    let r = http(ctx.ports.http, "GET", "/hls/main/master.m3u8", &[], "").await;
    assert_eq!(r.status, 404, "{}", r.body);
    assert!(events.lock().is_empty());
    let _publisher = publish(&ctx, 320, 240).await;
    let headers: Vec<(&str, &str)> = xff.map(|v| ("X-Forwarded-For", v)).into_iter().collect();
    let r = http(ctx.ports.http, "GET", "/hls/main/master.m3u8", &headers, "").await;
    assert_eq!(r.status, 200, "{}", r.body);
    let ev = events.lock().iter().find(|e| e["event"] == "play").cloned().expect("play が届いていない");
    ev["remote_addr"].as_str().unwrap().to_string()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn forwarded_for_only_from_trusted_proxies() {
    // 信頼するプロキシ(ここではテストの接続元 127.0.0.1)からなら、X-Forwarded-For の相手
    assert_eq!(play_remote(&["127.0.0.1"], Some("203.0.113.1, 198.51.100.7")).await, "198.51.100.7:0");
    // 信頼しないなら、ヘッダーは無視する(相手が書き換えられるため)
    let r = play_remote(&["10.0.0.0/8"], Some("198.51.100.7")).await;
    assert!(r.starts_with("127.0.0.1:"), "{r}");
    let r = play_remote(&[], Some("198.51.100.7")).await;
    assert!(r.starts_with("127.0.0.1:"), "{r}");
    // ヘッダーがなければ、直接の相手
    let r = play_remote(&["127.0.0.1"], None).await;
    assert!(r.starts_with("127.0.0.1:") && !r.ends_with(":0"), "{r}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn diagnostics_in_api() {
    let (ctx, _stop) = start(config(None, "")).await;
    let (s, v) = api(ctx.ports.http, "GET", "/api/v1/server").await;
    assert_eq!(s, 200);
    let d = v["diagnostics"].as_array().unwrap();
    // テストの設定: 候補はループバック(LAN の中)、キーは短い
    assert!(d.iter().any(|x| x["level"] == "warn" && x["message"].as_str().unwrap().contains("LAN の中")), "{v}");
    assert!(d.iter().any(|x| x["message"].as_str().unwrap().contains("ストリーム main のキー")), "{v}");
}
