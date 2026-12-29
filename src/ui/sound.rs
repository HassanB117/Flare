//! Embedded mono PCM cues. The worker owns the buffer until WinMM finishes.
use crate::config::{NotificationConfig, SoundCue, SoundPack};
use std::sync::{
    OnceLock,
    atomic::{AtomicBool, Ordering},
    mpsc,
};
use windows::Win32::Media::Audio::{
    HWAVEOUT, PlaySoundW, SND_MEMORY, SND_NODEFAULT, SND_SYNC, WAVEFORMATEX, waveOutClose,
    waveOutOpen,
};
use windows::core::PCWSTR;

pub const CUES: [(SoundCue, &str); 5] = [
    (SoundCue::Screenshot, "Screenshot shutter"),
    (SoundCue::Replay, "Replay saved"),
    (SoundCue::Start, "Recording started"),
    (SoundCue::Stop, "Recording stopped"),
    (SoundCue::Error, "Error"),
];

fn wav(pack: SoundPack, cue: SoundCue) -> &'static [u8] {
    macro_rules! sounds {
        ($name:literal) => {
            match cue {
                SoundCue::Screenshot => {
                    include_bytes!(concat!("../../assets/sounds/", $name, "-Screenshot.wav"))
                }
                SoundCue::Replay => {
                    include_bytes!(concat!("../../assets/sounds/", $name, "-Replay.wav"))
                }
                SoundCue::Start => {
                    include_bytes!(concat!("../../assets/sounds/", $name, "-Start.wav"))
                }
                SoundCue::Stop => {
                    include_bytes!(concat!("../../assets/sounds/", $name, "-Stop.wav"))
                }
                SoundCue::Error => {
                    include_bytes!(concat!("../../assets/sounds/", $name, "-Error.wav"))
                }
            }
        };
    }
    match pack {
        SoundPack::Minimal => sounds!("Minimal"),
        SoundPack::Mechanical => sounds!("Mechanical"),
        SoundPack::Digital => sounds!("Digital"),
    }
}

fn samples(pack: SoundPack, cue: SoundCue, volume: u8) -> Vec<u8> {
    let mut data = wav(pack, cue).to_vec();
    // All assets have the canonical 44-byte PCM header, checked below.
    for bytes in data[44..].as_chunks_mut::<2>().0 {
        let value = i32::from(i16::from_le_bytes(*bytes)) * i32::from(volume.min(100)) / 100;
        *bytes = (value as i16).to_le_bytes();
    }
    data
}

pub fn play(cfg: &NotificationConfig, cue: SoundCue) {
    if cfg.sound && !cfg.muted_cues.contains(&cue) {
        preview(cfg.sound_pack, cue, cfg.volume);
    }
}

static ALLOWED: AtomicBool = AtomicBool::new(true);

pub fn available() -> bool {
    ALLOWED.load(Ordering::Acquire)
}

pub fn allow_playback(allowed: bool) {
    ALLOWED.store(allowed, Ordering::Release);
}

// Keep an inactive session registered so the OBS exclusion already matches
// our PID before PlaySound starts, including after long periods of silence.
fn open_session() -> HWAVEOUT {
    let mut handle = HWAVEOUT::default();
    let format = WAVEFORMATEX {
        wFormatTag: 1,
        nChannels: 2,
        nSamplesPerSec: 48000,
        nAvgBytesPerSec: 192000,
        nBlockAlign: 4,
        wBitsPerSample: 16,
        cbSize: 0,
    };
    let result = unsafe {
        waveOutOpen(
            Some(&mut handle),
            u32::MAX,
            &format,
            None,
            None,
            Default::default(),
        )
    };
    if result != 0 {
        tracing::warn!(result, "Could not register Flare audio session");
    }
    handle
}

type Cue = (SoundPack, SoundCue, u8);
fn player() -> &'static mpsc::SyncSender<Option<Cue>> {
    static PLAYER: OnceLock<mpsc::SyncSender<Option<Cue>>> = OnceLock::new();
    PLAYER.get_or_init(|| {
        let (tx, rx) = mpsc::sync_channel(1);
        std::thread::spawn(move || {
            let mut session = HWAVEOUT::default();
            for request in rx {
                let Some((pack, cue, volume)) = request else {
                    if !session.0.is_null() {
                        unsafe {
                            waveOutClose(session);
                        }
                    }
                    session = open_session();
                    continue;
                };
                if !available() {
                    continue;
                }
                let data = samples(pack, cue, volume);
                let played = unsafe {
                    PlaySoundW(
                        PCWSTR(data.as_ptr().cast()),
                        None,
                        SND_MEMORY | SND_NODEFAULT | SND_SYNC,
                    )
                };
                if !played.as_bool() {
                    tracing::warn!(?pack, ?cue, "Could not play notification sound");
                }
            }
        });
        tx
    })
}

pub fn prepare_capture() {
    allow_playback(false);
    let _ = player().try_send(None);
}

pub fn preview(pack: SoundPack, cue: SoundCue, volume: u8) {
    if volume != 0 && available() {
        let _ = player().try_send(Some((pack, cue, volume)));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "requires a Windows audio output device"]
    fn windows_accepts_silent_cues() {
        for pack in [
            SoundPack::Minimal,
            SoundPack::Mechanical,
            SoundPack::Digital,
        ] {
            for (cue, _) in CUES {
                let data = samples(pack, cue, 0);
                let ok = unsafe {
                    PlaySoundW(
                        PCWSTR(data.as_ptr().cast()),
                        None,
                        SND_MEMORY | SND_NODEFAULT | SND_SYNC,
                    )
                };
                assert!(ok.as_bool(), "{pack:?} {cue:?}");
            }
        }
    }

    #[test]
    fn all_cues_are_distinct_pcm16_and_volume_preserves_headers() {
        let mut unique = std::collections::HashSet::new();
        for pack in [
            SoundPack::Minimal,
            SoundPack::Mechanical,
            SoundPack::Digital,
        ] {
            for (cue, _) in CUES {
                let data = wav(pack, cue);
                assert!(unique.insert(data));
                assert_eq!(&data[..4], b"RIFF");
                assert_eq!(&data[8..16], b"WAVEfmt ");
                assert_eq!(&data[20..24], &[1, 0, 1, 0]);
                assert_eq!(&data[34..40], b"\x10\x00data");
                assert_eq!(
                    data.len() - 44,
                    u32::from_le_bytes(data[40..44].try_into().unwrap()) as usize
                );
                assert_eq!(samples(pack, cue, 100), data);
                let silent = samples(pack, cue, 0);
                assert_eq!(&silent[..44], &data[..44]);
                assert!(silent[44..].iter().all(|b| *b == 0));
            }
        }
    }

    #[test]
    fn old_settings_default_to_minimal_and_pack_choice_roundtrips() {
        let mut cfg: NotificationConfig = toml::from_str("toast = true\nsound = false").unwrap();
        assert_eq!(cfg.sound_pack, SoundPack::Minimal);
        assert!(!cfg.sound);
        cfg.sound_pack = SoundPack::Digital;
        cfg.muted_cues.push(SoundCue::Error);
        let saved = toml::to_string(&cfg).unwrap();
        assert_eq!(toml::from_str::<NotificationConfig>(&saved).unwrap(), cfg);
    }
}
