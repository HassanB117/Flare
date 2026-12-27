//! Converts interactive `egui::Key` + `egui::Modifiers` captures into Flare's `config.toml` hotkey strings.

use eframe::egui::{Key, Modifiers};

use crate::core::hotkeys::parse_hotkey;

/// Converts an `egui` key press + modifiers into a validated Flare hotkey string
/// (e.g., `"Ctrl+Shift+F10"`). Returns `None` if the key is unsupported or `Escape`.
pub fn egui_combo_to_hotkey_string(modifiers: Modifiers, key: Key) -> Option<String> {
    let key_token = egui_key_to_token(key)?;
    let mut parts: Vec<&str> = Vec::new();
    if modifiers.ctrl {
        parts.push("Ctrl");
    }
    if modifiers.alt {
        parts.push("Alt");
    }
    if modifiers.shift {
        parts.push("Shift");
    }
    if modifiers.mac_cmd || modifiers.command && !modifiers.ctrl {
        parts.push("Win");
    }
    parts.push(key_token);

    let combo = parts.join("+");
    // Validate with Flare's actual hotkey parser so every recorded combo is guaranteed bindable
    parse_hotkey(&combo).ok()?;
    Some(combo)
}

fn egui_key_to_token(key: Key) -> Option<&'static str> {
    Some(match key {
        Key::F1 => "F1",
        Key::F2 => "F2",
        Key::F3 => "F3",
        Key::F4 => "F4",
        Key::F5 => "F5",
        Key::F6 => "F6",
        Key::F7 => "F7",
        Key::F8 => "F8",
        Key::F9 => "F9",
        Key::F10 => "F10",
        Key::F11 => "F11",
        Key::F12 => "F12",
        Key::A => "A",
        Key::B => "B",
        Key::C => "C",
        Key::D => "D",
        Key::E => "E",
        Key::F => "F",
        Key::G => "G",
        Key::H => "H",
        Key::I => "I",
        Key::J => "J",
        Key::K => "K",
        Key::L => "L",
        Key::M => "M",
        Key::N => "N",
        Key::O => "O",
        Key::P => "P",
        Key::Q => "Q",
        Key::R => "R",
        Key::S => "S",
        Key::T => "T",
        Key::U => "U",
        Key::V => "V",
        Key::W => "W",
        Key::X => "X",
        Key::Y => "Y",
        Key::Z => "Z",
        Key::Num0 => "0",
        Key::Num1 => "1",
        Key::Num2 => "2",
        Key::Num3 => "3",
        Key::Num4 => "4",
        Key::Num5 => "5",
        Key::Num6 => "6",
        Key::Num7 => "7",
        Key::Num8 => "8",
        Key::Num9 => "9",
        Key::Insert => "Insert",
        Key::Home => "Home",
        Key::End => "End",
        Key::PageUp => "PageUp",
        Key::PageDown => "PageDown",
        Key::Space => "Space",
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn converts_egui_key_combos_to_valid_flare_hotkeys() {
        let mods = Modifiers {
            ctrl: true,
            shift: true,
            ..Default::default()
        };
        assert_eq!(
            egui_combo_to_hotkey_string(mods, Key::F10).as_deref(),
            Some("Ctrl+Shift+F10")
        );
        assert_eq!(
            egui_combo_to_hotkey_string(Modifiers::ALT, Key::S).as_deref(),
            Some("Alt+S")
        );
        assert_eq!(
            egui_combo_to_hotkey_string(Modifiers::NONE, Key::F12).as_deref(),
            Some("F12")
        );
        assert_eq!(
            egui_combo_to_hotkey_string(Modifiers::NONE, Key::Escape),
            None
        );
    }
}
