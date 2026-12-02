//! Slide-over glassmorphic `QueueDrawer` displaying active queue / My Wave upcoming tracks.

use dioxus::prelude::*;
use dore_core::{QueueMode, UiCommand};
use dore_domain::ProviderKind;

use crate::components::icons::{IconArrowDown, IconArrowUp, IconClose, IconMusic, IconTrash};
use crate::state::{UiContext, format_duration_ms};

#[component]
pub fn QueueDrawer() -> Element {
    let mut ctx = use_context::<UiContext>();
    if !*ctx.queue_open.read() {
        return rsx! {};
    }

    let app = ctx.app.read();
    let queue = app.queue.clone();
    drop(app);

    let total = queue.items.len();

    rsx! {
        aside { class: "queue-drawer",
            div { style: "display: flex; align-items: center; justify-content: space-between; gap: 10px;",
                div { style: "display: flex; align-items: center; gap: 8px;",
                    h3 { style: "margin: 0; font-size: 16px;", "Очередь" }
                    match queue.mode {
                        QueueMode::MyWave => rsx! { span { class: "badge badge-yandex", "Моя волна" } },
                        QueueMode::Standard => rsx! { span { class: "badge badge-hybrid", "{total}" } },
                    }
                }
                div { style: "display: flex; align-items: center; gap: 6px;",
                    if total > 1 {
                        button {
                            class: "btn btn-ghost btn-sm",
                            onclick: move |_| ctx.dispatch(UiCommand::ClearQueue),
                            "Очистить"
                        }
                    }
                    button {
                        class: "icon-btn",
                        title: "Закрыть очередь",
                        onclick: move |_| ctx.queue_open.set(false),
                        IconClose {}
                    }
                }
            }

            if queue.items.is_empty() {
                div { class: "state-panel", style: "margin-top: 24px;",
                    IconMusic { size: 28 }
                    h3 { "Очередь пуста" }
                    p { "Запустите любой трек или «Мою волну», чтобы увидеть список воспроизведения." }
                }
            } else {
                div { class: "queue-list",
                    for (idx, track) in queue.items.iter().enumerate() {
                        {
                            let is_current = queue.current_index == Some(idx);
                            rsx! {
                                div {
                                    key: "{track.uri}-{idx}",
                                    style: if is_current {
                                        "display: flex; align-items: center; gap: 10px; padding: 8px 10px; border-radius: 10px; background: rgba(255, 207, 77, 0.12); border: 1px solid rgba(255, 207, 77, 0.25);"
                                    } else {
                                        "display: flex; align-items: center; gap: 10px; padding: 7px 10px; border-radius: 10px; background: rgba(255, 255, 255, 0.025);"
                                    },

                                    div {
                                        style: "flex: 1; min-width: 0; display: flex; align-items: center; gap: 10px; cursor: pointer;",
                                        onclick: move |_| ctx.dispatch(UiCommand::PlayQueueIndex(idx)),
                                        div { class: "track-thumb", style: "width: 34px; height: 34px; min-width: 34px;",
                                            if let Some(art) = &track.artwork_url {
                                                img { src: "{art}", alt: "" }
                                            } else {
                                                IconMusic { size: 15 }
                                            }
                                        }
                                        div { class: "track-text",
                                            div { class: "track-title-line",
                                                span {
                                                    class: "track-title",
                                                    style: if is_current { "color: var(--accent); font-size: 13px;" } else { "font-size: 13px;" },
                                                    "{track.title}"
                                                }
                                            }
                                            div { style: "display: flex; align-items: center; gap: 6px;",
                                                match track.provider() {
                                                    ProviderKind::Yandex => rsx! { span { class: "badge badge-yandex", style: "font-size: 9px; padding: 1px 4px;", "ЯМ" } },
                                                    ProviderKind::SoundCloud => rsx! { span { class: "badge badge-soundcloud", style: "font-size: 9px; padding: 1px 4px;", "SC" } },
                                                    ProviderKind::Local => rsx! { span { class: "badge badge-local", style: "font-size: 9px; padding: 1px 4px;", "ЛОК" } },
                                                }
                                                span { class: "track-artist", "{track.artists_display()}" }
                                            }
                                        }
                                    }

                                    span { class: "track-duration", style: "font-size: 11px;", "{format_duration_ms(track.duration_ms)}" }

                                    div { style: "display: flex; align-items: center; gap: 2px;",
                                        button {
                                            class: "icon-btn",
                                            style: "width: 24px; height: 24px;",
                                            disabled: idx == 0,
                                            title: "Выше",
                                            onclick: move |_| {
                                                if idx > 0 {
                                                    ctx.dispatch(UiCommand::ReorderQueue { from: idx, to: idx - 1 });
                                                }
                                            },
                                            IconArrowUp { size: 12 }
                                        }
                                        button {
                                            class: "icon-btn",
                                            style: "width: 24px; height: 24px;",
                                            disabled: idx + 1 >= total,
                                            title: "Ниже",
                                            onclick: move |_| {
                                                if idx + 1 < total {
                                                    ctx.dispatch(UiCommand::ReorderQueue { from: idx, to: idx + 1 });
                                                }
                                            },
                                            IconArrowDown { size: 12 }
                                        }
                                        button {
                                            class: "icon-btn",
                                            style: "width: 24px; height: 24px; color: #fca5a5;",
                                            title: "Убрать из очереди",
                                            onclick: move |_| ctx.dispatch(UiCommand::RemoveFromQueue(idx)),
                                            IconTrash { size: 12 }
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }
}
