//! End-to-end test with disposable OBS portable configuration and synthetic HDR color bars.
use super::*;
use crate::backend::obs_setup::{GpuVendor, choose_encoder, generate_ws_password};
use std::fs;
use tokio::time::{Duration, sleep, timeout};

fn copy_tree(src: &Path, dest: &Path) -> anyhow::Result<()> {
    fs::create_dir_all(dest)?;
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let out = dest.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            copy_tree(&entry.path(), &out)?;
        } else if entry.file_type()?.is_file() {
            fs::copy(entry.path(), out)?;
        }
    }
    Ok(())
}

#[tokio::test]
#[ignore = "requires OBS Studio 33, AMD AV1, FFmpeg and FFprobe. Runs a temporary portable OBS instance"]
async fn portable_obs_cqp_replay() -> anyhow::Result<()> {
    anyhow::ensure!(!is_obs_running(), "Close OBS before this test");
    let temp = tempfile::tempdir()?;
    let root = temp.path();
    let installed = Path::new(r"C:\Program Files\obs-studio");
    for folder in ["bin", "data", "obs-plugins", "core"] {
        copy_tree(&installed.join(folder), &root.join(folder))?;
    }
    let config = root.join("config/obs-studio");
    let profile = config.join("basic/profiles/FlareCapture");
    let scenes = config.join("basic/scenes");
    let ws = config.join("plugin_config/obs-websocket");
    let output = root.join("clips");
    for dir in [&profile, &scenes, &ws, &output] {
        fs::create_dir_all(dir)?;
    }
    let port = std::net::TcpListener::bind("127.0.0.1:0")?
        .local_addr()?
        .port();
    let password = generate_ws_password()?;
    fs::write(
        ws.join("config.json"),
        serde_json::to_vec(&serde_json::json!({
            "server_enabled":true,"server_port":port,"auth_required":true,
            "server_password":password,"first_load":false,"alerts_enabled":false
        }))?,
    )?;
    fs::write(
        config.join("global.ini"),
        "[General]\nLastVersion=553648131\nEnableAutoUpdates=false\n",
    )?;
    fs::write(
        config.join("user.ini"),
        "[General]\nFirstRun=true\nConfirmOnExit=false\n[Basic]\nProfile=FlareCapture\nProfileDir=FlareCapture\nSceneCollection=FlareCapture\nSceneCollectionFile=FlareCapture.json\n[BasicWindow]\nSysTrayEnabled=true\n",
    )?;
    let bars = root.join("bars.mkv");
    let reference = make_bars(&bars).await?;
    let fps = validated_fps(
        std::env::var("FLARE_TEST_FPS")
            .ok()
            .and_then(|v| v.parse::<u32>().ok())
            .unwrap_or(120),
    );
    let seconds = if fps > 60 { 30 } else { 15 };
    let preset = match std::env::var("FLARE_TEST_PRESET").as_deref() {
        Ok("balanced") => AmdPreset::Balanced,
        _ => AmdPreset::Quality,
    };
    let motion = root.join("motion.png");
    // A moving, textured lower strip exercises inter-frame motion while
    // leaving the fixed HDR samples in the middle of the frame intact.
    image::RgbImage::from_fn(2560, 576, |x, y| {
        let seed = ((x / 3) ^ ((y / 3) * 4099)).wrapping_mul(2654435761);
        image::Rgb([(seed >> 24) as u8, (seed >> 12) as u8, (seed >> 7) as u8])
    })
    .save(&motion)?;
    fs::write(
        scenes.join("FlareCapture.json"),
        serde_json::to_vec(&serde_json::json!({
            "name":"FlareCapture","current_scene":"Capture","current_program_scene":"Capture",
            "sources":[
                {"id":"scene","name":"Capture","settings":{"id_counter":3,"items":[
                    {"name":"Fallback","id":2,"visible":true,"scale":{"x":1.0,"y":1.0}},
                    {"name":"Bars","id":1,"visible":true,"scale":{"x":1.0,"y":1.0}},
                    {"name":"Motion","id":3,"visible":true,"pos":{"x":0.0,"y":864.0},"scale":{"x":1.0,"y":1.0}}
                ]}},
                {"id":"color_source","versioned_id":"color_source_v3","name":"Fallback","settings":{"width":1280,"height":720}},
                {"id":"image_source","name":"Motion","settings":{"file":motion},"filters":[
                    {"id":"scroll_filter","name":"Pan","settings":{"speed_x":480.0,"speed_y":240.0,"loop":true}}]},
                {"id":"ffmpeg_source","name":"Bars","settings":{
                    "is_local_file":true,"local_file":bars,"looping":true
                }}
            ]
        }))?,
    )?;
    let ini = include_str!("../../../obs_blueprint/profile/FlareCapture/basic.ini");
    fs::write(profile.join("basic.ini"), ini)?;
    let file = profile.join("recordEncoder.json");
    fs::write(
        &file,
        choose_encoder(GpuVendor::Amd, "RX 9060 XT", 16, None).record_encoder_json,
    )?;
    profile::sync_before_launch(&config, &ObsConfig::default(), Some(&output), Some(true))?;
    let output = output.join("_staging");
    let bin = root.join("bin/64bit");
    let mut child = Command::new(bin.join("obs64.exe"))
        .current_dir(&bin)
        .args([
            "--portable",
            "--minimize-to-tray",
            "--disable-updater",
            "--disable-missing-files-check",
        ])
        .kill_on_drop(true)
        .spawn()?;
    let result = timeout(Duration::from_secs(85), async {
        let mut backend = ObsBackend::new(ObsConfig {
            ws_host:"127.0.0.1".into(), ws_port:port, ws_password:Some(password),
            capture_method:CaptureMethod::Game, ..Default::default()
        });
        let client = timeout(Duration::from_secs(20), async {
            loop {
                if let Ok(c) = backend.connect_ws().await {
                    break Arc::new(c);
                }
                sleep(Duration::from_millis(400)).await;
            }
        })
        .await?;
        anyhow::ensure!(client.profiles().current().await? == "FlareCapture");
        let initial_path = client.profiles().parameter("AdvOut","RecFilePath").await?;
        anyhow::ensure!(initial_path.value.map(PathBuf::from).as_ref() == Some(&output));
        // A live output-folder change must use the running instance. Both
        // settings directories and every output stay in the disposable tree.
        *backend.client.write().await = Some(client.clone());
        let mut cfg = Config { output_dir:root.join("new clips"), ..Default::default() };
        cfg.backend.obs = backend.config.clone();
        backend.sync_config(&cfg).await;
        let output = cfg.output_dir.join("_staging");
        anyhow::ensure!(output.is_dir());
        // Exercise the real scene-item path using bars in place of the game
        // and a solid color in place of the desktop, without a game hook.
        use obws::requests::{scene_items::SetEnabled, scenes::SceneId};
        let scene = SceneId::Name("Capture");
        let items = client.scene_items();
        anyhow::ensure!(capture::configure(&client, CaptureMethod::Game, true).await.is_err());
        let pair = capture::Pair {display:2, game:1};
        timeout(Duration::from_secs(5), async {
            while items.transform(scene,1).await?.source_width <= 0. {
                sleep(Duration::from_millis(100)).await;
            }
            Ok::<_,anyhow::Error>(())
        }).await??;
        let client_ref = &client;
        let wait_display = |visible| async move {
            timeout(Duration::from_secs(2), async {
                while client_ref.scene_items().enabled(scene,2).await? != visible {
                    sleep(Duration::from_millis(50)).await;
                }
                Ok::<_,anyhow::Error>(())
            }).await?
        };
        let watcher = pair.watch(client.clone())?;
        wait_display(false).await?;
        items.set_enabled(SetEnabled {scene, item_id:1, enabled:false}).await?;
        wait_display(true).await?;
        items.set_enabled(SetEnabled {scene, item_id:1, enabled:true}).await?;
        wait_display(false).await?;
        // Transform events must switch back immediately, before the 5s recovery poll.
        items.set_enabled(SetEnabled {scene, item_id:2, enabled:true}).await?;
        capture::fit(&client, 1, &client.config().video_settings().await?).await?;
        wait_display(false).await?;
        println!("Verified automatic OBS event fallback and recovery on synthetic sources");
        let replay = client.replay_buffer();
        watcher.abort();
        let change = |q| VideoSettings {
            fps: if q == 18 {60} else {fps},
            preset: if q == 18 {None} else {Some(preset)},
            cqp: q,
            seconds,
        };
        let apply = |q| apply_live_video(&client, "FlareCapture", change(q), &file);
        anyhow::ensure!(apply(18).await? == VideoUpdate::Current);
        anyhow::ensure!(!replay.status().await?);
        start_replay_verified(&client).await?;
        sleep(Duration::from_secs(2)).await;
        anyhow::ensure!(replay.status().await?);
        client.recording().start().await?;
        // Allow an initial keyframe and at least one full GOP while replay is active.
        sleep(Duration::from_secs(6)).await;
        anyhow::ensure!(apply(16).await? == VideoUpdate::AfterRecording);
        anyhow::ensure!(client.recording().status().await?.active);
        let saved = PathBuf::from(client.recording().stop().await?);
        timeout(Duration::from_secs(10), async {
            while client.recording().status().await?.active {
                sleep(Duration::from_millis(100)).await;
            }
            Ok::<_,anyhow::Error>(())
        }).await??;
        anyhow::ensure!(saved.starts_with(&output));
        anyhow::ensure!(crate::backend::hdr_video::is_pq(&saved).await);
        let fixed = crate::backend::hdr_video::finalize(&saved)?;
        println!("Recording header updated {fixed}");
        compare_bars(&saved, reference).await?;
        verify_headers(&saved).await?;
        anyhow::ensure!(apply(16).await? == VideoUpdate::Current);
        anyhow::ensure!(replay.status().await?);
        let actual_video = client.config().video_settings().await?;
        anyhow::ensure!(rate_matches(&actual_video,fps,1));
        sleep(Duration::from_secs(1)).await;
        let before = CaptureHealth::read(&client, Some(16)).await?;
        client.recording().start().await?;
        sleep(Duration::from_secs(6)).await;
        anyhow::ensure!(client.recording().status().await?.active && replay.status().await?);
        let simultaneous = PathBuf::from(client.recording().stop().await?);
        anyhow::ensure!(simultaneous.starts_with(&output));
        sleep(Duration::from_secs(u64::from(seconds) - 3)).await;
        let health = CaptureHealth::read(&client, Some(16)).await?;
        println!("OBS health {health:?} start counters {:?}",before.stats);
        anyhow::ensure!(health.stats.render_total_frames > before.stats.render_total_frames);
        anyhow::ensure!(health.stats.output_total_frames > before.stats.output_total_frames);
        anyhow::ensure!(health.video.output_width == 2560 && health.video.output_height == 1440);
        anyhow::ensure!(health.hdr == Some(true) && health.encoder.as_deref() == Some("av1_texture_amf"));
        anyhow::ensure!(health.replay_limit_mb == Some(recommended_replay_buffer_ram_mb(seconds,16,fps)));
        replay.save().await?;
        let path = loop {
            if let Ok(path) = replay.last_replay().await
                && !path.is_empty()
            {
                break PathBuf::from(path);
            }
            sleep(Duration::from_millis(200)).await;
        };
        anyhow::ensure!(path.starts_with(&output));
        pause_replay(&client).await?;
        crate::backend::hdr_video::finalize(&simultaneous)?;
        let recording = Command::new("ffprobe").args(["-v","error","-select_streams","v:0","-show_entries","stream=avg_frame_rate,width,height,color_transfer,pix_fmt","-of","json"])
            .arg(&simultaneous).output().await?;
        let recording:serde_json::Value = serde_json::from_slice(&recording.stdout)?;
        let recorded = &recording["streams"][0];
        println!("Concurrent recording {recorded}");
        anyhow::ensure!(recorded["avg_frame_rate"] == format!("{fps}/1")
            && recorded["width"]==2560 && recorded["height"]==1440
            && recorded["color_transfer"]=="smpte2084" && recorded["pix_fmt"]=="yuv420p10le");
        let updated = crate::backend::hdr_video::finalize(&path)?;
        println!("HDR configuration updated {updated}");
        anyhow::ensure!(!crate::backend::hdr_video::finalize(&path)?);
        let probe = Command::new("ffprobe")
            .args([
                "-v",
                "error",
                "-select_streams",
                "v:0",
                "-show_data",
                "-show_entries",
                "stream=duration,codec_name,width,height,avg_frame_rate,color_primaries,color_transfer,color_space,pix_fmt,extradata",
                "-of",
                "json",
            ])
            .arg(&path)
            .output()
            .await?;
        let report: serde_json::Value = serde_json::from_slice(&probe.stdout)?;
        let stream = &report["streams"][0];
        println!("Saved replay {stream}");
        anyhow::ensure!(stream["avg_frame_rate"] == format!("{fps}/1"));
        anyhow::ensure!(stream["color_primaries"]=="bt2020" && stream["color_transfer"]=="smpte2084" && stream["color_space"]=="bt2020nc" && stream["pix_fmt"]=="yuv420p10le");
        let duration = stream["duration"].as_str().unwrap_or("0").parse::<f64>()?;
        anyhow::ensure!((f64::from(seconds)-2.1..=f64::from(seconds)+0.2).contains(&duration) && stream["codec_name"] == "av1");
        let pts = Command::new("ffprobe")
            .args(["-v","error","-select_streams","v:0","-show_entries","packet=pts_time","-of","csv=p=0"])
            .arg(&path).output().await?;
        anyhow::ensure!(pts.status.success());
        let mut times = std::str::from_utf8(&pts.stdout)?.lines().map(str::parse::<f64>).collect::<Result<Vec<_>,_>>()?;
        times.sort_by(f64::total_cmp);
        let max_error = times.windows(2).map(|w| (w[1]-w[0]-1./fps as f64).abs()).fold(0f64,f64::max);
        println!("{} replay frames, maximum frame interval error {:.3} ms",times.len(), max_error*1000.);
        anyhow::ensure!(times.len() > (seconds-3) as usize*fps as usize && max_error < 0.001);
        let motion_frames = Command::new("ffmpeg")
            .args(["-v","error","-threads","4","-ss","3","-i"]).arg(&path)
            .args(["-vf","crop=256:96:800:1024,format=gray","-frames:v",&fps.to_string(),"-fps_mode","passthrough","-f","rawvideo","pipe:1"])
            .output().await?;
        let (frames, tail) = motion_frames.stdout.as_chunks::<{256*96}>();
        anyhow::ensure!(tail.is_empty());
        let repeated = frames.windows(2).filter(|pair| {
            pair[0].iter().zip(&pair[1]).map(|(a,b)| a.abs_diff(*b) as usize).sum::<usize>() < 4 * 256 * 96
        }).count();
        println!("Motion check {} frames, {repeated} near duplicates",frames.len());
        anyhow::ensure!(motion_frames.status.success() && frames.len()==fps as usize && repeated < frames.len()/4);
        compare_bars(&path, reference).await?;
        verify_headers(&path).await?;
        anyhow::ensure!(crate::backend::hdr_video::is_pq(&path).await);
        let preview = crate::ui::preview::thumbnail(&path).await.unwrap();
        for (i,expected) in [0u8,186,229,246].into_iter().enumerate() {
            let center = (90*320+20+40*i)*4;
            let actual = &preview[center..center+3];
            println!("Preview bar {i} expected {expected}, got {actual:?}");
            anyhow::ensure!(actual.iter().all(|v| v.abs_diff(expected)<=3));
        }
        for target in [90,30,60] {
            let change = VideoSettings {fps:target,..change(16)};
            anyhow::ensure!(apply_live_video(&client, "FlareCapture", change, &file).await? == VideoUpdate::Current);
            anyhow::ensure!(!replay.status().await?);
            anyhow::ensure!(rate_matches(&client.config().video_settings().await?,target,1));
        }
        Ok::<_, anyhow::Error>(())
    })
    .await;
    graceful_shutdown_obs_child(&mut child).await;
    if child.try_wait()?.is_none() {
        child.kill().await?;
    }
    let mut levels = Vec::new();
    for entry in fs::read_dir(config.join("logs"))? {
        let log = fs::read_to_string(entry?.path())?;
        for line in log.lines() {
            if let Some((_, q)) = line.split_once("cqp:") {
                levels.push(q.trim().to_owned());
            }
            if [
                "preset:",
                "gop_size:",
                "b-frames:",
                "pre_analysis:",
                "rate_control:",
                "cqp:",
                "lagged frames",
                "skipped frames",
                "failed",
                "[error]",
            ]
            .iter()
            .any(|s| line.contains(s))
            {
                println!("{line}");
            }
        }
    }
    result??;
    anyhow::ensure!(
        levels.starts_with(&["18".to_owned()]) && levels.last().is_some_and(|q| q == "16"),
        "Unexpected CQP levels {levels:?}"
    );
    Ok(())
}

// Black, 80/300/1000 nits, RGB and an out-of-709 red. Generate the reference
// with the native screenshot pipeline, then feed lossless PQ video to OBS.
async fn make_bars(path: &Path) -> anyhow::Result<[[u16; 3]; 8]> {
    use crate::backend::native_still::color::{
        bt2020_rgb_to_ycbcr_10bit_full, scrgb_linear_to_pq, scrgb_to_bt2020_linear,
    };
    let bars = [
        [0.; 3],
        [1.; 3],
        [3.75; 3],
        [12.5; 3],
        [4., 0., 0.],
        [0., 4., 0.],
        [0., 0., 4.],
        [5., -0.15, -0.06],
    ];
    let reference = bars.map(|[r, g, b]| {
        let [r, g, b] = scrgb_to_bt2020_linear(r, g, b).map(scrgb_linear_to_pq);
        let (y, u, v) = bt2020_rgb_to_ycbcr_10bit_full(r, g, b);
        let limited = |c: u16| (512.0 + (c as f32 - 512.0) * 896.0 / 1023.0).round() as u16;
        [
            (64.0 + y as f32 * 876.0 / 1023.0).round() as u16,
            limited(u),
            limited(v),
        ]
    });
    let raw = path.with_extension("yuv");
    let mut data = Vec::<u16>::new();
    for (plane, width) in [2560, 1280, 1280].into_iter().enumerate() {
        for _ in 0..width * 9 / 16 {
            for bar in reference {
                data.extend(std::iter::repeat_n(bar[plane], width / 8));
            }
        }
    }
    fs::write(&raw, bytemuck::cast_slice(&data))?;
    let status = Command::new("ffmpeg")
        .args([
            "-v",
            "error",
            "-f",
            "rawvideo",
            "-pix_fmt",
            "yuv420p10le",
            "-s",
            "2560x1440",
            "-color_range","tv","-colorspace","bt2020nc","-color_primaries","bt2020","-color_trc","smpte2084",
            "-r",
            "2",
            "-i",
        ])
        .arg(raw)
        .args([
            "-vf",
            "loop=loop=9:size=1:start=0",
            "-c:v",
            "libx265","-preset","ultrafast","-x265-params",
            "lossless=1:log-level=error:pools=2:colorprim=bt2020:transfer=smpte2084:colormatrix=bt2020nc:max-cll=1000,300:master-display=G(13250,34500)B(7500,3000)R(34000,16000)WP(15635,16450)L(10000000,0)",
            "-threads",
            "2",
            "-color_range",
            "tv",
            "-colorspace",
            "bt2020nc",
            "-color_primaries",
            "bt2020",
            "-color_trc",
            "smpte2084",
        ])
        .arg(path)
        .status()
        .await?;
    anyhow::ensure!(status.success());
    compare_bars(path, reference).await?;
    Ok(reference)
}

async fn compare_bars(path: &Path, reference: [[u16; 3]; 8]) -> anyhow::Result<()> {
    let frame = Command::new("ffmpeg")
        .args(["-v", "error", "-threads", "2", "-ss", "3", "-i"])
        .arg(path)
        .args([
            "-frames:v",
            "1",
            "-pix_fmt",
            "yuv420p10le",
            "-f",
            "rawvideo",
            "pipe:1",
        ])
        .output()
        .await?;
    anyhow::ensure!(frame.status.success() && frame.stdout.len() == 2560 * 1440 * 3);
    let read =
        |index: usize| u16::from_le_bytes([frame.stdout[index * 2], frame.stdout[index * 2 + 1]]);
    let n = 2560 * 1440;
    let mut worst = 0;
    for (i, expected) in reference.into_iter().enumerate() {
        let x = 160 + 320 * i;
        let actual = [
            read(n / 2 + x),
            read(n + n / 8 + x / 2),
            read(n + n / 4 + n / 8 + x / 2),
        ];
        println!("Bar {i} screenshot {expected:?} replay {actual:?}");
        for (a, b) in actual.into_iter().zip(expected) {
            worst = worst.max(a.abs_diff(b));
        }
    }
    anyhow::ensure!(worst <= 5, "Largest 10-bit YUV error was {worst}");
    Ok(())
}

async fn verify_headers(path: &Path) -> anyhow::Result<()> {
    let trace = Command::new("ffmpeg")
        .args(["-hide_banner", "-v", "info", "-i"])
        .arg(path)
        .args([
            "-an",
            "-frames:v",
            "1",
            "-c:v",
            "copy",
            "-bsf:v",
            "trace_headers",
            "-f",
            "null",
            "-",
        ])
        .output()
        .await?;
    let log = String::from_utf8_lossy(&trace.stderr);
    for (key, value) in [
        ("color_primaries", 9),
        ("transfer_characteristics", 16),
        ("matrix_coefficients", 9),
    ] {
        let count = log
            .lines()
            .filter(|l| l.contains(key) && l.trim().ends_with(&format!("= {value}")))
            .count();
        anyhow::ensure!(
            count >= 2,
            "Expected both AV1 headers to specify {key}, got {count}"
        );
    }
    Ok(())
}
