//! Capture previews, branded status alerts, and asynchronous sound cues.

use super::preview::{CaptureKind, Preview};
use super::sound;
use crate::config::NotificationConfig;
use crate::config::SoundCue;
use crate::core::UiCommand;

pub async fn capture_saved(
    cfg: &NotificationConfig,
    ui: &(dyn Fn(UiCommand) + Send + Sync),
    kind: CaptureKind,
    game: &str,
    path: &std::path::Path,
) {
    match &kind {
        CaptureKind::Screenshot { .. } => {} // Shutter played when the frame was acquired.
        CaptureKind::Replay => sound::play(cfg, SoundCue::Replay),
        CaptureKind::Recording => sound::play(cfg, SoundCue::Stop),
    }
    if cfg.toast {
        let preview = Preview::new(kind, game, path).await;
        ui(UiCommand::ShowCapture(preview));
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CueKind {
    Status,
    RecordingStarted,
    Error,
}

pub fn notify_message(
    cfg: &NotificationConfig,
    ui: &(dyn Fn(UiCommand) + Send + Sync),
    title: &str,
    body: &str,
    cue: CueKind,
) {
    match cue {
        CueKind::RecordingStarted => sound::play(cfg, SoundCue::Start),
        CueKind::Error => sound::play(cfg, SoundCue::Error),
        CueKind::Status => {}
    }
    if cfg.toast {
        ui(UiCommand::ShowCapture(Preview::message(
            title,
            body,
            matches!(cue, CueKind::Error),
        )));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn disabled_notifications_skip_preview() {
        capture_saved(
            &NotificationConfig {
                toast: false,
                sound: false,
                ..Default::default()
            },
            &|_| panic!("disabled notifications should never send a UI command"),
            CaptureKind::Replay,
            "Desktop",
            std::path::Path::new("replay.mp4"),
        )
        .await;
    }
}
