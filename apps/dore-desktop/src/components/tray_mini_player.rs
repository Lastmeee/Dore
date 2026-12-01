//! Compact frameless popup mini-player opened on right-click in the system tray.

use std::sync::Arc;

use dioxus::prelude::*;
use dore_core::{CoreHandle, PlaybackStatus, UiCommand};
use tokio::sync::mpsc;

use crate::components::icons::{
    IconHeart, IconMusic, IconNext, IconPause, IconPlay, IconPrev, IconVolume,
};
use crate::state::format_duration_ms;
use crate::tray::TrayAction;

/// Props for the standalone [`TrayMiniPlayer`] popup window.
#[derive(Props, Clone)]
pub struct TrayMiniPlayerProps {
    pub core: Arc<dyn CoreHandle>,
    pub tray_tx: mpsc::UnboundedSender<TrayAction>,
    pub main_css: Asset,
}

impl PartialEq for TrayMiniPlayerProps {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.core, &other.core) && self.main_css == other.main_css
    }
}

/// Compact tray mini-player popup with track info, seek, transport, volume, Open & Quit.
#[component]
pub fn TrayMiniPlayer(props: TrayMiniPlayerProps) -> Element {
    let core = props.core.clone();
    let tray_tx = props.tray_tx.clone();

    let initial_app = core.subscribe_app_state().borrow().clone();
    let initial_progress = *core.subscribe_progress().borrow();

    let mut app_sig = use_signal(|| initial_app);
    let mut progress_sig = use_signal(|| initial_progress);

    use_future({
        let core_app = Arc::clone(&core);
        move || {
            let mut rx = core_app.subscribe_app_state();
            async move {
                while rx.changed().await.is_ok() {
                    app_sig.set(rx.borrow_and_update().clone());
                }
            }
        }
    });

    use_future({
        let core_prog = Arc::clone(&core);
        move || {
            let mut rx = core_prog.subscribe_progress();
            async move {
                while rx.changed().await.is_ok() {
                    progress_sig.set(*rx.borrow_and_update());
                }
            }
        }
    });

    let app = app_sig.read().clone();
    let progress = *progress_sig.read();
    let is_playing = app.playback == PlaybackStatus::Playing;
    let has_track = app.current_track.is_some();

    let is_liked = app
        .current_track
        .as_ref()
        .is_some_and(|t| app.library.liked_uris.contains(&t.uri));

    let duration_ms = progress
        .duration_ms
        .max(app.current_track.as_ref().map_or(0, |t| t.duration_ms))
        .max(1);
    let pos_ms = progress.position_ms.min(duration_ms);
    let volume_pct = if app.muted {
        0
    } else {
        (app.volume * 100.0).round() as u32
    };

    rsx! {
        document::Stylesheet { href: props.main_css }

        div { class: "mini-player-root",
            div { class: "mini-player-header",
                div { class: "mini-player-art",
                    if let Some(art) = app.current_track.as_ref().and_then(|t| t.artwork_url.as_deref()) {
                        img { src: "{art}", alt: "cover" }
                    } else {
                        IconMusic { size: 20 }
                    }
                }
                div { class: "mini-player-meta",
                    if let Some(track) = &app.current_track {
                        span { class: "mini-player-title", "{track.title}" }
                        span { class: "mini-player-artist", "{track.artists_display()}" }
                    } else {
                        span { class: "mini-player-title", "Ничего не играет" }
                        span { class: "mini-player-artist", "Откройте Dore, чтобы выбрать трек" }
                    }
                }
                if let Some(track) = app.current_track.clone() {
                    button {
                        class: if is_liked { "icon-btn liked" } else { "icon-btn" },
                        style: "width: 28px; height: 28px; flex-shrink: 0;",
                        title: if is_liked { "Убрать из «Мне нравится»" } else { "В «Мне нравится»" },
                        onclick: {
                            let c = Arc::clone(&core);
                            move |_| {
                                let _ = c.send(UiCommand::ToggleLike(track.clone()));
                            }
                        },
                        IconHeart { size: 15, filled: is_liked }
                    }
                }
            }

            div { class: "mini-player-progress",
                span { class: "tabular-nums mini-player-time", "{format_duration_ms(pos_ms)}" }
                input {
                    r#type: "range",
                    class: "range-slider",
                    min: "0",
                    max: "{duration_ms}",
                    value: "{pos_ms}",
                    disabled: !has_track,
                    onchange: {
                        let c = Arc::clone(&core);
                        move |e| {
                            if let Ok(ms) = e.value().parse::<u64>() {
                                let _ = c.send(UiCommand::Seek(std::time::Duration::from_millis(ms)));
                            }
                        }
                    },
                }
                span { class: "tabular-nums mini-player-time", "{format_duration_ms(duration_ms)}" }
            }

            div { class: "mini-player-controls",
                div { class: "mini-player-transport",
                    button {
                        class: "icon-btn",
                        style: "width: 30px; height: 30px;",
                        title: "Предыдущий",
                        disabled: !has_track,
                        onclick: {
                            let c = Arc::clone(&core);
                            move |_| {
                                let _ = c.send(UiCommand::PreviousTrack);
                            }
                        },
                        IconPrev { size: 15 }
                    }
                    button {
                        class: "play-btn",
                        style: "width: 36px; height: 36px;",
                        title: if is_playing { "Пауза" } else { "Воспроизвести" },
                        disabled: !has_track,
                        onclick: {
                            let c = Arc::clone(&core);
                            move |_| {
                                let _ = c.send(UiCommand::TogglePlayPause);
                            }
                        },
                        if is_playing { IconPause { size: 16 } } else { IconPlay { size: 16 } }
                    }
                    button {
                        class: "icon-btn",
                        style: "width: 30px; height: 30px;",
                        title: "Следующий",
                        disabled: !has_track,
                        onclick: {
                            let c = Arc::clone(&core);
                            move |_| {
                                let _ = c.send(UiCommand::NextTrack);
                            }
                        },
                        IconNext { size: 15 }
                    }
                }

                div { class: "mini-player-vol",
                    button {
                        class: "icon-btn",
                        style: "width: 26px; height: 26px;",
                        title: if app.muted { "Включить звук" } else { "Без звука" },
                        onclick: {
                            let c = Arc::clone(&core);
                            move |_| {
                                let _ = c.send(UiCommand::ToggleMute);
                            }
                        },
                        IconVolume { size: 15, muted: app.muted || volume_pct == 0 }
                    }
                    input {
                        r#type: "range",
                        class: "range-slider",
                        min: "0",
                        max: "100",
                        value: "{volume_pct}",
                        oninput: {
                            let c = Arc::clone(&core);
                            move |e| {
                                if let Ok(v) = e.value().parse::<f32>() {
                                    let _ = c.send(UiCommand::SetVolume((v / 100.0).clamp(0.0, 1.0)));
                                }
                            }
                        },
                    }
                }
            }

            div { class: "mini-player-footer",
                button {
                    class: "btn btn-secondary btn-sm",
                    style: "flex: 1;",
                    onclick: {
                        let tx = tray_tx.clone();
                        move |_| {
                            let _ = tx.send(TrayAction::ShowWindow);
                        }
                    },
                    "Открыть Dore"
                }
                button {
                    class: "btn btn-danger btn-sm",
                    onclick: {
                        let tx = tray_tx.clone();
                        move |_| {
                            let _ = tx.send(TrayAction::Quit);
                        }
                    },
                    "Выйти"
                }
            }
        }
    }
}
