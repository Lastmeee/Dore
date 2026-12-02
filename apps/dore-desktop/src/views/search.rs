//! `SearchView`: 180 ms debounced parallel unified search with `[Все / ЯМ / SC]` scope tabs
//! and per-provider diagnostics & unavailability badges.

use std::time::Duration;

use dioxus::prelude::*;
use dore_core::{LoadStatus, UiCommand};
use dore_domain::ProviderKind;
use dore_search::{ProviderSearchStatus, SearchScope};

use crate::components::icons::{IconClose, IconRefresh, IconSearch};
use crate::components::{SharedTrackQueue, TrackRow};
use crate::state::UiContext;

const SEARCH_DEBOUNCE_MS: u64 = 180;

#[component]
pub fn SearchView() -> Element {
    let ctx = use_context::<UiContext>();
    let search_state = ctx.app.read().search.clone();

    let mut input_text = use_signal(|| search_state.query.clone());
    let mut active_scope = use_signal(|| search_state.scope);
    let mut debounce_seq = use_signal(|| 0_u64);

    let mut trigger_debounced_search = move |query: String, scope: SearchScope| {
        let next_seq = debounce_seq.peek().wrapping_add(1);
        debounce_seq.set(next_seq);

        if query.trim().is_empty() {
            ctx.dispatch(UiCommand::ClearSearch);
            return;
        }

        spawn(async move {
            tokio::time::sleep(Duration::from_millis(SEARCH_DEBOUNCE_MS)).await;
            if *debounce_seq.peek() == next_seq {
                ctx.dispatch(UiCommand::Search { query, scope });
            }
        });
    };

    let quick_queries = ["Daft Punk", "Bicep", "СБПЧ", "Kavinsky Nightcall", "Moderat"];
    let tracks_context = SharedTrackQueue::from_vec(
        search_state.hits.iter().map(|h| h.track.clone()).collect(),
    );

    rsx! {
        div { class: "view-enter",
            div { class: "section-header",
                h1 { class: "section-title", style: "font-size: 24px;", "Единый поиск" }
                div { class: "segmented-tabs",
                    button {
                        class: if *active_scope.read() == SearchScope::All { "seg-tab active" } else { "seg-tab" },
                        onclick: move |_| {
                            active_scope.set(SearchScope::All);
                            let q = input_text.read().clone();
                            if !q.trim().is_empty() {
                                ctx.dispatch(UiCommand::Search { query: q, scope: SearchScope::All });
                            }
                        },
                        "Все"
                    }
                    button {
                        class: if *active_scope.read() == SearchScope::Only(ProviderKind::Yandex) { "seg-tab active" } else { "seg-tab" },
                        onclick: move |_| {
                            let sc = SearchScope::Only(ProviderKind::Yandex);
                            active_scope.set(sc);
                            let q = input_text.read().clone();
                            if !q.trim().is_empty() {
                                ctx.dispatch(UiCommand::Search { query: q, scope: sc });
                            }
                        },
                        "Яндекс Музыка"
                    }
                    button {
                        class: if *active_scope.read() == SearchScope::Only(ProviderKind::SoundCloud) { "seg-tab active" } else { "seg-tab" },
                        onclick: move |_| {
                            let sc = SearchScope::Only(ProviderKind::SoundCloud);
                            active_scope.set(sc);
                            let q = input_text.read().clone();
                            if !q.trim().is_empty() {
                                ctx.dispatch(UiCommand::Search { query: q, scope: sc });
                            }
                        },
                        "SoundCloud"
                    }
                }
            }

            div { class: "search-bar-wrap",
                span { style: "color: var(--ink-muted); display: flex;", IconSearch { size: 18 } }
                input {
                    class: "search-input",
                    placeholder: "Трек, артист или ремикс (поиск по Яндекс Музыке и SoundCloud одновременно)…",
                    value: "{input_text}",
                    oninput: move |evt| {
                        let val = evt.value();
                        input_text.set(val.clone());
                        let scope = *active_scope.peek();
                        trigger_debounced_search(val, scope);
                    },
                }
                if !input_text.read().is_empty() {
                    button {
                        class: "icon-btn",
                        style: "width: 28px; height: 28px;",
                        title: "Очистить поиск",
                        onclick: move |_| {
                            input_text.set(String::new());
                            ctx.dispatch(UiCommand::ClearSearch);
                        },
                        IconClose { size: 14 }
                    }
                }
            }

            // Per-provider diagnostics row
            if !search_state.providers.is_empty() {
                div { class: "provider-status-row",
                    for report in &search_state.providers {
                        {
                            let name = match report.provider {
                                ProviderKind::Yandex => "Яндекс Музыка",
                                ProviderKind::SoundCloud => "SoundCloud",
                                ProviderKind::Local => "Локальные",
                            };
                            let elapsed_ms = report.elapsed.as_millis();
                            match &report.status {
                                ProviderSearchStatus::Ok { fetched } => rsx! {
                                    span {
                                        key: "rep-{report.provider}",
                                        class: if report.provider == ProviderKind::Yandex { "badge badge-yandex" } else { "badge badge-soundcloud" },
                                        "{name}: {fetched} ({elapsed_ms} мс)"
                                    }
                                },
                                ProviderSearchStatus::TimedOut => rsx! {
                                    span { key: "rep-{report.provider}", class: "badge badge-warn",
                                        "{name}: таймаут"
                                    }
                                },
                                ProviderSearchStatus::Degraded(err) => rsx! {
                                    span { key: "rep-{report.provider}", class: "badge badge-danger",
                                        "{name}: {err}"
                                    }
                                },
                                ProviderSearchStatus::Skipped => rsx! {},
                            }
                        }
                    }
                }
            }

            // Search States: Loading / Error / Idle / Empty / Results
            match &search_state.status {
                LoadStatus::Loading => rsx! {
                    div { style: "margin-top: 8px;",
                        for i in 0..6 {
                            div { key: "search-sk-{i}", class: "skeleton-row" }
                        }
                    }
                },
                LoadStatus::Error(err) => rsx! {
                    div { class: "state-panel", style: "margin-top: 16px;",
                        h3 { "Поиск временно недоступен" }
                        p { "{err}" }
                        button {
                            class: "btn btn-primary btn-sm",
                            onclick: move |_| {
                                let q = input_text.read().clone();
                                let sc = *active_scope.peek();
                                ctx.dispatch(UiCommand::Search { query: q, scope: sc });
                            },
                            IconRefresh { size: 13 }
                            "Повторить поиск"
                        }
                    }
                },
                LoadStatus::Idle => rsx! {
                    div { class: "state-panel", style: "margin-top: 18px;",
                        IconSearch { size: 32 }
                        h3 { "Ищите сразу по двум сервисам" }
                        p { "Dore объединяет выдачу Яндекс Музыки и SoundCloud, убирает дубликаты по ISRC и длительности (±3 с) и оставляет ремиксы отдельными карточками." }
                        div { class: "chip-row", style: "justify-content: center; margin-top: 8px;",
                            for sample in quick_queries {
                                button {
                                    key: "sample-{sample}",
                                    class: "chip",
                                    onclick: move |_| {
                                        let q = sample.to_owned();
                                        let sc = *active_scope.peek();
                                        input_text.set(q.clone());
                                        ctx.dispatch(UiCommand::Search { query: q, scope: sc });
                                    },
                                    "{sample}"
                                }
                            }
                        }
                    }
                },
                LoadStatus::AuthRequired => rsx! {
                    div { class: "state-panel", style: "margin-top: 16px;",
                        h3 { "Требуется вход в Яндекс Музыку" }
                        p { "Переключитесь на SoundCloud или выполните вход в аккаунт Яндекса." }
                    }
                },
                LoadStatus::Ready => {
                    if search_state.hits.is_empty() {
                        rsx! {
                            div { class: "state-panel", style: "margin-top: 16px;",
                                h3 { "Ничего не найдено по запросу «{search_state.query}»" }
                                p { "Попробуйте изменить формулировку или переключить вкладку источника." }
                            }
                        }
                    } else {
                        rsx! {
                            div { style: "display: flex; flex-direction: column; gap: 2px;",
                                for (idx, hit) in search_state.hits.iter().enumerate() {
                                    {
                                        let alt_providers: Vec<ProviderKind> = hit
                                            .alternates
                                            .iter()
                                            .map(|a| a.provider())
                                            .collect();
                                        rsx! {
                                            TrackRow {
                                                key: "hit-{hit.track.uri}-{idx}",
                                                index: idx,
                                                track: hit.track.clone(),
                                                context_queue: tracks_context.clone(),
                                                alternate_providers: alt_providers,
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
}
