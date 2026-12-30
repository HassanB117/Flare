//! Zero-port, anonymous-pipe JSON-lines IPC between the background Flare tray daemon
//! and the on-demand `flare.exe --dashboard` egui window process.
//!
//! When the dashboard window closes, its child process exits cleanly so Windows reclaims
//! 100% of GPU driver DLLs, VRAM, and UI heap memory.

use std::env;
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::Command;
use tokio::sync::mpsc;
use tracing::{debug, info, warn};

use crate::backend::native_still::display::DisplayColorSummary;
use crate::backend::{BackendStatus, VideoUpdate};
use crate::config::Config;
use crate::core::xbox_share::XboxShareRuntimeStatus;

/// Complete live state snapshot pushed from the tray host to the dashboard UI.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DashboardSnapshot {
    #[serde(default)]
    pub sound_available: bool,
    pub status: BackendStatus,
    #[serde(default)]
    pub recording_started: Option<i64>,
    #[serde(default)]
    pub video_update: VideoUpdate,
    #[serde(default)]
    pub video_hdr: Option<bool>,
    pub display: DisplayColorSummary,
    pub config: Config,
    pub autostart_enabled: bool,
    pub gamebar_overridden: bool,
    pub xbox_share_status: XboxShareRuntimeStatus,
    pub obs_setup_ready: bool,
    pub obs_missing_items: Vec<String>,
}

/// Messages sent from the tray host -> dashboard child over `stdin` (1 JSON line per message).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum HostToUiMessage {
    Snapshot(Box<DashboardSnapshot>),
    Health(Option<Box<crate::backend::obs::CaptureHealth>>),
    Focus,
    Shutdown,
}

/// Triggerable actions sent from dashboard child -> tray host over `stdout`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum SimpleDashboardAction {
    RefreshHealth,
    SaveReplay,
    ToggleRecording,
    TakeScreenshot,
    ToggleReplayBuffer,
    ToggleEngineStandby,
    ToggleIdleMode,
    ToggleAutoStart,
    ToggleGameBarOverride,
    RunBackendSetup,
    OpenCapturesFolder,
    OpenConfigFile,
}

/// Messages sent from the dashboard child -> tray host over `stdout` (1 JSON line per message).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum UiToHostMessage {
    PreviewSound {
        pack: crate::config::SoundPack,
        cue: crate::config::SoundCue,
        volume: u8,
    },
    TriggerAction(SimpleDashboardAction),
    ApplyConfig(Box<Config>),
}

/// Host-side handle managing the optional running `flare.exe --dashboard` child process.
pub struct DashboardProcessHandle {
    tx: mpsc::UnboundedSender<HostToUiMessage>,
    alive: Arc<AtomicBool>,
}

impl DashboardProcessHandle {
    /// Spawns `flare.exe --dashboard` wired via anonymous stdin/stdout pipes.
    /// Incoming `UiToHostMessage`s are forwarded into `on_message`.
    pub fn spawn(
        initial_snapshot: DashboardSnapshot,
        on_message: impl Fn(UiToHostMessage) + Send + 'static,
    ) -> Result<Self> {
        let exe = env::current_exe().context("failed to locate current flare.exe")?;
        let mut child = Command::new(&exe)
            .arg("--dashboard")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .with_context(|| format!("failed to spawn dashboard UI from {}", exe.display()))?;

        let mut child_stdin = child
            .stdin
            .take()
            .context("dashboard child stdin pipe unavailable")?;
        let child_stdout = child
            .stdout
            .take()
            .context("dashboard child stdout pipe unavailable")?;

        let (tx, mut rx) = mpsc::unbounded_channel::<HostToUiMessage>();
        let alive = Arc::new(AtomicBool::new(true));
        let _ = tx.send(HostToUiMessage::Snapshot(Box::new(initial_snapshot)));

        // Writer + process-lifecycle task: streams JSON lines into child stdin and
        // immediately notices when the user closes the dashboard window (`child.wait()`).
        let writer_alive = alive.clone();
        tokio::spawn(async move {
            let mut exited_early = false;
            loop {
                tokio::select! {
                    biased;
                    _ = child.wait() => {
                        exited_early = true;
                        break;
                    }
                    maybe_msg = rx.recv() => {
                        let Some(msg) = maybe_msg else {
                            break;
                        };
                        let is_shutdown = matches!(msg, HostToUiMessage::Shutdown);
                        match serde_json::to_string(&msg) {
                            Ok(mut line) => {
                                line.push('\n');
                                if child_stdin.write_all(line.as_bytes()).await.is_err()
                                    || child_stdin.flush().await.is_err()
                                {
                                    break;
                                }
                            }
                            Err(err) => {
                                warn!(error = %err, "Failed to serialize HostToUiMessage");
                            }
                        }
                        if is_shutdown {
                            break;
                        }
                    }
                }
            }
            writer_alive.store(false, Ordering::Release);
            drop(rx);
            drop(child_stdin);
            if !exited_early {
                let _ = child.wait().await;
            }
            debug!("Dashboard UI child process exited cleanly");
        });

        // Reader task: receives JSON-line commands from child stdout
        let reader_alive = alive.clone();
        tokio::spawn(async move {
            let mut reader = BufReader::new(child_stdout).lines();
            while let Ok(Some(line)) = reader.next_line().await {
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    continue;
                }
                match serde_json::from_str::<UiToHostMessage>(trimmed) {
                    Ok(msg) => on_message(msg),
                    Err(err) => {
                        debug!(error = %err, line = trimmed, "Ignored non-JSON stdout from dashboard");
                    }
                }
            }
            reader_alive.store(false, Ordering::Release);
            info!("Dashboard UI closed");
        });

        Ok(Self { tx, alive })
    }

    pub fn is_alive(&self) -> bool {
        self.alive.load(Ordering::Acquire) && !self.tx.is_closed()
    }

    pub fn sender(&self) -> mpsc::UnboundedSender<HostToUiMessage> {
        self.tx.clone()
    }

    pub fn send(&self, msg: HostToUiMessage) -> bool {
        if !self.is_alive() {
            return false;
        }
        self.tx.send(msg).is_ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ipc_messages_roundtrip_json() {
        let snap = DashboardSnapshot {
            sound_available: true,
            recording_started: Some(1234),
            video_update: VideoUpdate::AfterRecording,
            video_hdr: Some(true),
            status: BackendStatus::Ready {
                replay_active: true,
                recording_active: true,
            },
            display: DisplayColorSummary {
                width: 2560,
                height: 1440,
                hdr_enabled: true,
                bits_per_channel: 10,
            },
            config: Config::default(),
            autostart_enabled: false,
            gamebar_overridden: true,
            xbox_share_status: XboxShareRuntimeStatus {
                game_input_active: true,
                raw_input_active: true,
            },
            obs_setup_ready: true,
            obs_missing_items: Vec::new(),
        };

        let host_msg = HostToUiMessage::Snapshot(Box::new(snap));
        let json = serde_json::to_string(&host_msg).expect("serialize host msg");
        let parsed: HostToUiMessage = serde_json::from_str(&json).expect("deserialize host msg");
        assert!(
            matches!(parsed, HostToUiMessage::Snapshot(snapshot) if snapshot.recording_started == Some(1234))
        );

        let ui_msg = UiToHostMessage::TriggerAction(SimpleDashboardAction::TakeScreenshot);
        let json2 = serde_json::to_string(&ui_msg).expect("serialize ui msg");
        let parsed2: UiToHostMessage = serde_json::from_str(&json2).expect("deserialize ui msg");
        assert!(matches!(
            parsed2,
            UiToHostMessage::TriggerAction(SimpleDashboardAction::TakeScreenshot)
        ));
    }
}
