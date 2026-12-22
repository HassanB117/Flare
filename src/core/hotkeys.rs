use std::collections::HashMap;
use std::sync::{Arc, RwLock};

use anyhow::{Context, Result, bail};
use global_hotkey::GlobalHotKeyManager;
use global_hotkey::hotkey::{Code, HotKey, Modifiers};
use tracing::{info, warn};

use crate::config::HotkeyConfig;
use crate::core::FlareAction;

pub type HotkeyActionMap = Arc<RwLock<HashMap<u32, FlareAction>>>;

/// Manages native Win32 global hotkeys (`RegisterHotKey`) with zero polling.
pub struct HotkeyRegistry {
    manager: GlobalHotKeyManager,
    registered: Vec<HotKey>,
    action_map: HotkeyActionMap,
}

impl HotkeyRegistry {
    pub fn new(action_map: HotkeyActionMap) -> Result<Self> {
        let manager =
            GlobalHotKeyManager::new().context("failed to initialize GlobalHotKeyManager")?;
        Ok(Self {
            manager,
            registered: Vec::new(),
            action_map,
        })
    }

    /// Replaces all registered global hotkeys from `HotkeyConfig`.
    pub fn apply_config(&mut self, cfg: &HotkeyConfig) -> Result<()> {
        self.unregister_all();

        let bindings = [
            (&cfg.save_replay, FlareAction::SaveReplay, "save_replay"),
            (
                &cfg.toggle_recording,
                FlareAction::ToggleRecording,
                "toggle_recording",
            ),
            (&cfg.screenshot, FlareAction::TakeScreenshot, "screenshot"),
        ];

        let mut new_map = HashMap::new();
        for (spec, action, label) in bindings {
            if spec.trim().is_empty() {
                continue;
            }
            match parse_hotkey(spec) {
                Ok(hk) => match self.manager.register(hk) {
                    Ok(()) => {
                        info!(binding = spec, action = label, "Registered global hotkey");
                        new_map.insert(hk.id(), action);
                        self.registered.push(hk);
                    }
                    Err(err) => {
                        warn!(
                            binding = spec,
                            action = label,
                            error = %err,
                            "Failed to register global hotkey (may already be in use by another app)"
                        );
                    }
                },
                Err(err) => {
                    warn!(binding = spec, action = label, error = %err, "Invalid hotkey syntax");
                }
            }
        }

        if let Ok(mut guard) = self.action_map.write() {
            *guard = new_map;
        }
        Ok(())
    }

    pub fn unregister_all(&mut self) {
        if !self.registered.is_empty() {
            let _ = self.manager.unregister_all(&self.registered);
            self.registered.clear();
        }
        if let Ok(mut guard) = self.action_map.write() {
            guard.clear();
        }
    }
}

impl Drop for HotkeyRegistry {
    fn drop(&mut self) {
        self.unregister_all();
    }
}

/// Parses a human-friendly shortcut like `"Ctrl+Shift+F10"` or `"Alt+F9"` into a `HotKey`.
pub fn parse_hotkey(spec: &str) -> Result<HotKey> {
    let mut mods = Modifiers::empty();
    let mut key: Option<Code> = None;

    for raw_token in spec.split('+') {
        let token = raw_token.trim();
        if token.is_empty() {
            continue;
        }
        match token.to_ascii_lowercase().as_str() {
            "ctrl" | "control" => mods |= Modifiers::CONTROL,
            "shift" => mods |= Modifiers::SHIFT,
            "alt" => mods |= Modifiers::ALT,
            "win" | "super" | "meta" => mods |= Modifiers::META,
            other => {
                if key.is_some() {
                    bail!("multiple primary keys in hotkey '{spec}'");
                }
                key = Some(parse_key_code(other)?);
            }
        }
    }

    let code = key.with_context(|| format!("missing primary key in hotkey '{spec}'"))?;
    let opt_mods = if mods.is_empty() { None } else { Some(mods) };
    Ok(HotKey::new(opt_mods, code))
}

fn parse_key_code(token: &str) -> Result<Code> {
    let code = match token {
        "f1" => Code::F1,
        "f2" => Code::F2,
        "f3" => Code::F3,
        "f4" => Code::F4,
        "f5" => Code::F5,
        "f6" => Code::F6,
        "f7" => Code::F7,
        "f8" => Code::F8,
        "f9" => Code::F9,
        "f10" => Code::F10,
        "f11" => Code::F11,
        "f12" => Code::F12,
        "f13" => Code::F13,
        "f14" => Code::F14,
        "f15" => Code::F15,
        "f16" => Code::F16,
        "f17" => Code::F17,
        "f18" => Code::F18,
        "f19" => Code::F19,
        "f20" => Code::F20,
        "f21" => Code::F21,
        "f22" => Code::F22,
        "f23" => Code::F23,
        "f24" => Code::F24,
        "a" => Code::KeyA,
        "b" => Code::KeyB,
        "c" => Code::KeyC,
        "d" => Code::KeyD,
        "e" => Code::KeyE,
        "f" => Code::KeyF,
        "g" => Code::KeyG,
        "h" => Code::KeyH,
        "i" => Code::KeyI,
        "j" => Code::KeyJ,
        "k" => Code::KeyK,
        "l" => Code::KeyL,
        "m" => Code::KeyM,
        "n" => Code::KeyN,
        "o" => Code::KeyO,
        "p" => Code::KeyP,
        "q" => Code::KeyQ,
        "r" => Code::KeyR,
        "s" => Code::KeyS,
        "t" => Code::KeyT,
        "u" => Code::KeyU,
        "v" => Code::KeyV,
        "w" => Code::KeyW,
        "x" => Code::KeyX,
        "y" => Code::KeyY,
        "z" => Code::KeyZ,
        "0" => Code::Digit0,
        "1" => Code::Digit1,
        "2" => Code::Digit2,
        "3" => Code::Digit3,
        "4" => Code::Digit4,
        "5" => Code::Digit5,
        "6" => Code::Digit6,
        "7" => Code::Digit7,
        "8" => Code::Digit8,
        "9" => Code::Digit9,
        "printscreen" | "prtsc" => Code::PrintScreen,
        "insert" | "ins" => Code::Insert,
        "delete" | "del" => Code::Delete,
        "home" => Code::Home,
        "end" => Code::End,
        "pageup" | "pgup" => Code::PageUp,
        "pagedown" | "pgdn" => Code::PageDown,
        "space" => Code::Space,
        "pause" => Code::Pause,
        "numpad0" | "num0" => Code::Numpad0,
        "numpad1" | "num1" => Code::Numpad1,
        "numpad2" | "num2" => Code::Numpad2,
        "numpad3" | "num3" => Code::Numpad3,
        "numpad4" | "num4" => Code::Numpad4,
        "numpad5" | "num5" => Code::Numpad5,
        "numpad6" | "num6" => Code::Numpad6,
        "numpad7" | "num7" => Code::Numpad7,
        "numpad8" | "num8" => Code::Numpad8,
        "numpad9" | "num9" => Code::Numpad9,
        _ => bail!("unsupported key '{token}'"),
    };
    Ok(code)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_standard_hotkeys() {
        let hk = parse_hotkey("Ctrl+Shift+F10").expect("valid hotkey");
        assert_eq!(
            hk,
            HotKey::new(Some(Modifiers::CONTROL | Modifiers::SHIFT), Code::F10)
        );

        let hk2 = parse_hotkey("F12").expect("single function key");
        assert_eq!(hk2, HotKey::new(None, Code::F12));
    }

    #[test]
    fn rejects_invalid_hotkeys() {
        assert!(parse_hotkey("Ctrl+Shift").is_err());
        assert!(parse_hotkey("Ctrl+NotAKey").is_err());
        assert!(parse_hotkey("Ctrl+F9+F10").is_err());
    }
}
