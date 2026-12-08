//! macOS: ScreenCaptureKit(macOS 12.3 以降)で画面・ウィンドウを取り込む.
//!
//! - 画面全体・範囲は `SCContentFilter(display:excludingWindows:)`、範囲は `sourceRect` で OS 側が切り抜く
//! - ウィンドウは `SCContentFilter(desktopIndependentWindow:)`
//! - 出力は BGRA. 大きさは論理ピクセル(ポイント)を上限 `max` に収めたもので、縮小は OS 側(GPU)で行う
//! - フレームの時刻は、サンプルバッファの表示時刻(ホストの時計)を `Instant` に直したもの
//!
//! ScreenCaptureKit は弱リンク(アプリの build.rs)にしてあり、古い macOS ではクラスが見つからず None を返す.

use std::ptr::NonNull;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use anyhow::{Result, anyhow, bail};
use block2::RcBlock;
use dispatch2::{DispatchQueue, DispatchQueueAttr, DispatchRetained};
use objc2::rc::Retained;
use objc2::runtime::{AnyClass, ProtocolObject};
use objc2::{AllocAnyThread, DefinedClass, define_class, msg_send};
use objc2_core_foundation::{CGPoint, CGRect, CGSize};
use objc2_core_graphics::{CGPreflightScreenCaptureAccess, CGRequestScreenCaptureAccess};
use objc2_core_media::{CMClock, CMSampleBuffer, CMTime, CMTimeFlags};
use objc2_core_video::{
    CVPixelBufferGetBaseAddress, CVPixelBufferGetBytesPerRow, CVPixelBufferGetHeight, CVPixelBufferGetWidth,
    CVPixelBufferLockBaseAddress, CVPixelBufferLockFlags, CVPixelBufferUnlockBaseAddress, kCVPixelFormatType_32BGRA,
};
use objc2_foundation::{NSArray, NSError, NSNumber, NSObject, NSObjectProtocol};
use objc2_screen_capture_kit::{
    SCContentFilter, SCFrameStatus, SCShareableContent, SCStream, SCStreamConfiguration, SCStreamDelegate,
    SCStreamFrameInfoStatus, SCStreamOutput, SCStreamOutputType,
};

use super::{Layout, RawFrame, Request, Sink, Stream, Target, fit, to_rgba};

/// 取り込み中のストリーム. drop すると止める
struct Capture {
    stream: Retained<SCStream>,
    _output: Retained<Output>,
    _queue: DispatchRetained<DispatchQueue>,
}

impl Drop for Capture {
    fn drop(&mut self) {
        unsafe { self.stream.stopCaptureWithCompletionHandler(None) };
    }
}

/// 画面収録が許可されているか. ask が真で許可がなければ、許可を求めるダイアログを出す
/// (初回だけ. 許可した後はアプリの再起動が必要)
pub(super) fn allowed(ask: bool) -> bool {
    if CGPreflightScreenCaptureAccess() {
        return true;
    }
    if ask {
        CGRequestScreenCaptureAccess();
    }
    false
}

pub(super) fn open(req: &Request, sink: Sink) -> Result<Option<Stream>> {
    if AnyClass::get(c"SCStream").is_none() {
        tracing::info!("ScreenCaptureKit がありません(macOS 12.3 より前)");
        return Ok(None);
    }
    if !allowed(true) {
        bail!(
            "画面収録が許可されていません. システム設定 > プライバシーとセキュリティ > 画面収録とシステムオーディオ録音 で\
             このアプリを許可し、アプリを起動し直してください"
        );
    }
    let content = shareable_content()?;
    let config = unsafe { SCStreamConfiguration::new() };
    let (filter, size) = match req.target {
        Target::Screen { monitor, region } => {
            let displays = unsafe { content.displays() };
            let display = displays
                .iter()
                .find(|d| unsafe { d.displayID() } == monitor)
                .ok_or_else(|| anyhow!("画面が見つかりません: {monitor}"))?;
            let filter = unsafe {
                SCContentFilter::initWithDisplay_excludingWindows(SCContentFilter::alloc(), &display, &NSArray::new())
            };
            let (dw, dh) = unsafe { (display.width() as f64, display.height() as f64) };
            let size = match region {
                Some([x, y, w, h]) => {
                    // 範囲は画面の左上からの論理ピクセル(xcap の画面の一覧と同じ単位)
                    let (x, y) = (x as f64, y as f64);
                    let w = (w as f64).min(dw - x).max(2.0);
                    let h = (h as f64).min(dh - y).max(2.0);
                    let rect = CGRect { origin: CGPoint { x, y }, size: CGSize { width: w, height: h } };
                    unsafe { config.setSourceRect(rect) };
                    (w, h)
                }
                None => (dw, dh),
            };
            (filter, size)
        }
        Target::Window { id } => {
            let windows = unsafe { content.windows() };
            let window = windows
                .iter()
                .find(|w| unsafe { w.windowID() } == id)
                .ok_or_else(|| anyhow!("ウィンドウが見つかりません: {id}"))?;
            let frame = unsafe { window.frame() };
            let filter =
                unsafe { SCContentFilter::initWithDesktopIndependentWindow(SCContentFilter::alloc(), &window) };
            (filter, (frame.size.width, frame.size.height))
        }
    };
    let (w, h) = fit(size.0, size.1, req.max);
    unsafe {
        config.setWidth(w);
        config.setHeight(h);
        config.setPixelFormat(kCVPixelFormatType_32BGRA);
        config.setShowsCursor(true);
        config.setQueueDepth(3);
        config.setMinimumFrameInterval(CMTime {
            value: 1,
            timescale: req.fps.max(1) as i32,
            flags: CMTimeFlags::Valid,
            epoch: 0,
        });
    }

    let output = Output::new(sink);
    let queue = DispatchQueue::new("tsumami.screen", DispatchQueueAttr::SERIAL);
    let stream = unsafe {
        SCStream::initWithFilter_configuration_delegate(
            SCStream::alloc(),
            &filter,
            &config,
            Some(ProtocolObject::from_ref(&*output)),
        )
    };
    unsafe {
        stream
            .addStreamOutput_type_sampleHandlerQueue_error(
                ProtocolObject::from_ref(&*output),
                SCStreamOutputType::Screen,
                Some(&queue),
            )
            .map_err(|e| anyhow!("画面の取り込みを始められません: {}", e.localizedDescription()))?;
    }
    let (tx, rx) = mpsc::channel::<Option<String>>();
    let done = RcBlock::new(move |err: *mut NSError| {
        let msg = unsafe { err.as_ref() }.map(|e| e.localizedDescription().to_string());
        let _ = tx.send(msg);
    });
    unsafe { stream.startCaptureWithCompletionHandler(Some(&done)) };
    match rx.recv_timeout(Duration::from_secs(10)) {
        Ok(None) => {}
        Ok(Some(e)) => bail!("画面の取り込みを始められません: {e}"),
        Err(_) => bail!("画面の取り込みを始められません(タイムアウト)"),
    }
    Ok(Some(Stream {
        _inner: Box::new(Capture { stream, _output: output, _queue: queue }),
        cropped: true,
        name: "ScreenCaptureKit",
    }))
}

/// 取り込める画面・ウィンドウの一覧を得る
fn shareable_content() -> Result<Retained<SCShareableContent>> {
    let (tx, rx) = mpsc::channel::<Result<Retained<SCShareableContent>, String>>();
    let block = RcBlock::new(move |content: *mut SCShareableContent, err: *mut NSError| {
        let r = match unsafe { Retained::retain(content) } {
            Some(c) => Ok(c),
            None => Err(unsafe { err.as_ref() }.map(|e| e.localizedDescription().to_string()).unwrap_or_default()),
        };
        let _ = tx.send(r);
    });
    unsafe { SCShareableContent::getShareableContentWithCompletionHandler(&block) };
    match rx.recv_timeout(Duration::from_secs(10)) {
        Ok(Ok(c)) => Ok(c),
        Ok(Err(e)) => bail!("画面の一覧を取れません(画面収録の許可を確認してください): {e}"),
        Err(_) => bail!("画面の一覧を取れません(タイムアウト)"),
    }
}

/// サンプルバッファの表示時刻(ホストの時計)を Instant に直す
fn instant_of(sample: &CMSampleBuffer) -> Instant {
    let now = Instant::now();
    unsafe {
        let pts = sample.presentation_time_stamp();
        if !pts.flags.contains(CMTimeFlags::Valid) {
            return now;
        }
        let host = CMClock::host_time_clock().time();
        let age = host.seconds() - pts.seconds();
        if (0.0..1.0).contains(&age) { now - Duration::from_secs_f64(age) } else { now }
    }
}

/// フレームが新しい画像を持つか(変化がないときは Idle のフレームが届く)
fn is_complete(sample: &CMSampleBuffer) -> bool {
    unsafe {
        let Some(arr) = sample.sample_attachments_array(false) else { return true };
        if arr.count() < 1 {
            return true;
        }
        let dict = arr.value_at_index(0) as *const objc2_core_foundation::CFDictionary;
        let Some(dict) = dict.as_ref() else { return true };
        let key: *const objc2_foundation::NSString = SCStreamFrameInfoStatus;
        let v = dict.value(key.cast()) as *const NSNumber;
        match v.as_ref() {
            Some(n) => n.integerValue() == SCFrameStatus::Complete.0,
            None => true,
        }
    }
}

fn convert(sample: &CMSampleBuffer) -> Option<RawFrame> {
    if !is_complete(sample) {
        return None;
    }
    let at = instant_of(sample);
    unsafe {
        let pb = sample.image_buffer()?;
        if CVPixelBufferLockBaseAddress(&pb, CVPixelBufferLockFlags::ReadOnly) != 0 {
            return None;
        }
        let (w, h) = (CVPixelBufferGetWidth(&pb), CVPixelBufferGetHeight(&pb));
        let stride = CVPixelBufferGetBytesPerRow(&pb);
        let base = NonNull::new(CVPixelBufferGetBaseAddress(&pb).cast::<u8>());
        let rgba = base.map(|p| {
            let data = std::slice::from_raw_parts(p.as_ptr(), stride * h);
            to_rgba(w, h, stride, data, Layout::Bgra)
        });
        CVPixelBufferUnlockBaseAddress(&pb, CVPixelBufferLockFlags::ReadOnly);
        Some(RawFrame { width: w as u32, height: h as u32, rgba: rgba?, at })
    }
}

struct OutputIvars {
    /// 取り込みが止まったら None にして、受け取り側に終わりを知らせる
    sink: parking_lot::Mutex<Option<Sink>>,
}

define_class!(
    // SCStreamOutput: 取り込んだフレームを受け取る. SCStreamDelegate: 止まったこと(ウィンドウが閉じられたなど)を受け取る
    #[unsafe(super(NSObject))]
    #[name = "TsumamiScreenOutput"]
    #[ivars = OutputIvars]
    struct Output;

    unsafe impl NSObjectProtocol for Output {}

    unsafe impl SCStreamOutput for Output {
        #[unsafe(method(stream:didOutputSampleBuffer:ofType:))]
        unsafe fn did_output(&self, _stream: &SCStream, sample: &CMSampleBuffer, kind: SCStreamOutputType) {
            if kind != SCStreamOutputType::Screen {
                return;
            }
            if let Some(f) = convert(sample)
                && let Some(sink) = self.ivars().sink.lock().as_ref()
            {
                // 送信側が詰まっていたら捨てる
                let _ = sink.try_send(f);
            }
        }
    }

    unsafe impl SCStreamDelegate for Output {
        #[unsafe(method(stream:didStopWithError:))]
        unsafe fn did_stop(&self, _stream: &SCStream, error: &NSError) {
            tracing::info!("画面の取り込みが止まりました: {}", error.localizedDescription());
            self.ivars().sink.lock().take();
        }
    }
);

impl Output {
    fn new(sink: Sink) -> Retained<Self> {
        let this = Self::alloc().set_ivars(OutputIvars { sink: parking_lot::Mutex::new(Some(sink)) });
        unsafe { msg_send![super(this), init] }
    }
}
