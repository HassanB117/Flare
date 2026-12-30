//! Source selection is confined to the stock, idle FlareCapture scene.
use super::*;
use crate::config::CaptureMethod;
use anyhow::{Result, ensure};
use obws::{
    common::{Alignment, BoundsType},
    requests::{
        inputs::{Create, InputId, SetSettings},
        scene_items::{Bounds, SceneItemTransform, SetEnabled, SetTransform},
        scenes::SceneId,
    },
};
use serde_json::{Value, json};

pub(crate) const GAME: &str = "Flare Game Capture";
const DISPLAY: &str = "Display Capture";
const SCENE: SceneId<'static> = SceneId::Name("Capture");

fn game_settings(hdr: bool) -> Value {
    json!({"capture_mode":"any_fullscreen", "limit_framerate":true,
        "capture_cursor":true, "capture_audio":false,
        "rgb10a2_space": if hdr {"2100pq"} else {"srgb"}})
}

#[derive(Clone, Copy, Debug)]
pub(super) struct Pair {
    pub(super) display: i64,
    pub(super) game: i64,
}

async fn set_enabled(client: &Client, item_id: i64, enabled: bool) -> Result<()> {
    let items = client.scene_items();
    if items.enabled(SCENE, item_id).await? != enabled {
        items
            .set_enabled(SetEnabled {
                scene: SCENE,
                item_id,
                enabled,
            })
            .await?;
    }
    Ok(())
}

async fn stock_scene(client: &Client) -> Result<()> {
    ensure!(
        client.profiles().current().await? == "FlareCapture"
            && client.scene_collections().current().await? == "FlareCapture"
            && client.scenes().current_program_scene().await?.id.name == "Capture",
        "Different OBS profile, collection or scene"
    );
    Ok(())
}

pub(super) async fn configure(
    client: &Client,
    method: CaptureMethod,
    hdr: bool,
) -> Result<Option<Pair>> {
    stock_scene(client).await?;
    let items = client.scene_items().list(SCENE).await?;
    ensure!(
        items.iter().all(|i| matches!(
            (i.source_name.as_str(), i.input_kind.as_deref()),
            (DISPLAY, Some("monitor_capture"))
                | (GAME, Some("game_capture"))
                | (obs_audio::MIX, Some("audio_capture"))
        )),
        "Custom OBS scene items"
    );
    let display = items
        .iter()
        .find(|i| i.source_name == DISPLAY)
        .ok_or_else(|| anyhow::anyhow!("Missing display source"))?;
    let game = items.iter().find(|i| i.source_name == GAME);
    ensure!(
        items
            .iter()
            .filter(|i| i.source_name == DISPLAY || i.source_name == GAME)
            .count()
            == 1 + usize::from(game.is_some()),
        "Duplicate sources"
    );
    // A reconnect may find the game source already running. Resume the
    // existing switching service without reconfiguring an active output.
    if let Some(game) = game
        && method == CaptureMethod::Game
        && client.scene_items().enabled(SCENE, game.id).await?
        && (client.replay_buffer().status().await? || client.recording().status().await?.active)
    {
        return Ok(Some(Pair {
            display: display.id,
            game: game.id,
        }));
    }
    check_idle_profile(client).await?;
    ensure!(
        !client.replay_buffer().status().await?,
        "Replay already running"
    );
    let inputs = client.inputs();
    let monitor = InputId::Name(DISPLAY);
    let current = inputs.settings::<Value>(monitor).await?.settings;
    let target = if method == CaptureMethod::Dxgi { 1 } else { 2 };
    if game.is_some() {
        // Recover a hidden fallback after a previous game or an interrupted shutdown.
        set_enabled(client, display.id, true).await?;
    } else {
        ensure!(
            client.scene_items().enabled(SCENE, display.id).await?,
            "Display hidden manually"
        );
    }
    if current["method"] != target {
        inputs
            .set_settings(SetSettings {
                input: monitor,
                settings: &json!({"method":target}),
                overlay: Some(true),
            })
            .await?;
    }
    if method != CaptureMethod::Game {
        if let Some(game) = game {
            set_enabled(client, game.id, false).await?;
        }
        return Ok(None);
    }
    let video = client.config().video_settings().await?;
    let settings = game_settings(hdr);
    let id = if let Some(game) = game {
        set_enabled(client, game.id, false).await?;
        inputs
            .set_settings(SetSettings {
                input: InputId::Name(GAME),
                settings: &settings,
                overlay: Some(true),
            })
            .await?;
        game.id
    } else {
        inputs
            .create(Create {
                scene: SCENE,
                input: GAME,
                kind: "game_capture",
                settings: Some(settings),
                enabled: Some(false),
            })
            .await?
            .scene_item_id
    };
    fit(client, id, &video).await?;
    set_enabled(client, id, true).await?;
    Ok(Some(Pair {
        display: display.id,
        game: id,
    }))
}

pub(super) async fn fit(
    client: &Client,
    id: i64,
    video: &obws::responses::config::VideoSettings,
) -> Result<()> {
    client
        .scene_items()
        .set_transform(SetTransform {
            scene: SCENE,
            item_id: id,
            transform: SceneItemTransform {
                bounds: Some(Bounds {
                    r#type: Some(BoundsType::ScaleInner),
                    alignment: Some(Alignment::CENTER),
                    width: Some(video.base_width as f32),
                    height: Some(video.base_height as f32),
                }),
                ..Default::default()
            },
        })
        .await?;
    Ok(())
}

impl Pair {
    // Zero source dimensions mean the OBS game hook isn't producing a texture.
    // Re-read after events so a delayed resize cannot hide the desktop after game exit.
    pub(super) async fn reconcile(self, client: &Client) -> Result<()> {
        let items = client.scene_items();
        let t = items.transform(SCENE, self.game).await?;
        let fallback = t.source_width <= 0.
            || t.source_height <= 0.
            || !items.enabled(SCENE, self.game).await?;
        if items.enabled(SCENE, self.display).await? != fallback {
            stock_scene(client).await?;
            items
                .set_enabled(SetEnabled {
                    scene: SCENE,
                    item_id: self.display,
                    enabled: fallback,
                })
                .await?;
            info!(fallback, "Switched OBS display fallback");
        }
        Ok(())
    }

    pub(super) fn watch(self, client: Arc<Client>) -> Result<JoinHandle<()>> {
        let events = client.events()?;
        Ok(tokio::spawn(async move {
            futures_util::pin_mut!(events);
            // Low-frequency recovery for lost events. Only used in opt-in game mode.
            let mut recovery = tokio::time::interval(Duration::from_secs(5));
            loop {
                tokio::select! {
                    _ = recovery.tick() => (),
                    event = events.next() => match event {
                        Some(Event::SceneItemRemoved {scene,item_id,..})
                            if scene.name == "Capture" && item_id == self.game as u64 => {
                                if stock_scene(&client).await.is_ok() {
                                    let _ = set_enabled(&client, self.display, true).await;
                                }
                                break;
                            }
                        Some(Event::SceneItemTransformChanged {scene,item_id,..}
                            | Event::SceneItemEnableStateChanged {scene,item_id,..})
                            if scene.name == "Capture" && item_id == self.game as u64 => (),
                        None | Some(Event::CurrentSceneCollectionChanging { .. }) => break,
                        _ => continue,
                    }
                }
                match tokio::time::timeout(Duration::from_secs(2), self.reconcile(&client)).await {
                    Ok(Ok(())) => (),
                    Ok(Err(err)) => warn!(%err,"Could not switch display fallback"),
                    Err(_) => warn!("Timed out switching display fallback"),
                }
            }
        }))
    }

    pub(super) async fn restore(self, client: &Client) -> Result<()> {
        stock_scene(client).await?;
        set_enabled(client, self.display, true).await?;
        set_enabled(client, self.game, false).await
    }
}

pub(super) async fn source(client: &Client) -> Result<String> {
    stock_scene(client).await?;
    let items = client.scene_items();
    let list = items.list(SCENE).await?;
    let mut game = false;
    if let Some(item) = list.iter().find(|i| i.source_name == GAME)
        && items.enabled(SCENE, item.id).await?
    {
        game = true;
        let t = items.transform(SCENE, item.id).await?;
        if t.source_width > 0. && t.source_height > 0. {
            return Ok("Game Capture".into());
        }
    }
    let display = list
        .iter()
        .find(|i| i.source_name == DISPLAY)
        .ok_or_else(|| anyhow::anyhow!("No display"))?;
    ensure!(
        items.enabled(SCENE, display.id).await?,
        "No display enabled"
    );
    let settings = client
        .inputs()
        .settings::<Value>(InputId::Name(DISPLAY))
        .await?
        .settings;
    let method = match settings["method"].as_i64() {
        Some(2) => "Windows Graphics Capture",
        Some(1) => "Desktop Duplication (DXGI)",
        _ => "Display capture (auto)",
    };
    Ok(if game {
        format!("{method} · fallback")
    } else {
        method.into()
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn game_capture_limits_copies_and_preserves_hdr() {
        assert_eq!(game_settings(true)["rgb10a2_space"], "2100pq");
        assert_eq!(game_settings(false)["rgb10a2_space"], "srgb");
        assert_eq!(game_settings(true)["limit_framerate"], true);
        assert_eq!(game_settings(true)["capture_audio"], false);
    }
}
