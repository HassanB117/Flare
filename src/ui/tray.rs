//! Native Win32 system tray icon and context menu (`tray-icon`).
//! Wired in Phase 1 with status indicator, replay toggle, open captures folder, reload config, and quit.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(dead_code)]
pub enum TrayState {
    Idle,
    Ready,
    Recording,
}
