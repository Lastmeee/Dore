//! Cross-provider search view (Yandex Music + SoundCloud) with debounced input & scope filters.

use std::time::Duration;

use dioxus::prelude::*;
use dore_core::{LoadStatus, UiCommand};
use dore_domain::{ProviderKind, UnifiedTrack};
use dore_search::SearchScope;

use crate::components::icons::{IconClose, IconSearch};
use crate::components::track_row::MobileTrackRow;
use crate::state::MobileCtx;

#[component]
pub fn MobileSearchView() -> Element {
    let ctx = use_context::<MobileCtx>();
    let mut query = use_signal(String::new);
    let mut scope = use_signal(|| SearchScope::All);
    let mut debounce_gen = use_signal(|| 0u64);

    let search = ctx.app.read().search.clone();
    let queue: Vec<UnifiedTrack> = search.hits.iter().map(|h| h.track.clone()).collect();

    let trigger_search = move |q: String, sc: SearchScope| {
        let trimmed = q.trim().to_owned();
        if trimmed.is_empty() {
            ctx.dispatch(UiCommand::ClearSearch);
        } else {
            ctx.dispatch(UiCommand::Search {
                query: trimmed,
                scope: sc,
            });
        }
    };

    let scopes: &[(SearchScope, &str)] = &[
        (SearchScope::All, "Все"),
        (SearchScope::Only(ProviderKind::Yandex), "Яндекс Музыка"),
        (SearchScope::Only(ProviderKind::SoundCloud), "SoundCloud"),
    ];

    rsx! {
        div { class: "m-page-stack",
            div { class: "m-search-sticky",
                div { class: "m-search-box",
                    span { class: "m-search-icon",
                        IconSearch { size: 18 }
                    }
                    input {
                        class: "m-search-input",
                        placeholder: "Треки, артисты в ЯМ и SoundCloud…",
                        value: "{query}",
                        oninput: move |e| {
                            let val = e.value();
                            query.set(val.clone());
                            let next_gen = *debounce_gen.peek() + 1;
                            debounce_gen.set(next_gen);
                            let sc = *scope.peek();
                            spawn(async move {
                                tokio::time::sleep(Duration::from_millis(350)).await;
                                if *debounce_gen.peek() == next_gen {
                                    let trimmed = val.trim().to_owned();
                                    if trimmed.is_empty() {
                                        ctx.dispatch(UiCommand::ClearSearch);
                                    } else {
                                        ctx.dispatch(UiCommand::Search {
                                            query: trimmed,
                                            scope: sc,
                                        });
                                    }
                                }
                            });
                        },
                        onkeydown: move |e| {
                            if e.key() == Key::Enter {
                                let q = query.read().clone();
                                let sc = *scope.read();
                                trigger_search(q, sc);
                            }
                        },
                    }
                    if !query.read().is_empty() {
                        button {
                            class: "m-icon-btn",
                            aria_label: "Очистить поиск",
                            onclick: move |_| {
                                query.set(String::new());
                                let next_gen = *debounce_gen.peek() + 1;
                                debounce_gen.set(next_gen);
                                ctx.dispatch(UiCommand::ClearSearch);
                            },
                            IconClose { size: 16 }
                        }
                    }
                }

                div { class: "m-chips-row",
                    for (sc, label) in scopes {
                        {
                            let sc_val = *sc;
                            let active = *scope.read() == sc_val;
                            rsx! {
                                button {
                                    key: "{label}",
                                    class: if active { "m-chip active" } else { "m-chip" },
                                    onclick: move |_| {
                                        scope.set(sc_val);
                                        let q = query.read().clone();
                                        if !q.trim().is_empty() {
                                            ctx.dispatch(UiCommand::Search {
                                                query: q,
                                                scope: sc_val,
                                            });
                                        }
                                    },
                                    "{label}"
                                }
                            }
                        }
                    }
                }
            }

            if search.status == LoadStatus::Loading {
                div { class: "m-card",
                    p { class: "m-muted-note", "Ищем треки в Яндекс Музыке и SoundCloud…" }
                }
            } else if let LoadStatus::Error(err) = &search.status {
                div { class: "m-card",
                    p { class: "m-danger-note", "Ошибка поиска: {err}" }
                }
            } else if queue.is_empty() && !query.read().trim().is_empty() {
                div { class: "m-card",
                    p { class: "m-muted-note", "По запросу «{query}» ничего не найдено." }
                }
            } else if queue.is_empty() {
                div { class: "m-card",
                    p { class: "m-muted-note",
                        "Введите название трека или исполнителя — поиск идёт одновременно по Яндекс Музыке и SoundCloud."
                    }
                }
            } else {
                div { class: "m-card m-list-card",
                    div { class: "m-list-head-meta",
                        span { "Найдено треков: {queue.len()}" }
                        span { "ЯМ + SC" }
                    }
                    for (idx, hit) in search.hits.iter().enumerate() {
                        MobileTrackRow {
                            key: "{hit.track.uri}-{idx}",
                            track: hit.track.clone(),
                            queue: queue.clone(),
                            index: idx,
                        }
                    }
                }
            }
        }
    }
}
