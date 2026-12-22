/// Fallback folder name when no identifiable game/application window is active.
pub const FALLBACK_GAME_NAME: &str = "Desktop";

/// Detects the active foreground game/window on demand (zero background polling).
/// Full Win32 foreground window + process executable lookup will be wired in Phase 1.
#[allow(dead_code)]
pub fn detect_active_game() -> String {
    FALLBACK_GAME_NAME.to_string()
}

/// Sanitizes a window title or executable name into a safe Windows folder name.
#[allow(dead_code)]
pub fn sanitize_game_name(raw: &str) -> String {
    let cleaned: String = raw
        .chars()
        .map(|c| match c {
            '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*' => '_',
            c if c.is_control() => ' ',
            other => other,
        })
        .collect();

    let collapsed = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    let trimmed = collapsed.trim_matches(|c| c == '.' || c == ' ');

    if trimmed.is_empty() {
        FALLBACK_GAME_NAME.to_string()
    } else {
        trimmed.chars().take(64).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitizes_invalid_windows_filename_chars() {
        assert_eq!(
            sanitize_game_name("Cyberpunk 2077: Phantom Liberty?"),
            "Cyberpunk 2077_ Phantom Liberty_"
        );
        assert_eq!(sanitize_game_name("   ...  "), FALLBACK_GAME_NAME);
        assert_eq!(sanitize_game_name("Elden Ring"), "Elden Ring");
    }
}
