//! System tray icon: LMB double-click restores main window, RMB click toggles the mini-player popup.

use dioxus::desktop::trayicon::{
    Icon, MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent,
};
use tokio::sync::mpsc;

/// High-level actions triggered from the OS system tray icon or mini-player popup.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum TrayAction {
    ShowWindow,
    ToggleMiniPlayer { x: f64, y: f64 },
    HideMiniPlayer,
    Quit,
}

/// Owns the OS [`TrayIcon`] handle for the lifetime of the app so it remains visible in the tray.
pub struct SystemTrayHandle {
    _tray: TrayIcon,
}

/// Maps a [`TrayIconEvent`] received from Dioxus's event loop to a [`TrayAction`].
pub fn map_tray_icon_event(event: &TrayIconEvent) -> Option<TrayAction> {
    match event {
        TrayIconEvent::DoubleClick {
            button: MouseButton::Left,
            ..
        } => Some(TrayAction::ShowWindow),
        TrayIconEvent::Click {
            button: MouseButton::Right,
            button_state: MouseButtonState::Up,
            position,
            ..
        } => Some(TrayAction::ToggleMiniPlayer {
            x: position.x,
            y: position.y,
        }),
        _ => None,
    }
}

/// Creates the system tray icon from a 64x64 RGBA buffer and returns its handle + action channel.
pub fn init_system_tray(
    rgba_64: &[u8],
) -> Option<(
    SystemTrayHandle,
    mpsc::UnboundedSender<TrayAction>,
    mpsc::UnboundedReceiver<TrayAction>,
)> {
    let icon = Icon::from_rgba(rgba_64.to_vec(), 64, 64).ok()?;

    let tray = TrayIconBuilder::new()
        .with_tooltip("Dore")
        .with_icon(icon)
        .build()
        .ok()?;

    let (tx, rx) = mpsc::unbounded_channel();

    Some((SystemTrayHandle { _tray: tray }, tx, rx))
}

#[cfg(test)]
mod tests {
    use dioxus::desktop::trayicon::{Rect, TrayIconId};

    use super::*;

    #[test]
    fn maps_left_double_click_to_show_window() {
        let rect = Rect::default();
        let ev = TrayIconEvent::DoubleClick {
            id: TrayIconId::new("dore"),
            position: rect.position,
            rect,
            button: MouseButton::Left,
        };
        assert_eq!(map_tray_icon_event(&ev), Some(TrayAction::ShowWindow));
    }

    #[test]
    fn maps_right_click_up_to_toggle_mini_player() {
        let mut rect = Rect::default();
        rect.position.x = 1750.0;
        rect.position.y = 1040.0;
        let ev = TrayIconEvent::Click {
            id: TrayIconId::new("dore"),
            position: rect.position,
            rect,
            button: MouseButton::Right,
            button_state: MouseButtonState::Up,
        };
        assert_eq!(
            map_tray_icon_event(&ev),
            Some(TrayAction::ToggleMiniPlayer {
                x: 1750.0,
                y: 1040.0
            })
        );
    }

    #[test]
    fn ignores_right_click_down() {
        let rect = Rect::default();
        let ev = TrayIconEvent::Click {
            id: TrayIconId::new("dore"),
            position: rect.position,
            rect,
            button: MouseButton::Right,
            button_state: MouseButtonState::Down,
        };
        assert_eq!(map_tray_icon_event(&ev), None);
    }
}
