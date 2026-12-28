//! Install the audio plugin from one-click OBS setup.
use std::{
    env, mem,
    os::windows::{ffi::OsStrExt, process::CommandExt},
    path::{Path, PathBuf},
    process::{Command, Output},
    ptr,
};

use anyhow::{Context, Result, bail, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};
use windows::{
    Win32::Storage::FileSystem::{
        GetFileVersionInfoSizeW, GetFileVersionInfoW, VS_FIXEDFILEINFO, VerQueryValueW,
    },
    core::{PCWSTR, w},
};

pub const LABEL: &str = "win-capture-audio 2.4.0 or later";
const DLL: &str = "win-capture-audio.dll";
const SCRIPT: &str = include_str!("../../scripts/install-audio-plugin.ps1");

fn plugin_dir() -> Result<PathBuf> {
    Ok(
        PathBuf::from(env::var_os("ProgramData").context("Windows ProgramData is unavailable")?)
            .join("obs-studio")
            .join("plugins")
            .join("win-capture-audio"),
    )
}

fn dll_version(path: &Path) -> Option<(u32, u32, u32)> {
    let path: Vec<_> = path.as_os_str().encode_wide().chain(Some(0)).collect();
    let path = PCWSTR(path.as_ptr());
    unsafe {
        let size = GetFileVersionInfoSizeW(path, None);
        if size == 0 {
            return None;
        }
        let mut data = vec![0u32; (size as usize).div_ceil(4)];
        GetFileVersionInfoW(path, None, size, data.as_mut_ptr().cast()).ok()?;
        let mut info = ptr::null_mut();
        let mut len = 0;
        if !VerQueryValueW(data.as_ptr().cast(), w!("\\"), &mut info, &mut len).as_bool()
            || info.is_null()
            || len < mem::size_of::<VS_FIXEDFILEINFO>() as u32
        {
            return None;
        }
        let version = info.cast::<VS_FIXEDFILEINFO>().read_unaligned();
        Some((
            version.dwFileVersionMS >> 16,
            version.dwFileVersionMS & 0xffff,
            version.dwFileVersionLS >> 16,
        ))
    }
}

fn existing_plugin(obs_exe: &Path) -> Result<Option<PathBuf>> {
    if let Some(root) = obs_exe.ancestors().nth(3) {
        // Older OBS builds may load an in-tree module before the shared plugin.
        for relative in [
            Path::new("obs-plugins").join("64bit").join(DLL),
            Path::new("plugins")
                .join("win-capture-audio")
                .join("bin")
                .join("64bit")
                .join(DLL),
        ] {
            let dll = root.join(relative);
            if dll.try_exists()? {
                return Ok(Some(dll));
            }
        }
    }
    let dir = plugin_dir()?;
    if dir.try_exists()? {
        let nested = dir.join("bin").join("64bit").join(DLL);
        return Ok(Some(if nested.try_exists()? {
            nested
        } else {
            dir.join(DLL)
        }));
    }
    Ok(None)
}

pub fn ready(obs_exe: &Path) -> Result<bool> {
    Ok(existing_plugin(obs_exe)?
        .and_then(|dll| dll_version(&dll))
        .is_some_and(|version| version >= (2, 4, 0)))
}

fn powershell(script: &str) -> Result<Output> {
    let executable =
        PathBuf::from(env::var_os("SystemRoot").context("Windows SystemRoot is unavailable")?)
            .join("System32")
            .join("WindowsPowerShell")
            .join("v1.0")
            .join("powershell.exe");
    let bytes: Vec<_> = script.encode_utf16().flat_map(u16::to_le_bytes).collect();
    Command::new(executable)
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-EncodedCommand",
            &STANDARD.encode(bytes),
        ])
        .creation_flags(0x08000000) // CREATE_NO_WINDOW
        .output()
        .context("could not start the audio plugin installer")
}

pub fn install(obs_exe: &Path) -> Result<()> {
    if let Some(dll) = existing_plugin(obs_exe)? {
        ensure!(
            dll_version(&dll).is_some_and(|version| version >= (2, 4, 0)),
            "Update the existing OBS audio plugin at {} to win-capture-audio 2.4.0 or later, then run setup again.",
            dll.display()
        );
        return Ok(());
    }

    let mut output = powershell(SCRIPT)?;
    if output.status.code() == Some(5) {
        let bytes: Vec<_> = SCRIPT.encode_utf16().flat_map(u16::to_le_bytes).collect();
        let encoded = STANDARD.encode(bytes);
        output = powershell(&format!(
            "$ErrorActionPreference = 'Stop'\n\
             $process = Start-Process -FilePath (Join-Path $PSHOME 'powershell.exe') `\n\
             -ArgumentList '-NoProfile','-NonInteractive','-EncodedCommand','{encoded}' `\n\
             -WindowStyle Hidden -Verb RunAs -Wait -PassThru\n\
             exit $process.ExitCode"
        ))?;
    }
    if !output.status.success() {
        let detail = String::from_utf8_lossy(&output.stdout);
        let detail = detail.trim();
        let detail = if detail.is_empty() {
            "Check your internet connection and approve the Windows administrator prompt if shown."
        } else {
            detail
        };
        bail!("Could not install win-capture-audio. {detail}");
    }
    ensure!(
        ready(obs_exe)?,
        "OBS audio plugin installation could not be verified."
    );
    Ok(())
}
