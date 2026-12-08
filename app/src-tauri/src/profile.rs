//! 自分の ID(鍵ペア)と、プロフィール(ニックネームなど).
//! 秘密鍵は OS のキーチェーン(使えなければデータフォルダのファイル. `tsumami_identity::store`)、
//! プロフィールはデータフォルダに保存する.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use tsumami_identity::Identity;
use tsumami_identity::store::KeyStore;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Profile {
    pub nickname: String,
    /// 補助サーバーの URL(例: ws://example.com:7700/ws)
    pub server_url: String,
    /// TURN サーバー(利用者が設定する. D5)
    pub turn: Option<TurnConfig>,
    /// ホストのときの待合室
    pub lobby: LobbySettings,
    /// 招待リンクから入るときに、参加前のチェックの画面を出す
    pub precheck: bool,
}

/// ホストのときの待合室(参加の承認)の設定
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct LobbySettings {
    /// 参加しようとした人を、ホストが承認してから入れる
    pub enabled: bool,
    /// 友達は承認せずに入れる
    pub friends: bool,
}

impl Default for LobbySettings {
    fn default() -> LobbySettings {
        LobbySettings { enabled: true, friends: true }
    }
}

pub use tsumami_transport::turn::TurnConfig;

pub struct Me {
    pub identity: Identity,
    pub profile: Profile,
    pub dir: PathBuf,
    keys: KeyStore,
}

impl Me {
    pub fn load(dir: &Path) -> Result<Me> {
        let mut keys = KeyStore::new(dir);
        let identity = keys.load_or_create()?;
        tracing::info!("秘密鍵の保存先: {}", keys.describe());
        let path = dir.join("profile.json");
        let profile = match std::fs::read_to_string(&path) {
            Ok(s) => serde_json::from_str(&s).with_context(|| format!("{} を読めません", path.display()))?,
            Err(_) => {
                let p = Profile {
                    nickname: format!("ゲスト-{}", &identity.user_id()[4..8]),
                    server_url: String::new(),
                    turn: None,
                    lobby: LobbySettings::default(),
                    precheck: true,
                };
                crate::json_file::save(&path, &p)?;
                p
            }
        };
        Ok(Me { identity, profile, dir: dir.to_path_buf(), keys })
    }

    pub fn save(&self) -> Result<()> {
        crate::json_file::save(&self.dir.join("profile.json"), &self.profile)?;
        Ok(())
    }

    /// 秘密鍵をパスフレーズで暗号化してファイルに書き出す
    pub fn export_key(&self, path: &Path, passphrase: &str) -> Result<()> {
        let text = tsumami_identity::export::export(&self.identity, passphrase)?;
        tsumami_identity::write_private(path, text.as_bytes())?;
        tracing::info!("秘密鍵を書き出しました: {}", path.display());
        Ok(())
    }

    /// ID を置き換える(インポートした鍵を保存先に書いてから使う)
    pub fn replace_identity(&mut self, id: Identity) -> Result<()> {
        self.keys.replace(&id)?;
        tracing::info!("ID を置き換えました: {} → {}", self.identity.user_id(), id.user_id());
        self.identity = id;
        Ok(())
    }

    pub fn peer_info(&self) -> tsumami_protocol::PeerInfo {
        tsumami_protocol::PeerInfo {
            user_id: self.identity.user_id(),
            public_key: self.identity.public_key_b64(),
            nickname: self.profile.nickname.clone(),
        }
    }
}

/// 鍵のファイルをパスフレーズで復号し、ID を置き換える. `confirm(今の ID, 新しい ID)` が false ならやめる.
/// 置き換えたら新しい ID を返す. 接続中は置き換えない(相手やサーバーが前の ID のままになるため)
pub fn import_key(
    state: &crate::SharedApp,
    session: &crate::session::Session,
    path: &Path,
    passphrase: &str,
    confirm: impl FnOnce(&str, &str) -> bool,
) -> Result<Option<String>> {
    if session.is_connected() {
        anyhow::bail!("接続中は ID を置き換えられません. 切断してからインポートしてください");
    }
    let text = std::fs::read_to_string(path)?;
    let id = tsumami_identity::export::import(&text, passphrase)?;
    let (old, new) = (state.me.lock().identity.user_id(), id.user_id());
    if old == new {
        anyhow::bail!("すでにこの ID({new})を使っています");
    }
    if !confirm(&old, &new) {
        return Ok(None);
    }
    state.me.lock().replace_identity(id)?;
    Ok(Some(new))
}
