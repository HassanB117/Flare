//! Windows per-user auto-start via `HKCU\Software\Microsoft\Windows\CurrentVersion\Run`.
//! Requires zero administrator privileges or UAC prompts.

use std::env;

use anyhow::{Context, Result};
use windows::Win32::Foundation::ERROR_SUCCESS;
use windows::Win32::System::Registry::{
    HKEY, HKEY_CURRENT_USER, KEY_QUERY_VALUE, KEY_SET_VALUE, REG_SZ, RegCloseKey, RegDeleteValueW,
    RegOpenKeyExW, RegQueryValueExW, RegSetValueExW,
};
use windows::core::PCWSTR;

const RUN_SUBKEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
const VALUE_NAME: &str = "Flare";

fn to_wide_null(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Returns `true` if Flare is currently registered to start automatically with Windows.
pub fn is_enabled() -> bool {
    let subkey = to_wide_null(RUN_SUBKEY);
    let value_name = to_wide_null(VALUE_NAME);
    let mut hkey = HKEY::default();

    let opened = unsafe {
        RegOpenKeyExW(
            HKEY_CURRENT_USER,
            PCWSTR(subkey.as_ptr()),
            Some(0),
            KEY_QUERY_VALUE,
            &mut hkey,
        )
    };
    if opened != ERROR_SUCCESS {
        return false;
    }

    let mut data_size = 0u32;
    let queried = unsafe {
        RegQueryValueExW(
            hkey,
            PCWSTR(value_name.as_ptr()),
            None,
            None,
            None,
            Some(&mut data_size),
        )
    };
    let _ = unsafe { RegCloseKey(hkey) };

    queried == ERROR_SUCCESS && data_size > 2
}

/// Enables or disables starting Flare automatically on Windows login for the current user.
pub fn set_enabled(enable: bool) -> Result<()> {
    let subkey = to_wide_null(RUN_SUBKEY);
    let value_name = to_wide_null(VALUE_NAME);
    let mut hkey = HKEY::default();

    let opened = unsafe {
        RegOpenKeyExW(
            HKEY_CURRENT_USER,
            PCWSTR(subkey.as_ptr()),
            Some(0),
            KEY_SET_VALUE,
            &mut hkey,
        )
    };
    if opened != ERROR_SUCCESS {
        anyhow::bail!("failed to open HKCU Run registry key ({opened:?})");
    }

    let result = if enable {
        let exe = env::current_exe().context("failed to resolve current Flare executable path")?;
        let quoted = format!("\"{}\"", exe.display());
        let wide = to_wide_null(&quoted);
        let bytes = unsafe {
            std::slice::from_raw_parts(wide.as_ptr() as *const u8, wide.len() * size_of::<u16>())
        };
        let status = unsafe {
            RegSetValueExW(
                hkey,
                PCWSTR(value_name.as_ptr()),
                Some(0),
                REG_SZ,
                Some(bytes),
            )
        };
        if status != ERROR_SUCCESS {
            Err(anyhow::anyhow!(
                "failed to write Start with Windows registry entry ({status:?})"
            ))
        } else {
            Ok(())
        }
    } else {
        let status = unsafe { RegDeleteValueW(hkey, PCWSTR(value_name.as_ptr())) };
        // Deleting a value that is already absent is idempotent
        if status == ERROR_SUCCESS || status == windows::Win32::Foundation::ERROR_FILE_NOT_FOUND {
            Ok(())
        } else {
            Err(anyhow::anyhow!(
                "failed to remove Start with Windows registry entry ({status:?})"
            ))
        }
    };

    let _ = unsafe { RegCloseKey(hkey) };
    result
}
