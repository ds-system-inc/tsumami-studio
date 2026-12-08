//! 同じデータフォルダのアプリは 1 つだけ起動する. 2 つ目は起動時の引数(招待リンク)を 1 つ目に渡して終わる.
//!
//! OS から招待リンク(`tsumami://`)を開くと、Windows・Linux ではアプリが新しく起動してリンクを引数で受け取る.
//! 起動中のアプリがあれば、そちらにリンクを渡して参加させる. 開発で同じ PC に複数起動する(`TSUMAMI_DATA_DIR` を分ける)
//! ことと両立するように、待ち受けの名前はデータフォルダごとに変える(データフォルダの絶対パスの SHA-256 の先頭 16 桁).
//!
//! | OS | 待ち受け |
//! |---|---|
//! | macOS・Linux | Unix ドメインソケット `<データフォルダ>/instance.sock`(パスが長すぎるときは `$XDG_RUNTIME_DIR` か一時フォルダの `tsumami-<16 桁>.sock`) |
//! | Windows | 名前付きパイプ `\\.\pipe\tsumami-studio-<16 桁>` |
//!
//! 渡す内容は、引数を 1 行に 1 つ並べた UTF-8.

use std::path::Path;

use anyhow::{Context, Result};
use sha2::{Digest, Sha256};

/// 1 つ目として起動した: 2 つ目から渡された引数を受け取る
pub struct Primary {
    #[cfg(unix)]
    listener: tokio::net::UnixListener,
    #[cfg(unix)]
    path: std::path::PathBuf,
    #[cfg(windows)]
    server: tokio::net::windows::named_pipe::NamedPipeServer,
    #[cfg(windows)]
    name: String,
}

pub enum Instance {
    Primary(Primary),
    /// すでに起動しているアプリに渡した
    Forwarded,
}

/// データフォルダごとの名前(絶対パスの SHA-256 の先頭 16 桁)
fn key(dir: &Path) -> String {
    let abs = std::fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());
    let h = Sha256::digest(abs.to_string_lossy().as_bytes());
    hex::encode(&h[..8])
}

/// 1 つ目なら待ち受けを始め、2 つ目なら `args` を 1 つ目に渡す
pub fn acquire(dir: &Path, args: &[String]) -> Result<Instance> {
    std::fs::create_dir_all(dir).with_context(|| format!("データフォルダを作れません: {}", dir.display()))?;
    let k = key(dir);
    let msg: String = args.iter().map(|a| format!("{}\n", a.replace(['\r', '\n'], ""))).collect();
    tauri::async_runtime::block_on(imp::acquire(dir, &k, msg))
}

impl Primary {
    /// 2 つ目から渡された引数を受け取るたびに `on_args` を呼ぶ(裏のタスクで)
    pub fn serve(self, on_args: impl Fn(Vec<String>) + Send + Sync + 'static) {
        tauri::async_runtime::spawn(imp::serve(self, on_args));
    }
}

/// 受け取る内容の大きさの上限(招待リンクなどの引数だけなので小さい)
const MAX_MESSAGE: u64 = 64 * 1024;

fn parse(text: &str) -> Vec<String> {
    text.lines().map(str::trim).filter(|l| !l.is_empty()).map(String::from).collect()
}

#[cfg(unix)]
mod imp {
    use std::path::{Path, PathBuf};

    use anyhow::{Context, Result};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{UnixListener, UnixStream};

    use super::{Instance, Primary, parse};

    /// ソケットのパス. Unix ドメインソケットのパスは 104 バイトほどまでなので、長ければ別の場所にする
    fn socket_path(dir: &Path, key: &str) -> PathBuf {
        let p = dir.join("instance.sock");
        if p.as_os_str().len() < 100 {
            return p;
        }
        let base = std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from).unwrap_or_else(std::env::temp_dir);
        base.join(format!("tsumami-{key}.sock"))
    }

    pub async fn acquire(dir: &Path, key: &str, msg: String) -> Result<Instance> {
        let path = socket_path(dir, key);
        if let Ok(mut s) = UnixStream::connect(&path).await {
            s.write_all(msg.as_bytes()).await?;
            // 書く側だけ閉じ、1 つ目が読み終えて閉じるまで待つ(すぐ切ると、macOS では 1 つ目が相手のユーザーを確かめられない)
            s.shutdown().await?;
            let _ = tokio::time::timeout(std::time::Duration::from_secs(3), s.read(&mut [0u8; 1])).await;
            return Ok(Instance::Forwarded);
        }
        // 前のアプリが落ちて残ったソケットは消す
        let _ = std::fs::remove_file(&path);
        let listener = UnixListener::bind(&path).with_context(|| format!("{} で待ち受けられません", path.display()))?;
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
        }
        Ok(Instance::Primary(Primary { listener, path }))
    }

    pub async fn serve(p: Primary, on_args: impl Fn(Vec<String>) + Send + Sync + 'static) {
        use std::os::unix::fs::MetadataExt;
        tracing::debug!("instance: {} で待ち受けます", p.path.display());
        // ソケットを作った(自分と同じ)ユーザーからの接続だけ受け付ける. 一時フォルダに置いたときにほかのユーザーから渡されないように
        let owner = std::fs::metadata(&p.path).map(|m| m.uid()).ok();
        while let Ok((s, _)) = p.listener.accept().await {
            let peer = s.peer_cred().ok().map(|c| c.uid());
            if owner.is_none() || peer != owner {
                tracing::warn!("instance: ほかのユーザー({peer:?})からの接続を断りました");
                continue;
            }
            let mut text = String::new();
            let r = tokio::time::timeout(
                std::time::Duration::from_secs(5),
                s.take(super::MAX_MESSAGE).read_to_string(&mut text),
            )
            .await;
            if matches!(r, Ok(Ok(_))) {
                on_args(parse(&text));
            }
        }
    }
}

#[cfg(windows)]
mod imp {
    use std::path::Path;
    use std::time::Duration;

    use anyhow::{Context, Result};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::windows::named_pipe::{ClientOptions, ServerOptions};

    use super::{Instance, Primary, parse};

    /// ERROR_PIPE_BUSY: 1 つ目がほかの相手とやり取りしている
    const ERROR_PIPE_BUSY: i32 = 231;

    pub async fn acquire(_dir: &Path, key: &str, msg: String) -> Result<Instance> {
        let name = format!(r"\\.\pipe\tsumami-studio-{key}");
        // 最初の 1 つとして作れたら 1 つ目. 作れなければ(すでにある)、つないで渡す
        match ServerOptions::new().first_pipe_instance(true).create(&name) {
            Ok(server) => Ok(Instance::Primary(Primary { server, name })),
            Err(_) => {
                for _ in 0..50 {
                    match ClientOptions::new().open(&name) {
                        Ok(mut c) => {
                            c.write_all(msg.as_bytes()).await?;
                            c.shutdown().await?;
                            return Ok(Instance::Forwarded);
                        }
                        Err(e) if e.raw_os_error() == Some(ERROR_PIPE_BUSY) => {
                            tokio::time::sleep(Duration::from_millis(50)).await
                        }
                        Err(e) => return Err(e).context("起動中のアプリに接続できません"),
                    }
                }
                anyhow::bail!("起動中のアプリが応答しません")
            }
        }
    }

    pub async fn serve(p: Primary, on_args: impl Fn(Vec<String>) + Send + Sync + 'static) {
        let Primary { mut server, name } = p;
        loop {
            if server.connect().await.is_err() {
                break;
            }
            let mut connected = server;
            // 次の相手のために、すぐ次の口を作る
            server = match ServerOptions::new().create(&name) {
                Ok(s) => s,
                Err(e) => {
                    tracing::warn!("instance: 名前付きパイプを作れません: {e}");
                    break;
                }
            };
            let mut text = String::new();
            let r = tokio::time::timeout(
                Duration::from_secs(5),
                (&mut connected).take(super::MAX_MESSAGE).read_to_string(&mut text),
            )
            .await;
            if matches!(r, Ok(Ok(_))) {
                on_args(parse(&text));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn key_differs_by_folder() {
        let a = std::env::temp_dir().join("tsumami-instance-a");
        let b = std::env::temp_dir().join("tsumami-instance-b");
        assert_ne!(key(&a), key(&b));
        assert_eq!(key(&a), key(&a));
        assert_eq!(key(&a).len(), 16);
        assert_eq!(parse("tsumami://join?a=1\n\n  x \n"), vec!["tsumami://join?a=1".to_string(), "x".to_string()]);
    }

    /// 1 つ目が待ち受け、2 つ目が渡した引数を受け取る. 別のデータフォルダなら別々に起動できる
    #[test]
    fn forwards_to_the_first() {
        let dir = std::env::temp_dir().join(format!("tsumami-instance-{:016x}", rand::random::<u64>()));
        let Instance::Primary(p) = acquire(&dir, &[]).unwrap() else { panic!("1 つ目のはず") };
        let (tx, rx) = std::sync::mpsc::channel();
        p.serve(move |args| {
            let _ = tx.send(args);
        });
        let link = "tsumami://join?addr=192.0.2.1:7700&room=main&key=abc".to_string();
        assert!(matches!(acquire(&dir, &["--flag".into(), link.clone()]).unwrap(), Instance::Forwarded));
        let got = rx.recv_timeout(std::time::Duration::from_secs(5)).unwrap();
        assert_eq!(got, vec!["--flag".to_string(), link]);
        let other = dir.join("other");
        assert!(matches!(acquire(&other, &[]).unwrap(), Instance::Primary(_)));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
