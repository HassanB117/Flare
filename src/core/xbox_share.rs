//! Zero-polling Xbox Series X|S controller **Share** button listener for Windows 11.
//!
//! Uses a dual event-driven architecture (0.00% idle CPU):
//! 1. **Microsoft `GameInput.dll` (`RegisterSystemButtonCallback`)**: handles USB-C, Xbox
//!    Wireless Adapter (`xboxgip.sys`), Bluetooth, and certified third-party Xbox controllers.
//! 2. **Win32 Raw Input (`WM_INPUT` + `RIDEV_INPUTSINK`)**: listens on HID Consumer Control
//!    (`UsagePage 0x0C, Usage 0x01`) for `Usage 0xB2` (Record — Xbox Share over Bluetooth HID)
//!    as an automatic companion/fallback.
//!
//! Both sources feed into a single deduplicated `ShareButtonTracker` so pressing Share once
//! always produces exactly one press and one release edge.

use std::cell::RefCell;
use std::collections::HashMap;
use std::ffi::c_void;
use std::mem::size_of;
use std::sync::Mutex;
use std::sync::OnceLock;

use serde::{Deserialize, Serialize};
use tracing::{debug, info, warn};
use windows::Win32::Devices::HumanInterfaceDevice::{
    HIDP_CAPS, HIDP_STATUS_SUCCESS, HidP_GetCaps, HidP_GetUsages, HidP_Input, PHIDP_PREPARSED_DATA,
};
use windows::Win32::Foundation::{FreeLibrary, HMODULE, HWND, LPARAM};
use windows::Win32::System::LibraryLoader::{
    GetProcAddress, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW,
};
use windows::Win32::UI::Input::{
    GetRawInputData, GetRawInputDeviceInfoW, HRAWINPUT, RAWINPUT, RAWINPUTDEVICE, RAWINPUTHEADER,
    RID_INPUT, RIDEV_INPUTSINK, RIDI_PREPARSEDDATA, RIM_TYPEHID, RegisterRawInputDevices,
};
use windows::core::{GUID, HRESULT, PCSTR, w};

const HID_USAGE_PAGE_CONSUMER: u16 = 0x000C;
const HID_USAGE_CONSUMER_CONTROL: u16 = 0x0001;
const HID_USAGE_CONSUMER_RECORD: u16 = 0x00B2; // Xbox Series Share button over Bluetooth HID

const GAME_INPUT_SYSTEM_BUTTON_SHARE: u32 = 0x0000_0002;
const GAME_INPUT_DEFAULT_FOCUS_POLICY: u32 = 0x0000_0000;
const GAME_INPUT_ENABLE_BACKGROUND_SHARE_POLICY: u32 = 0x0000_0140; // EnableBackgroundInput | EnableBackgroundShareButton

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShareButtonEdge {
    Pressed,
    Released,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct XboxShareRuntimeStatus {
    pub game_input_active: bool,
    pub raw_input_active: bool,
}

impl XboxShareRuntimeStatus {
    pub fn summary(&self) -> &'static str {
        match (self.game_input_active, self.raw_input_active) {
            (true, true) => "Active (GameInput + Raw Input HID — USB / Wireless / Bluetooth)",
            (true, false) => "Active (GameInput — USB / Wireless / Bluetooth)",
            (false, true) => "Active (Raw Input HID — Bluetooth)",
            (false, false) => "Inactive",
        }
    }
}

/// Deduplicates press/release state across GameInput and Raw Input HID sources.
#[derive(Debug, Default)]
pub struct ShareButtonDeduplicator {
    game_input_down: bool,
    raw_input_down: bool,
    combined_down: bool,
}

impl ShareButtonDeduplicator {
    pub fn update_game_input(&mut self, pressed: bool) -> Option<ShareButtonEdge> {
        self.game_input_down = pressed;
        self.recompute()
    }

    pub fn update_raw_input(&mut self, pressed: bool) -> Option<ShareButtonEdge> {
        self.raw_input_down = pressed;
        self.recompute()
    }

    fn recompute(&mut self) -> Option<ShareButtonEdge> {
        let next = self.game_input_down || self.raw_input_down;
        if next == self.combined_down {
            return None;
        }
        self.combined_down = next;
        Some(if next {
            ShareButtonEdge::Pressed
        } else {
            ShareButtonEdge::Released
        })
    }
}

type EdgeCallback = Box<dyn Fn(ShareButtonEdge) + Send + Sync>;

static DEDUP: OnceLock<Mutex<ShareButtonDeduplicator>> = OnceLock::new();
static EDGE_CB: OnceLock<EdgeCallback> = OnceLock::new();

fn dedup() -> &'static Mutex<ShareButtonDeduplicator> {
    DEDUP.get_or_init(|| Mutex::new(ShareButtonDeduplicator::default()))
}

fn emit_edge(edge: ShareButtonEdge) {
    if let Some(cb) = EDGE_CB.get() {
        cb(edge);
    }
}

/// Installs the global edge callback invoked whenever the Xbox Share button is pressed or released.
pub fn install_edge_callback(cb: impl Fn(ShareButtonEdge) + Send + Sync + 'static) {
    let _ = EDGE_CB.set(Box::new(cb));
}

// ---------------------------------------------------------------------------
// Channel 1: Microsoft GameInput.dll (v0 COM ABI from Windows 11 SDK GameInput.h)
// ---------------------------------------------------------------------------

type GameInputCreateFn = unsafe extern "system" fn(*mut *mut c_void) -> HRESULT;

type GameInputSystemButtonCallbackFn = unsafe extern "system" fn(
    callback_token: u64,
    context: *mut c_void,
    device: *mut c_void,
    timestamp: u64,
    current_buttons: u32,
    previous_buttons: u32,
);

#[repr(C)]
struct IGameInputVtbl {
    // IUnknown [0..2]
    query_interface:
        unsafe extern "system" fn(*mut c_void, *const GUID, *mut *mut c_void) -> HRESULT,
    add_ref: unsafe extern "system" fn(*mut c_void) -> u32,
    release: unsafe extern "system" fn(*mut c_void) -> u32,
    // IGameInput [3..21]
    get_current_timestamp: unsafe extern "system" fn(*mut c_void) -> u64,
    get_current_reading: *const c_void,
    get_next_reading: *const c_void,
    get_previous_reading: *const c_void,
    get_temporal_reading: *const c_void,
    register_reading_callback: *const c_void,
    register_device_callback: *const c_void,
    register_system_button_callback: unsafe extern "system" fn(
        this: *mut c_void,
        device: *mut c_void,
        button_filter: u32,
        context: *mut c_void,
        callback_func: GameInputSystemButtonCallbackFn,
        callback_token: *mut u64,
    ) -> HRESULT,
    register_keyboard_layout_callback: *const c_void,
    stop_callback: unsafe extern "system" fn(this: *mut c_void, token: u64),
    unregister_callback:
        unsafe extern "system" fn(this: *mut c_void, token: u64, timeout_us: u64) -> bool,
    create_dispatcher: *const c_void,
    create_aggregate_device: *const c_void,
    find_device_from_id: *const c_void,
    find_device_from_object: *const c_void,
    find_device_from_platform_handle: *const c_void,
    find_device_from_platform_string: *const c_void,
    enable_oem_device_support: *const c_void,
    set_focus_policy: unsafe extern "system" fn(this: *mut c_void, policy: u32),
}

#[repr(C)]
struct IGameInputRaw {
    vtbl: *const IGameInputVtbl,
}

unsafe extern "system" fn game_input_system_button_proc(
    _callback_token: u64,
    _context: *mut c_void,
    _device: *mut c_void,
    _timestamp: u64,
    current_buttons: u32,
    previous_buttons: u32,
) {
    let curr_share = (current_buttons & GAME_INPUT_SYSTEM_BUTTON_SHARE) != 0;
    let prev_share = (previous_buttons & GAME_INPUT_SYSTEM_BUTTON_SHARE) != 0;
    if curr_share == prev_share {
        return;
    }

    let edge = dedup()
        .lock()
        .ok()
        .and_then(|mut d| d.update_game_input(curr_share));
    if let Some(edge) = edge {
        debug!(?edge, source = "GameInput", "Xbox Share button event");
        emit_edge(edge);
    }
}

/// RAII handle holding the active `GameInput.dll` system-button callback registration.
pub struct GameInputShareGuard {
    hmodule: HMODULE,
    game_input: *mut IGameInputRaw,
    token: u64,
}

impl GameInputShareGuard {
    /// Dynamically loads inbox `GameInput.dll` and registers a background-capable Share button
    /// callback covering USB-C, Xbox Wireless Adapter, and Bluetooth controllers.
    pub fn start() -> Option<Self> {
        unsafe {
            let hmodule =
                match LoadLibraryExW(w!("GameInput.dll"), None, LOAD_LIBRARY_SEARCH_SYSTEM32) {
                    Ok(m) => m,
                    Err(err) => {
                        debug!(error = %err, "GameInput.dll unavailable; relying on Raw Input HID");
                        return None;
                    }
                };

            let Some(proc_addr) =
                GetProcAddress(hmodule, PCSTR(c"GameInputCreate".as_ptr().cast()))
            else {
                warn!("GameInput.dll missing GameInputCreate export");
                let _ = FreeLibrary(hmodule);
                return None;
            };

            let create_fn: GameInputCreateFn = std::mem::transmute(proc_addr);
            let mut raw_ptr: *mut c_void = std::ptr::null_mut();
            let hr = create_fn(&mut raw_ptr);
            if hr.is_err() || raw_ptr.is_null() {
                warn!(
                    hresult = format_args!("{:#x}", hr.0),
                    "GameInputCreate failed"
                );
                let _ = FreeLibrary(hmodule);
                return None;
            }

            let gi = raw_ptr as *mut IGameInputRaw;
            let vtbl = &*(*gi).vtbl;

            // Ensure background Share button events remain enabled across both v0 inbox and v2+ runtimes.
            (vtbl.set_focus_policy)(raw_ptr, GAME_INPUT_DEFAULT_FOCUS_POLICY);
            (vtbl.set_focus_policy)(raw_ptr, GAME_INPUT_ENABLE_BACKGROUND_SHARE_POLICY);

            let mut token = 0u64;
            let reg_hr = (vtbl.register_system_button_callback)(
                raw_ptr,
                std::ptr::null_mut(),
                GAME_INPUT_SYSTEM_BUTTON_SHARE,
                std::ptr::null_mut(),
                game_input_system_button_proc,
                &mut token,
            );
            if reg_hr.is_err() || token == 0 {
                warn!(
                    hresult = format_args!("{:#x}", reg_hr.0),
                    "IGameInput::RegisterSystemButtonCallback failed"
                );
                (vtbl.release)(raw_ptr);
                let _ = FreeLibrary(hmodule);
                return None;
            }

            info!("Xbox Share button listener active via Microsoft GameInput");
            Some(Self {
                hmodule,
                game_input: gi,
                token,
            })
        }
    }
}

impl Drop for GameInputShareGuard {
    fn drop(&mut self) {
        unsafe {
            let raw_ptr = self.game_input as *mut c_void;
            let vtbl = &*(*self.game_input).vtbl;
            let _ = (vtbl.unregister_callback)(raw_ptr, self.token, 500_000);
            let _ = (vtbl.release)(raw_ptr);
            let _ = FreeLibrary(self.hmodule);
        }
    }
}

// ---------------------------------------------------------------------------
// Channel 2: Win32 Raw Input HID Consumer Control (UsagePage 0x0C, Usage 0xB2)
// ---------------------------------------------------------------------------

thread_local! {
    static PREPARSED_CACHE: RefCell<HashMap<usize, Option<Vec<u8>>>> = RefCell::new(HashMap::new());
}

/// Registers `hwnd` for background Raw Input HID Consumer Control reports (`RIDEV_INPUTSINK`)
/// so Bluetooth Xbox controllers' Share button (`0x0C / 0xB2`) is always captured.
pub fn register_raw_input_share_listener(hwnd: HWND) -> bool {
    let devices = [RAWINPUTDEVICE {
        usUsagePage: HID_USAGE_PAGE_CONSUMER,
        usUsage: HID_USAGE_CONSUMER_CONTROL,
        dwFlags: RIDEV_INPUTSINK,
        hwndTarget: hwnd,
    }];

    match unsafe { RegisterRawInputDevices(&devices, size_of::<RAWINPUTDEVICE>() as u32) } {
        Ok(()) => {
            info!(
                "Xbox Share button companion listener active via Win32 Raw Input HID (0x0C/0xB2)"
            );
            true
        }
        Err(err) => {
            warn!(error = %err, "Failed to register Raw Input HID Consumer Control listener");
            false
        }
    }
}

/// Processes a `WM_INPUT` message on the Win32 UI thread and emits deduplicated Share button edges.
pub fn handle_wm_input(lparam: LPARAM) {
    unsafe {
        let hraw = HRAWINPUT(lparam.0 as *mut c_void);
        let mut size = 0u32;
        if GetRawInputData(
            hraw,
            RID_INPUT,
            None,
            &mut size,
            size_of::<RAWINPUTHEADER>() as u32,
        ) != 0
            || size < size_of::<RAWINPUTHEADER>() as u32
        {
            return;
        }

        let mut buf = vec![0u8; size as usize];
        let copied = GetRawInputData(
            hraw,
            RID_INPUT,
            Some(buf.as_mut_ptr().cast()),
            &mut size,
            size_of::<RAWINPUTHEADER>() as u32,
        );
        if copied == u32::MAX || copied < size_of::<RAWINPUTHEADER>() as u32 {
            return;
        }

        let raw = &*(buf.as_ptr() as *const RAWINPUT);
        if raw.header.dwType != RIM_TYPEHID.0 {
            return;
        }

        let hdevice = raw.header.hDevice;
        let hid_size = raw.data.hid.dwSizeHid as usize;
        let hid_count = raw.data.hid.dwCount as usize;
        if hid_size == 0 || hid_count == 0 {
            return;
        }

        let data_offset = (raw.data.hid.bRawData.as_ptr() as usize) - (buf.as_ptr() as usize);
        let total_hid_bytes = hid_size.saturating_mul(hid_count);
        if data_offset + total_hid_bytes > buf.len() {
            return;
        }
        let reports = &mut buf[data_offset..data_offset + total_hid_bytes];

        let pressed = PREPARSED_CACHE.with(|cache| {
            let mut map = cache.borrow_mut();
            let key = hdevice.0 as usize;
            let entry = map
                .entry(key)
                .or_insert_with(|| fetch_consumer_preparsed_data(hdevice));

            let preparsed_bytes = entry.as_deref()?;
            let preparsed = PHIDP_PREPARSED_DATA(preparsed_bytes.as_ptr() as isize);

            let mut any_record = false;
            for report in reports.chunks_exact_mut(hid_size) {
                let mut usages = [0u16; 32];
                let mut usage_len = usages.len() as u32;
                let status = HidP_GetUsages(
                    HidP_Input,
                    HID_USAGE_PAGE_CONSUMER,
                    Some(0),
                    usages.as_mut_ptr(),
                    &mut usage_len,
                    preparsed,
                    report,
                );
                if status == HIDP_STATUS_SUCCESS {
                    let count = (usage_len as usize).min(usages.len());
                    if usages[..count].contains(&HID_USAGE_CONSUMER_RECORD) {
                        any_record = true;
                    }
                }
            }
            Some(any_record)
        });

        if let Some(is_record_down) = pressed {
            let edge = dedup()
                .lock()
                .ok()
                .and_then(|mut d| d.update_raw_input(is_record_down));
            if let Some(edge) = edge {
                debug!(?edge, source = "RawInputHID", "Xbox Share button event");
                emit_edge(edge);
            }
        }
    }
}

unsafe fn fetch_consumer_preparsed_data(
    hdevice: windows::Win32::Foundation::HANDLE,
) -> Option<Vec<u8>> {
    let mut size = 0u32;
    let res = unsafe { GetRawInputDeviceInfoW(Some(hdevice), RIDI_PREPARSEDDATA, None, &mut size) };
    if res == u32::MAX || size == 0 {
        return None;
    }

    let mut data = vec![0u8; size as usize];
    let copied = unsafe {
        GetRawInputDeviceInfoW(
            Some(hdevice),
            RIDI_PREPARSEDDATA,
            Some(data.as_mut_ptr().cast()),
            &mut size,
        )
    };
    if copied == u32::MAX {
        return None;
    }

    let preparsed = PHIDP_PREPARSED_DATA(data.as_ptr() as isize);
    let mut caps = HIDP_CAPS::default();
    if unsafe { HidP_GetCaps(preparsed, &mut caps) } != HIDP_STATUS_SUCCESS {
        return None;
    }
    if caps.UsagePage != HID_USAGE_PAGE_CONSUMER || caps.Usage != HID_USAGE_CONSUMER_CONTROL {
        return None;
    }

    Some(data)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deduplicator_coalesces_dual_sources_without_double_fire() {
        let mut d = ShareButtonDeduplicator::default();
        // GameInput fires down first, RawInput follows 2ms later -> only 1 Pressed edge
        assert_eq!(d.update_game_input(true), Some(ShareButtonEdge::Pressed));
        assert_eq!(d.update_raw_input(true), None);
        // GameInput releases first, RawInput releases 2ms later -> only 1 Released edge
        assert_eq!(d.update_game_input(false), None);
        assert_eq!(d.update_raw_input(false), Some(ShareButtonEdge::Released));
        // Duplicate release ignored
        assert_eq!(d.update_raw_input(false), None);
    }

    #[test]
    #[ignore = "loads Windows 11 GameInput.dll live; run with --ignored --nocapture"]
    fn live_gameinput_share_callback_registers_cleanly() {
        let guard = GameInputShareGuard::start();
        println!(
            "GameInputShareGuard::start() -> is_some={}",
            guard.is_some()
        );
        assert!(
            guard.is_some(),
            "expected GameInput.dll callback to register on Windows 11"
        );
    }
}
