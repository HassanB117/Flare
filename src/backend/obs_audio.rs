//! Route only the stock FlareCapture desktop mix through win-capture-audio.
//! Keep the original input available for recovery if the plugin disappears.
use anyhow::{Result, ensure};
use obws::{
    Client,
    requests::{
        inputs::{Create, InputId},
        scenes::SceneId,
        sources::SourceId,
    },
};
use serde_json::{Value, json};
use std::time::Duration;

pub const MIX: &str = "Flare desktop (excluding Flare)";
pub const DESKTOP: &str = "Desktop Audio";
const KIND: &str = "audio_capture";

fn settings(exe: &str) -> Value {
    json!({"mode":0,"exclude":true,"executable_list":[{"value":exe}]})
}

fn matches(settings: &Value, exe: &str) -> bool {
    settings["exclude"] == true
        && (settings.get("mode").is_none() || settings["mode"] == 0)
        && settings["executable_list"]
            .as_array()
            .is_some_and(|items| items.len() == 1 && items[0]["value"] == exe)
}

fn session_matches(name: &str, exe: &str, pid: u32) -> bool {
    let Some((ids, label)) = name.strip_prefix('[').and_then(|s| s.split_once("] ")) else {
        return false;
    };
    label
        .strip_suffix(" (added)")
        .is_some_and(|s| s.eq_ignore_ascii_case(exe))
        && ids
            .split(|c: char| !c.is_ascii_digit())
            .any(|s| s.parse::<u32>() == Ok(pid))
}

async fn verify(client: &Client, exe: &str) -> Result<()> {
    let inputs = client.inputs();
    let mix = InputId::Name(MIX);
    let actual = inputs.settings::<Value>(mix).await?;
    ensure!(
        actual.kind == KIND && matches(&actual.settings, exe),
        "Unexpected audio exclusion settings"
    );
    ensure!(
        client.sources().active(SourceId::Name(MIX)).await?.active,
        "Audio source inactive"
    );
    for _ in 0..12 {
        let items = inputs
            .properties_list_property_items(mix, "active_session_list")
            .await?;
        if items
            .iter()
            .any(|i| session_matches(&i.name, exe, std::process::id()))
        {
            // The plugin applies session changes on its own capture thread.
            tokio::time::sleep(Duration::from_millis(200)).await;
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    anyhow::bail!("OBS did not recognize the Flare audio session")
}

pub async fn configure(client: &Client) -> Result<()> {
    ensure!(
        client.profiles().current().await? == "FlareCapture"
            && client.scene_collections().current().await? == "FlareCapture"
            && client.scenes().current_program_scene().await?.id.name == "Capture",
        "Custom OBS collection or scene"
    );
    let running =
        client.recording().status().await?.active || client.replay_buffer().status().await?;
    let inputs = client.inputs();
    let desktop = InputId::Name(DESKTOP);
    let mix = InputId::Name(MIX);
    let special = inputs.specials().await?;
    ensure!(
        special.desktop1.as_deref() == Some(DESKTOP) && special.desktop2.is_none(),
        "Custom desktop inputs"
    );
    let original = inputs.settings::<Value>(desktop).await?;
    ensure!(
        original.kind == "wasapi_output_capture" && original.settings["device_id"] == "default",
        "Custom desktop device"
    );
    let sources = inputs.list(None).await?;
    let existing = sources.iter().any(|s| s.id.name == MIX && s.kind == KIND);
    ensure!(
        sources.iter().all(|s| matches!(
            (s.id.name.as_str(), s.unversioned_kind.as_str()),
            (DESKTOP, "wasapi_output_capture")
                | (MIX, _)
                | ("Display Capture", "monitor_capture")
                | (super::obs::capture::GAME, "game_capture")
        )),
        "Custom OBS sources"
    );
    let available = inputs
        .list_kinds(false)
        .await?
        .iter()
        .any(|kind| kind == KIND);
    let path = std::env::current_exe()?;
    let exe = path
        .file_name()
        .and_then(|s| s.to_str())
        .ok_or_else(|| anyhow::anyhow!("Unknown Flare executable"))?;
    if running {
        // Never change the mix underneath an existing recording or buffer.
        ensure!(
            existing && available && inputs.muted(desktop).await? && !inputs.muted(mix).await?,
            "Existing OBS output has no isolated mix"
        );
        return verify(client, exe).await;
    }
    if existing || (!available && sources.iter().any(|s| s.id.name == MIX)) {
        // Recover a previous run (including an unclean shutdown).
        inputs.set_muted(desktop, false).await?;
        if available {
            inputs.set_muted(mix, true).await?;
        }
    }
    ensure!(available, "Install win-capture-audio 2.4.0 and restart OBS");
    ensure!(
        !inputs.muted(desktop).await?,
        "Desktop Audio manually muted"
    );
    if !existing {
        inputs
            .create(Create {
                scene: SceneId::Name("Capture"),
                input: MIX,
                kind: KIND,
                settings: Some(settings(exe)),
                enabled: Some(true),
            })
            .await?;
    }
    let result = async {
        verify(client, exe).await?;
        inputs.set_muted(mix, false).await?;
        inputs.set_muted(desktop, true).await?;
        ensure!(
            inputs.muted(desktop).await? && !inputs.muted(mix).await?,
            "OBS did not switch audio sources"
        );
        Ok(())
    }
    .await;
    if result.is_err() {
        inputs.set_muted(desktop, false).await?;
        inputs.set_muted(mix, true).await?;
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn exclude_only_our_executable() {
        let mut cfg = settings("flare.exe");
        assert!(matches(&cfg, "flare.exe"));
        assert!(!matches(&cfg, "other.exe"));
        cfg["exclude"] = json!(false);
        assert!(!matches(&cfg, "flare.exe"));
        cfg["exclude"] = json!(true);
        cfg["executable_list"]
            .as_array_mut()
            .unwrap()
            .push(json!({"value":"game.exe"}));
        assert!(!matches(&cfg, "flare.exe"));
    }
    #[test]
    fn require_excluded_host_pid() {
        assert!(session_matches(
            "[123, 456] Flare.exe (added)",
            "flare.exe",
            456
        ));
        assert!(!session_matches("[123] flare.exe (added)", "flare.exe", 23));
        assert!(!session_matches("[123] flare.exe", "flare.exe", 123));
    }

    #[tokio::test]
    #[ignore = "requires a disposable FlareCapture OBS instance and plays a test sound"]
    async fn check_live_mix() -> Result<()> {
        use crate::{
            config::{SoundCue, SoundPack},
            ui::sound,
        };
        use futures_util::StreamExt;
        let password = std::env::var("FLARE_OBS_TEST_PASSWORD")?;
        let client = Client::connect("127.0.0.1", 28455, Some(&password)).await?;
        sound::prepare_capture();
        configure(&client).await?;
        sound::allow_playback(true);
        client
            .reidentify(obws::requests::EventSubscription::INPUT_VOLUME_METERS)
            .await?;
        let events = client.events()?;
        futures_util::pin_mut!(events);
        let control = std::env::var_os("FLARE_EXTERNAL_AUDIO_CONTROL").is_some();
        if !control {
            sound::preview(SoundPack::Minimal, SoundCue::Replay, 45);
        }
        let mut levels = [0f32; 2];
        let mut count = [0; 2];
        let _ = tokio::time::timeout(Duration::from_millis(1300), async {
            while let Some(event) = events.next().await {
                if let obws::events::Event::InputVolumeMeters { inputs } = event {
                    for input in inputs {
                        let i = match input.name.as_str() {
                            DESKTOP => 0,
                            MIX => 1,
                            _ => continue,
                        };
                        count[i] += 1;
                        for channel in input.levels {
                            levels[i] = levels[i].max(channel[2]);
                        }
                    }
                }
            }
        })
        .await;
        eprintln!("Desktop and filtered input peaks {levels:?} across {count:?} readings");
        ensure!(
            count.iter().all(|&n| n > 0) && levels[0] > 0.001,
            "No desktop signal or missing meter"
        );
        if control {
            ensure!(levels[1] > 0.001, "External test sound missing");
        } else {
            ensure!(
                levels[1] < levels[0] * 0.1,
                "Test requires an otherwise quiet desktop"
            );
        }
        Ok(())
    }
}
