//! `PlaylistView`: displays cloud Yandex or local hybrid Dore playlists with play, clone-to-hybrid,
//! track reordering, track removal, and virtualization for 1000+ tracks.

use dioxus::prelude::*;
use dore_core::{LoadStatus, UiCommand};
use dore_domain::PlaylistOrigin;

use crate::components::icons::{
    IconCloud, IconDownload, IconLayers, IconPlay, IconRefresh, IconTrash,
};
use crate::components::{TrackRowEditActions, VirtualizedTrackList};
use crate::state::{AppRoute, UiContext, format_duration_ms};

#[component]
pub fn PlaylistView(playlist_id: String) -> Element {
    let mut ctx = use_context::<UiContext>();
    let active = ctx.app.read().library.active_playlist.clone();

    let matching = active.filter(|a| a.playlist_id == playlist_id);

    let Some(state) = matching else {
        return rsx! {
            div { class: "state-panel",
                h3 { "Загрузка плейлиста…" }
                button {
                    class: "btn btn-secondary btn-sm",
                    onclick: {
                        let pid = playlist_id.clone();
                        move |_| ctx.dispatch(UiCommand::OpenPlaylist(pid.clone()))
                    },
                    "Загрузить"
                }
            }
        };
    };

    match state.status {
        LoadStatus::Loading if state.playlist.is_none() => rsx! {
            div { class: "view-enter",
                div { class: "skeleton-row", style: "height: 164px; margin-bottom: 20px;" }
                for i in 0..6 {
                    div { key: "pl-sk-{i}", class: "skeleton-row" }
                }
            }
        },
        LoadStatus::Error(err) => rsx! {
            div { class: "state-panel view-enter",
                h3 { "Не удалось открыть плейлист" }
                p { "{err}" }
                button {
                    class: "btn btn-primary btn-sm",
                    onclick: {
                        let pid = playlist_id.clone();
                        move |_| ctx.dispatch(UiCommand::OpenPlaylist(pid.clone()))
                    },
                    IconRefresh { size: 14 }
                    "Повторить"
                }
            }
        },
        _ => {
            let Some(playlist) = state.playlist else {
                return rsx! {
                    div { class: "state-panel",
                        h3 { "Плейлист не найден" }
                        button {
                            class: "btn btn-secondary btn-sm",
                            onclick: move |_| ctx.navigate(AppRoute::Library),
                            "В медиатеку"
                        }
                    }
                };
            };

            let is_hybrid = playlist.summary.origin == PlaylistOrigin::DoreHybrid;
            let tracks: Vec<_> = playlist.items.iter().map(|i| i.track.clone()).collect();
            let tracks_for_play = tracks.clone();
            let track_count = tracks.len();
            let is_empty = tracks.is_empty();
            let total_ms: u64 = tracks.iter().map(|t| t.duration_ms).sum();
            let pid = playlist.summary.id.clone();

            rsx! {
                div { class: if track_count >= 60 { "view-enter view-fill" } else { "view-enter" },
                    div { class: "playlist-header",
                        div {
                            class: "playlist-cover-lg",
                            style: if !is_hybrid {
                                "background: linear-gradient(135deg, #272e47, #161a29);"
                            } else {
                                ""
                            },
                            if let Some(cover) = &playlist.summary.cover_url {
                                img { src: "{cover}", alt: "{playlist.summary.title}" }
                            } else if is_hybrid {
                                IconLayers { size: 54 }
                            } else {
                                IconCloud { size: 54 }
                            }
                        }

                        div { class: "playlist-meta",
                            div { style: "display: flex; align-items: center; gap: 8px;",
                                if is_hybrid {
                                    span { class: "badge badge-hybrid", "Гибридный плейлист Dore" }
                                } else {
                                    span { class: "badge badge-yandex",
                                        "Облачный ЯМ · rev {playlist.summary.remote_revision.unwrap_or(0)}"
                                    }
                                }
                                span { class: "tabular-nums", style: "font-size: 12px; color: var(--ink-muted);",
                                    "{track_count} треков · {format_duration_ms(total_ms)}"
                                }
                            }

                            h1 { class: "playlist-title-lg", "{playlist.summary.title}" }

                            if let Some(desc) = &playlist.summary.description {
                                p { style: "margin: 0; font-size: 13px; color: var(--ink-secondary); max-width: 560px;",
                                    "{desc}"
                                }
                            }

                            div { style: "display: flex; flex-wrap: wrap; align-items: center; gap: 10px; margin-top: 6px;",
                                button {
                                    class: "btn btn-primary",
                                    disabled: is_empty,
                                    onclick: {
                                        let q = tracks_for_play;
                                        move |_| {
                                            if let Some(first) = q.first().cloned() {
                                                ctx.dispatch(UiCommand::PlayTrack {
                                                    track: first,
                                                    context_queue: q.clone(),
                                                    start_index: Some(0),
                                                });
                                            }
                                        }
                                    },
                                    IconPlay { size: 15 }
                                    "Слушать"
                                }

                                button {
                                    class: "btn btn-secondary",
                                    disabled: is_empty,
                                    onclick: {
                                        let p = pid.clone();
                                        move |_| ctx.dispatch(UiCommand::DownloadPlaylistOffline(p.clone()))
                                    },
                                    IconDownload { size: 14 }
                                    "Скачать офлайн"
                                }

                                if !is_hybrid {
                                    button {
                                        class: "btn btn-secondary",
                                        onclick: {
                                            let p = pid.clone();
                                            move |_| ctx.dispatch(UiCommand::CloneCloudToHybrid {
                                                playlist_id: p.clone(),
                                            })
                                        },
                                        IconLayers { size: 14 }
                                        "Скопировать в гибридный"
                                    }
                                } else {
                                    button {
                                        class: "btn btn-danger btn-sm",
                                        onclick: {
                                            let p = pid.clone();
                                            move |_| {
                                                ctx.dispatch(UiCommand::DeleteHybridPlaylist {
                                                    playlist_id: p.clone(),
                                                });
                                                ctx.navigate(AppRoute::Library);
                                            }
                                        },
                                        IconTrash { size: 13 }
                                        "Удалить плейлист"
                                    }
                                }
                            }
                        }
                    }

                    if is_empty {
                        div { class: "state-panel",
                            h3 { "В плейлисте пока нет треков" }
                            p { "Найдите треки через поиск и нажмите «+», чтобы добавить их сюда." }
                            button {
                                class: "btn btn-primary btn-sm",
                                onclick: move |_| ctx.navigate(AppRoute::Search),
                                "Перейти в поиск"
                            }
                        }
                    } else {
                        VirtualizedTrackList {
                            tracks,
                            viewport_height_px: 520.0,
                            edit: Some(TrackRowEditActions {
                                playlist_id: pid.clone(),
                                allow_reorder: is_hybrid,
                                allow_remove: true,
                            }),
                        }
                    }
                }
            }
        }
    }
}
