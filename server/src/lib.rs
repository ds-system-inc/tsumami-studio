//! 補助サーバー(`tsumami-server`): ランデブー(WebSocket)・STUN・TURN・API を 1 つのプロセスで動かす.
//! 機能ごとに設定で有効・無効を切り替える. 仕組みは docs/11-server.md.
//!
//! | モジュール | 内容 |
//! |---|---|
//! | [`config`] | 設定(TOML + 環境変数) |
//! | [`http`] | HTTP の入り口(ランデブー・API などを 1 つのポートにまとめる)、CORS |
//! | [`api`] | REST API(管理トークン) |
//! | [`access`] | 配信・視聴の許可(ストリームキー・視聴トークン・Webhook) |
//! | [`token`] | 視聴トークン |
//! | [`webhook`] | Webhook(HMAC の署名) |
//! | [`streams`] | 配信の置き場(受け取り・変換・視聴・録画の間の受け渡し) |
//! | [`tls`] | 証明書(置き換えたら読み直す)と HTTPS |
//! | [`forwarded`] | リバースプロキシの後ろでの相手のアドレス(`X-Forwarded-For`) |
//! | [`diag`] | 起動時の自己診断 |
//! | [`webrtc`] | WebRTC のセッションを 1 つの UDP ポートで動かす(WHIP・WHEP) |
//! | [`ingest`] | 配信の受け取り(WHIP・RTMP) |
//! | [`abr`] | 複数解像度への変換(復号・縮小・OpenH264) |
//! | [`whep`] | WHEP の視聴(画質の選択・帯域推定での切り替え) |
//! | [`web`] | 視聴ページ(`/watch/{stream}`) |
//! | [`hls`] | LL-HLS の視聴(fMP4・部分セグメント・Opus → AAC) |
//! | [`record`] | 録画(受け取った配信だけ. fMP4) |

pub mod abr;
pub mod access;
pub mod api;
pub mod config;
pub mod diag;
pub mod forwarded;
pub mod hls;
pub mod http;
pub mod ingest;
pub mod record;
pub mod streams;
pub mod tls;
pub mod token;
pub mod web;
pub mod webhook;
pub mod webrtc;
pub mod whep;

use std::future::Future;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use tokio::net::{TcpListener, UdpSocket};
use tokio::sync::watch;
use tokio_rustls::TlsAcceptor;
use tsumami_rendezvous::Rendezvous;
use tsumami_turn::server::{TurnServer, TurnServerConfig};

use crate::access::Access;
use crate::config::Config;
use crate::streams::Hub;
use crate::webrtc::WebRtc;

/// 終了の合図(HTTP 以外の待ち受け・変換・録画などは、これで後始末を始める)
#[derive(Clone)]
pub struct Shutdown(watch::Receiver<bool>);

impl Shutdown {
    pub async fn wait(&self) {
        let mut rx = self.0.clone();
        let _ = rx.wait_for(|v| *v).await;
    }

    pub fn is_set(&self) -> bool {
        *self.0.borrow()
    }
}

/// 実際に開いたポート(設定でポート 0 にしたときも、ここに実際の番号が入る)
#[derive(Debug, Clone, Copy)]
pub struct Ports {
    pub http: SocketAddr,
    pub stun: Option<SocketAddr>,
    pub turn_tcp: Option<SocketAddr>,
    pub turn_tls: Option<SocketAddr>,
    /// WebRTC のメディア(WHIP・WHEP)
    pub webrtc: Option<SocketAddr>,
    pub rtmp: Option<SocketAddr>,
}

/// 機能の間で共有する状態
pub struct Ctx {
    pub config: Config,
    pub ports: Ports,
    pub hub: Arc<Hub>,
    pub access: Access,
    pub turn: Option<Arc<TurnServer>>,
    pub rendezvous: Option<Rendezvous>,
    pub webrtc: Option<Arc<WebRtc>>,
    /// WHEP の視聴中のセッション
    pub viewers: whep::Viewers,
    /// LL-HLS のセグメンター
    pub hls: hls::Hls,
    /// 録画(`[recording]` が有効なときだけ)
    pub recordings: Option<record::Recordings>,
    /// 証明書(`[tls]` があるときだけ. HTTPS と TURN の TLS で共有し、置き換えたら読み直す)
    pub certs: Option<Arc<tls::Certs>>,
    /// 起動時の自己診断
    pub diagnostics: Vec<diag::Diag>,
    /// リバースプロキシの後ろでの相手のアドレス(`[http] trusted_proxies`)
    pub forwarding: Arc<forwarded::Forwarding>,
    pub shutdown: Shutdown,
}

enum HttpListener {
    Plain(TcpListener),
    Tls(tls::TlsListener),
}

/// 待ち受けを開いたサーバー. [`Server::run`] で動かす
pub struct Server {
    ctx: Arc<Ctx>,
    http: HttpListener,
    udp: Option<UdpSocket>,
    turn_tcp: Option<TcpListener>,
    turn_tls: Option<(TcpListener, TlsAcceptor)>,
    rtmp: Option<TcpListener>,
    shutdown_tx: watch::Sender<bool>,
}

async fn bind_tcp(addr: &str, what: &str) -> Result<Option<TcpListener>> {
    if addr.is_empty() {
        return Ok(None);
    }
    let l = TcpListener::bind(addr).await.with_context(|| format!("{what} {addr} を開けません"))?;
    Ok(Some(l))
}

impl Server {
    /// 設定に従ってポートを開く(まだ動かさない)
    pub async fn bind(config: Config) -> Result<Server> {
        let certs = match (&config.tls.cert, &config.tls.key) {
            (Some(c), Some(k)) if config.http.tls || (config.turn.enabled && !config.turn.tls_listen.is_empty()) => {
                Some(tls::Certs::load(c, k)?)
            }
            _ => None,
        };
        let tls_cfg = |alpn: &[&[u8]]| -> Result<Arc<rustls::ServerConfig>> {
            certs.as_ref().context("証明書がありません")?.server_config(alpn)
        };
        let http_tcp = TcpListener::bind(config.http.listen)
            .await
            .with_context(|| format!("HTTP {} を開けません", config.http.listen))?;
        let http_addr = http_tcp.local_addr()?;
        let http = if config.http.tls {
            HttpListener::Tls(tls::TlsListener::new(http_tcp, TlsAcceptor::from(tls_cfg(&[b"h2", b"http/1.1"])?))?)
        } else {
            HttpListener::Plain(http_tcp)
        };
        let udp = match config.stun.enabled {
            true => Some(
                UdpSocket::bind(config.stun.listen)
                    .await
                    .with_context(|| format!("STUN {} を開けません", config.stun.listen))?,
            ),
            false => None,
        };
        let stun_addr = udp.as_ref().map(|s| s.local_addr()).transpose()?;

        let (mut turn, mut turn_tcp, mut turn_tls) = (None, None, None);
        if config.turn.enabled {
            let t = &config.turn;
            let relay_ip = config.relay_ip()?;
            let cfg = TurnServerConfig {
                realm: t.realm.clone(),
                users: t.users.clone(),
                secrets: t.secrets.clone(),
                relay_ip,
                external_ip: config.external_ip()?,
                port_min: t.port_min,
                port_max: t.port_max,
                max_allocations: t.max_allocations,
                max_allocations_per_user: t.max_allocations_per_user,
                max_bps: t.max_kbps * 1000,
                max_lifetime: Duration::from_secs(t.max_lifetime_sec),
                allow_loopback_peers: t.allow_loopback_peers,
                allow_private_peers: t.allow_private_peers,
                ..Default::default()
            };
            turn = Some(TurnServer::new(cfg));
            turn_tcp = bind_tcp(&t.tcp_listen, "TURN の TCP").await?;
            if let Some(l) = bind_tcp(&t.tls_listen, "TURN の TLS").await? {
                turn_tls = Some((l, TlsAcceptor::from(tls_cfg(&[])?)));
            }
        }
        let webrtc = match config.webrtc.enabled {
            true => Some(
                WebRtc::bind(config.webrtc.udp_listen, config.webrtc_public_ip()?, config.webrtc.max_sessions).await?,
            ),
            false => None,
        };
        let rtmp = match config.rtmp.enabled {
            true => Some(
                TcpListener::bind(config.rtmp.listen)
                    .await
                    .with_context(|| format!("RTMP {} を開けません", config.rtmp.listen))?,
            ),
            false => None,
        };
        let ports = Ports {
            http: http_addr,
            stun: stun_addr,
            turn_tcp: turn_tcp.as_ref().map(|l| l.local_addr()).transpose()?,
            turn_tls: turn_tls.as_ref().map(|(l, _)| l.local_addr()).transpose()?,
            webrtc: webrtc.as_ref().map(|w| w.local_addr()),
            rtmp: rtmp.as_ref().map(|l| l.local_addr()).transpose()?,
        };
        let recordings = match config.recording_enabled() {
            true => Some(record::Recordings::open(&config.recording)?),
            false => None,
        };
        if !config.hls.ffmpeg_download_dir.is_empty() {
            tsumami_deps::init(std::path::Path::new(&config.hls.ffmpeg_download_dir));
        }
        let diagnostics = diag::run(&config);
        let forwarding =
            Arc::new(forwarded::Forwarding::new(forwarded::TrustedProxies::parse(&config.http.trusted_proxies)?));
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let ctx = Arc::new(Ctx {
            access: Access::new(&config),
            rendezvous: config.rendezvous.enabled.then(|| Rendezvous::new(stun_addr.map(|a| a.port()))),
            config,
            ports,
            hub: Hub::new(),
            turn,
            webrtc,
            viewers: whep::Viewers::default(),
            hls: hls::Hls::default(),
            recordings,
            certs,
            diagnostics,
            forwarding,
            shutdown: Shutdown(shutdown_rx),
        });
        Ok(Server { ctx, http, udp, turn_tcp, turn_tls, rtmp, shutdown_tx })
    }

    pub fn ctx(&self) -> &Arc<Ctx> {
        &self.ctx
    }

    /// 動かす. `signal` が終わったら止める(HTTP は新しい接続を断り、最大 5 秒待って終わる)
    pub async fn run(self, signal: impl Future<Output = ()> + Send + 'static) -> Result<()> {
        let ctx = self.ctx.clone();
        let p = ctx.ports;
        tracing::info!(
            "補助サーバーを起動しました: 機能 {:?}, HTTP {}://{}{}, STUN/TURN(UDP) {:?}, TURN(TCP) {:?}, TURN(TLS) {:?}",
            ctx.config.features(),
            if ctx.config.http.tls { "https" } else { "http" },
            p.http,
            if ctx.rendezvous.is_some() { " (ランデブー /ws)" } else { "" },
            p.stun,
            p.turn_tcp,
            p.turn_tls
        );
        if let Some(w) = &ctx.webrtc {
            tracing::info!("WebRTC(WHIP・WHEP): UDP {}(候補 {})", w.local_addr(), w.public_addr());
            if !ctx.config.webrtc.send_limit.is_empty() {
                tracing::warn!("確認用に WHEP の送信を絞ります: {}", ctx.config.webrtc.send_limit);
            }
        }
        if let Some(a) = p.rtmp {
            tracing::info!("RTMP: {a}");
        }
        if ctx.config.ingest_enabled() && ctx.config.streams.is_empty() && ctx.config.webhook.url.is_empty() {
            tracing::warn!("[[streams]] も Webhook もないので、配信は受け取れません");
        }
        if ctx.config.api.enabled && ctx.config.api.admin_tokens.is_empty() {
            tracing::warn!("管理トークン([api] admin_tokens)がないので、管理用の API は使えません");
        }
        if !ctx.config.http.trusted_proxies.is_empty() {
            tracing::info!("信頼するプロキシ(X-Forwarded-For を読む): {:?}", ctx.config.http.trusted_proxies);
        }
        diag::log(&ctx.diagnostics);
        let mut tasks = tokio::task::JoinSet::new();
        if let Some(udp) = self.udp {
            match &ctx.turn {
                Some(t) => {
                    tasks.spawn(t.clone().serve_udp(Arc::new(udp)));
                }
                None => {
                    tasks.spawn(
                        async move { tsumami_rendezvous::stun::serve(udp).await.map_err(std::io::Error::other) },
                    );
                }
            }
        }
        if let (Some(t), Some(l)) = (&ctx.turn, self.turn_tcp) {
            tasks.spawn(t.clone().serve_tcp(l, None));
        }
        if let (Some(t), Some((l, acc))) = (&ctx.turn, self.turn_tls) {
            tasks.spawn(t.clone().serve_tcp(l, Some(acc)));
        }
        if let Some(w) = &ctx.webrtc {
            tasks.spawn(w.clone().serve());
        }
        if let Some(c) = &ctx.certs {
            let (c, sd) = (c.clone(), ctx.shutdown.clone());
            tasks.spawn(async move {
                c.watch(sd).await;
                Ok(())
            });
        }
        if let Some(l) = self.rtmp {
            tasks.spawn(ingest::rtmp::serve(ctx.clone(), l));
        }
        if ctx.config.abr.enabled && ctx.config.ingest_enabled() {
            tasks.spawn(abr::serve(ctx.clone()));
        }
        if ctx.config.hls_enabled() {
            tasks.spawn(hls::serve(ctx.clone()));
        }
        if ctx.recordings.is_some() {
            tasks.spawn(record::Recordings::sweep_loop(ctx.clone()));
        }

        let app = http::router(&ctx);
        let shutdown_tx = self.shutdown_tx;
        let (stop_tx, stop_rx) = tokio::sync::oneshot::channel::<()>();
        tokio::spawn(async move {
            signal.await;
            tracing::info!("終了します");
            shutdown_tx.send_replace(true);
            let _ = stop_tx.send(());
        });
        let graceful = async move {
            let _ = stop_rx.await;
        };
        let http = async move {
            match self.http {
                HttpListener::Plain(l) => {
                    axum::serve(l, app.into_make_service_with_connect_info::<SocketAddr>())
                        .with_graceful_shutdown(graceful)
                        .await
                }
                HttpListener::Tls(l) => {
                    // 接続ごとに相手のアドレスを ConnectInfo として入れる(ランデブーが使う)
                    let make = tower::service_fn(move |inc: axum::serve::IncomingStream<'_, tls::TlsListener>| {
                        let svc = app.clone().layer(axum::Extension(axum::extract::ConnectInfo(*inc.remote_addr())));
                        async move { Ok::<_, std::convert::Infallible>(svc) }
                    });
                    axum::serve(l, make).with_graceful_shutdown(graceful).await
                }
            }
        };
        let mut http = Box::pin(http);
        tokio::select! {
            r = &mut http => r.context("HTTP の待ち受けが止まりました")?,
            Some(r) = tasks.join_next() => {
                r?.context("待ち受けが止まりました")?;
            }
            // 終了の合図の後、WebSocket などが閉じるのを最大 5 秒待つ
            _ = async {
                ctx.shutdown.wait().await;
                tokio::time::sleep(Duration::from_secs(5)).await;
            } => tracing::info!("閉じていない接続を切って終わります"),
        }
        // 録画のファイルを閉じ終えるまで待つ
        if let Some(r) = &ctx.recordings {
            r.wait_all(Duration::from_secs(5)).await;
        }
        tasks.abort_all();
        Ok(())
    }
}
