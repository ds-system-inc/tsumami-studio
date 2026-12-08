//! Linux (Wayland): xdg-desktop-portal の ScreenCast で対象を選び、PipeWire でフレームを受け取る.
//!
//! - 対象(画面・ウィンドウ)は OS のダイアログで選ぶ. アプリで選んだ画面の ID は使わない
//! - 範囲(region)は受け取った後に切り抜く
//! - フレームの時刻は PipeWire からフレームを受け取った時刻
//!
//! X11 のセッションや、portal がない環境では None を返す(xcap で一定間隔ごとに撮る).

use std::io::Cursor;
use std::os::fd::OwnedFd;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use anyhow::{Result, anyhow, bail};
use ashpd::desktop::PersistMode;
use ashpd::desktop::screencast::{CursorMode, Screencast, SelectSourcesOptions, SourceType};
use pipewire as pw;
use pw::spa;
use spa::param::ParamType;
use spa::param::format::{FormatProperties, MediaSubtype, MediaType};
use spa::param::video::{VideoFormat, VideoInfoRaw};
use spa::pod::serialize::PodSerializer;
use spa::pod::{self, Pod};
use spa::utils::{Direction, Fraction, Rectangle, SpaTypes};

use super::{Layout, RawFrame, Request, Sink, Stream, Target, to_rgba};

/// 取り込み中の PipeWire のスレッド. drop すると止める
struct Capture {
    quit: pw::channel::Sender<()>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Drop for Capture {
    fn drop(&mut self) {
        let _ = self.quit.send(());
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

pub(super) fn open(req: &Request, sink: Sink) -> Result<Option<Stream>> {
    if std::env::var_os("WAYLAND_DISPLAY").is_none() {
        return Ok(None);
    }
    let types = match req.target {
        Target::Screen { region: Some(_), .. } => SourceType::MONITOR,
        Target::Screen { region: None, .. } => SourceType::MONITOR | SourceType::WINDOW,
        Target::Window { .. } => SourceType::WINDOW,
    };
    // portal とのやりとり(ダイアログで選ぶ)と PipeWire は、同じスレッドで持つ(セッションを最後に閉じるため)
    let (ready_tx, ready_rx) = mpsc::channel::<Result<Option<()>>>();
    let (quit_tx, quit_rx) = pw::channel::channel::<()>();
    let fps = req.fps;
    let thread = std::thread::Builder::new().name("screen-pipewire".into()).spawn(move || {
        let portal = pw_portal(types);
        let (session, fd, node) = match portal {
            Ok(Some(v)) => v,
            Ok(None) => {
                let _ = ready_tx.send(Ok(None));
                return;
            }
            Err(e) => {
                let _ = ready_tx.send(Err(e));
                return;
            }
        };
        if let Err(e) = run_pipewire(fd, node, fps, sink, quit_rx, &ready_tx) {
            let _ = ready_tx.send(Err(e));
        }
        let _ = pollster::block_on(session.close());
    })?;
    let capture = Capture { quit: quit_tx, thread: Some(thread) };
    // ダイアログで選ぶ時間を待つ
    match ready_rx.recv_timeout(Duration::from_secs(110)) {
        Ok(Ok(Some(()))) => {
            Ok(Some(Stream { _inner: Box::new(capture), cropped: false, name: "xdg-desktop-portal + PipeWire" }))
        }
        Ok(Ok(None)) => Ok(None),
        Ok(Err(e)) => Err(e),
        Err(_) => bail!("画面の共有が選ばれませんでした(タイムアウト)"),
    }
}

type Session = ashpd::desktop::Session<Screencast>;

/// portal で対象を選んでもらい、PipeWire のつなぎ先を得る. portal がなければ None
fn pw_portal(types: SourceType) -> Result<Option<(Session, OwnedFd, u32)>> {
    pollster::block_on(async {
        let proxy = match Screencast::new().await {
            Ok(p) => p,
            Err(e) => {
                tracing::info!("xdg-desktop-portal の ScreenCast が使えません: {e}");
                return Ok(None);
            }
        };
        let cursor = match proxy.available_cursor_modes().await {
            Ok(m) if m.contains(CursorMode::EMBEDDED) => CursorMode::EMBEDDED,
            _ => CursorMode::HIDDEN,
        };
        let session = proxy.create_session(Default::default()).await?;
        proxy
            .select_sources(
                &session,
                SelectSourcesOptions::default()
                    .set_sources(types)
                    .set_cursor_mode(cursor)
                    .set_multiple(false)
                    .set_persist_mode(PersistMode::DoNot),
            )
            .await?;
        let streams = match proxy.start(&session, None, Default::default()).await?.response() {
            Ok(s) => s,
            Err(ashpd::Error::Response(ashpd::desktop::ResponseError::Cancelled)) => {
                bail!("画面の共有が取り消されました")
            }
            Err(e) => return Err(e.into()),
        };
        let stream = streams.streams().first().ok_or_else(|| anyhow!("共有する画面が選ばれませんでした"))?;
        let node = stream.pipe_wire_node_id();
        tracing::info!(
            "portal: 共有する対象 {:?}(大きさ {:?}、PipeWire のノード {node})",
            stream.source_type(),
            stream.size()
        );
        let fd = proxy.open_pipe_wire_remote(&session, Default::default()).await?;
        Ok(Some((session, fd, node)))
    })
}

/// PipeWire のストリームにつなぎ、フレームを受け取る(止めるまで戻らない)
fn run_pipewire(
    fd: OwnedFd,
    node: u32,
    fps: u32,
    sink: Sink,
    quit: pw::channel::Receiver<()>,
    ready: &mpsc::Sender<Result<Option<()>>>,
) -> Result<()> {
    pw::init();
    let main_loop = pw::main_loop::MainLoopRc::new(None)?;
    let context = pw::context::ContextRc::new(&main_loop, None)?;
    let core = context.connect_fd_rc(fd, None)?;
    let stream = pw::stream::StreamRc::new(
        core,
        "tsumami-screen",
        pw::properties::properties! {
            *pw::keys::MEDIA_TYPE => "Video",
            *pw::keys::MEDIA_CATEGORY => "Capture",
            *pw::keys::MEDIA_ROLE => "Screen",
        },
    )?;
    let _listener = stream
        .add_local_listener_with_user_data(VideoInfoRaw::default())
        .state_changed({
            let ml = main_loop.clone();
            move |_, _, old, new| {
                tracing::debug!("PipeWire のストリーム: {old:?} → {new:?}");
                if matches!(new, pw::stream::StreamState::Unconnected | pw::stream::StreamState::Error(_)) {
                    // 共有が止められた(OS の「共有を停止」など)
                    ml.quit();
                }
            }
        })
        .param_changed(|_, info, id, param| {
            let Some(param) = param else { return };
            if id != ParamType::Format.as_raw() {
                return;
            }
            if let Ok((MediaType::Video, MediaSubtype::Raw)) = spa::param::format_utils::parse_format(param)
                && info.parse(param).is_ok()
            {
                tracing::info!("PipeWire の形式: {:?} {}x{}", info.format(), info.size().width, info.size().height);
            }
        })
        .process(move |stream, info| {
            let Some(mut buffer) = stream.dequeue_buffer() else { return };
            let at = Instant::now();
            let Some(d) = buffer.datas_mut().first_mut() else { return };
            let (w, h) = (info.size().width as usize, info.size().height as usize);
            let chunk = d.chunk();
            let (offset, size, stride) = (chunk.offset() as usize, chunk.size() as usize, chunk.stride() as usize);
            let layout = match info.format() {
                VideoFormat::BGRx | VideoFormat::BGRA => Layout::Bgra,
                VideoFormat::RGBx | VideoFormat::RGBA => Layout::Rgba,
                _ => return,
            };
            let stride = if stride == 0 { w * 4 } else { stride };
            let Some(data) = d.data() else { return };
            if w < 2 || h < 2 || size < stride * (h - 1) + w * 4 || data.len() < offset + size {
                return;
            }
            let rgba = to_rgba(w, h, stride, &data[offset..offset + size], layout);
            // 送信側が詰まっていたら捨てる
            let _ = sink.try_send(RawFrame { width: w as u32, height: h as u32, rgba, at });
        })
        .register()?;

    let format = pod::object!(
        SpaTypes::ObjectParamFormat,
        ParamType::EnumFormat,
        pod::property!(FormatProperties::MediaType, Id, MediaType::Video),
        pod::property!(FormatProperties::MediaSubtype, Id, MediaSubtype::Raw),
        pod::property!(
            FormatProperties::VideoFormat,
            Choice,
            Enum,
            Id,
            VideoFormat::BGRx,
            VideoFormat::BGRx,
            VideoFormat::BGRA,
            VideoFormat::RGBx,
            VideoFormat::RGBA
        ),
        pod::property!(
            FormatProperties::VideoSize,
            Choice,
            Range,
            Rectangle,
            Rectangle { width: 1280, height: 720 },
            Rectangle { width: 1, height: 1 },
            Rectangle { width: 8192, height: 8192 }
        ),
        pod::property!(
            FormatProperties::VideoFramerate,
            Choice,
            Range,
            Fraction,
            Fraction { num: fps.max(1), denom: 1 },
            Fraction { num: 0, denom: 1 },
            Fraction { num: 1000, denom: 1 }
        ),
    );
    let bytes = PodSerializer::serialize(Cursor::new(Vec::new()), &pod::Value::Object(format))
        .map_err(|e| anyhow!("PipeWire の形式を作れません: {e:?}"))?
        .0
        .into_inner();
    let mut params = [Pod::from_bytes(&bytes).ok_or_else(|| anyhow!("PipeWire の形式を作れません"))?];
    stream.connect(
        Direction::Input,
        Some(node),
        pw::stream::StreamFlags::AUTOCONNECT | pw::stream::StreamFlags::MAP_BUFFERS,
        &mut params,
    )?;
    let _quit = quit.attach(main_loop.loop_(), {
        let ml = main_loop.clone();
        move |()| ml.quit()
    });
    let _ = ready.send(Ok(Some(())));
    main_loop.run();
    let _ = stream.disconnect();
    Ok(())
}
