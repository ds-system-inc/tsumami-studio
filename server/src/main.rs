//! 補助サーバー.
//!
//!   tsumami-server [--config server.toml] [--listen 0.0.0.0:7700] [--stun 0.0.0.0:3478] [--check]
//!   tsumami-server --health [URL]   ヘルスチェック(Docker の HEALTHCHECK など. 既定 http://127.0.0.1:7700/health)
//!
//! 設定は TOML のファイルと環境変数 `TSUMAMI_SERVER_<節>__<項目>`(docs/11-server.md の「設定」). `--listen`・`--stun` はそれより優先する.

use std::path::PathBuf;

use anyhow::{Context, Result};
use tsumami_server::config::Config;

const USAGE: &str = "tsumami-server [--config <server.toml>] [--listen 0.0.0.0:7700] [--stun 0.0.0.0:3478] [--check]
  --config  設定ファイル(環境変数 TSUMAMI_SERVER_CONFIG でもよい)
  --listen  HTTP(ランデブーの WebSocket・API)の待ち受け
  --stun    STUN(と TURN の UDP)の待ち受け
  --check   設定を確かめて終わる
tsumami-server --health [URL]
  動いているサーバーの /health を確かめる(既定 http://127.0.0.1:7700/health. 答えが ok なら終了コード 0)";

fn main() -> Result<()> {
    if std::env::args().nth(1).as_deref() == Some("--health") {
        let url = std::env::args().nth(2).unwrap_or_else(|| "http://127.0.0.1:7700/health".into());
        return health(&url);
    }
    let mut config: Option<PathBuf> = std::env::var_os("TSUMAMI_SERVER_CONFIG").map(PathBuf::from);
    let (mut listen, mut stun, mut check) = (None, None, false);
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        match a.as_str() {
            "--config" => config = Some(args.next().context("--config の値がありません")?.into()),
            "--listen" => listen = Some(args.next().context("--listen の値がありません")?),
            "--stun" => stun = Some(args.next().context("--stun の値がありません")?),
            "--check" => check = true,
            "-h" | "--help" => {
                println!("{USAGE}");
                return Ok(());
            }
            other => anyhow::bail!("不明な引数: {other}\n{USAGE}"),
        }
    }
    let mut cfg = Config::load(config.as_deref())?;
    if let Some(l) = listen {
        cfg.http.listen = l.parse().with_context(|| format!("--listen の値が不正です: {l}"))?;
    }
    if let Some(s) = stun {
        cfg.stun.listen = s.parse().with_context(|| format!("--stun の値が不正です: {s}"))?;
    }
    if check {
        println!(
            "設定を読めました: 機能 {:?}, HTTP {}, STUN/TURN(UDP) {}",
            cfg.features(),
            cfg.http.listen,
            cfg.stun.listen
        );
        for d in tsumami_server::diag::run(&cfg) {
            println!(
                "自己診断({}): {}",
                if d.level == tsumami_server::diag::Level::Warn { "警告" } else { "情報" },
                d.message
            );
        }
        return Ok(());
    }
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new(&cfg.log.level)),
        )
        .init();
    tokio::runtime::Runtime::new()?.block_on(async move {
        let server = tsumami_server::Server::bind(cfg).await?;
        server.run(shutdown_signal()).await
    })
}

/// ヘルスチェック: `/health` が 200 で `ok` を返すか
fn health(url: &str) -> Result<()> {
    let agent =
        ureq::Agent::config_builder().timeout_global(Some(std::time::Duration::from_secs(5))).build().new_agent();
    let body = agent
        .get(url)
        .call()
        .with_context(|| format!("{url} に届きません"))?
        .body_mut()
        .read_to_string()
        .context("答えを読めません")?;
    anyhow::ensure!(body.trim() == "ok", "答えが ok ではありません: {body}");
    println!("ok");
    Ok(())
}

/// Ctrl+C か SIGTERM
async fn shutdown_signal() {
    #[cfg(unix)]
    {
        let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
            .expect("SIGTERM を受け取れません");
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = term.recv() => {}
        }
    }
    #[cfg(not(unix))]
    let _ = tokio::signal::ctrl_c().await;
}
