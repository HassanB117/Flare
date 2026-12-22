pub mod active_game;
pub mod hotkeys;
pub mod organizer;

/// Semantic actions triggered by global hotkeys or tray menu items.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(dead_code)]
pub enum FlareAction {
    SaveReplay,
    ToggleRecording,
    TakeScreenshot,
    ToggleReplayBuffer,
    OpenCapturesFolder,
    ReloadConfig,
    Quit,
}
