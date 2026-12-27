//! Reversible per-user Xbox Game Bar Share-button & capture override (`HKCU`, zero admin/UAC).
//!
//! Disables Windows Xbox Game Bar's built-in capture & controller overlay shortcut so pressing
//! the Xbox Series X|S controller Share button triggers ONLY Flare without duplicate Game Bar
//! screenshots, recordings, or overlay popups. Restorable in one click anytime.

use std::mem::size_of;

use anyhow::Result;
use tracing::{debug, info};
use windows::Win32::Foundation::{CloseHandle, ERROR_SUCCESS, LPARAM, WPARAM};
use windows::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS,
};
use windows::Win32::System::Registry::{
    HKEY, HKEY_CURRENT_USER, KEY_QUERY_VALUE, KEY_SET_VALUE, REG_DWORD, REG_OPTION_NON_VOLATILE,
    RegCloseKey, RegCreateKeyExW, RegOpenKeyExW, RegQueryValueExW, RegSetValueExW,
};
use windows::Win32::System::Threading::{OpenProcess, PROCESS_TERMINATE, TerminateProcess};
use windows::Win32::UI::WindowsAndMessaging::{
    HWND_BROADCAST, SMTO_ABORTIFHUNG, SendMessageTimeoutW, WM_SETTINGCHANGE,
};
use windows::core::PCWSTR;

const KEY_GAMEDVR: &str = r"Software\Microsoft\Windows\CurrentVersion\GameDVR";
const KEY_GAME_CONFIG: &str = r"System\GameConfigStore";
const KEY_GAMEBAR: &str = r"Software\Microsoft\GameBar";

const GAMEBAR_PROCS: &[&str] = &["gamebar.exe", "gamebarftserver.exe", "bcastdvr.exe"];

fn to_wide_null(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn read_hkcu_dword(subkey: &str, value_name: &str) -> Option<u32> {
    let subkey_w = to_wide_null(subkey);
    let name_w = to_wide_null(value_name);
    let mut hkey = HKEY::default();

    let opened = unsafe {
        RegOpenKeyExW(
            HKEY_CURRENT_USER,
            PCWSTR(subkey_w.as_ptr()),
            Some(0),
            KEY_QUERY_VALUE,
            &mut hkey,
        )
    };
    if opened != ERROR_SUCCESS {
        return None;
    }

    let mut val = 0u32;
    let mut size = size_of::<u32>() as u32;
    let status = unsafe {
        RegQueryValueExW(
            hkey,
            PCWSTR(name_w.as_ptr()),
            None,
            None,
            Some((&mut val as *mut u32).cast()),
            Some(&mut size),
        )
    };
    let _ = unsafe { RegCloseKey(hkey) };

    if status == ERROR_SUCCESS {
        Some(val)
    } else {
        None
    }
}

fn write_hkcu_dword(subkey: &str, value_name: &str, value: u32) -> Result<()> {
    let subkey_w = to_wide_null(subkey);
    let name_w = to_wide_null(value_name);
    let mut hkey = HKEY::default();

    let status = unsafe {
        RegCreateKeyExW(
            HKEY_CURRENT_USER,
            PCWSTR(subkey_w.as_ptr()),
            Some(0),
            PCWSTR::null(),
            REG_OPTION_NON_VOLATILE,
            KEY_SET_VALUE,
            None,
            &mut hkey,
            None,
        )
    };
    if status != ERROR_SUCCESS {
        anyhow::bail!("failed to open/create HKCU\\{subkey} ({status:?})");
    }

    let bytes = value.to_le_bytes();
    let write_status = unsafe {
        RegSetValueExW(
            hkey,
            PCWSTR(name_w.as_ptr()),
            Some(0),
            REG_DWORD,
            Some(&bytes),
        )
    };
    let _ = unsafe { RegCloseKey(hkey) };

    if write_status != ERROR_SUCCESS {
        anyhow::bail!("failed to write HKCU\\{subkey}\\{value_name} ({write_status:?})");
    }
    Ok(())
}

/// Returns `true` when Windows Xbox Game Bar captures and controller shortcut are suppressed.
pub fn is_overridden() -> bool {
    let app_capture = read_hkcu_dword(KEY_GAMEDVR, "AppCaptureEnabled");
    let gamedvr = read_hkcu_dword(KEY_GAME_CONFIG, "GameDVR_Enabled");
    let nexus = read_hkcu_dword(KEY_GAMEBAR, "UseNexusForGameBarEnabled");
    app_capture == Some(0) && gamedvr == Some(0) && nexus == Some(0)
}

/// Applies the reversible `HKCU` Xbox Game Bar override and stops active Game Bar capture
/// processes so the Xbox Share button routes exclusively to Flare immediately.
pub fn apply_override() -> Result<()> {
    write_hkcu_dword(KEY_GAMEDVR, "AppCaptureEnabled", 0)?;
    write_hkcu_dword(KEY_GAMEDVR, "HistoricalCaptureEnabled", 0)?;
    write_hkcu_dword(KEY_GAME_CONFIG, "GameDVR_Enabled", 0)?;
    write_hkcu_dword(KEY_GAMEBAR, "UseNexusForGameBarEnabled", 0)?;

    broadcast_setting_change();
    let stopped = stop_running_gamebar_processes();
    info!(
        stopped_processes = stopped,
        "Applied Xbox Game Bar override (Share button now routes exclusively to Flare)"
    );
    Ok(())
}

/// Restores Windows Xbox Game Bar capture and controller defaults (`HKCU`).
pub fn restore_defaults() -> Result<()> {
    write_hkcu_dword(KEY_GAMEDVR, "AppCaptureEnabled", 1)?;
    write_hkcu_dword(KEY_GAME_CONFIG, "GameDVR_Enabled", 1)?;
    write_hkcu_dword(KEY_GAMEBAR, "UseNexusForGameBarEnabled", 1)?;

    broadcast_setting_change();
    info!("Restored Windows Xbox Game Bar defaults");
    Ok(())
}

fn broadcast_setting_change() {
    let area = to_wide_null("GameBar");
    unsafe {
        let mut _result = 0usize;
        let _ = SendMessageTimeoutW(
            HWND_BROADCAST,
            WM_SETTINGCHANGE,
            WPARAM(0),
            LPARAM(area.as_ptr() as isize),
            SMTO_ABORTIFHUNG,
            500,
            Some(&mut _result),
        );
    }
}

fn stop_running_gamebar_processes() -> usize {
    let mut stopped = 0usize;
    unsafe {
        let Ok(snapshot) = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) else {
            return 0;
        };
        let mut entry = PROCESSENTRY32W {
            dwSize: size_of::<PROCESSENTRY32W>() as u32,
            ..Default::default()
        };

        if Process32FirstW(snapshot, &mut entry).is_ok() {
            loop {
                let len = entry
                    .szExeFile
                    .iter()
                    .position(|&c| c == 0)
                    .unwrap_or(entry.szExeFile.len());
                let name = String::from_utf16_lossy(&entry.szExeFile[..len]).to_ascii_lowercase();

                if GAMEBAR_PROCS.iter().any(|&target| target == name)
                    && let Ok(proc_handle) =
                        OpenProcess(PROCESS_TERMINATE, false, entry.th32ProcessID)
                {
                    if TerminateProcess(proc_handle, 0).is_ok() {
                        debug!(process = %name, pid = entry.th32ProcessID, "Stopped Game Bar process");
                        stopped += 1;
                    }
                    let _ = CloseHandle(proc_handle);
                }

                if Process32NextW(snapshot, &mut entry).is_err() {
                    break;
                }
            }
        }
        let _ = CloseHandle(snapshot);
    }
    stopped
}
