//! 会議のセッション: ランデブーへの接続(またはホスト)・ルーム・参加者ごとの P2P 接続・チャネル.
//!
//! - 自分のチャネルにはトラックの枠(`a0`〜、`v0`〜)を割り当て、`PeerMsg::Channels` で相手に知らせる
//! - 相手から届いたメディアは、枠から相手のチャネルを探して、音声エンジン・映像に渡す
//! - 状態が変わったら UI にイベント `session` を送る

use std::collections::HashMap;
use std::sync::Arc;

use anyhow::{Context, Result, bail};
use parking_lot::Mutex;
use serde::Serialize;
use tauri::{AppHandle, Emitter};
use tokio::sync::mpsc;
use tsumami_protocol::{ChannelInfo, ClientMsg, MediaKind, PeerInfo, PeerMsg, ServerMsg, SignalPayload, SourceKind};
use tsumami_transport::invite::Invite;
use tsumami_transport::portmap::{self, Mapping, Proto};
use tsumami_transport::{PeerCmd, PeerConfig, PeerEvent, PeerHandle, Signaling, Signer, Slot, spawn_peer};

use crate::SharedApp;
use crate::profile::LobbySettings;

/// 相手の情報より先に届いた接続情報を覚えておく相手の数
const MAX_EARLY_SIGNALS: usize = 64;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PeerState {
    Connecting,
    Connected,
    Failed,
}

struct PeerEntry {
    info: PeerInfo,
    handle: PeerHandle,
    state: PeerState,
    channels: Vec<ChannelInfo>,
    /// 往復時間(ミリ秒)
    rtt_ms: Option<f64>,
    /// 送信の状況(帯域推定など)
    net: Option<crate::media::NetView>,
    /// 回線品質(信号の色・経路・受信の様子・履歴)
    quality: crate::quality::Tracker,
}

/// 自分のチャネル
#[derive(Clone)]
pub struct LocalChannel {
    pub info: ChannelInfo,
    pub slot: Slot,
}

#[derive(Default)]
struct Inner {
    signaling: Option<Signaling>,
    server_url: Option<String>,
    stun: Option<std::net::SocketAddr>,
    /// ホストが配った TURN サーバー(自分の設定がなければ使う)
    host_turn: Option<tsumami_transport::turn::TurnConfig>,
    room: Option<String>,
    peers: HashMap<String, PeerEntry>,
    /// まだ接続を作っていない相手から先に届いた接続情報
    early_signals: HashMap<String, Vec<SignalPayload>>,
    locals: Vec<LocalChannel>,
    host: Option<HostInfo>,
    host_run: Option<HostRun>,
    next_channel_id: u32,
    /// ホストのとき: 待合室で承認を待っている人
    lobby: Vec<PeerInfo>,
    /// 参加者のとき: ホストの承認を待っている
    waiting: bool,
    /// 待合室の設定を、保存した設定の代わりに使う(自動操作用. 保存しない)
    lobby_override: Option<LobbySettings>,
}

#[derive(Debug, Clone, Serialize)]
pub struct HostInfo {
    pub port: u16,
    /// 参加者に伝える URL(このマシンの IP ごと)
    pub urls: Vec<String>,
    /// 招待リンク(外部のアドレスが分かれば先頭). ルームは今いるルーム
    pub invites: Vec<InviteLink>,
    pub portmap: PortmapView,
    /// ホストの公開鍵(base64)
    #[serde(skip)]
    key: String,
    /// LAN のアドレス(`IP:ポート`)
    #[serde(skip)]
    lan: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct InviteLink {
    /// 「インターネット」「LAN」
    pub label: String,
    pub link: String,
}

/// 自動のポート開放の状態
#[derive(Debug, Clone, Serialize)]
pub struct PortmapView {
    /// trying / ok / failed / off
    pub state: &'static str,
    /// UPnP / NAT-PMP / PCP
    pub method: Option<String>,
    /// ルーターの外側のアドレス(`IP:ポート`)
    pub external: Option<String>,
    pub message: Option<String>,
}

/// ホストモードで動かしているもの(止めるときに使う)
struct HostRun {
    server: tauri::async_runtime::JoinHandle<()>,
    mapper: Option<tauri::async_runtime::JoinHandle<()>>,
    mapping: Arc<Mutex<Option<Mapping>>>,
}

impl HostInfo {
    fn invite_links(&self, room: &str) -> Vec<InviteLink> {
        let link = |addr: &str| Invite { addr: addr.into(), room: room.into(), host_key: self.key.clone() }.to_link();
        let mut v = vec![];
        if let Some(ext) = &self.portmap.external {
            v.push(InviteLink { label: "インターネット".into(), link: link(ext) });
        }
        for a in &self.lan {
            v.push(InviteLink { label: "LAN".into(), link: link(a) });
        }
        v
    }
}

/// ルーターの外側のアドレスがプライベート(二重 NAT・CGNAT)か
fn is_private_external(ip: std::net::IpAddr) -> bool {
    match ip {
        std::net::IpAddr::V4(v) => v.is_private() || (v.octets()[0] == 100 && (v.octets()[1] & 0xC0) == 64),
        std::net::IpAddr::V6(_) => false,
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct PeerView {
    pub user_id: String,
    pub nickname: String,
    pub state: PeerState,
    pub channels: Vec<ChannelInfo>,
    pub rtt_ms: Option<f64>,
    pub net: Option<crate::media::NetView>,
    pub quality: Option<crate::quality::QualityView>,
}

/// 待合室で承認を待っている人(ホストの UI 用)
#[derive(Debug, Clone, Serialize)]
pub struct LobbyPeer {
    pub user_id: String,
    pub nickname: String,
    pub friend: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct SessionView {
    pub connected: bool,
    pub server_url: Option<String>,
    pub room: Option<String>,
    pub host: Option<HostInfo>,
    pub peers: Vec<PeerView>,
    pub locals: Vec<ChannelInfo>,
    /// ホストのとき: 待合室で承認を待っている人
    pub lobby: Vec<LobbyPeer>,
    /// 参加者のとき: ホストの承認を待っている
    pub waiting: bool,
    /// 待合室の設定
    pub lobby_settings: LobbySettings,
}

/// セッション. 複製して共有する
#[derive(Clone)]
pub struct Session {
    inner: Arc<Mutex<Inner>>,
    app: AppHandle,
    state: SharedApp,
    peer_tx: mpsc::UnboundedSender<(String, PeerEvent)>,
}

impl Session {
    pub fn new(app: AppHandle, state: SharedApp) -> Session {
        let (peer_tx, mut peer_rx) = mpsc::unbounded_channel::<(String, PeerEvent)>();
        let s = Session { inner: Arc::default(), app, state, peer_tx };
        let me = s.clone();
        tauri::async_runtime::spawn(async move {
            while let Some((uid, e)) = peer_rx.recv().await {
                me.on_peer_event(&uid, e);
            }
        });
        s
    }

    pub fn app(&self) -> &AppHandle {
        &self.app
    }

    fn signer(&self) -> Signer {
        let state = self.state.clone();
        Arc::new(move |m: &[u8]| state.me.lock().identity.sign(m))
    }

    fn my_info(&self) -> PeerInfo {
        self.state.me.lock().peer_info()
    }

    pub fn view(&self) -> SessionView {
        // 友達・プロフィールのロックは、セッションのロックの外で取る
        let friends = crate::friends::ids(&self.state);
        let saved_lobby = self.state.me.lock().profile.lobby;
        let g = self.inner.lock();
        let mut peers: Vec<PeerView> = g
            .peers
            .values()
            .map(|p| PeerView {
                user_id: p.info.user_id.clone(),
                nickname: p.info.nickname.clone(),
                state: p.state,
                channels: p.channels.clone(),
                rtt_ms: p.rtt_ms,
                net: p.net.clone(),
                quality: p.quality.view.clone(),
            })
            .collect();
        peers.sort_by(|a, b| a.nickname.cmp(&b.nickname));
        let lobby = g
            .lobby
            .iter()
            .map(|p| LobbyPeer {
                user_id: p.user_id.clone(),
                nickname: p.nickname.clone(),
                friend: friends.contains(&p.user_id),
            })
            .collect();
        let lobby_settings = g.lobby_override.unwrap_or(saved_lobby);
        SessionView {
            lobby,
            waiting: g.waiting,
            lobby_settings,
            connected: g.signaling.is_some(),
            server_url: g.server_url.clone(),
            room: g.room.clone(),
            host: g.host.clone().map(|mut h| {
                h.invites = h.invite_links(g.room.as_deref().unwrap_or("main"));
                h
            }),
            peers,
            locals: g.locals.iter().map(|l| l.info.clone()).collect(),
        }
    }

    /// UI に状態を知らせる
    pub fn notify(&self) {
        let _ = self.app.emit("session", self.view());
    }

    fn toast(&self, message: impl Into<String>) {
        let _ = self.app.emit("toast", message.into());
    }

    /// ランデブーに接続する
    pub async fn connect(&self, url: &str) -> Result<()> {
        self.disconnect();
        self.open(url, None).await
    }

    /// 招待リンクで参加する: ホストに接続し、ホストの公開鍵を確かめてからルームに入る
    pub async fn join_link(&self, link: &str) -> Result<()> {
        let inv = Invite::parse(link)?;
        self.disconnect();
        self.open(&inv.ws_url(), Some(&inv.host_key)).await?;
        self.join(&inv.room)
    }

    /// OS から渡された招待リンクを開く. 会議中なら開かない(今の会議を切らないため).
    /// Web ページなどからも開けるので、参加する前に確認のダイアログを出す(知らない相手の会議に勝手に入らないように).
    /// 参加前のチェックを毎回出す設定なら、ダイアログの代わりにチェックの画面を出す(参加はその画面のボタンで)
    pub fn open_link(&self, link: String) {
        if self.inner.lock().room.is_some() {
            self.toast("会議中なので招待リンクを開きません. 退出してから、もう一度開いてください");
            return;
        }
        let inv = match Invite::parse(&link) {
            Ok(i) => i,
            Err(e) => {
                self.toast(format!("招待リンクを開けません: {e:#}"));
                return;
            }
        };
        if crate::precheck::show_for_link(&self.app, &self.state, &link) {
            return;
        }
        let me = self.clone();
        tauri::async_runtime::spawn(async move {
            let app = me.app.clone();
            let ok = tauri::async_runtime::spawn_blocking(move || {
                use tauri_plugin_dialog::{DialogExt, MessageDialogButtons, MessageDialogKind};
                app.dialog()
                    .message(format!(
                        "招待リンクで次の会議に参加しますか?\n\nホスト: {}\nルーム: {}\n\n\
                         参加すると、相手にニックネーム・ID・IP アドレスが伝わり、送信中のマイク・映像が届きます.",
                        crate::text::prefix(&inv.addr, 100),
                        crate::text::prefix(&inv.room, 64)
                    ))
                    .title("招待リンク")
                    .kind(MessageDialogKind::Info)
                    .buttons(MessageDialogButtons::OkCancelCustom("参加する".into(), "やめる".into()))
                    .blocking_show()
            })
            .await
            .unwrap_or(false);
            if !ok {
                return;
            }
            tracing::info!("招待リンクを開きます: {link}");
            if let Err(e) = me.join_link(&link).await {
                tracing::warn!("招待リンクで参加できません: {e:#}");
                me.toast(format!("招待リンクで参加できません: {e:#}"));
            }
        });
    }

    /// 今つないでいるランデブーの URL・STUN・ホストから受け取った TURN(参加前のチェック用)
    pub fn net_info(
        &self,
    ) -> (Option<String>, Option<std::net::SocketAddr>, Option<tsumami_transport::turn::TurnConfig>) {
        let g = self.inner.lock();
        (g.server_url.clone(), g.stun, g.host_turn.clone())
    }

    /// ランデブーに接続する. `expect_host` を渡すと、その公開鍵のホストかを確かめる
    async fn open(&self, url: &str, expect_host: Option<&str>) -> Result<()> {
        let (pk, nick) = {
            let me = self.state.me.lock();
            (me.identity.public_key_b64(), me.profile.nickname.clone())
        };
        let (tx, mut rx) = mpsc::unbounded_channel::<ServerMsg>();
        let (sig, info) = Signaling::connect(url, pk, nick, self.signer(), expect_host, tx).await?;
        tracing::info!("ランデブーに接続しました: {url} (外から見たアドレス {})", info.observed_addr);
        {
            let mut g = self.inner.lock();
            g.signaling = Some(sig);
            g.server_url = Some(url.to_string());
            g.stun = info.stun;
            g.host_turn = info.turn.map(tsumami_transport::turn::TurnConfig::from_host);
            if let Some(t) = &g.host_turn {
                tracing::info!("ホストから TURN サーバーの設定を受け取りました: {}", t.url);
            }
        }
        // 友達のオンライン状態を受け取る
        let friends = crate::friends::ids(&self.state);
        self.send(ClientMsg::Watch { users: friends });
        let me = self.clone();
        tauri::async_runtime::spawn(async move {
            while let Some(m) = rx.recv().await {
                me.on_server(m);
            }
        });
        self.notify();
        Ok(())
    }

    pub fn send(&self, m: ClientMsg) {
        if let Some(s) = &self.inner.lock().signaling {
            s.send(m);
        }
    }

    /// 今いるルーム
    pub fn room(&self) -> Option<String> {
        self.inner.lock().room.clone()
    }

    pub fn is_connected(&self) -> bool {
        self.inner.lock().signaling.is_some()
    }

    /// このアプリの中でランデブーを動かし(ホストモード)、自分もそこに接続する.
    /// `portmap` なら、ルーターのポート開放(UPnP / NAT-PMP / PCP)を裏で試す
    pub async fn host(&self, port: u16, portmap: bool) -> Result<HostInfo> {
        self.disconnect();
        let ws = tokio::net::TcpListener::bind(("0.0.0.0", port))
            .await
            .with_context(|| format!("ポート {port} を開けません"))?;
        let stun = tokio::net::UdpSocket::bind(("0.0.0.0", port))
            .await
            .with_context(|| format!("UDP ポート {port} を開けません"))?;
        let port = ws.local_addr()?.port();
        let key = self.state.me.lock().identity.public_key_b64();
        // 自分の TURN サーバーを参加者に配る設定なら、認証できた参加者に渡す(共有の秘密なら参加者ごとに期限付きの認証情報を作る)
        let turn = self.state.me.lock().profile.turn.clone().filter(|t| t.share && !t.url.trim().is_empty());
        let grant = turn.map(|t| {
            let g: tsumami_rendezvous::TurnGrant = Arc::new(move |user: &str| Some(t.grant(user)));
            g
        });
        // 待合室: 設定が off の人・友達(設定で自動にしたとき)はすぐ入れ、ほかはホストの承認を待たせる.
        // 設定は会議中に変えられるので、来るたびに今の設定を見る
        let admit: tsumami_rendezvous::AdmitPolicy = {
            let me = self.clone();
            Arc::new(move |p: &PeerInfo| {
                let s = me.lobby_settings();
                !s.enabled || (s.friends && crate::friends::ids(&me.state).contains(&p.user_id))
            })
        };
        let host_key = tsumami_rendezvous::HostKey {
            public_key: key.clone(),
            sign: self.signer(),
            turn: grant,
            admit: Some(admit),
        };
        let server = tauri::async_runtime::spawn(async move {
            if let Err(e) = tsumami_rendezvous::serve_with(ws, Some(stun), Some(host_key)).await {
                tracing::error!("ホストのランデブーが止まりました: {e:#}");
            }
        });
        let ips = tsumami_transport::net::local_ipv4();
        let info = HostInfo {
            port,
            urls: ips.iter().map(|ip| format!("ws://{ip}:{port}/ws")).collect(),
            invites: vec![],
            portmap: PortmapView {
                state: if portmap { "trying" } else { "off" },
                method: None,
                external: None,
                message: None,
            },
            key,
            lan: ips.iter().map(|ip| format!("{ip}:{port}")).collect(),
        };
        let mapping = Arc::new(Mutex::new(None));
        {
            let mut g = self.inner.lock();
            g.host = Some(info.clone());
            g.host_run = Some(HostRun { server, mapper: None, mapping: mapping.clone() });
        }
        if let Err(e) = self.open(&format!("ws://127.0.0.1:{port}/ws"), None).await {
            self.stop_host();
            return Err(e);
        }
        if portmap {
            let me = self.clone();
            let task = tauri::async_runtime::spawn(async move { me.run_portmap(port, mapping).await });
            if let Some(r) = self.inner.lock().host_run.as_mut() {
                r.mapper = Some(task);
            }
        }
        for l in info.invite_links("main") {
            tracing::info!("招待リンク({}): {}", l.label, l.link);
        }
        self.notify();
        Ok(info)
    }

    /// 待合室の設定(自動操作で上書きしていればそれ)
    pub fn lobby_settings(&self) -> LobbySettings {
        let o = self.inner.lock().lobby_override;
        o.unwrap_or_else(|| self.state.me.lock().profile.lobby)
    }

    /// 待合室の設定を変える. `save` なら保存する(しなければ自動操作用の一時的な上書き).
    /// 待合室を使わなくしたら、待っている人を全員入れる
    pub fn set_lobby(&self, s: LobbySettings, save: bool) -> Result<()> {
        if save {
            let mut me = self.state.me.lock();
            me.profile.lobby = s;
            me.save()?;
            drop(me);
            self.inner.lock().lobby_override = None;
        } else {
            self.inner.lock().lobby_override = Some(s);
        }
        let waiting: Vec<String> = self.inner.lock().lobby.iter().map(|p| p.user_id.clone()).collect();
        let friends = crate::friends::ids(&self.state);
        for uid in waiting {
            if !s.enabled || (s.friends && friends.contains(&uid)) {
                self.lobby_admit(&uid, true);
            }
        }
        self.notify();
        Ok(())
    }

    /// ホストが、待合室の人を入れる / 断る
    pub fn lobby_admit(&self, user_id: &str, accept: bool) {
        self.send(ClientMsg::LobbyAdmit { user_id: user_id.to_string(), accept });
    }

    /// 開放したポートの記録(アプリが落ちて取り消せなかった分を次の起動時に取り消す)
    pub fn portmap_journal(&self) -> portmap::Journal {
        portmap::Journal::new(&self.state.me.lock().dir)
    }

    /// ポート開放を試し、成功したら寿命が切れる前に延長し続ける
    async fn run_portmap(&self, port: u16, slot: Arc<Mutex<Option<Mapping>>>) {
        let set = |f: &dyn Fn(&mut PortmapView)| {
            if let Some(h) = self.inner.lock().host.as_mut() {
                f(&mut h.portmap);
            }
            self.notify();
        };
        // 前回の起動の後始末が終わってから開放する(同じポートの古い記録で、新しい開放を消さないように)
        let journal = self.portmap_journal();
        journal.cleanup().await;
        let mut m = match portmap::map_ports(&[(Proto::Tcp, port), (Proto::Udp, port)]).await {
            Ok(m) => m,
            Err(e) => {
                tracing::warn!("ポートを自動で開放できませんでした: {e:#}");
                set(&|p| {
                    p.state = "failed";
                    p.message = Some(format!("{e:#}"));
                });
                return;
            }
        };
        let external = m.external_ip.map(|ip| {
            let p = m.external_port(Proto::Tcp).unwrap_or(port);
            std::net::SocketAddr::new(ip, p).to_string()
        });
        tracing::info!("ポートを開放しました({}): 外部のアドレス {external:?}", m.method.label());
        let private = m.external_ip.is_some_and(is_private_external);
        set(&|p| {
            p.state = "ok";
            p.method = Some(m.method.label().into());
            p.external = external.clone();
            p.message = private.then(|| {
                "ルーターの外側のアドレスがプライベートです(二重 NAT か CGNAT). インターネットからはつながらない可能性があります".into()
            });
        });
        journal.record(&m);
        *slot.lock() = Some(m.clone());
        let Some(every) = m.renew_interval() else { return };
        loop {
            tokio::time::sleep(every).await;
            match m.renew().await {
                Ok(()) => {
                    journal.record(&m);
                    *slot.lock() = Some(m.clone());
                }
                Err(e) => tracing::warn!("ポート開放を延長できません: {e:#}"),
            }
        }
    }

    /// ホストモードをやめる: ランデブーを止め、ポート開放を取り消す
    fn stop_host(&self) {
        let run = {
            let mut g = self.inner.lock();
            g.host = None;
            g.host_run.take()
        };
        let Some(run) = run else { return };
        run.server.abort();
        if let Some(t) = run.mapper {
            t.abort();
        }
        if let Some(m) = run.mapping.lock().take() {
            let journal = self.portmap_journal();
            tauri::async_runtime::spawn(async move {
                // 取り消せなかったら記録を残し、次の起動で取り消す
                if m.remove().await {
                    journal.forget(&m);
                }
            });
        }
        tracing::info!("ホストを止めました");
    }

    pub fn disconnect(&self) {
        self.leave();
        let mut g = self.inner.lock();
        g.signaling = None;
        g.server_url = None;
        g.host_turn = None;
        g.lobby.clear();
        drop(g);
        self.stop_host();
        self.notify();
    }

    pub fn join(&self, room: &str) -> Result<()> {
        let room = room.trim().to_string();
        if room.is_empty() {
            bail!("ルーム名を入れてください");
        }
        if !self.is_connected() {
            bail!("ランデブーに接続していません");
        }
        self.leave();
        self.inner.lock().room = Some(room.clone());
        self.send(ClientMsg::Join { room });
        self.notify();
        Ok(())
    }

    pub fn leave(&self) {
        if self.inner.lock().room.is_some() {
            // 相手とつながっている間に、収録を止めて知らせる
            crate::recording::on_leave(&self.app, &self.state, self);
        }
        let (room, peers) = {
            let mut g = self.inner.lock();
            g.waiting = false;
            (g.room.take(), std::mem::take(&mut g.peers))
        };
        for (uid, p) in peers {
            p.handle.send(PeerCmd::Close);
            self.state.audio.remove_peer(&uid);
            self.state.frames.remove_prefix(&format!("peer:{uid}:"));
            crate::media::on_peer_left(&self.state, &uid);
        }
        if let Some(room) = room {
            self.send(ClientMsg::Leave { room });
        }
        self.notify();
    }

    fn start_peer(&self, info: PeerInfo) {
        let my_id = self.state.me.lock().identity.user_id();
        if info.user_id == my_id {
            return;
        }
        // ID は公開鍵から決まる. 合わなければ(ランデブーが別の人の ID を名乗らせている)つながない.
        // P2P の接続はこの公開鍵の署名で確かめるので、ここで確かめれば ID のなりすましはできない
        if !crate::friends::valid(&info) {
            tracing::warn!("{}: 公開鍵と ID が一致しないので接続しません", info.user_id);
            return;
        }
        let info = info.limited();
        let (stun, host_turn) = {
            let g = self.inner.lock();
            (g.stun, g.host_turn.clone())
        };
        // 自分の TURN の設定がなければ、ホストが配ったものを使う
        let turn = self.state.me.lock().profile.turn.clone().filter(|t| !t.url.trim().is_empty()).or(host_turn);
        let offerer = my_id < info.user_id;
        let handle =
            spawn_peer(PeerConfig { remote: info.clone(), offerer, stun, turn }, self.signer(), self.peer_tx.clone());
        let early = {
            let mut g = self.inner.lock();
            if let Some(old) = g.peers.remove(&info.user_id) {
                old.handle.send(PeerCmd::Close);
            }
            g.peers.insert(
                info.user_id.clone(),
                PeerEntry {
                    info: info.clone(),
                    handle: handle.clone(),
                    state: PeerState::Connecting,
                    channels: vec![],
                    rtt_ms: None,
                    net: None,
                    quality: Default::default(),
                },
            );
            g.early_signals.remove(&info.user_id).unwrap_or_default()
        };
        for s in early {
            handle.send(PeerCmd::Signal(s));
        }
        self.notify();
    }

    fn on_server(&self, m: ServerMsg) {
        match m {
            ServerMsg::RoomPeers { peers, .. } => {
                for p in peers {
                    self.start_peer(p);
                }
            }
            ServerMsg::PeerJoined { peer, .. } => self.start_peer(peer),
            ServerMsg::PeerLeft { user_id, .. } => {
                let p = self.inner.lock().peers.remove(&user_id);
                if let Some(p) = p {
                    p.handle.send(PeerCmd::Close);
                    self.toast(format!("{} が退出しました", p.info.nickname));
                }
                self.state.audio.remove_peer(&user_id);
                self.state.frames.remove_prefix(&format!("peer:{user_id}:"));
                crate::media::on_peer_left(&self.state, &user_id);
                self.notify();
            }
            ServerMsg::Signal { from, payload } => {
                let h = self.inner.lock().peers.get(&from).map(|p| p.handle.clone());
                match h {
                    Some(h) => {
                        h.send(PeerCmd::Signal(payload));
                    }
                    None => {
                        // 相手の情報より先に届いた接続情報. ランデブーが送り続けても増え続けないように、数を限る
                        let mut g = self.inner.lock();
                        if g.early_signals.len() < MAX_EARLY_SIGNALS || g.early_signals.contains_key(&from) {
                            let v = g.early_signals.entry(from).or_default();
                            if v.len() < 4 {
                                v.push(payload);
                            }
                        }
                    }
                }
            }
            ServerMsg::Lobby { waiting } => {
                // 待っている人の一覧(ホストのとき). ID が公開鍵と合わないものは出さない
                let waiting: Vec<PeerInfo> =
                    waiting.into_iter().filter(crate::friends::valid).take(100).map(PeerInfo::limited).collect();
                let new: Vec<String> = {
                    let mut g = self.inner.lock();
                    let new = waiting
                        .iter()
                        .filter(|p| !g.lobby.iter().any(|o| o.user_id == p.user_id))
                        .map(|p| p.nickname.clone())
                        .collect();
                    g.lobby = waiting;
                    new
                };
                for n in new {
                    tracing::info!("待合室: {n} が参加を待っています");
                    self.toast(format!("{n} が参加を待っています(ルームで承認してください)"));
                }
                self.notify();
            }
            ServerMsg::LobbyWait { room } => {
                tracing::info!("待合室: ルーム {room} への参加をホストが承認するのを待っています");
                self.inner.lock().waiting = true;
                self.notify();
            }
            ServerMsg::LobbyAdmitted { turn } => {
                tracing::info!("待合室: ホストが参加を承認しました");
                {
                    let mut g = self.inner.lock();
                    g.waiting = false;
                    if let Some(t) = turn {
                        tracing::info!("ホストから TURN サーバーの設定を受け取りました: {}", t.url);
                        g.host_turn = Some(tsumami_transport::turn::TurnConfig::from_host(t));
                    }
                }
                self.toast("ホストが参加を承認しました");
                self.notify();
            }
            ServerMsg::LobbyDenied { room } => {
                tracing::info!("待合室: ホストがルーム {room} への参加を断りました");
                self.toast("ホストに参加を断られました");
                self.disconnect();
            }
            ServerMsg::Error { message } => {
                tracing::warn!("ランデブー: {message}");
                if message.contains("接続が切れました") {
                    let mut g = self.inner.lock();
                    g.signaling = None;
                    drop(g);
                    self.notify();
                }
                self.toast(message);
            }
            ServerMsg::Presence { .. }
            | ServerMsg::Invite { .. }
            | ServerMsg::FriendRequest { .. }
            | ServerMsg::FriendResponse { .. }
            | ServerMsg::Call { .. } => crate::friends::on_server(&self.app, &self.state, self, m),
            ServerMsg::Challenge { .. } | ServerMsg::Welcome { .. } | ServerMsg::Pong => {}
        }
    }

    fn on_peer_event(&self, uid: &str, e: PeerEvent) {
        match e {
            PeerEvent::Signal(payload) => self.send(ClientMsg::Signal { to: uid.to_string(), payload }),
            PeerEvent::Connected => {
                let (h, nick) = {
                    let mut g = self.inner.lock();
                    let Some(p) = g.peers.get_mut(uid) else { return };
                    p.state = PeerState::Connected;
                    (p.handle.clone(), p.info.nickname.clone())
                };
                h.send(PeerCmd::Send(PeerMsg::Hello { peer: self.my_info() }));
                h.send(PeerCmd::Send(self.channels_msg()));
                crate::media::on_peer_connected(&self.state, uid);
                crate::files::on_peer_connected(&self.state, self, uid);
                crate::recording::on_peer_connected(&self.state, self, uid);
                self.toast(format!("{nick} とつながりました"));
                self.notify();
            }
            PeerEvent::Disconnected => {
                let mut g = self.inner.lock();
                if let Some(p) = g.peers.get_mut(uid)
                    && p.state != PeerState::Failed
                {
                    p.state = PeerState::Failed;
                }
                drop(g);
                self.notify();
            }
            PeerEvent::Error(e) => {
                tracing::warn!("{uid}: {e}");
                self.toast(format!("接続のエラー: {e}"));
            }
            PeerEvent::Media { slot, rtp_time, data, contiguous } => {
                // パケットごとに呼ばれるので、名前を作らずに枠で比べる. 音声はチャネルの ID だけを取る
                fn find(p: &PeerEntry, slot: Slot) -> Option<&ChannelInfo> {
                    p.channels.iter().find(|c| Slot::parse(&c.mid) == Some(slot))
                }
                match slot {
                    Slot::Audio(_) => {
                        let id = self.inner.lock().peers.get(uid).and_then(|p| find(p, slot).map(|c| c.id));
                        if let Some(id) = id {
                            self.state.audio.push_remote(uid, id, rtp_time, data);
                        }
                    }
                    Slot::Video(_) => {
                        let ch = self.inner.lock().peers.get(uid).and_then(|p| find(p, slot).cloned());
                        if let Some(ch) = ch {
                            crate::media::on_remote_video(&self.state, self, uid, &ch, rtp_time, data, contiguous)
                        }
                    }
                }
            }
            PeerEvent::KeyframeRequest(slot) => crate::media::on_keyframe_request(&self.state, self, uid, slot),
            PeerEvent::Network(n) => {
                let view = crate::media::on_network(&self.state, self, uid, n);
                let counters = crate::quality::counters(&self.state, uid);
                let alarm = {
                    let mut g = self.inner.lock();
                    let Some(p) = g.peers.get_mut(uid) else { return };
                    p.net = Some(view);
                    let alarm = p.quality.update(&n, p.rtt_ms, counters, std::time::Instant::now());
                    alarm.map(|why| (p.info.nickname.clone(), why))
                };
                if let Some((nick, why)) = alarm {
                    tracing::info!("回線品質 {uid:.8}: 悪い状態が続いています({why})");
                    self.toast(format!("{nick} との回線が悪くなっています({why}). ルームのパネルで詳しく見られます"));
                }
            }
            PeerEvent::Binary(b) => crate::files::on_binary(&self.state, self, uid, b),
            PeerEvent::Message(m) => self.on_peer_msg(uid, m),
        }
    }

    fn on_peer_msg(&self, uid: &str, m: PeerMsg) {
        match m {
            PeerMsg::Hello { peer } => {
                let mut g = self.inner.lock();
                if let Some(p) = g.peers.get_mut(uid) {
                    p.info.nickname = peer.nickname;
                }
                drop(g);
                self.notify();
            }
            PeerMsg::Channels { channels } => {
                let nick = self.inner.lock().peers.get(uid).map(|p| p.info.nickname.clone()).unwrap_or_default();
                let old = {
                    let mut g = self.inner.lock();
                    let Some(p) = g.peers.get_mut(uid) else { return };
                    std::mem::replace(&mut p.channels, channels.clone())
                };
                for c in &old {
                    if !channels.iter().any(|n| n.id == c.id) {
                        match c.kind {
                            MediaKind::Audio => self.state.audio.remove_remote(uid, c.id),
                            MediaKind::Video => crate::media::remove_remote(&self.state, uid, c.id),
                        }
                    }
                }
                for c in &channels {
                    if c.kind == MediaKind::Audio {
                        let role = tsumami_engine::audio::RemoteRole {
                            voice: matches!(c.source, SourceKind::Microphone { .. }),
                            talkback: c.talkback,
                        };
                        self.state.audio.ensure_remote(uid, c.id, &format!("{nick} / {}", c.label), role);
                    }
                }
                self.notify();
            }
            PeerMsg::TimePing { t0 } => {
                let t1 = crate::clock::now_micros();
                self.peer_send(uid, PeerMsg::TimePong { t0, t1 });
            }
            PeerMsg::TimePong { t0, t1 } => {
                let rtt = crate::clock::on_pong(&self.state, uid, t0, t1, crate::clock::now_micros());
                if let Some(rtt) = rtt
                    && let Some(p) = self.inner.lock().peers.get_mut(uid)
                {
                    p.rtt_ms = Some(rtt);
                }
            }
            PeerMsg::VideoRequest { channel, width, height } => {
                crate::media::on_video_request(&self.state, uid, channel, width, height)
            }
            PeerMsg::RecordStart { session, .. } => {
                crate::recording::on_remote_start(&self.app, &self.state, self, uid, session)
            }
            PeerMsg::RecordStop { session } => {
                crate::recording::on_remote_stop(&self.app, &self.state, self, uid, &session)
            }
            PeerMsg::RecordAnswer { session, accept } => {
                crate::recording::on_answer(&self.app, &self.state, self, uid, &session, accept)
            }
            m @ PeerMsg::RecordMark { .. } => crate::recording::on_remote_mark(&self.app, &self.state, self, uid, m),
            PeerMsg::RecordFiles { session, files } => {
                crate::collect::on_files(&self.app, &self.state, self, uid, &session, files)
            }
            m @ (PeerMsg::FileOffer { .. }
            | PeerMsg::FileAccept { .. }
            | PeerMsg::FileDone { .. }
            | PeerMsg::FileResult { .. }
            | PeerMsg::FileReject { .. }) => crate::files::on_msg(&self.app, &self.state, self, uid, m),
            m @ (PeerMsg::FriendOffer { .. } | PeerMsg::FriendAccept { .. }) => {
                crate::friends::on_peer_msg(&self.app, &self.state, self, uid, m)
            }
            m @ (PeerMsg::ProducerSet { .. } | PeerMsg::ProducerState { .. }) => {
                crate::mixer::on_peer_msg(&self.state, self, uid, m)
            }
            PeerMsg::Chat { text } => {
                let nick = self.inner.lock().peers.get(uid).map(|p| p.info.nickname.clone()).unwrap_or_default();
                let _ = self.app.emit("chat", serde_json::json!({ "from": nick, "text": text }));
            }
        }
    }

    /// 相手 1 人にメッセージを送る
    pub fn peer_send(&self, uid: &str, m: PeerMsg) {
        if let Some(p) = self.inner.lock().peers.get(uid) {
            p.handle.send(PeerCmd::Send(m));
        }
    }

    /// つながっている全員にメッセージを送る
    pub fn broadcast(&self, m: PeerMsg) {
        for p in self.inner.lock().peers.values() {
            if p.state == PeerState::Connected {
                p.handle.send(PeerCmd::Send(m.clone()));
            }
        }
    }

    pub fn send_binary(&self, uid: &str, b: Vec<u8>) {
        if let Some(p) = self.inner.lock().peers.get(uid) {
            p.handle.send(PeerCmd::SendBinary(b));
        }
    }

    /// ファイル用の DataChannel で、まだ送れていないバイト数
    pub fn binary_backlog(&self, uid: &str) -> usize {
        self.inner.lock().peers.get(uid).map(|p| p.handle.backlog()).unwrap_or(0)
    }

    pub fn request_keyframe(&self, uid: &str, slot: Slot) {
        if let Some(p) = self.inner.lock().peers.get(uid) {
            p.handle.send(PeerCmd::RequestKeyframe(slot));
        }
    }

    /// 相手への送りたい量の合計(帯域推定がここまで探る)
    pub fn set_desired_bitrate(&self, uid: &str, bps: u64) {
        if let Some(p) = self.inner.lock().peers.get(uid) {
            p.handle.send(PeerCmd::SetDesiredBitrate(bps));
        }
    }

    /// つながっている相手(ユーザー ID と情報)
    /// 相手 uid とつながっているか
    pub fn is_peer_connected(&self, uid: &str) -> bool {
        self.inner.lock().peers.get(uid).is_some_and(|p| p.state == PeerState::Connected)
    }

    pub fn connected_peers(&self) -> Vec<PeerInfo> {
        self.inner.lock().peers.values().filter(|p| p.state == PeerState::Connected).map(|p| p.info.clone()).collect()
    }

    /// 相手が送っているチャネル
    pub fn peer_channels(&self, uid: &str) -> Vec<ChannelInfo> {
        self.inner.lock().peers.get(uid).map(|p| p.channels.clone()).unwrap_or_default()
    }

    pub fn peer_info(&self, uid: &str) -> Option<PeerInfo> {
        self.inner.lock().peers.get(uid).map(|p| p.info.clone())
    }

    /// 自分のチャネルのメディアを全員に送る
    pub fn write_media(&self, channel_id: u32, rtp_time: u64, data: Arc<[u8]>) {
        let g = self.inner.lock();
        let Some(slot) = g.locals.iter().find(|l| l.info.id == channel_id).map(|l| l.slot) else { return };
        for p in g.peers.values() {
            if p.state == PeerState::Connected {
                p.handle.send(PeerCmd::Write { slot, rtp_time, data: data.clone() });
            }
        }
    }

    /// 自分の映像チャネルのメディアを、指定した相手にだけ送る(サイマルキャストの層ごと)
    pub fn write_media_to(&self, channel_id: u32, rtp_time: u64, data: Arc<[u8]>, to: &[String]) {
        let g = self.inner.lock();
        let Some(slot) = g.locals.iter().find(|l| l.info.id == channel_id).map(|l| l.slot) else { return };
        for uid in to {
            if let Some(p) = g.peers.get(uid)
                && p.state == PeerState::Connected
            {
                p.handle.send(PeerCmd::Write { slot, rtp_time, data: data.clone() });
            }
        }
    }

    pub fn local_infos(&self) -> Vec<ChannelInfo> {
        self.inner.lock().locals.iter().map(|l| l.info.clone()).collect()
    }

    /// 相手に送る自分のチャネルの一覧. マイクのデバイス名は相手に要らないので送らない
    fn channels_msg(&self) -> PeerMsg {
        let mut channels = self.local_infos();
        for c in &mut channels {
            if let SourceKind::Microphone { device } = &mut c.source {
                device.clear();
            }
        }
        PeerMsg::Channels { channels }
    }

    /// 自分のチャネルが変わった: 相手と UI に知らせる
    fn channels_changed(&self) {
        self.broadcast(self.channels_msg());
        self.notify();
    }

    pub fn local_slot(&self, channel_id: u32) -> Option<Slot> {
        self.inner.lock().locals.iter().find(|l| l.info.id == channel_id).map(|l| l.slot)
    }

    /// 自分のチャネルを登録し、枠を割り当てる. 相手に一覧を知らせる
    pub fn add_local(&self, kind: MediaKind, label: &str, source: SourceKind) -> Result<ChannelInfo> {
        self.add_local_with(kind, label, source, false)
    }

    /// トークバックを送るチャネルを登録する(相手には `talkback` の印付きで知らせる. mixer.rs)
    pub fn add_talkback(&self, label: &str, source: SourceKind) -> Result<ChannelInfo> {
        self.add_local_with(MediaKind::Audio, label, source, true)
    }

    fn add_local_with(&self, kind: MediaKind, label: &str, source: SourceKind, talkback: bool) -> Result<ChannelInfo> {
        let info = {
            let mut g = self.inner.lock();
            let used: Vec<Slot> = g.locals.iter().map(|l| l.slot).collect();
            let slot = match kind {
                MediaKind::Audio => {
                    (0..tsumami_transport::AUDIO_SLOTS as u8).map(Slot::Audio).find(|s| !used.contains(s))
                }
                MediaKind::Video => {
                    (0..tsumami_transport::VIDEO_SLOTS as u8).map(Slot::Video).find(|s| !used.contains(s))
                }
            }
            .context("これ以上チャネルを追加できません")?;
            g.next_channel_id += 1;
            let info =
                ChannelInfo { id: g.next_channel_id, kind, label: label.into(), source, mid: slot.name(), talkback };
            g.locals.push(LocalChannel { info: info.clone(), slot });
            info
        };
        self.channels_changed();
        Ok(info)
    }

    pub fn remove_local(&self, id: u32) {
        self.inner.lock().locals.retain(|l| l.info.id != id);
        self.channels_changed();
    }

    pub fn rename_local(&self, id: u32, label: &str) {
        if let Some(l) = self.inner.lock().locals.iter_mut().find(|l| l.info.id == id) {
            l.info.label = label.into();
        }
        self.channels_changed();
    }

    /// 定期的に呼ぶ: 時計合わせの ping
    pub fn tick(&self) {
        let peers: Vec<String> = self.connected_peers().into_iter().map(|p| p.user_id).collect();
        for uid in peers {
            self.peer_send(&uid, PeerMsg::TimePing { t0: crate::clock::now_micros() });
        }
        self.notify();
    }
}
