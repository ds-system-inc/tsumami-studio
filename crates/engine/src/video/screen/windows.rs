//! Windows: Windows.Graphics.Capture(Windows 10 1903 以降)で画面・ウィンドウを取り込む.
//!
//! - 対象は `GraphicsCaptureItem`(画面は HMONITOR、ウィンドウは HWND から作る. xcap の ID と同じ)
//! - フレームは D3D11 のテクスチャで届くので、範囲だけを読み出し用のテクスチャに写して CPU に読む(範囲の切り抜きは GPU)
//! - フレームの時刻は `SystemRelativeTime`(QueryPerformanceCounter の時計)を `Instant` に直したもの
//! - 間隔は `MinUpdateInterval`(Windows 11 24H2 以降)で指定し、使えない OS では受け取った後に間引く

use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use parking_lot::Mutex;
use windows::Foundation::{TimeSpan, TypedEventHandler};
use windows::Graphics::Capture::{Direct3D11CaptureFramePool, GraphicsCaptureItem, GraphicsCaptureSession};
use windows::Graphics::DirectX::Direct3D11::IDirect3DDevice;
use windows::Graphics::DirectX::DirectXPixelFormat;
use windows::Graphics::SizeInt32;
use windows::Win32::Foundation::{HMODULE, HWND};
use windows::Win32::Graphics::Direct3D::{D3D_DRIVER_TYPE, D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_WARP};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BOX, D3D11_CPU_ACCESS_READ, D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_MAP_READ, D3D11_MAPPED_SUBRESOURCE,
    D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING, D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext,
    ID3D11Resource, ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::IDXGIDevice;
use windows::Win32::Graphics::Gdi::HMONITOR;
use windows::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};
use windows::Win32::System::WinRT::Direct3D11::{CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess};
use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;
use windows::core::{IInspectable, Interface, factory};

use super::{Layout, RawFrame, Request, Sink, Stream, Target, to_rgba};

/// フレームプールに置くバッファの数
const BUFFERS: i32 = 2;

/// 取り込み中のセッション. drop すると止める
struct Capture {
    session: GraphicsCaptureSession,
    pool: Direct3D11CaptureFramePool,
}

impl Drop for Capture {
    fn drop(&mut self) {
        let _ = self.session.Close();
        let _ = self.pool.Close();
    }
}

/// フレームを CPU に読み出す
struct Reader {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    winrt: IDirect3DDevice,
    /// 読み出し用のテクスチャ(大きさが変わったら作り直す)
    staging: Option<(ID3D11Texture2D, u32, u32)>,
    /// プールのバッファの大きさ(対象の大きさが変わったら作り直す)
    pool_size: SizeInt32,
    region: Option<[u32; 4]>,
    /// 対象が閉じられたら None にして、受け取り側に終わりを知らせる
    sink: Option<Sink>,
}

// D3D11 のコンテキストはスレッドをまたいで使えるが、同時には使えない. Reader は常に Mutex の中で使う
unsafe impl Send for Reader {}

pub(super) fn open(req: &Request, sink: Sink) -> Result<Option<Stream>> {
    if !GraphicsCaptureSession::IsSupported().unwrap_or(false) {
        tracing::info!("Windows.Graphics.Capture が使えません(Windows 10 1903 より前)");
        return Ok(None);
    }
    let interop = factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()?;
    let (item, region): (GraphicsCaptureItem, _) = match req.target {
        Target::Screen { monitor, region } => (
            unsafe { interop.CreateForMonitor(HMONITOR(monitor as usize as *mut _)) }
                .with_context(|| format!("画面を取り込めません: {monitor}"))?,
            region,
        ),
        Target::Window { id } => (
            unsafe { interop.CreateForWindow(HWND(id as usize as *mut _)) }
                .with_context(|| format!("ウィンドウを取り込めません: {id}"))?,
            None,
        ),
    };
    let (device, context) = create_device()?;
    let dxgi: IDXGIDevice = device.cast()?;
    let winrt: IDirect3DDevice = unsafe { CreateDirect3D11DeviceFromDXGIDevice(&dxgi)? }.cast()?;
    let size = item.Size()?;
    let pool = Direct3D11CaptureFramePool::CreateFreeThreaded(
        &winrt,
        DirectXPixelFormat::B8G8R8A8UIntNormalized,
        BUFFERS,
        size,
    )?;
    let session = pool.CreateCaptureSession(&item)?;
    // 黄色い枠を出さない・カーソルを入れる・間隔(使えない OS では失敗するので無視する)
    let _ = session.SetIsBorderRequired(false);
    let _ = session.SetIsCursorCaptureEnabled(true);
    let _ = session.SetMinUpdateInterval(TimeSpan { Duration: 10_000_000 / req.fps.max(1) as i64 });

    let reader = Arc::new(Mutex::new(Reader {
        device,
        context,
        winrt,
        staging: None,
        pool_size: size,
        region,
        sink: Some(sink),
    }));
    {
        let reader = reader.clone();
        pool.FrameArrived(&TypedEventHandler::<Direct3D11CaptureFramePool, IInspectable>::new(move |pool, _| {
            if let Some(pool) = pool.as_ref() {
                let mut r = reader.lock();
                if let Err(e) = r.read(pool) {
                    tracing::debug!("画面のフレームを読めません: {e:#}");
                }
            }
            Ok(())
        }))?;
    }
    {
        let reader = reader.clone();
        item.Closed(&TypedEventHandler::<GraphicsCaptureItem, IInspectable>::new(move |_, _| {
            reader.lock().sink = None;
            Ok(())
        }))?;
    }
    session.StartCapture()?;
    Ok(Some(Stream { _inner: Box::new(Capture { session, pool }), cropped: true, name: "Windows.Graphics.Capture" }))
}

fn create_device() -> Result<(ID3D11Device, ID3D11DeviceContext)> {
    let make = |kind: D3D_DRIVER_TYPE| -> Result<(ID3D11Device, ID3D11DeviceContext)> {
        let mut device = None;
        let mut context = None;
        unsafe {
            D3D11CreateDevice(
                None,
                kind,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                None,
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            )?
        };
        Ok((device.context("D3D11 のデバイスがありません")?, context.context("D3D11 のコンテキストがありません")?))
    };
    // GPU がなければソフトウェア(WARP)
    make(D3D_DRIVER_TYPE_HARDWARE).or_else(|_| make(D3D_DRIVER_TYPE_WARP))
}

/// SystemRelativeTime(100ns 単位、QueryPerformanceCounter の時計)を Instant に直す
fn instant_of(t: TimeSpan) -> Instant {
    let now = Instant::now();
    let (mut qpc, mut freq) = (0i64, 0i64);
    unsafe {
        if QueryPerformanceCounter(&mut qpc).is_err() || QueryPerformanceFrequency(&mut freq).is_err() || freq == 0 {
            return now;
        }
    }
    let now_100ns = (qpc as i128 * 10_000_000 / freq as i128) as i64;
    let age = now_100ns - t.Duration;
    if (0..10_000_000).contains(&age) { now - Duration::from_nanos(age as u64 * 100) } else { now }
}

impl Reader {
    fn read(&mut self, pool: &Direct3D11CaptureFramePool) -> Result<()> {
        let frame = pool.TryGetNextFrame()?;
        let at = instant_of(frame.SystemRelativeTime()?);
        let content = frame.ContentSize()?;
        // ウィンドウの大きさが変わったら、プールを作り直す(このフレームは今の大きさの分だけ使う)
        if content.Width != self.pool_size.Width || content.Height != self.pool_size.Height {
            self.pool_size = content;
            pool.Recreate(&self.winrt, DirectXPixelFormat::B8G8R8A8UIntNormalized, BUFFERS, content)?;
        }
        let texture: ID3D11Texture2D =
            unsafe { frame.Surface()?.cast::<IDirect3DDxgiInterfaceAccess>()?.GetInterface()? };
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        unsafe { texture.GetDesc(&mut desc) };
        let full_w = (content.Width.max(2) as u32).min(desc.Width);
        let full_h = (content.Height.max(2) as u32).min(desc.Height);
        let (x, y, w, h) = match self.region {
            Some([x, y, w, h]) => {
                let x = x.min(full_w - 2);
                let y = y.min(full_h - 2);
                (x, y, w.clamp(2, full_w - x), h.clamp(2, full_h - y))
            }
            None => (0, 0, full_w, full_h),
        };
        let staging = match &self.staging {
            Some((t, sw, sh)) if (*sw, *sh) == (w, h) => t.clone(),
            _ => {
                let sd = D3D11_TEXTURE2D_DESC {
                    Width: w,
                    Height: h,
                    BindFlags: 0,
                    MiscFlags: 0,
                    Usage: D3D11_USAGE_STAGING,
                    CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                    ..desc
                };
                let mut t = None;
                unsafe { self.device.CreateTexture2D(&sd, None, Some(&mut t))? };
                let t = t.context("読み出し用のテクスチャを作れません")?;
                self.staging = Some((t.clone(), w, h));
                t
            }
        };
        let src: ID3D11Resource = texture.cast()?;
        let dst: ID3D11Resource = staging.cast()?;
        let region = D3D11_BOX { left: x, top: y, right: x + w, bottom: y + h, front: 0, back: 1 };
        unsafe { self.context.CopySubresourceRegion(&dst, 0, 0, 0, 0, &src, 0, Some(&region)) };
        drop(frame);
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        unsafe { self.context.Map(&dst, 0, D3D11_MAP_READ, 0, Some(&mut mapped))? };
        let stride = mapped.RowPitch as usize;
        let data = unsafe { std::slice::from_raw_parts(mapped.pData as *const u8, stride * h as usize) };
        let rgba = to_rgba(w as usize, h as usize, stride, data, Layout::Bgra);
        unsafe { self.context.Unmap(&dst, 0) };
        if let Some(sink) = &self.sink {
            // 送信側が詰まっていたら捨てる
            let _ = sink.try_send(RawFrame { width: w, height: h, rgba, at });
        }
        Ok(())
    }
}
