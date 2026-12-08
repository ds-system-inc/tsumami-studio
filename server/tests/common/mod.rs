//! 結合テストの共通の部品: サーバーを立てる・HTTP・待つ・テスト用の映像.
#![allow(dead_code)] // テストごとに使うものが違う

use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use axum::Json;
use axum::routing::post;
use parking_lot::Mutex;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::oneshot;
use tsumami_broadcast::whip::Whip;
use tsumami_engine::video::codec::H264Encoder;
use tsumami_server::config::Config;
use tsumami_server::{Ctx, Server};

pub const ADMIN: &str = "admin-token-1";

/// 受け取り(WHIP・RTMP)を有効にした設定. `extra` は TOML の節を足す
pub fn config(webhook: Option<SocketAddr>, extra: &str) -> Config {
    let hook = webhook
        .map(|a| format!("[webhook]\nurl = \"http://{a}/hook\"\nsecret = \"hook-secret\"\ntimeout_ms = 2000\n"))
        .unwrap_or_default();
    let text = format!(
        r#"
        [http]
        listen = "127.0.0.1:0"
        [stun]
        enabled = false
        [rendezvous]
        enabled = false
        [webrtc]
        enabled = true
        # 0.0.0.0 で待ち受け、候補はループバック(宛先と候補が違っても受けられること)
        udp_listen = "0.0.0.0:0"
        public_ip = "127.0.0.1"
        [rtmp]
        enabled = true
        listen = "127.0.0.1:0"
        [api]
        admin_tokens = ["{ADMIN}"]
        {hook}
        {extra}
        [[streams]]
        name = "main"
        key = "k1"
        [[streams]]
        name = "cam"
        key = "k2"
        "#
    );
    Config::parse(&text, &[]).unwrap()
}

pub async fn start(cfg: Config) -> (Arc<Ctx>, oneshot::Sender<()>) {
    let server = Server::bind(cfg).await.unwrap();
    let ctx = server.ctx().clone();
    let (tx, rx) = oneshot::channel::<()>();
    tokio::spawn(server.run(async move {
        let _ = rx.await;
    }));
    (ctx, tx)
}

/// HTTP の答え
pub struct HttpResponse {
    pub status: u16,
    /// ヘッダー(名前は小文字)
    pub headers: Vec<(String, String)>,
    pub body: String,
    /// 本文のバイト列(fMP4 など)
    pub bytes: Vec<u8>,
}

impl HttpResponse {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers.iter().find(|(k, _)| k == name).map(|(_, v)| v.as_str())
    }

    pub fn json(&self) -> serde_json::Value {
        serde_json::from_str(&self.body).unwrap_or(serde_json::Value::Null)
    }
}

/// 最小の HTTP/1.1 クライアント(`Connection: close`)
pub async fn http(addr: SocketAddr, method: &str, path: &str, headers: &[(&str, &str)], body: &str) -> HttpResponse {
    let mut s = TcpStream::connect(addr).await.unwrap();
    let mut req = format!(
        "{method} {path} HTTP/1.1\r\nHost: localhost\r\nContent-Length: {}\r\nConnection: close\r\n",
        body.len()
    );
    for (k, v) in headers {
        req.push_str(&format!("{k}: {v}\r\n"));
    }
    req.push_str("\r\n");
    req.push_str(body);
    s.write_all(req.as_bytes()).await.unwrap();
    let mut out = vec![];
    let _ = s.read_to_end(&mut out).await;
    let split = out.windows(4).position(|w| w == b"\r\n\r\n").unwrap_or(out.len());
    let head = String::from_utf8_lossy(&out[..split]).to_string();
    let bytes = out.get(split + 4..).unwrap_or_default().to_vec();
    let body = String::from_utf8_lossy(&bytes).to_string();
    let mut lines = head.lines();
    let status = lines.next().and_then(|l| l.split(' ').nth(1)).and_then(|c| c.parse().ok()).unwrap_or(0);
    let headers = lines
        .filter_map(|l| l.split_once(':'))
        .map(|(k, v)| (k.trim().to_ascii_lowercase(), v.trim().to_string()))
        .collect();
    HttpResponse { status, headers, body, bytes }
}

/// 管理用の API
pub async fn api(addr: SocketAddr, method: &str, path: &str) -> (u16, serde_json::Value) {
    let auth = format!("Bearer {ADMIN}");
    let r = http(addr, method, path, &[("Authorization", &auth)], "").await;
    (r.status, r.json())
}

pub async fn wait_for<T>(what: &str, secs: u64, mut f: impl FnMut() -> Option<T>) -> T {
    let deadline = Instant::now() + Duration::from_secs(secs);
    loop {
        if let Some(v) = f() {
            return v;
        }
        assert!(Instant::now() < deadline, "{what} を待ちきれませんでした");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// テスト用の映像(動く縞)を H.264 にする. 30 フレームごとにキーフレーム
pub struct TestVideo {
    enc: H264Encoder,
    w: u32,
    h: u32,
    n: u32,
}

impl TestVideo {
    pub fn new(w: u32, h: u32) -> TestVideo {
        // フレームを捨てない設定(1 フレームが必ず 1 つの出力になる)
        TestVideo { enc: H264Encoder::new_for_file(w, h, 30.0).unwrap(), w, h, n: 0 }
    }

    /// 次のフレーム. `key` なら(30 フレームごとでなくても)キーフレームにする
    pub fn next_with(&mut self, key: bool) -> Vec<u8> {
        if key || self.n.is_multiple_of(30) {
            self.enc.force_keyframe();
        }
        let n = self.n;
        let rgba: Vec<u8> = (0..self.w * self.h).flat_map(|i| [((i + n * 7) % 256) as u8, 80, 160, 255]).collect();
        self.n += 1;
        self.enc.encode(&rgba).unwrap()
    }

    pub fn next(&mut self) -> Vec<u8> {
        self.next_with(false)
    }
}

/// 30fps の映像と 20ms ごとの音声を送り続ける. キーフレームを求められたら入れる
pub struct Publisher {
    _whip: Arc<Whip>,
    stop: Arc<AtomicBool>,
    /// キーフレームを求められた回数
    pub asked: Arc<AtomicUsize>,
    /// 映像の大きさ(変えると、次のフレームから新しい大きさのキーフレームで送る)
    pub size: Arc<Mutex<(u32, u32)>>,
    /// true の間は何も送らない(接続は残す. 配信する側が黙って落ちたときの代わり)
    pub paused: Arc<AtomicBool>,
}

impl Drop for Publisher {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

pub async fn publish(ctx: &Arc<Ctx>, w: u32, h: u32) -> Publisher {
    let url = format!("http://{}/whip/main", ctx.ports.http);
    let whip = Arc::new(Whip::connect(&url, Some("k1".into())).await.unwrap());
    wait_for("WHIP の接続", 10, || (whip.status.lock().as_str() == "live").then_some(())).await;
    let (stop, asked) = (Arc::new(AtomicBool::new(false)), Arc::new(AtomicUsize::new(0)));
    let (size, paused) = (Arc::new(Mutex::new((w, h))), Arc::new(AtomicBool::new(false)));
    let (wh, st, ak, sz, ps) = (whip.clone(), stop.clone(), asked.clone(), size.clone(), paused.clone());
    tokio::spawn(async move {
        let mut video = TestVideo::new(w, h);
        let mut enc = opus::Encoder::new(48_000, opus::Channels::Stereo, opus::Application::Audio).unwrap();
        let mut buf = vec![0u8; 1500];
        let start = Instant::now();
        let mut i = 0u64;
        while !st.load(Ordering::Relaxed) {
            if ps.load(Ordering::Relaxed) {
                i += 1;
                tokio::time::sleep_until((start + Duration::from_millis(20 * i)).into()).await;
                continue;
            }
            let want = *sz.lock();
            if want != (video.w, video.h) {
                video = TestVideo::new(want.0, want.1);
            }
            let n = enc.encode_float(&[0.0f32; 1920], &mut buf).unwrap();
            wh.send_audio(i * 960, Arc::from(&buf[..n]));
            // 映像は 20ms ごとに 2 回に 1 回(25fps)
            if i.is_multiple_of(2) {
                let key = wh.take_keyframe_request();
                if key {
                    ak.fetch_add(1, Ordering::Relaxed);
                }
                // キーフレームは求められたときと、30 フレームごと
                let data = video.next_with(key);
                wh.send_video(start.elapsed().as_micros() as u64 * 90 / 1000, Arc::from(data));
            }
            i += 1;
            tokio::time::sleep_until((start + Duration::from_millis(20 * i)).into()).await;
        }
    });
    Publisher { _whip: whip, stop, asked, size, paused }
}

/// Webhook の受け手. 届いたできごとを覚え、`answer` の答えを返す
pub async fn webhook(
    answer: impl Fn(&serde_json::Value) -> serde_json::Value + Clone + Send + Sync + 'static,
) -> (SocketAddr, Arc<Mutex<Vec<serde_json::Value>>>) {
    let events: Arc<Mutex<Vec<serde_json::Value>>> = Arc::default();
    let ev = events.clone();
    let app = axum::Router::new().route(
        "/hook",
        post(move |Json(v): Json<serde_json::Value>| {
            let (ev, answer) = (ev.clone(), answer.clone());
            async move {
                let a = answer(&v);
                ev.lock().push(v);
                Json(a)
            }
        }),
    );
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
    (addr, events)
}
