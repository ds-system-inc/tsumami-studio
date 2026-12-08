//! テスト用の小さな WHIP サーバー([`tsumami_broadcast::receiver`])に配信し、音声と映像が届くことを確かめる.

use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use axum::Router;
use axum::http::{HeaderMap, StatusCode, header};
use axum::routing::post;
use str0m::media::MediaKind;
use tsumami_broadcast::receiver::serve_peer;
use tsumami_broadcast::whip::Whip;

#[derive(Default)]
struct Counts {
    audio: AtomicUsize,
    video: AtomicUsize,
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn publish_to_whip() {
    let counts = Arc::new(Counts::default());
    let c = counts.clone();
    let app = Router::new().route(
        "/whip",
        post(move |headers: HeaderMap, body: String| {
            let c = c.clone();
            async move {
                assert_eq!(headers.get(header::AUTHORIZATION).unwrap(), "Bearer secret");
                let answer = serve_peer(&body, move |kind, _| match kind {
                    MediaKind::Audio => _ = c.audio.fetch_add(1, Ordering::Relaxed),
                    _ => _ = c.video.fetch_add(1, Ordering::Relaxed),
                })
                .await
                .unwrap();
                (
                    StatusCode::CREATED,
                    [(header::CONTENT_TYPE, "application/sdp"), (header::LOCATION, "/whip/1")],
                    answer,
                )
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr: SocketAddr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let whip = Whip::connect(&format!("http://{addr}/whip"), Some("secret".into())).await.unwrap();
    let deadline = Instant::now() + Duration::from_secs(15);
    let mut i = 0u64;
    while Instant::now() < deadline
        && (counts.audio.load(Ordering::Relaxed) < 5 || counts.video.load(Ordering::Relaxed) < 2)
    {
        i += 1;
        whip.send_audio(i * 480, Arc::from(vec![0xFC, 0xFF, 0xFE]));
        if i.is_multiple_of(3) {
            // H.264 の最小限の NAL(SPS 風のデータ)
            whip.send_video(i * 3000, Arc::from(vec![0, 0, 0, 1, 0x67, 0x42, 0, 0x1f, 0, 0, 0, 1, 0x65, 0x88, 0x84]));
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(whip.status.lock().as_str(), "live");
    assert!(counts.audio.load(Ordering::Relaxed) >= 5, "音声が届きません");
    assert!(counts.video.load(Ordering::Relaxed) >= 2, "映像が届きません");
}
