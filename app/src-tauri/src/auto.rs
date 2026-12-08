//! 動作確認用: 起動時に環境変数 `TSUMAMI_AUTO` の操作を順に行う(画面を操作できない環境・自動テスト用).
//!
//!   TSUMAMI_AUTO="host=7700,join=main,tone"
//!   TSUMAMI_AUTO="connect=ws://127.0.0.1:7700/ws,join=main,mic"
//!
//! 操作: host=<port>(`TSUMAMI_NO_PORTMAP` があればポート開放をしない) / connect=<url> / join=<room> /
//!       join-link=<招待リンク> / disconnect / tone / mic / aec(マイクのエコーキャンセルを on) / solo=<名前の一部> / unsolo=<名前の一部>(空ならすべて) / camera / screen / test-video /
//!       screen-region=<x:y:幅:高さ> / window=<ウィンドウの名前の一部> /
//!       record-all / record-stop / send-last / export-last(最新の収録を位置をそろえて書き出す) /
//!       mark(収録のマーカーを付ける) / mark-name=<n>:<名前>(今の収録の n 番目のマーカーの名前を変える) /
//!       overlay-text=<1 行目>[|<2 行目>] / overlay-image=<画像> / overlay-clock=<clock|timer>(今のシーンに重ねる要素を足す) /
//!       overlay-toggle=<n>(今のシーンの n 番目の要素の表示を切り替える) /
//!       broadcast-rtmp=<url> / broadcast-whip=<url> / broadcast-add=<幅>x<高さ>[@fps] <url> [<キー>] / broadcast-go / broadcast-preview(送り先に送らず合成だけ) /
//!       broadcast-stop / scene=<ID か名前> / scene-next=<ID か名前> / scene-take / scene-bg=<画像> / scene-color=<#rrggbb> / scene-layout=<配置> /
//!       scene-labels=<on|off> / ui=<UI の操作> / voice(マイクとして扱うテストトーン) /
//!       mic=<端子>(`2`・`1-2`) / talkback=<on|off> / duck=<名前の一部>:<on|off>[:<深さ dB>] / limiter=<on|off|上限 dB> /
//!       preset-save=<名前> / preset-load=<名前> / producer-allow(つながっている全員を許可) / producer-gain=<dB> /
//!       producer-mute=<on|off>(相手のマイクすべてに) / audio-status(ミキサーと配信バスの状態をログに出す) /
//!       lobby=<on|friends|off>(ホストの待合室. on は全員を承認、friends は友達だけ自動で入れる. 保存しない.
//!       自動操作では、`lobby=` を書かなければ待合室を使わない) / admit / deny(待合室の人を全員入れる / 断る) /
//!       key-export=<path> / key-import=<path>(秘密鍵の書き出し・読み込み. パスフレーズは `TSUMAMI_KEY_PASS`.
//!       読み込みは確認しない) / stats=<秒>(試験用の統計を一定の間隔でログに出す. 既定 5 秒) / wait=<ms>

use std::time::Duration;

use tsumami_engine::audio::{ChannelSettings, LocalSource};
use tsumami_protocol::{MediaKind, SourceKind};

use crate::SharedApp;
use crate::session::Session;

pub fn spawn(state: SharedApp, session: Session) {
    let Ok(script) = std::env::var("TSUMAMI_AUTO") else { return };
    // 自動操作では、指定がなければ待合室を使わない(参加者が承認を待ったままにならないように)
    if !script.contains("lobby=") {
        let _ = session.set_lobby(crate::profile::LobbySettings { enabled: false, friends: true }, false);
    }
    tauri::async_runtime::spawn(async move {
        tokio::time::sleep(Duration::from_millis(1500)).await;
        for step in script.split(',').map(str::trim).filter(|s| !s.is_empty()) {
            let (cmd, arg) = step.split_once('=').unwrap_or((step, ""));
            // 配信の送り先はキーを伏せて出す(`<大きさ> <URL> <キー>` の URL のクエリとキー)
            let shown = if cmd.starts_with("broadcast-") {
                let mut parts: Vec<String> = arg.split(' ').map(crate::broadcast::redact_url).collect();
                if cmd == "broadcast-add" && parts.len() > 2 {
                    parts.truncate(2);
                    parts.push("(キー)".into());
                }
                parts.join(" ")
            } else {
                arg.to_string()
            };
            tracing::info!("auto: {cmd} {shown}");
            let r: anyhow::Result<()> = async {
                match cmd {
                    "host" => {
                        let portmap = std::env::var_os("TSUMAMI_NO_PORTMAP").is_none();
                        session.host(arg.parse().unwrap_or(7700), portmap).await?;
                    }
                    "connect" => session.connect(arg).await?,
                    "join" => session.join(arg)?,
                    "join-link" => session.join_link(arg).await?,
                    "disconnect" => session.disconnect(),
                    "tone" => {
                        let info = session.add_local(MediaKind::Audio, "テストトーン", SourceKind::Player)?;
                        state.audio.add_local(
                            info.id,
                            "テストトーン",
                            LocalSource::Tone,
                            ChannelSettings::default(),
                        )?;
                    }
                    "voice" => {
                        // 話者の判断を試すための、マイクとして扱うテストトーン
                        let info = session.add_local(
                            MediaKind::Audio,
                            "テスト音声",
                            SourceKind::Microphone { device: "テストトーン".into() },
                        )?;
                        state.audio.add_local(
                            info.id,
                            "テスト音声",
                            LocalSource::TestVoice,
                            ChannelSettings::default(),
                        )?;
                    }
                    "mic" => {
                        // mic=<端子>(1 始まり. `2` はモノラル、`1-2` はステレオ. 省くと全端子の平均)
                        let pick = match arg.split_once('-') {
                            _ if arg.is_empty() => Default::default(),
                            Some((l, r)) => tsumami_engine::audio::bus::InputPick::Stereo {
                                l: l.parse::<u16>()?.saturating_sub(1),
                                r: r.parse::<u16>()?.saturating_sub(1),
                            },
                            None => tsumami_engine::audio::bus::InputPick::Mono {
                                ch: arg.parse::<u16>()?.saturating_sub(1),
                            },
                        };
                        crate::mics::add(&state, &session, None, pick, "マイク")?;
                    }
                    "aec" => {
                        // マイクのチャネルすべてでエコーキャンセルを on にする
                        for c in state.audio.status().into_iter().filter(|c| c.mic) {
                            state.audio.set_settings(&c.key, ChannelSettings { aec: true, ..c.settings })?;
                        }
                    }
                    "solo" | "unsolo" => {
                        // 名前に arg を含むチャネル(空ならすべて)の SOLO を on / off にする
                        let on = cmd == "solo";
                        for c in state.audio.status().into_iter().filter(|c| c.label.contains(arg)) {
                            state.audio.set_settings(&c.key, ChannelSettings { solo: on, ..c.settings })?;
                        }
                    }
                    "record-all" => {
                        crate::recording::start_all(session.app(), &state, &session)?;
                    }
                    "record-stop" => {
                        crate::recording::stop_all(session.app(), &state, &session)?;
                    }
                    "send-last" => {
                        // 最新の収録のファイルを全員に送る
                        let last = crate::recording::list(&state).into_iter().find(|s| !s.name.starts_with("received"));
                        let root = crate::recording::root(&state);
                        for f in last.map(|s| s.files).unwrap_or_default() {
                            let p = std::path::PathBuf::from(&f.path);
                            let name = p.strip_prefix(&root).unwrap_or(&p).display().to_string();
                            for peer in session.connected_peers() {
                                crate::files::send(
                                    session.app(),
                                    &state,
                                    &session,
                                    &peer.user_id,
                                    p.clone(),
                                    name.clone(),
                                )?;
                            }
                        }
                    }
                    "export-last" => {
                        let last = crate::recording::list(&state).into_iter().find(|s| !s.name.starts_with("received"));
                        let dir = last
                            .map(|s| std::path::PathBuf::from(s.dir))
                            .ok_or_else(|| anyhow::anyhow!("収録がありません"))?;
                        let out = crate::align::export(&crate::recording::root(&state), &dir)?;
                        tracing::info!("auto: 書き出しました: {}", out.display());
                    }
                    "bgm-add" | "se-add" => {
                        let want_bgm = cmd == "bgm-add";
                        let ch = crate::players::list(&state)
                            .into_iter()
                            .find(|p| p.exclusive == want_bgm)
                            .map(|p| p.channel);
                        crate::players::add_files(
                            &state,
                            ch.ok_or_else(|| anyhow::anyhow!("プレイヤーがありません"))?,
                            vec![arg.into()],
                        )?;
                    }
                    "bgm-play" => {
                        let ch = crate::players::list(&state).into_iter().find(|p| p.exclusive).map(|p| p.channel);
                        crate::players::play(
                            &state,
                            ch.ok_or_else(|| anyhow::anyhow!("プレイヤーがありません"))?,
                            arg.parse().unwrap_or(0),
                            500.0,
                        )?;
                    }
                    "broadcast-rtmp" | "broadcast-whip" | "broadcast-add" => {
                        // broadcast-add=<幅>x<高さ>[@<fps>] <URL> [<キー>](送り先を足す. 方式は URL で決める.
                        // キーは WHIP のトークン・RTMP のストリームキー)
                        // broadcast-rtmp=<URL> / broadcast-whip=<URL>(送り先をそれだけにして配信を始める)
                        let (size, url) = if cmd == "broadcast-add" {
                            arg.split_once(' ').ok_or_else(|| anyhow::anyhow!("<幅>x<高さ> <URL> で指定します"))?
                        } else {
                            ("0x0", arg)
                        };
                        let (url, key) = url.split_once(' ').unwrap_or((url, ""));
                        let (size, fps) = size.split_once('@').unwrap_or((size, "0"));
                        let (w, h) = size.split_once('x').unwrap_or(("0", "0"));
                        let mut c = crate::broadcast::config(&state);
                        let o = crate::broadcast::OutputConfig {
                            id: String::new(),
                            name: String::new(),
                            kind: if url.starts_with("rtmp") { "rtmp".into() } else { "whip".into() },
                            url: url.into(),
                            key: key.into(),
                            enabled: true,
                            width: w.parse()?,
                            height: h.parse()?,
                            fps: fps.parse()?,
                            bitrate_kbps: 3000,
                            audio_kbps: 128,
                            status_url: String::new(),
                        };
                        if cmd == "broadcast-add" {
                            c.outputs.push(o);
                            crate::broadcast::set_config(&state, c)?;
                        } else {
                            c.outputs = vec![o];
                            crate::broadcast::set_config(&state, c)?;
                            crate::broadcast::start(&state, &session, true).await?;
                        }
                    }
                    "ui" => {
                        // UI の操作(画面を撮って確かめる用): broadcast-scenes / broadcast-outputs / broadcast-canvas /
                        // shortcuts / left / right / panels / reset(既定の配置に戻す) / hide:<ID> / show:<ID> / detach:<ID> / dock:<ID> / into:<ID>:<別ウィンドウの ID>(まとめる) /
                        // close:<別ウィンドウの ID>(閉じる) / mixer:<list|console>(ミキサーの表示) / move:<ID>:<left|right>[:<この前の ID>] /
                        // dialog:<add-video|add-audio>(追加のウィンドウを開く)
                        use tauri::Emitter;
                        session.app().emit("auto_ui", arg)?;
                    }
                    "broadcast-go" => crate::broadcast::start(&state, &session, true).await?,
                    "broadcast-preview" => crate::broadcast::start(&state, &session, false).await?,
                    "broadcast-stop" => crate::broadcast::stop(&state),
                    "scene" => {
                        crate::broadcast::set_scene(&state, &session, arg)?;
                    }
                    // 次のシーン方式: scene-next=<ID か名前> で次のシーンを選び、scene-take で本番に出す
                    "scene-next" => {
                        crate::broadcast::select_scene(&state, &session, arg)?;
                    }
                    "scene-take" => {
                        crate::broadcast::take(&state, &session)?;
                    }
                    "scene-bg" | "scene-color" | "scene-layout" | "scene-labels" => {
                        // 今のシーンの背景画像 / 背景色(#rrggbb)/ 配置(grid・speaker・solo・pip)/ ラベル(on・off)
                        let mut c = crate::broadcast::config(&state);
                        let id = c.active_scene.clone();
                        let s = c
                            .scenes
                            .iter_mut()
                            .find(|s| s.id == id)
                            .ok_or_else(|| anyhow::anyhow!("シーンがありません"))?;
                        match cmd {
                            "scene-bg" => {
                                s.background.image = crate::broadcast::import_background(&state, arg.as_ref())?
                            }
                            "scene-color" => {
                                let v = u32::from_str_radix(arg.trim_start_matches('#'), 16)?;
                                s.background.color = [(v >> 16) as u8, (v >> 8) as u8, v as u8];
                            }
                            "scene-layout" => s.layout = serde_json::from_value(serde_json::json!(arg))?,
                            _ => s.labels = arg != "off",
                        }
                        crate::broadcast::set_config(&state, c)?;
                    }
                    "mark" => {
                        crate::recording::add_marker(session.app(), &state, &session)?;
                    }
                    "mark-name" => {
                        let (n, name) =
                            arg.split_once(':').ok_or_else(|| anyhow::anyhow!("<n>:<名前> で指定します"))?;
                        let m = crate::recording::status(&state)
                            .markers
                            .get(n.parse::<usize>()?.saturating_sub(1))
                            .cloned()
                            .ok_or_else(|| anyhow::anyhow!("マーカーがありません"))?;
                        crate::recording::rename_marker(session.app(), &state, &session, None, &m.id, name)?;
                    }
                    "overlay-text" | "overlay-image" | "overlay-clock" => {
                        use tsumami_renderer::{Overlay, OverlayContent};
                        let content = match cmd {
                            "overlay-text" => {
                                let (a, b) = arg.split_once('|').unwrap_or((arg, ""));
                                OverlayContent::Text { line1: a.into(), line2: b.into() }
                            }
                            "overlay-image" => OverlayContent::Image {
                                path: crate::broadcast::import_image(&state, arg.as_ref(), "overlays")?,
                            },
                            _ => OverlayContent::Clock { timer: arg == "timer" },
                        };
                        let mut o = Overlay::new("", content);
                        // 画像は右上、時計は左上に置く
                        match &o.content {
                            OverlayContent::Image { .. } => (o.x, o.y, o.size) = (0.78, 0.04, 0.18),
                            OverlayContent::Clock { .. } => (o.x, o.y, o.size) = (0.03, 0.04, 0.045),
                            _ => {}
                        }
                        let mut c = crate::broadcast::config(&state);
                        let id = c.active_scene.clone();
                        let s = c
                            .scenes
                            .iter_mut()
                            .find(|s| s.id == id)
                            .ok_or_else(|| anyhow::anyhow!("シーンがありません"))?;
                        s.overlays.push(o);
                        crate::broadcast::set_config(&state, c)?;
                        use tauri::Emitter;
                        session.app().emit("broadcast_config_changed", ())?;
                    }
                    "overlay-toggle" => {
                        crate::broadcast::toggle_overlay(&state, arg, None)?;
                        use tauri::Emitter;
                        session.app().emit("broadcast_config_changed", ())?;
                    }
                    "friend-offer" => {
                        for p in session.connected_peers() {
                            crate::friends::offer_peer(&state, &session, &p.user_id);
                        }
                    }
                    "friend-accept" => {
                        for p in crate::friends::view(&state).pending {
                            crate::friends::respond(session.app(), &state, &session, &p.peer.user_id, true)?;
                        }
                    }
                    "key-export" | "key-import" => {
                        let pass = std::env::var("TSUMAMI_KEY_PASS").unwrap_or_default();
                        let path = std::path::Path::new(arg);
                        if cmd == "key-export" {
                            state.me.lock().export_key(path, &pass)?;
                        } else {
                            let id = crate::profile::import_key(&state, &session, path, &pass, |_, _| true)?;
                            tracing::info!("auto: ID を置き換えました: {id:?}");
                        }
                    }
                    "lobby" => {
                        let (enabled, friends) = match arg {
                            "on" => (true, false),
                            "friends" => (true, true),
                            "off" => (false, true),
                            _ => anyhow::bail!("lobby=on|friends|off で指定します"),
                        };
                        session.set_lobby(crate::profile::LobbySettings { enabled, friends }, false)?;
                    }
                    "admit" | "deny" => {
                        for p in session.view().lobby {
                            session.lobby_admit(&p.user_id, cmd == "admit");
                        }
                    }
                    "talkback" | "duck" | "limiter" | "preset-save" | "preset-load" | "producer-allow"
                    | "producer-gain" | "producer-mute" | "audio-status" => {
                        crate::mixer::auto(&state, &session, cmd, arg)?
                    }
                    "wait" => tokio::time::sleep(Duration::from_millis(arg.parse().unwrap_or(1000))).await,
                    other => crate::media::auto(&state, &session, other, arg)?,
                }
                Ok(())
            }
            .await;
            if let Err(e) = r {
                tracing::error!("auto: {step}: {e:#}");
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
    });
}
