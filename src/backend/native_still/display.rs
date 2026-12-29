//! Win32 DisplayConfig (CCD) query for per-monitor HDR / Advanced Color state.

use std::mem::size_of;

use serde::{Deserialize, Serialize};
use tracing::{debug, warn};
use windows::Win32::Devices::Display::{
    DISPLAYCONFIG_DEVICE_INFO_GET_ADVANCED_COLOR_INFO, DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME,
    DISPLAYCONFIG_DEVICE_INFO_GET_TARGET_NAME, DISPLAYCONFIG_DEVICE_INFO_HEADER,
    DISPLAYCONFIG_DEVICE_INFO_TYPE, DISPLAYCONFIG_GET_ADVANCED_COLOR_INFO, DISPLAYCONFIG_MODE_INFO,
    DISPLAYCONFIG_PATH_INFO, DISPLAYCONFIG_SOURCE_DEVICE_NAME, DISPLAYCONFIG_TARGET_DEVICE_NAME,
    DisplayConfigGetDeviceInfo, GetDisplayConfigBufferSizes, QDC_ONLY_ACTIVE_PATHS,
    QueryDisplayConfig,
};

const DISPLAYCONFIG_DEVICE_INFO_GET_ADVANCED_COLOR_INFO_2_TYPE: i32 = 15;
const DISPLAYCONFIG_ADVANCED_COLOR_MODE_HDR: u32 = 2;

/// Win32 SDK 26100+ `DISPLAYCONFIG_GET_ADVANCED_COLOR_INFO_2` layout (`wingdi.h`).
#[repr(C)]
#[derive(Default)]
struct DisplayConfigGetAdvancedColorInfo2 {
    header: DISPLAYCONFIG_DEVICE_INFO_HEADER,
    value: u32,
    color_encoding: u32,
    bits_per_color_channel: u32,
    active_color_mode: u32,
}
use windows::Win32::Foundation::{ERROR_INSUFFICIENT_BUFFER, ERROR_SUCCESS, HWND};
use windows::Win32::Graphics::Gdi::{
    DEVMODEW, ENUM_CURRENT_SETTINGS, EnumDisplaySettingsW, GetMonitorInfoW, HMONITOR,
    MONITOR_DEFAULTTOPRIMARY, MONITORINFOEXW, MonitorFromWindow,
};

#[derive(Debug, Clone)]
pub struct TargetMonitor {
    pub hmonitor: HMONITOR,
    pub color_state_known: bool,
    pub device_name: String,
    pub hdr_enabled: bool,
    pub bits_per_channel: u32,
    pub raw_color_flags: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DisplayColorSummary {
    pub width: u32,
    pub height: u32,
    pub hdr_enabled: bool,
    pub bits_per_channel: u32,
}

impl DisplayColorSummary {
    pub fn tray_label(&self) -> String {
        let mode = if self.hdr_enabled {
            format!("HDR ({}-bit)", self.bits_per_channel.max(10))
        } else {
            "SDR".to_string()
        };
        format!("Display: {}x{} · {mode}", self.width, self.height)
    }
}

/// Queries the primary monitor's current physical resolution and live HDR/SDR state.
pub fn query_primary_display_summary() -> DisplayColorSummary {
    let target = query_target_monitor(0);
    let (width, height) = unsafe {
        let mut dev = DEVMODEW {
            dmSize: size_of::<DEVMODEW>() as u16,
            ..Default::default()
        };
        if EnumDisplaySettingsW(None, ENUM_CURRENT_SETTINGS, &mut dev).as_bool()
            && dev.dmPelsWidth > 0
            && dev.dmPelsHeight > 0
        {
            (dev.dmPelsWidth, dev.dmPelsHeight)
        } else {
            (1920, 1080)
        }
    };

    DisplayColorSummary {
        width,
        height,
        hdr_enabled: target.hdr_enabled,
        bits_per_channel: target.bits_per_channel,
    }
}

/// Resolves the monitor hosting `foreground_hwnd` (or the primary monitor if null/invalid)
/// and queries its live HDR / Advanced Color state via Win32 DisplayConfig.
pub fn query_target_monitor(foreground_hwnd: isize) -> TargetMonitor {
    unsafe {
        let hwnd = HWND(foreground_hwnd as *mut core::ffi::c_void);
        let hmonitor = MonitorFromWindow(hwnd, MONITOR_DEFAULTTOPRIMARY);
        let device_name = get_monitor_device_name(hmonitor).unwrap_or_default();

        let state = query_monitor_hdr_state(&device_name);
        let color_state_known = state.is_ok() && !device_name.is_empty();
        let (hdr_enabled, bits_per_channel, raw_color_flags) = state.unwrap_or_else(|err| {
            warn!(
                monitor = %device_name,
                error = %err,
                "DisplayConfig HDR query failed; defaulting to SDR capture"
            );
            (false, 8, 0)
        });

        debug!(
            monitor = %device_name,
            hdr_enabled,
            bits_per_channel,
            raw_color_flags = format_args!("{raw_color_flags:#x}"),
            "Resolved target monitor color state"
        );

        TargetMonitor {
            hmonitor,
            color_state_known,
            device_name,
            hdr_enabled,
            bits_per_channel,
            raw_color_flags,
        }
    }
}

/// Queries active DisplayConfig paths with Microsoft-recommended retry on
/// `ERROR_INSUFFICIENT_BUFFER` (guards against topology races during `WM_DISPLAYCHANGE`).
unsafe fn query_active_display_paths() -> Result<Vec<DISPLAYCONFIG_PATH_INFO>, String> {
    for _ in 0..4 {
        let mut path_count = 0u32;
        let mut mode_count = 0u32;
        let status = unsafe {
            GetDisplayConfigBufferSizes(QDC_ONLY_ACTIVE_PATHS, &mut path_count, &mut mode_count)
        };
        if status != ERROR_SUCCESS {
            return Err(format!("GetDisplayConfigBufferSizes failed ({status:?})"));
        }

        let mut paths = vec![DISPLAYCONFIG_PATH_INFO::default(); path_count as usize];
        let mut modes = vec![DISPLAYCONFIG_MODE_INFO::default(); mode_count as usize];

        let status = unsafe {
            QueryDisplayConfig(
                QDC_ONLY_ACTIVE_PATHS,
                &mut path_count,
                paths.as_mut_ptr(),
                &mut mode_count,
                modes.as_mut_ptr(),
                None,
            )
        };
        if status == ERROR_INSUFFICIENT_BUFFER {
            continue;
        }
        if status != ERROR_SUCCESS {
            return Err(format!("QueryDisplayConfig failed ({status:?})"));
        }

        paths.truncate(path_count as usize);
        return Ok(paths);
    }

    Err("QueryDisplayConfig repeatedly returned ERROR_INSUFFICIENT_BUFFER".to_string())
}

/// Resolves the primary monitor's Windows DisplayConfig device interface path
/// (e.g. `\\?\DISPLAY#...#{e6f07b5f-ee97-4a90-b076-33f57bf4eaa7}`), which OBS Studio 31+
/// requires in `monitor_capture.settings.monitor_id` to capture WGC frames instead of black.
pub fn query_primary_monitor_device_path() -> Option<String> {
    unsafe {
        let hmonitor = MonitorFromWindow(HWND(core::ptr::null_mut()), MONITOR_DEFAULTTOPRIMARY);
        let target_gdi_name = get_monitor_device_name(hmonitor).unwrap_or_default();
        let paths = query_active_display_paths().ok()?;

        for path in &paths {
            let mut source_name = DISPLAYCONFIG_SOURCE_DEVICE_NAME::default();
            source_name.header.r#type = DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME;
            source_name.header.size = size_of::<DISPLAYCONFIG_SOURCE_DEVICE_NAME>() as u32;
            source_name.header.adapterId = path.sourceInfo.adapterId;
            source_name.header.id = path.sourceInfo.id;

            if DisplayConfigGetDeviceInfo(&mut source_name.header) != ERROR_SUCCESS.0 as i32 {
                continue;
            }

            let slen = source_name
                .viewGdiDeviceName
                .iter()
                .position(|&c| c == 0)
                .unwrap_or(source_name.viewGdiDeviceName.len());
            let gdi_name = String::from_utf16_lossy(&source_name.viewGdiDeviceName[..slen]);

            if !target_gdi_name.is_empty() && !gdi_name.eq_ignore_ascii_case(&target_gdi_name) {
                continue;
            }

            let mut target_name = DISPLAYCONFIG_TARGET_DEVICE_NAME::default();
            target_name.header.r#type = DISPLAYCONFIG_DEVICE_INFO_GET_TARGET_NAME;
            target_name.header.size = size_of::<DISPLAYCONFIG_TARGET_DEVICE_NAME>() as u32;
            target_name.header.adapterId = path.targetInfo.adapterId;
            target_name.header.id = path.targetInfo.id;

            if DisplayConfigGetDeviceInfo(&mut target_name.header) == ERROR_SUCCESS.0 as i32 {
                let dlen = target_name
                    .monitorDevicePath
                    .iter()
                    .position(|&c| c == 0)
                    .unwrap_or(target_name.monitorDevicePath.len());
                let device_path = String::from_utf16_lossy(&target_name.monitorDevicePath[..dlen]);
                if !device_path.is_empty() {
                    return Some(device_path);
                }
            }
        }
        None
    }
}

unsafe fn get_monitor_device_name(hmonitor: HMONITOR) -> Option<String> {
    let mut info = MONITORINFOEXW::default();
    info.monitorInfo.cbSize = size_of::<MONITORINFOEXW>() as u32;
    let ok = unsafe { GetMonitorInfoW(hmonitor, &mut info.monitorInfo as *mut _) };
    if !ok.as_bool() {
        return None;
    }
    let len = info
        .szDevice
        .iter()
        .position(|&c| c == 0)
        .unwrap_or(info.szDevice.len());
    Some(String::from_utf16_lossy(&info.szDevice[..len]))
}

/// Queries active DisplayConfig paths to find the matching GDI monitor name and inspect its
/// Advanced Color (HDR) state. Prefers Windows 11 24H2+ `GET_ADVANCED_COLOR_INFO_2` to cleanly
/// distinguish HDR from SDR Auto Color Management (WCG/ACM), falling back to v1 on older builds.
unsafe fn query_monitor_hdr_state(target_gdi_name: &str) -> Result<(bool, u32, u32), String> {
    let paths = unsafe { query_active_display_paths() }?;

    for path in &paths {
        let mut source_name = DISPLAYCONFIG_SOURCE_DEVICE_NAME::default();
        source_name.header.r#type = DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME;
        source_name.header.size = size_of::<DISPLAYCONFIG_SOURCE_DEVICE_NAME>() as u32;
        source_name.header.adapterId = path.sourceInfo.adapterId;
        source_name.header.id = path.sourceInfo.id;

        if unsafe { DisplayConfigGetDeviceInfo(&mut source_name.header) } != ERROR_SUCCESS.0 as i32
        {
            continue;
        }

        let len = source_name
            .viewGdiDeviceName
            .iter()
            .position(|&c| c == 0)
            .unwrap_or(source_name.viewGdiDeviceName.len());
        let gdi_name = String::from_utf16_lossy(&source_name.viewGdiDeviceName[..len]);

        if !target_gdi_name.is_empty() && !gdi_name.eq_ignore_ascii_case(target_gdi_name) {
            continue;
        }

        // Prefer Windows 11 24H2+ v2 API which unambiguously separates SDR / WCG (ACM) / HDR.
        let mut color_info2 = DisplayConfigGetAdvancedColorInfo2::default();
        color_info2.header.r#type = DISPLAYCONFIG_DEVICE_INFO_TYPE(
            DISPLAYCONFIG_DEVICE_INFO_GET_ADVANCED_COLOR_INFO_2_TYPE,
        );
        color_info2.header.size = size_of::<DisplayConfigGetAdvancedColorInfo2>() as u32;
        color_info2.header.adapterId = path.targetInfo.adapterId;
        color_info2.header.id = path.targetInfo.id;

        if unsafe { DisplayConfigGetDeviceInfo(&mut color_info2.header) } == ERROR_SUCCESS.0 as i32
        {
            let hdr_active = color_info2.active_color_mode == DISPLAYCONFIG_ADVANCED_COLOR_MODE_HDR;
            return Ok((
                hdr_active,
                color_info2.bits_per_color_channel,
                color_info2.value,
            ));
        }

        let mut color_info = DISPLAYCONFIG_GET_ADVANCED_COLOR_INFO::default();
        color_info.header.r#type = DISPLAYCONFIG_DEVICE_INFO_GET_ADVANCED_COLOR_INFO;
        color_info.header.size = size_of::<DISPLAYCONFIG_GET_ADVANCED_COLOR_INFO>() as u32;
        color_info.header.adapterId = path.targetInfo.adapterId;
        color_info.header.id = path.targetInfo.id;

        if unsafe { DisplayConfigGetDeviceInfo(&mut color_info.header) } == ERROR_SUCCESS.0 as i32 {
            // Bit 0: advancedColorSupported, Bit 1: advancedColorEnabled (HDR),
            // Bit 2: wideColorEnforced (Windows 11 ACM on SDR), Bit 3: advancedColorForceDisabled
            let flags = unsafe { color_info.Anonymous.value };
            let advanced_color_enabled = (flags & 0x02) != 0;
            let wide_color_enforced = (flags & 0x04) != 0;
            // True HDR is active when advancedColorEnabled is set without SDR ACM-only wideColorEnforced.
            let hdr_active = advanced_color_enabled && !wide_color_enforced;
            return Ok((hdr_active, color_info.bitsPerColorChannel, flags));
        }
    }

    Err(format!(
        "No display color information for {target_gdi_name}"
    ))
}
