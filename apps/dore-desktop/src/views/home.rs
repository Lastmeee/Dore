//! `HomeView`: "Моя волна" living orb, quick playlists ("Мне нравится", hybrid & cloud), and recently played tracks.

use dioxus::prelude::*;
use dore_core::{LoadStatus, UiCommand};
use dore_domain::PlaylistOrigin;

use crate::components::icons::{IconCloud, IconHeart, IconLayers, IconMusic, IconPlus, IconRefresh};
use crate::components::{MyWaveHeroButton, SharedTrackQueue, TrackRow, render_boundary_fallback};
use crate::state::{AppRoute, UiContext};

#[component]
pub fn HomeView() -> Element {
    let mut ctx = use_context::<UiContext>();
    let app = ctx.app.read();
    let liked_count = app.library.liked_tracks.len();
    let playlists = app.library.playlists.clone();
    let playlists_status = app.library.playlists_status.clone();
    let recent = app.library.recent_tracks.clone();
    drop(app);

    rsx! {
        div { class: "view-enter",
            ErrorBoundary {
                handle_error: move |errors| render_boundary_fallback("Моя волна", errors),
                MyWaveHeroButton {}
            }

            ErrorBoundary {
                handle_error: move |errors| render_boundary_fallback("Быстрые плейлисты", errors),
                div { class: "section-header",
                    h2 { class: "section-title", "Ваша медиатека" }
                    div { style: "display: flex; align-items: center; gap: 8px;",
                        button {
                            class: "btn btn-ghost btn-sm",
                            onclick: move |_| ctx.dispatch(UiCommand::RefreshLibrary),
                            IconRefresh { size: 14 }
                            "Обновить"
                        }
                        button {
                            class: "btn btn-secondary btn-sm",
                            onclick: move |_| ctx.create_playlist_modal.set(true),
                            IconPlus { size: 14 }
                            "Новый гибрид"
                        }
                    }
                }

                match playlists_status {
                    LoadStatus::Loading if playlists.is_empty() => rsx! {
                        div { class: "cards-grid",
                            for i in 0..4 {
                                div { key: "sk-{i}", class: "skeleton-row", style: "height: 220px;" }
                            }
                        }
                    },
                    LoadStatus::Error(err) => rsx! {
                        div { class: "state-panel", style: "margin-bottom: 24px;",
                            h3 { "Не удалось загрузить плейлисты" }
                            p { "{err}" }
                            button {
                                class: "btn btn-secondary btn-sm",
                                onclick: move |_| ctx.dispatch(UiCommand::RefreshLibrary),
                                "Повторить"
                            }
                        }
                    },
                    _ => rsx! {
                        div { class: "cards-grid",
                            // "Мне нравится" quick card
                            button {
                                class: "media-card",
                                onclick: move |_| ctx.navigate(AppRoute::Library),
                                div { class: "card-art liked-art",
                                    IconHeart { size: 46, filled: true }
                                }
                                span { class: "card-title", "Мне нравится" }
                                div { class: "card-sub",
                                    span { "ЯМ + SoundCloud" }
                                    span { class: "tabular-nums", "{liked_count}" }
                                }
                            }

                            for pl in playlists.iter().take(7) {
                                {
                                    let pid = pl.id.clone();
                                    let is_hybrid = pl.origin == PlaylistOrigin::DoreHybrid;
                                    rsx! {
                                        button {
                                            key: "{pl.id}",
                                            class: "media-card",
                                            onclick: move |_| ctx.navigate(AppRoute::Playlist(pid.clone())),
                                            div {
                                                class: if is_hybrid { "card-art hybrid-art" } else { "card-art" },
                                                if let Some(cover) = &pl.cover_url {
                                                    img { src: "{cover}", alt: "{pl.title}" }
                                                } else if is_hybrid {
                                                    IconLayers { size: 40 }
                                                } else {
                                                    IconCloud { size: 40 }
                                                }
                                            }
                                            span { class: "card-title", "{pl.title}" }
                                            div { class: "card-sub",
                                                span {
                                                    if is_hybrid { "Гибрид Dore" } else { "Яндекс Облако" }
                                                }
                                                span { class: "tabular-nums", "{pl.track_count}" }
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    },
                }
            }

            ErrorBoundary {
                handle_error: move |errors| render_boundary_fallback("Недавно прослушано", errors),
                div { class: "section-header",
                    h2 { class: "section-title", "Недавно прослушано" }
                    if !recent.is_empty() {
                        button {
                            class: "btn btn-ghost btn-sm",
                            onclick: {
                                let tracks = recent.clone();
                                move |_| {
                                    if let Some(first) = tracks.first().cloned() {
                                        ctx.dispatch(UiCommand::PlayTrack {
                                            track: first,
                                            context_queue: tracks.clone(),
                                            start_index: Some(0),
                                        });
                                    }
                                }
                            },
                            "Играть всё"
                        }
                    }
                }

                if recent.is_empty() {
                    div { class: "state-panel",
                        IconMusic { size: 28 }
                        h3 { "История прослушиваний пока пуста" }
                        p { "Найдите любимый трек через единый поиск или включите «Мою волну»." }
                    }
                } else {
                    {
                        let shared_recent = SharedTrackQueue::from_vec(recent.clone());
                        rsx! {
                            div { style: "display: flex; flex-direction: column; gap: 2px;",
                                for (idx, track) in recent.iter().take(12).enumerate() {
                                    TrackRow {
                                        key: "recent-{track.uri}-{idx}",
                                        index: idx,
                                        track: track.clone(),
                                        context_queue: shared_recent.clone(),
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
