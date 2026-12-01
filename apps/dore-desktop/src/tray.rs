//! System tray icon, LMB double-click restore, and basic context menu (`Открыть Dore`, `Выйти`).

use dioxus::desktop::trayicon::{
    Icon, MouseButton, TrayIcon, TrayIconBuilder, TrayIconEvent,
    menu::{Menu, MenuEvent, MenuItem},
};
use tokio::sync::mpsc;

const MENU_SHOW_ID: &str = "dore_tray_show";
const MENU_QUIT_ID: &str = "dore_tray_quit";

/// High-level actions triggered from the OS system tray icon.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayAction {
    ShowWindow,
    Quit,
}

/// Owns the OS [`TrayIcon`] handle for the lifetime of the app so it remains visible in the tray.
pub struct SystemTrayHandle {
    _tray: TrayIcon,
}

/// Creates the system tray icon from a 64x64 RGBA buffer and returns its handle + action receiver.
pub fn init_system_tray(
    rgba_64: &[u8],
) -> Option<(SystemTrayHandle, mpsc::UnboundedReceiver<TrayAction>)> {
    let icon = Icon::from_rgba(rgba_64.to_vec(), 64, 64).ok()?;

    let menu = Menu::new();
    let show_item = MenuItem::with_id(MENU_SHOW_ID, "Открыть Dore", true, None);
    let quit_item = MenuItem::with_id(MENU_QUIT_ID, "Выйти", true, None);
    let _ = menu.append(&show_item);
    let _ = menu.append(&quit_item);

    let tray = TrayIconBuilder::new()
        .with_tooltip("Dore")
        .with_menu(Box::new(menu))
        .with_icon(icon)
        .with_menu_on_left_click(false)
        .build()
        .ok()?;

    let (tx, rx) = mpsc::unbounded_channel();

    let tx_icon = tx.clone();
    TrayIconEvent::set_event_handler(Some(move |event: TrayIconEvent| {
        if matches!(
            event,
            TrayIconEvent::DoubleClick {
                button: MouseButton::Left,
                ..
            }
        ) {
            let _ = tx_icon.send(TrayAction::ShowWindow);
        }
    }));

    MenuEvent::set_event_handler(Some(move |event: MenuEvent| {
        let id = event.id().as_ref();
        if id == MENU_SHOW_ID {
            let _ = tx.send(TrayAction::ShowWindow);
        } else if id == MENU_QUIT_ID {
            let _ = tx.send(TrayAction::Quit);
        }
    }));

    Some((SystemTrayHandle { _tray: tray }, rx))
}
