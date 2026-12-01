//! Layout-independent customizable keyboard shortcuts (`KeyboardEvent.code`) for Dore Desktop.

use dore_core::HotkeySettings;

/// Supported playback & volume actions bound to keyboard shortcuts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HotkeyAction {
    PlayPause,
    NextTrack,
    PrevTrack,
    SeekForward,
    SeekBackward,
    VolumeUp,
    VolumeDown,
    ToggleMute,
}

/// Ordered list of all configurable hotkey actions shown in Settings.
pub const ALL_HOTKEY_ACTIONS: [HotkeyAction; 8] = [
    HotkeyAction::PlayPause,
    HotkeyAction::NextTrack,
    HotkeyAction::PrevTrack,
    HotkeyAction::SeekForward,
    HotkeyAction::SeekBackward,
    HotkeyAction::VolumeUp,
    HotkeyAction::VolumeDown,
    HotkeyAction::ToggleMute,
];

impl HotkeyAction {
    /// Human-readable Russian label for Settings.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::PlayPause => "Пауза / Воспроизведение",
            Self::NextTrack => "Следующий трек",
            Self::PrevTrack => "Предыдущий трек",
            Self::SeekForward => "Перемотать вперёд (+5 с)",
            Self::SeekBackward => "Перемотать назад (−5 с)",
            Self::VolumeUp => "Увеличить громкость (+5%)",
            Self::VolumeDown => "Уменьшить громкость (−5%)",
            Self::ToggleMute => "Выключить / включить звук",
        }
    }

    /// Reads the currently assigned key combo from [`HotkeySettings`].
    #[must_use]
    pub fn get(self, settings: &HotkeySettings) -> &str {
        match self {
            Self::PlayPause => &settings.play_pause,
            Self::NextTrack => &settings.next_track,
            Self::PrevTrack => &settings.prev_track,
            Self::SeekForward => &settings.seek_forward,
            Self::SeekBackward => &settings.seek_backward,
            Self::VolumeUp => &settings.volume_up,
            Self::VolumeDown => &settings.volume_down,
            Self::ToggleMute => &settings.toggle_mute,
        }
    }

    /// Updates the key combo for `self` inside [`HotkeySettings`].
    pub fn set(self, settings: &mut HotkeySettings, combo: String) {
        match self {
            Self::PlayPause => settings.play_pause = combo,
            Self::NextTrack => settings.next_track = combo,
            Self::PrevTrack => settings.prev_track = combo,
            Self::SeekForward => settings.seek_forward = combo,
            Self::SeekBackward => settings.seek_backward = combo,
            Self::VolumeUp => settings.volume_up = combo,
            Self::VolumeDown => settings.volume_down = combo,
            Self::ToggleMute => settings.toggle_mute = combo,
        }
    }
}

/// Assigns `combo` to `action`, clearing any other action that previously used the same combo.
pub fn assign_hotkey(settings: &mut HotkeySettings, action: HotkeyAction, combo: String) {
    let trimmed = combo.trim().to_owned();
    if !trimmed.is_empty() {
        for other in ALL_HOTKEY_ACTIONS {
            if other != action && other.get(settings).eq_ignore_ascii_case(&trimmed) {
                other.set(settings, String::new());
            }
        }
    }
    action.set(settings, trimmed);
}

/// Finds which [`HotkeyAction`] matches `combo` (case-insensitive, ignoring empty bindings).
#[must_use]
pub fn match_hotkey(combo: &str, settings: &HotkeySettings) -> Option<HotkeyAction> {
    let needle = combo.trim();
    if needle.is_empty() {
        return None;
    }
    ALL_HOTKEY_ACTIONS
        .into_iter()
        .find(|action| action.get(settings).eq_ignore_ascii_case(needle))
}

/// Returns all currently active non-empty hotkey combo strings for the JS `keydown` listener.
#[must_use]
pub fn active_hotkey_codes(settings: &HotkeySettings) -> Vec<String> {
    ALL_HOTKEY_ACTIONS
        .into_iter()
        .map(|a| a.get(settings).trim().to_owned())
        .filter(|s| !s.is_empty())
        .collect()
}

/// Formats a canonical `KeyboardEvent.code` combo (e.g. `"Ctrl+ArrowRight"`) for UI display.
#[must_use]
pub fn format_hotkey_label(combo: &str) -> String {
    let trimmed = combo.trim();
    if trimmed.is_empty() {
        return "Не назначено".to_owned();
    }

    trimmed
        .split('+')
        .map(format_single_code)
        .collect::<Vec<_>>()
        .join(" + ")
}

fn format_single_code(part: &str) -> String {
    match part.trim() {
        "Ctrl" | "Alt" | "Shift" | "Meta" => part.trim().to_owned(),
        "Space" => "Пробел".to_owned(),
        "ArrowRight" => "→".to_owned(),
        "ArrowLeft" => "←".to_owned(),
        "ArrowUp" => "↑".to_owned(),
        "ArrowDown" => "↓".to_owned(),
        "BracketLeft" => "[".to_owned(),
        "BracketRight" => "]".to_owned(),
        "Minus" => "−".to_owned(),
        "Equal" => "=".to_owned(),
        "Comma" => ",".to_owned(),
        "Period" => ".".to_owned(),
        "Slash" => "/".to_owned(),
        "Backquote" => "`".to_owned(),
        other => {
            if let Some(letter) = other.strip_prefix("Key") {
                letter.to_owned()
            } else if let Some(digit) = other.strip_prefix("Digit") {
                digit.to_owned()
            } else if let Some(np) = other.strip_prefix("Numpad") {
                format!("Num {np}")
            } else {
                other.to_owned()
            }
        }
    }
}

/// Global window `keydown` listener installed once from `App()`.
///
/// Communicates with Rust via `dioxus.send("REC:<combo>" | "ACT:<combo>")` and reads
/// `window.__doreRecordingHotkey` and `window.__doreActiveHotkeys`.
pub const HOTKEY_LISTENER_JS: &str = r#"
(function() {
  if (window.__doreHotkeyListenerInstalled) return;
  window.__doreHotkeyListenerInstalled = true;
  window.__doreRecordingHotkey = window.__doreRecordingHotkey || false;
  window.__doreActiveHotkeys = window.__doreActiveHotkeys || [];

  const MOD_CODES = new Set([
    'ControlLeft', 'ControlRight',
    'ShiftLeft', 'ShiftRight',
    'AltLeft', 'AltRight',
    'MetaLeft', 'MetaRight'
  ]);

  function buildCombo(e) {
    const parts = [];
    if (e.ctrlKey) parts.push('Ctrl');
    if (e.altKey) parts.push('Alt');
    if (e.shiftKey) parts.push('Shift');
    if (e.metaKey) parts.push('Meta');
    parts.push(e.code);
    return parts.join('+');
  }

  function isTextInput(el) {
    if (!el) return false;
    if (el.isContentEditable) return true;
    const tag = el.tagName;
    if (tag === 'TEXTAREA' || tag === 'SELECT') return true;
    if (tag === 'INPUT') {
      const t = (el.type || 'text').toLowerCase();
      return t !== 'range' && t !== 'button' && t !== 'checkbox' && t !== 'radio' && t !== 'submit';
    }
    return false;
  }

  window.addEventListener('keydown', function(e) {
    if (!e.code || MOD_CODES.has(e.code)) return;

    if (window.__doreRecordingHotkey) {
      e.preventDefault();
      e.stopPropagation();
      if (e.code === 'Escape') {
        dioxus.send('REC:Escape');
      } else {
        dioxus.send('REC:' + buildCombo(e));
      }
      return;
    }

    if (isTextInput(e.target)) return;

    const combo = buildCombo(e);
    const active = window.__doreActiveHotkeys || [];
    if (!active.some((c) => c.toLowerCase() === combo.toLowerCase())) return;

    if (e.repeat && (combo === 'Space' || combo === 'KeyM')) return;

    e.preventDefault();
    dioxus.send('ACT:' + combo);
  }, true);
})();
"#;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_default_and_custom_hotkeys_case_insensitively() {
        let settings = HotkeySettings::default();
        assert_eq!(match_hotkey("Space", &settings), Some(HotkeyAction::PlayPause));
        assert_eq!(
            match_hotkey("ctrl+arrowright", &settings),
            Some(HotkeyAction::NextTrack)
        );
        assert_eq!(match_hotkey("KeyM", &settings), Some(HotkeyAction::ToggleMute));
        assert_eq!(match_hotkey("KeyZ", &settings), None);
        assert_eq!(match_hotkey("", &settings), None);
    }

    #[test]
    fn assign_hotkey_clears_conflicting_binding() {
        let mut settings = HotkeySettings::default();
        assign_hotkey(&mut settings, HotkeyAction::VolumeUp, "Space".to_owned());

        assert_eq!(settings.volume_up, "Space");
        assert_eq!(settings.play_pause, "");
        assert_eq!(match_hotkey("Space", &settings), Some(HotkeyAction::VolumeUp));
    }

    #[test]
    fn format_hotkey_label_renders_readable_names() {
        assert_eq!(format_hotkey_label("Space"), "Пробел");
        assert_eq!(format_hotkey_label("Ctrl+ArrowRight"), "Ctrl + →");
        assert_eq!(format_hotkey_label("KeyM"), "M");
        assert_eq!(format_hotkey_label(""), "Не назначено");
    }
}
