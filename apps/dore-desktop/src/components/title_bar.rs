//! Custom frameless window `TitleBar` with drag region, quick search trigger, and OS window controls.

use dioxus::desktop::window;
use dioxus::prelude::*;
use dore_core::FaultSimulation;

use crate::components::icons::{IconClose, IconMaximize, IconMinimize, IconSearch};
use crate::state::{AppRoute, UiContext};

#[component]
pub fn TitleBar() -> Element {
    let mut ctx = use_context::<UiContext>();
    let app = ctx.app.read();
    let is_mock = app.is_mock_audio;
    let fault_sim = app.fault_simulation;
    drop(app);
    let safe_mode = ctx.health.read().safe_mode;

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
                    onclick: move |_| window().close(),
                    IconClose {}
                }
            }
        }
    }
}
