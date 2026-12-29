//! Install the audio plugin from one-click OBS setup.
use std::{
    env, fs,
    io::Cursor,
    mem,
    os::windows::ffi::OsStrExt,
    path::{Path, PathBuf},
    ptr,
};

use anyhow::{Context, Result, ensure};
use sha2::{Digest, Sha256};
use windows::{
    Win32::Storage::FileSystem::{
        GetFileVersionInfoSizeW, GetFileVersionInfoW, VS_FIXEDFILEINFO, VerQueryValueW,
    },
    core::{PCWSTR, w},
};

pub const LABEL: &str = "win-capture-audio 2.4.0 or later";
const DLL: &str = "win-capture-audio.dll";
const RELEASE: &str = "https://github.com/Ayrton09/win-capture-audio/releases/download/2.4.0/win-capture-audio-2.4.0.zip";
const ZIP_SHA256: &str = "08f3b38206046cb010ddaa25662fcc35ff6fcb1970fbadd19e7c434e8d276c7e";
const DLL_SHA256: &str = "39e361fe8fc8cd72bb4eecd473df793d24e65096c8e6845c50b311c0e0f72fde";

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

fn download() -> Result<Vec<u8>> {
    use windows::{
        Foundation::Uri,
        Storage::Streams::DataReader,
        Web::Http::{
            Filters::{HttpBaseProtocolFilter, HttpCookieUsageBehavior},
            HttpClient,
        },
        Win32::System::WinRT::{RO_INIT_MULTITHREADED, RoInitialize, RoUninitialize},
        core::HSTRING,
    };
    struct Apartment;
    impl Drop for Apartment {
        fn drop(&mut self) {
            unsafe { RoUninitialize() };
        }
    }
    unsafe {
        RoInitialize(RO_INIT_MULTITHREADED)?;
    }
    let _apartment = Apartment;
    let filter = HttpBaseProtocolFilter::new()?;
    filter.SetAllowUI(false)?;
    filter.SetCookieUsageBehavior(HttpCookieUsageBehavior::NoCookies)?;
    let client = HttpClient::Create(&filter)?;
    let uri = Uri::CreateUri(&HSTRING::from(RELEASE))?;
    let buffer = client.GetBufferAsync(&uri)?.join()?;
    ensure!(
        buffer.Length()? == 374_041,
        "Unexpected audio plugin download size"
    );
    let mut bytes = vec![0; buffer.Length()? as usize];
    DataReader::FromBuffer(&buffer)?.ReadBytes(&mut bytes)?;
    Ok(bytes)
}

fn verify_module(path: &Path) -> Result<()> {
    ensure!(
        format!("{:x}", Sha256::digest(fs::read(path)?)) == DLL_SHA256,
        "Unexpected win-capture-audio 2.4.0 module"
    );
    Ok(())
}

fn install_archive(bytes: &[u8], destination: &Path) -> Result<()> {
    ensure!(
        format!("{:x}", Sha256::digest(bytes)) == ZIP_SHA256,
        "Audio plugin ZIP failed checksum verification"
    );
    let parent = destination.parent().context("Missing OBS plugin folder")?;
    fs::create_dir_all(parent)?;
    let stage = tempfile::Builder::new()
        .prefix(".flare-")
        .tempdir_in(parent)?;
    let mut archive = zip::ZipArchive::new(Cursor::new(bytes))?;
    // Only the two OBS module locations and flat locale files are valid.
    // No archive-supplied links, attributes or executable helpers are installed.
    for i in 0..archive.len() {
        let mut entry = archive.by_index(i)?;
        if entry.is_dir() {
            continue;
        }
        let name = entry.name()?;
        let relative = name
            .strip_prefix("win-capture-audio/")
            .context("Unexpected plugin root")?;
        let locale = relative
            .strip_prefix("data/locale/")
            .and_then(|s| s.strip_suffix(".ini"))
            .is_some_and(|s| {
                !s.is_empty() && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
            });
        ensure!(
            entry.is_file()
                && (locale || matches!(relative, DLL | "bin/64bit/win-capture-audio.dll")),
            "Unexpected audio plugin file"
        );
        let path = stage.path().join(relative);
        fs::create_dir_all(path.parent().context("Missing directory")?)?;
        let mut output = fs::File::create_new(path)?;
        std::io::copy(&mut entry, &mut output)?;
    }
    for dll in [
        stage.path().join(DLL),
        stage.path().join("bin/64bit").join(DLL),
    ] {
        verify_module(&dll)?;
    }
    // Publish the verified directory in one rename on the same volume.
    fs::rename(stage.path(), destination)?;
    Ok(())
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
    let bytes = download().context("Could not download win-capture-audio 2.4.0 from GitHub")?;
    let destination = plugin_dir()?;
    install_archive(&bytes, &destination).with_context(|| format!(
        "Could not install win-capture-audio in {}. For restricted folders, use the official plugin installer and retry setup.", destination.display()))?;
    ensure!(
        ready(obs_exe)?,
        "OBS audio plugin installation could not be verified."
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reject_untrusted_archive_before_writing() {
        let dir = tempfile::tempdir().unwrap();
        let destination = dir.path().join("win-capture-audio");
        assert!(install_archive(b"untrusted", &destination).is_err());
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 0);
    }

    #[test]
    #[ignore = "downloads the official release and verifies an isolated installation"]
    fn verify_release_install() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let destination = dir.path().join("win-capture-audio");
        let bytes = download()?;
        install_archive(&bytes, &destination)?;
        assert_eq!(dll_version(&destination.join(DLL)), Some((2, 4, 0)));
        assert!(install_archive(&bytes, &destination).is_err());
        verify_module(&destination.join(DLL))?;
        Ok(())
    }
}
