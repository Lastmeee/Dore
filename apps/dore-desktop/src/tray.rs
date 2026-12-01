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

    let tx_icon = tx.clone();
    TrayIconEvent::set_event_handler(Some(move |event: TrayIconEvent| match event {
        TrayIconEvent::DoubleClick {
            button: MouseButton::Left,
            ..
        } => {
            let _ = tx_icon.send(TrayAction::ShowWindow);
        }
        TrayIconEvent::Click {
            button: MouseButton::Right,
            button_state: MouseButtonState::Up,
            position,
            ..
        } => {
            let _ = tx_icon.send(TrayAction::ToggleMiniPlayer {
                x: position.x,
                y: position.y,
            });
        }
        _ => {}
    }));

    Some((SystemTrayHandle { _tray: tray }, tx, rx))
}
