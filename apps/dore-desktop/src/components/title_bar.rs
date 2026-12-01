//! Custom frameless window `TitleBar` with drag region, quick search trigger, and OS window controls.

use dioxus::desktop::window;
use dioxus::prelude::*;
use dore_core::{
    FaultSimulation, PlaybackStatus, ServerReachability, ServerStatusSnapshot, UiCommand,
};

use crate::components::icons::{IconClose, IconMaximize, IconMinimize, IconSearch};
use crate::state::{AppRoute, UiContext};

#[component]
pub fn TitleBar() -> Element {
    let mut ctx = use_context::<UiContext>();
    let app = ctx.app.read();
    let is_mock = app.is_mock_audio;
    let fault_sim = app.fault_simulation;
    drop(app);
    let health = ctx.health.read().clone();
    let safe_mode = health.safe_mode;
    let ym_server = health.yandex_server;
    let sc_server = health.soundcloud_server;

    rsx! {
        header { class: "titlebar",
            div {
                class: "titlebar-drag",
                onmousedown: move |_| {
                    window().drag();
                },
                ondoubleclick: move |_| {
                    window().toggle_maximized();
                },

                span { class: "brand-mark",
                    span { class: "brand-dot" }
                    "Dore"
                }

                button {
                    class: "titlebar-pill",
                    onmousedown: move |e| e.stop_propagation(),
                    onclick: move |_| ctx.navigate(AppRoute::Search),
                    IconSearch { size: 12 }
                    span { "Поиск по ЯМ и SoundCloud" }
                }

                button {
                    class: "titlebar-pill server-pill",
                    title: "Состояние серверов и задержка (нажмите, чтобы открыть настройки и обновить)",
                    onmousedown: move |e| e.stop_propagation(),
                    onclick: move |_| {
                        ctx.dispatch(UiCommand::CheckServerHealth);
                        ctx.navigate(AppRoute::Settings);
                    },
                    span { class: server_dot_class(ym_server.status) }
                    span { class: "tabular-nums", "ЯМ {format_pill_latency(&ym_server)}" }
                    span { style: "opacity: 0.35;", "·" }
                    span { class: server_dot_class(sc_server.status) }
                    span { class: "tabular-nums", "SC {format_pill_latency(&sc_server)}" }
                }

                if safe_mode {
                    button {
                        class: "titlebar-pill warning",
                        title: "Безопасный режим после повторных сбоев запуска; нажмите для настроек",
                        onmousedown: move |e| e.stop_propagation(),
                        onclick: move |_| ctx.navigate(AppRoute::Settings),
                        "Безопасный режим"
                    }
                }

                if is_mock {
                    button {
                        class: if fault_sim != FaultSimulation::None {
                            "titlebar-pill warning"
                        } else {
                            "titlebar-pill"
                        },
                        title: "Звук имитирован MockCore; нажмите для настройки симуляции отказов",
                        onmousedown: move |e| e.stop_propagation(),
                        onclick: move |_| ctx.navigate(AppRoute::Settings),
                        if fault_sim != FaultSimulation::None {
                            "MockCore · {fault_sim.label()}"
                        } else {
                            "MockCore · имитация звука"
                        }
                    }
                }
            }

            div { class: "titlebar-actions",
                button {
                    class: "win-btn",
                    title: "Свернуть",
                    onclick: move |_| window().set_minimized(true),
                    IconMinimize {}
                }
                button {
                    class: "win-btn",
                    title: "Развернуть / Восстановить",
                    onclick: move |_| window().toggle_maximized(),
                    IconMaximize {}
                }
                button {
                    class: "win-btn close",
                    title: "Закрыть",
                    onclick: move |_| {
                        let should_minimize = {
                            let app = ctx.app.read();
                            app.settings.minimize_to_tray_on_close
                                && matches!(
                                    app.playback,
                                    PlaybackStatus::Playing | PlaybackStatus::Buffering
                                )
                        };
                        if should_minimize {
                            window().set_visible(false);
                            ctx.dispatch(UiCommand::SetWindowVisible(false));
                        } else {
                            window().close();
                        }
                    },
                    IconClose {}
                }
            }
        }
    }
}

fn server_dot_class(status: ServerReachability) -> &'static str {
    match status {
        ServerReachability::Online => "server-dot online",
        ServerReachability::HighLatency => "server-dot high-latency",
        ServerReachability::Unreachable => "server-dot unreachable",
        ServerReachability::Checking => "server-dot checking",
        ServerReachability::Unknown => "server-dot",
    }
}

fn format_pill_latency(snap: &ServerStatusSnapshot) -> String {
    match snap.status {
        ServerReachability::Checking => "…".to_owned(),
        ServerReachability::Unreachable => "off".to_owned(),
        ServerReachability::Unknown => "—".to_owned(),
        ServerReachability::Online | ServerReachability::HighLatency => snap
            .latency_ms
            .map_or_else(|| "ok".to_owned(), |ms| format!("{ms}ms")),
    }
}
