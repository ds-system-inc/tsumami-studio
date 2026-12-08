//! 動作確認用の WHIP サーバー. 届いた映像(H.264 Annex B)をファイルに書く.
//!
//!   cargo run -p tsumami-broadcast --example whip_receiver -- 127.0.0.1:8899 out.h264
//!
//! 送り先は `http://127.0.0.1:8899/whip`. 書いたファイルは `ffmpeg -i out.h264 -frames:v 1 frame.png` などで画像にできる.

use std::io::Write;
use std::sync::Arc;

use axum::Router;
use axum::http::{StatusCode, header};
use axum::routing::{delete, post};
use parking_lot::Mutex;
use str0m::media::MediaKind;
use tsumami_broadcast::receiver::serve_peer;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let mut args = std::env::args().skip(1);
    let addr = args.next().unwrap_or("127.0.0.1:8899".into());
    let out = args.next().unwrap_or("whip.h264".into());
    let file = Arc::new(Mutex::new(std::fs::File::create(&out)?));
    let app = Router::new()
        .route(
            "/whip",
            post(move |body: String| {
                let file = file.clone();
                async move {
                    let mut audio = 0usize;
                    let answer = serve_peer(&body, move |kind, data| match kind {
                        MediaKind::Video => {
                            let _ = file.lock().write_all(data);
                        }
                        _ => {
                            audio += 1;
                            if audio.is_multiple_of(500) {
                                println!("音声 {audio} パケット");
                            }
                        }
                    })
                    .await;
                    match answer {
                        Ok(a) => {
                            println!("接続しました");
                            (
                                StatusCode::CREATED,
                                [(header::CONTENT_TYPE, "application/sdp"), (header::LOCATION, "/whip/1")],
                                a,
                            )
                        }
                        Err(e) => (
                            StatusCode::BAD_REQUEST,
                            [(header::CONTENT_TYPE, "text/plain"), (header::LOCATION, "")],
                            e.to_string(),
                        ),
                    }
                }
            }),
        )
        .route(
            "/whip/{id}",
            delete(|| async {
                println!("終わりました");
                StatusCode::OK
            }),
        );
    let listener = tokio::net::TcpListener::bind(&addr).await?;
    println!("http://{addr}/whip で待っています. 映像は {out} に書きます");
    axum::serve(listener, app).await?;
    Ok(())
}
