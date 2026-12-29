//! Single-frame Windows Graphics Capture (WGC) grabber with a short-lived D3D11 device.
//!
//! Captures one `R16G16B16A16_FLOAT` (HDR) or
//! `B8G8R8A8_UNORM` (SDR) monitor frame via `Direct3D11CaptureFramePool::CreateFreeThreaded`,
//! drops unused alpha during readback and immediately closes the capture session.

mod gpu;

use super::color::{YuvPlanar8, YuvPlanar10};
use crate::config::ChromaSubsampling;
use std::sync::{Mutex, mpsc};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use windows::Foundation::{IClosable, TypedEventHandler};
use windows::Graphics::Capture::{Direct3D11CaptureFramePool, GraphicsCaptureItem};
use windows::Graphics::DirectX::Direct3D11::IDirect3DDevice;
use windows::Graphics::DirectX::DirectXPixelFormat;
use windows::Win32::Graphics::Direct3D::{
    D3D_DRIVER_TYPE, D3D_DRIVER_TYPE_HARDWARE, D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_11_1,
};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_CPU_ACCESS_READ, D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_MAP_READ,
    D3D11_MAPPED_SUBRESOURCE, D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING,
    D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Multithread, ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_R16G16B16A16_FLOAT,
};
use windows::Win32::Graphics::Dxgi::IDXGIDevice;
use windows::Win32::Graphics::Gdi::HMONITOR;
use windows::Win32::System::WinRT::Direct3D11::{
    CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess,
};
use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;
use windows::Win32::System::WinRT::{RO_INIT_MULTITHREADED, RoInitialize, RoUninitialize};
use windows::core::Interface;

const CAPTURE_TIMEOUT: Duration = Duration::from_millis(2500);

pub const PREVIEW_SIZE: [u32; 2] = [320, 180];

pub fn preview_size(w: u32, h: u32) -> [u32; 2] {
    let [tw, th] = PREVIEW_SIZE;
    let scale = (tw as f64 / w as f64).min(th as f64 / h as f64);
    [
        ((w as f64 * scale).round() as u32).clamp(1, tw),
        ((h as f64 * scale).round() as u32).clamp(1, th),
    ]
}

#[derive(Clone, Copy)]
pub(super) struct Options {
    pub cursor: bool,
    pub gpu: Option<ChromaSubsampling>,
    pub preview: bool,
}

pub enum CapturedPixels {
    // GPU conversion returns encoder-ready planes and an optional BGRA popup.
    HdrPlanes(YuvPlanar10, Vec<u8>),
    SdrPlanes(YuvPlanar8, Vec<u8>),
    /// Tightly packed IEEE 754 binary16 RGB (`3 * u16` per pixel) in DWM scRGB linear space.
    Rgb16Float(Vec<u16>),
    /// Tightly packed 8-bit sRGB BGR (`3 * u8` per pixel).
    Bgr8Srgb(Vec<u8>),
}

pub struct CapturedFrame {
    pub width: u32,
    pub height: u32,
    pub pixels: CapturedPixels,
}

struct WinRtGuard {
    should_uninit: bool,
}

impl WinRtGuard {
    fn init_mta() -> Self {
        let hr = unsafe { RoInitialize(RO_INIT_MULTITHREADED) };
        Self {
            should_uninit: hr.is_ok(),
        }
    }
}

impl Drop for WinRtGuard {
    fn drop(&mut self) {
        if self.should_uninit {
            unsafe { RoUninitialize() };
        }
    }
}

const DEVICE_IDLE: Duration = Duration::from_secs(10);

struct Request {
    monitor: isize,
    hdr: bool,
    options: Options,
    reply: mpsc::SyncSender<Result<CapturedFrame>>,
}

struct Device {
    d3d: ID3D11Device,
    context: ID3D11DeviceContext,
    winrt: IDirect3DDevice,
}

impl Device {
    fn new() -> Result<Self> {
        let (d3d, context) = create_d3d11_device(D3D_DRIVER_TYPE_HARDWARE)?;
        let winrt = create_winrt_d3d_device(&d3d)?;
        Ok(Self {
            d3d,
            context,
            winrt,
        })
    }
}

/// Keep WinRT objects on one MTA thread. A zero-capacity channel means a
/// successful send has a receiver even when racing the idle timeout.
pub(super) fn capture_monitor_frame(
    hmonitor: HMONITOR,
    hdr: bool,
    options: Options,
) -> Result<CapturedFrame> {
    static WORKER: Mutex<Option<mpsc::SyncSender<Request>>> = Mutex::new(None);
    let (reply, result) = mpsc::sync_channel(1);
    let mut request = Request {
        monitor: hmonitor.0 as isize,
        hdr,
        options,
        reply,
    };
    let mut worker = WORKER.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(sender) = worker.as_ref() {
        match sender.send(request) {
            Ok(()) => {
                drop(worker);
                return result.recv().context("WGC capture thread stopped")?;
            }
            Err(err) => request = err.0,
        }
    }
    let (sender, receiver) = mpsc::sync_channel(0);
    std::thread::Builder::new()
        .name("flare-wgc-capture".to_string())
        .spawn(move || capture_loop(request, receiver))
        .context("failed to spawn dedicated WGC capture thread")?;
    *worker = Some(sender);
    drop(worker);
    result.recv().context("WGC capture thread stopped")?
}

fn capture_loop(mut request: Request, receiver: mpsc::Receiver<Request>) {
    let _winrt = WinRtGuard::init_mta();
    let mut cached = None;
    loop {
        let started = Instant::now();
        let key = (request.monitor, request.hdr);
        let warm = cached.is_some();
        let device = match cached.take() {
            Some(device) => device,
            None => match Device::new() {
                Ok(device) => device,
                Err(err) => {
                    let _ = request.reply.send(Err(err));
                    return;
                }
            },
        };
        let monitor = HMONITOR(request.monitor as *mut core::ffi::c_void);
        let result = capture_once(&device, monitor, request.hdr, request.options, started);
        tracing::debug!(
            warm,
            elapsed_ms = started.elapsed().as_millis(),
            "WGC capture"
        );
        let success = result.is_ok();
        let _ = request.reply.send(result);
        if !success {
            return;
        }
        let Ok(next) = receiver.recv_timeout(DEVICE_IDLE) else {
            return;
        };
        if key == (next.monitor, next.hdr) && unsafe { device.d3d.GetDeviceRemovedReason() }.is_ok()
        {
            cached = Some(device);
        }
        request = next;
    }
}

fn capture_once(
    device: &Device,
    hmonitor: HMONITOR,
    hdr: bool,
    options: Options,
    started: Instant,
) -> Result<CapturedFrame> {
    let item = create_capture_item_for_monitor(hmonitor)?;

    let size = item
        .Size()
        .context("failed to read GraphicsCaptureItem dimensions")?;
    if size.Width <= 0 || size.Height <= 0 {
        bail!(
            "invalid capture monitor dimensions: {}x{}",
            size.Width,
            size.Height
        );
    }

    let pixel_format = if hdr {
        DirectXPixelFormat::R16G16B16A16Float
    } else {
        DirectXPixelFormat::B8G8R8A8UIntNormalized
    };

    let frame_pool =
        Direct3D11CaptureFramePool::CreateFreeThreaded(&device.winrt, pixel_format, 1, size)
            .context("failed to create WGC free-threaded frame pool")?;

    let session = frame_pool
        .CreateCaptureSession(&item)
        .context("failed to create WGC capture session")?;

    // Best-effort Windows 11 capture session polish (ignored on older Windows builds)
    let _ = session.SetIsBorderRequired(false);
    let _ = session.SetIsCursorCaptureEnabled(options.cursor);

    let (tx, rx) = mpsc::sync_channel::<()>(1);
    let handler = TypedEventHandler::<Direct3D11CaptureFramePool, windows::core::IInspectable>::new(
        move |_sender, _args| {
            let _ = tx.try_send(());
            Ok(())
        },
    );
    let event_token = frame_pool
        .FrameArrived(&handler)
        .context("failed to register WGC FrameArrived handler")?;

    session
        .StartCapture()
        .context("failed to start Windows Graphics Capture session")?;

    let session_started = Instant::now();
    let result = (|| -> Result<(CapturedFrame, Instant)> {
        rx.recv_timeout(CAPTURE_TIMEOUT)
            .context("timed out waiting for Windows Graphics Capture frame")?;

        let frame = frame_pool
            .TryGetNextFrame()
            .context("failed to dequeue captured frame from WGC pool")?;

        let received = Instant::now();
        let capture_result = read_frame_to_cpu(&device.d3d, &device.context, &frame, hdr, options);
        if let Ok(closable) = frame.cast::<IClosable>() {
            let _ = closable.Close();
        }
        capture_result.map(|pixels| (pixels, received))
    })();

    // Always clean up WGC resources deterministically so idle overhead stays 0%
    let _ = frame_pool.RemoveFrameArrived(event_token);
    if let Ok(closable) = session.cast::<IClosable>() {
        let _ = closable.Close();
    }
    if let Ok(closable) = frame_pool.cast::<IClosable>() {
        let _ = closable.Close();
    }

    let (pixels, received) = result?;
    if started.elapsed() >= Duration::from_millis(250) {
        tracing::info!(
            setup_ms = session_started.duration_since(started).as_millis(),
            frame_wait_ms = received.duration_since(session_started).as_millis(),
            readback_and_close_ms = received.elapsed().as_millis(),
            "Slow Windows Graphics Capture"
        );
    }
    Ok(pixels)
}

fn create_d3d11_device(driver: D3D_DRIVER_TYPE) -> Result<(ID3D11Device, ID3D11DeviceContext)> {
    let feature_levels = [D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0];
    let mut device = None;
    let mut context = None;

    unsafe {
        D3D11CreateDevice(
            None,
            driver,
            windows::Win32::Foundation::HMODULE::default(),
            D3D11_CREATE_DEVICE_BGRA_SUPPORT,
            Some(&feature_levels),
            D3D11_SDK_VERSION,
            Some(&mut device),
            None,
            Some(&mut context),
        )
        .context("D3D11CreateDevice failed")?;
    }

    let device = device.context("D3D11CreateDevice returned null device")?;
    let context = context.context("D3D11CreateDevice returned null immediate context")?;

    // Free-threaded WGC accesses the shared D3D11 device concurrently from a system worker thread.
    if let Ok(mt) = device.cast::<ID3D11Multithread>() {
        unsafe {
            let _ = mt.SetMultithreadProtected(true);
        }
    }

    Ok((device, context))
}

fn create_winrt_d3d_device(d3d_device: &ID3D11Device) -> Result<IDirect3DDevice> {
    let dxgi_device: IDXGIDevice = d3d_device
        .cast()
        .context("failed to cast ID3D11Device to IDXGIDevice")?;
    let inspectable = unsafe { CreateDirect3D11DeviceFromDXGIDevice(&dxgi_device) }
        .context("CreateDirect3D11DeviceFromDXGIDevice failed")?;
    inspectable
        .cast::<IDirect3DDevice>()
        .context("failed to cast inspectable to WinRT IDirect3DDevice")
}

fn create_capture_item_for_monitor(hmonitor: HMONITOR) -> Result<GraphicsCaptureItem> {
    let interop = windows::core::factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()
        .context("failed to obtain IGraphicsCaptureItemInterop factory")?;
    unsafe { interop.CreateForMonitor(hmonitor) }
        .context("IGraphicsCaptureItemInterop::CreateForMonitor failed")
}

fn read_frame_to_cpu(
    device: &ID3D11Device,
    context: &ID3D11DeviceContext,
    frame: &windows::Graphics::Capture::Direct3D11CaptureFrame,
    hdr: bool,
    options: Options,
) -> Result<CapturedFrame> {
    let surface = frame
        .Surface()
        .context("failed to get IDirect3DSurface from captured frame")?;
    let access: IDirect3DDxgiInterfaceAccess = surface
        .cast()
        .context("failed to cast surface to IDirect3DDxgiInterfaceAccess")?;
    let src_tex: ID3D11Texture2D = unsafe { access.GetInterface() }
        .context("failed to unwrap ID3D11Texture2D from WGC frame")?;

    let mut desc = D3D11_TEXTURE2D_DESC::default();
    unsafe { src_tex.GetDesc(&mut desc) };

    let expected_fmt = if hdr {
        DXGI_FORMAT_R16G16B16A16_FLOAT
    } else {
        DXGI_FORMAT_B8G8R8A8_UNORM
    };
    if desc.Format != expected_fmt {
        bail!(
            "unexpected WGC frame pixel format {:?} (expected {:?})",
            desc.Format,
            expected_fmt
        );
    }

    let content_size = frame.ContentSize().ok();
    let width = content_size
        .map(|s| (s.Width.max(1) as u32).min(desc.Width))
        .unwrap_or(desc.Width);
    let height = content_size
        .map(|s| (s.Height.max(1) as u32).min(desc.Height))
        .unwrap_or(desc.Height);
    if width == 0 || height == 0 {
        bail!("WGC frame had zero dimensions ({width}x{height})");
    }

    if let Some(sub) = options.gpu {
        let layout = gpu::Layout::new(width, height, hdr, sub, options.preview);
        let started = Instant::now();
        match gpu::convert(device, context, &src_tex, &layout) {
            Ok(pixels) => {
                tracing::debug!(
                    gpu_ms = started.elapsed().as_millis(),
                    readback_bytes = layout.bytes(),
                    "GPU screenshot conversion"
                );
                return Ok(CapturedFrame {
                    width,
                    height,
                    pixels,
                });
            }
            Err(err) => {
                tracing::warn!(error = %err, "GPU conversion failed, using CPU for this frame")
            }
        }
    }

    let mut staging_desc = desc;
    staging_desc.Usage = D3D11_USAGE_STAGING;
    staging_desc.BindFlags = 0;
    staging_desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
    staging_desc.MiscFlags = 0;

    let mut staging_tex: Option<ID3D11Texture2D> = None;
    unsafe {
        device
            .CreateTexture2D(&staging_desc, None, Some(&mut staging_tex))
            .context("failed to create D3D11 CPU staging texture")?;
    }
    let staging_tex = staging_tex.context("CreateTexture2D returned null staging texture")?;

    unsafe {
        context.CopyResource(&staging_tex, &src_tex);
    }

    let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
    unsafe {
        context
            .Map(&staging_tex, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
            .context("failed to map D3D11 staging texture for CPU read")?;
    }

    struct UnmapGuard<'a> {
        context: &'a ID3D11DeviceContext,
        tex: &'a ID3D11Texture2D,
    }
    impl Drop for UnmapGuard<'_> {
        fn drop(&mut self) {
            unsafe {
                self.context.Unmap(self.tex, 0);
            }
        }
    }
    let _unmap = UnmapGuard {
        context,
        tex: &staging_tex,
    };

    if mapped.pData.is_null() {
        bail!("D3D11 Map returned null data pointer");
    }

    // SAFETY: the live mapping contains at least height rows of the verified
    // format. Content dimensions are clamped to the texture dimensions above.
    let pixels = unsafe {
        if hdr {
            CapturedPixels::Rgb16Float(pack_rows::<u16>(&mapped, width, height)?)
        } else {
            CapturedPixels::Bgr8Srgb(pack_rows::<u8>(&mapped, width, height)?)
        }
    };

    drop(_unmap);
    tracing::debug!(
        frame_bytes = width as usize * height as usize * if hdr { 6 } else { 3 },
        "Packed WGC frame"
    );

    Ok(CapturedFrame {
        width,
        height,
        pixels,
    })
}

/// Read only the visible portion of each mapped row. Never read pitch padding.
/// Safety: mapped must hold height readable rows of width four-channel pixels
/// of type T, aligned for T, and remain mapped for the duration of this call.
unsafe fn pack_rows<T: bytemuck::Pod>(
    mapped: &D3D11_MAPPED_SUBRESOURCE,
    width: u32,
    height: u32,
) -> Result<Vec<T>> {
    let pitch = mapped.RowPitch as usize;
    let width = width as usize;
    let height = height as usize;
    if pitch < width * size_of::<[T; 4]>() || !pitch.is_multiple_of(align_of::<T>()) {
        bail!("invalid staging row pitch {pitch} for width {width}");
    }
    let mut out = Vec::with_capacity(width * height);
    let src = mapped.pData.cast::<u8>();
    for y in 0..height {
        let row = unsafe { std::slice::from_raw_parts(src.add(y * pitch).cast::<[T; 4]>(), width) };
        out.extend(row.iter().map(|&[r, g, b, _]| [r, g, b]));
    }
    Ok(out.into_flattened())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pack_visible_channels_without_alpha_or_padding() {
        fn check<T: bytemuck::Pod + From<u8> + PartialEq + std::fmt::Debug>() {
            let mut data = [
                1, 2, 3, 99, 4, 5, 6, 98, 77, 77, 7, 8, 9, 97, 10, 11, 12, 96,
            ]
            .map(T::from);
            let mut mapped = D3D11_MAPPED_SUBRESOURCE {
                pData: data.as_mut_ptr().cast(),
                RowPitch: (10 * size_of::<T>()) as u32,
                ..Default::default()
            };
            let packed = unsafe { pack_rows::<T>(&mapped, 2, 2) }.unwrap();
            assert_eq!(packed, [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12].map(T::from));
            mapped.RowPitch = (7 * size_of::<T>()) as u32;
            assert!(unsafe { pack_rows::<T>(&mapped, 2, 2) }.is_err());
        }
        check::<u8>();
        check::<u16>();
    }
}
