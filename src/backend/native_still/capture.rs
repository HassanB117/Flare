//! Single-frame Windows Graphics Capture (WGC) grabber with zero idle overhead.
//!
//! Creates a temporary D3D11 device, captures one `R16G16B16A16_FLOAT` (HDR) or
//! `B8G8R8A8_UNORM` (SDR) monitor frame via `Direct3D11CaptureFramePool::CreateFreeThreaded`,
//! copies it into a CPU staging buffer, and tears down all GPU/WGC resources immediately.

use std::sync::mpsc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use windows::Foundation::{IClosable, TypedEventHandler};
use windows::Graphics::Capture::{Direct3D11CaptureFramePool, GraphicsCaptureItem};
use windows::Graphics::DirectX::Direct3D11::IDirect3DDevice;
use windows::Graphics::DirectX::DirectXPixelFormat;
use windows::Win32::Graphics::Direct3D::{
    D3D_DRIVER_TYPE_HARDWARE, D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_11_1,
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

pub enum CapturedPixels {
    /// Tightly packed IEEE 754 binary16 RGBA (`4 * u16` per pixel) in DWM scRGB linear space.
    Rgba16Float(Vec<u16>),
    /// Tightly packed 8-bit sRGB BGRA (`4 * u8` per pixel).
    Bgra8Srgb(Vec<u8>),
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

/// Captures a single frame from `hmonitor` using Windows Graphics Capture.
///
/// Spawns a dedicated fresh OS thread so WinRT MTA initialization (`RO_INIT_MULTITHREADED`)
/// never collides with STA threads in Tokio's blocking pool (e.g. after toast/shell calls).
pub fn capture_monitor_frame(
    hmonitor: HMONITOR,
    hdr: bool,
    capture_cursor: bool,
) -> Result<CapturedFrame> {
    let raw_hmonitor = hmonitor.0 as isize;
    let handle = std::thread::Builder::new()
        .name("flare-wgc-capture".to_string())
        .spawn(move || {
            let mon = HMONITOR(raw_hmonitor as *mut core::ffi::c_void);
            capture_monitor_frame_on_mta_thread(mon, hdr, capture_cursor)
        })
        .context("failed to spawn dedicated WGC capture thread")?;

    match handle.join() {
        Ok(res) => res,
        Err(_) => bail!("WGC capture thread panicked"),
    }
}

fn capture_monitor_frame_on_mta_thread(
    hmonitor: HMONITOR,
    hdr: bool,
    capture_cursor: bool,
) -> Result<CapturedFrame> {
    let started = Instant::now();
    let _winrt = WinRtGuard::init_mta();

    let (d3d_device, d3d_context) = create_d3d11_device()?;
    let winrt_device = create_winrt_d3d_device(&d3d_device)?;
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
        Direct3D11CaptureFramePool::CreateFreeThreaded(&winrt_device, pixel_format, 1, size)
            .context("failed to create WGC free-threaded frame pool")?;

    let session = frame_pool
        .CreateCaptureSession(&item)
        .context("failed to create WGC capture session")?;

    // Best-effort Windows 11 capture session polish (ignored on older Windows builds)
    let _ = session.SetIsBorderRequired(false);
    let _ = session.SetIsCursorCaptureEnabled(capture_cursor);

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
        let capture_result = read_frame_to_cpu(&d3d_device, &d3d_context, &frame, hdr);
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

fn create_d3d11_device() -> Result<(ID3D11Device, ID3D11DeviceContext)> {
    let feature_levels = [D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0];
    let mut device = None;
    let mut context = None;

    unsafe {
        D3D11CreateDevice(
            None,
            D3D_DRIVER_TYPE_HARDWARE,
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

    let row_pitch = mapped.RowPitch as usize;
    let src_ptr = mapped.pData as *const u8;

    let pixels = if hdr {
        let row_bytes = (width as usize) * 8; // 4 x u16 per pixel
        if row_pitch < row_bytes {
            bail!("D3D11 staging RowPitch ({row_pitch}) smaller than row size ({row_bytes})");
        }
        let mut out = vec![0u16; (width as usize) * (height as usize) * 4];
        unsafe {
            for y in 0..(height as usize) {
                let src_row = src_ptr.add(y * row_pitch);
                let dst_row = out.as_mut_ptr().add(y * (width as usize) * 4) as *mut u8;
                std::ptr::copy_nonoverlapping(src_row, dst_row, row_bytes);
            }
        }
        CapturedPixels::Rgba16Float(out)
    } else {
        let row_bytes = (width as usize) * 4; // 4 x u8 per pixel
        if row_pitch < row_bytes {
            bail!("D3D11 staging RowPitch ({row_pitch}) smaller than row size ({row_bytes})");
        }
        let mut out = vec![0u8; (width as usize) * (height as usize) * 4];
        unsafe {
            for y in 0..(height as usize) {
                let src_row = src_ptr.add(y * row_pitch);
                let dst_row = out.as_mut_ptr().add(y * row_bytes);
                std::ptr::copy_nonoverlapping(src_row, dst_row, row_bytes);
            }
        }
        CapturedPixels::Bgra8Srgb(out)
    };

    drop(_unmap);

    Ok(CapturedFrame {
        width,
        height,
        pixels,
    })
}
