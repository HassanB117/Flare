//! Snapshot capture settings at the hotkey. The controller only participates
//! again if the capture worker needs the mutable OBS backend.
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

use anyhow::{Context, Result};
use chrono::{DateTime, Local};
use tokio::sync::{mpsc, oneshot};
use tracing::{debug, error, warn};

use super::active_game::game_for_window;
use super::burst::Burst;
use super::organizer::{ReservedCapturePath, capture_directory, reserve_capture_path};
use super::{CoreController, UiCommand};
use crate::backend::BackendStatus;
use crate::backend::native_still::{
    NativeStillResult, PreparedNativeCapture, capture_native_frame, current_foreground_hwnd,
    encode_and_save, finalize_backend_png,
};
use crate::config::{NotificationConfig, ScreenshotConfig, SoundCue};
use crate::ui::notify::{self, CueKind};
use crate::ui::preview::{CaptureKind, Thumbnail};

pub(super) struct Request {
    started: Instant,
    timestamp: DateTime<Local>,
    hwnd: isize,
    game: String,
    directory: PathBuf,
    config: ScreenshotConfig,
    notifications: NotificationConfig,
    ui: Arc<dyn Fn(UiCommand) + Send + Sync>,
}

enum Frame {
    Native(PreparedNativeCapture),
    Backend(ReservedCapturePath),
}

pub(super) struct BackendShot {
    path: PathBuf,
    native_error: Option<anyhow::Error>,
    reply: oneshot::Sender<Result<()>>,
}

pub(super) fn start() -> (Burst<Request>, mpsc::Receiver<BackendShot>) {
    let (tx, rx) = mpsc::channel(1);
    let queue = Burst::new(
        move |shot: Request| {
            let tx = tx.clone();
            async move {
                match shot.capture(tx).await {
                    Ok(frame) => {
                        let acquired = Instant::now();
                        crate::ui::sound::play(&shot.notifications, SoundCue::Screenshot);
                        Some((shot, frame, acquired))
                    }
                    Err(err) => {
                        shot.report_error("Flare — Screenshot Failed", err);
                        None
                    }
                }
            }
        },
        |(shot, frame, acquired)| shot.save(frame, acquired),
    );
    (queue, rx)
}

impl CoreController {
    pub(super) fn handle_take_screenshot(&self) {
        if !self.screenshots.try_submit(|| {
            let started = Instant::now();
            let timestamp = Local::now();
            let hwnd = current_foreground_hwnd();
            let game = game_for_window(hwnd);
            Request {
                started,
                timestamp,
                hwnd,
                directory: capture_directory(&self.config, &game),
                game,
                config: self.config.screenshots.clone(),
                notifications: self.config.notifications.clone(),
                ui: self.ui_tx.clone(),
            }
        }) {
            warn!("Screenshot skipped: both screenshot slots are occupied");
            self.notify(
                "Flare — Screenshot busy",
                "Two screenshots are in progress. Try again shortly.",
                CueKind::Error,
            );
        }
    }

    pub(super) async fn backend_shot(&mut self, shot: BackendShot) {
        if let Some(err) = shot.native_error
            && (self.in_standby || !matches!(self.last_status, BackendStatus::Ready { .. }))
        {
            let _ = shot.reply.send(Err(err));
            return;
        }
        let result = self
            .backend
            .take_screenshot(&shot.path)
            .await
            .map(|_| ())
            .map_err(Into::into);
        if result.is_err() {
            let _ = tokio::fs::remove_file(&shot.path).await;
        }
        let _ = shot.reply.send(result);
    }
}

impl Request {
    fn report_error(&self, title: &str, err: anyhow::Error) {
        error!(error = %err, "{title}");
        notify::notify_message(
            &self.notifications,
            &*self.ui,
            title,
            &err.to_string(),
            CueKind::Error,
        );
    }

    async fn capture(&self, backend: mpsc::Sender<BackendShot>) -> Result<Frame> {
        let mut native_error = None;
        if self.config.native_hdr_avif {
            let hwnd = self.hwnd;
            let config = self.config.clone();
            let preview = self.notifications.toast;
            let result =
                tokio::task::spawn_blocking(move || capture_native_frame(hwnd, &config, preview))
                    .await
                    .map_err(anyhow::Error::from)
                    .and_then(|res| res);
            match result {
                Ok(frame) => return Ok(Frame::Native(frame)),
                Err(err) if self.config.fallback_to_backend && !self.config.true_lossless => {
                    warn!(error=%err,"Native screenshot failed, checking backend");
                    native_error = Some(err);
                }
                Err(err) => return Err(err),
            }
        }
        let staged = reserve_capture_path(&self.directory, self.timestamp, "png.tmp");
        let (reply, rx) = oneshot::channel();
        backend
            .send(BackendShot {
                path: staged.path().to_owned(),
                native_error,
                reply,
            })
            .await
            .context("screenshot backend stopped")?;
        rx.await.context("screenshot backend stopped")??;
        Ok(Frame::Backend(staged))
    }

    async fn save(self, frame: Frame, acquired: Instant) {
        let Self {
            started,
            timestamp,
            game,
            directory,
            config,
            notifications,
            ui,
            ..
        } = self;
        let show_preview = notifications.toast;
        let result = tokio::task::spawn_blocking(
            move || -> Result<(NativeStillResult, Option<Thumbnail>)> {
                let dequeued = Instant::now();
                // Filename checks can touch a slow drive. Only do them after
                // acquisition, on the single save worker, in capture order.
                match frame {
                    Frame::Native(mut captured) => {
                        let path = reserve_capture_path(
                            &directory,
                            timestamp,
                            captured.extension(&config)?,
                        );
                        let preview_start = Instant::now();
                        let preview = if show_preview {
                            Thumbnail::take_from_frame(&mut captured.frame)
                        } else {
                            None
                        };
                        let preview_ms = preview_start.elapsed().as_millis();
                        let saved = encode_and_save(captured, path.path(), &config)?;
                        debug!(
                            acquire_ms = acquired.duration_since(started).as_millis(),
                            queue_ms = dequeued.duration_since(acquired).as_millis(),
                            preview_ms,
                            total_ms = started.elapsed().as_millis(),
                            "Native screenshot request to disk"
                        );
                        Ok((saved, preview))
                    }
                    Frame::Backend(staged) => {
                        let avif = reserve_capture_path(&directory, timestamp, "avif");
                        let png = reserve_capture_path(&directory, timestamp, "png");
                        let saved =
                            finalize_backend_png(staged.path(), png.path(), avif.path(), &config);
                        if let Err(err) = std::fs::remove_file(staged.path())
                            && err.kind() != std::io::ErrorKind::NotFound
                        {
                            warn!(error=%err,"Failed to remove staging PNG");
                        }
                        saved.map(|res| (res, None))
                    }
                }
            },
        )
        .await
        .map_err(anyhow::Error::from)
        .and_then(|res| res);
        match result {
            Ok(_) if !show_preview => {}
            Ok((res, preview)) => {
                let kind = CaptureKind::Screenshot {
                    hdr: res.is_hdr,
                    width: res.width,
                    height: res.height,
                    bytes: res.bytes_written,
                    preview,
                };
                // A backend thumbnail can require a slow external decoder.
                // It no longer needs a capture slot or the encoder.
                tokio::spawn(async move {
                    notify::capture_saved(&notifications, &*ui, kind, &game, &res.path).await;
                });
            }
            Err(err) => {
                error!(error=%err,"Failed to encode/save screenshot");
                notify::notify_message(
                    &notifications,
                    &*ui,
                    "Flare — Screenshot Encode Failed",
                    &err.to_string(),
                    CueKind::Error,
                );
            }
        }
    }
}
