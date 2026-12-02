//! Mobile track row, `⋮` action sheet, and "Add to playlist" sheet.

use dioxus::prelude::*;
use dore_core::UiCommand;
use dore_domain::{PlaylistOrigin, ProviderKind, UnifiedTrack};

use crate::components::icons::{
    IconCheck, IconClose, IconDownload, IconHeart, IconMoreVertical, IconPlus, IconQueue,
    IconTrash,
};
use crate::state::MobileCtx;

/// Single track row with artwork, provider/FLAC/offline badges, and `⋮` menu trigger.
#[component]
pub fn MobileTrackRow(
    track: UnifiedTrack,
    queue: Vec<UnifiedTrack>,
    index: usize,
) -> Element {
    let mut ctx = use_context::<MobileCtx>();
    let app = ctx.app.read();
    let is_cur = app.current_track.as_ref().is_some_and(|c| c.uri == track.uri);
    let is_offline = app.library.offline_uris.contains(&track.uri);
    let download_pct = app.library.downloading_uris.get(&track.uri).copied();
    let is_lossless = is_cur
        && app
            .active_codec_label
            .as_deref()
            .is_some_and(|lbl| lbl.contains("FLAC") || lbl.contains("Lossless"));
    drop(app);

    let (badge, badge_cls) = match track.provider() {
        ProviderKind::Yandex => ("ЯМ", "m-badge m-badge-ym"),
        ProviderKind::SoundCloud => ("SC", "m-badge m-badge-sc"),
        ProviderKind::Local => ("ЛОК", "m-badge"),
    };

    let track_for_play = track.clone();
    let track_for_menu = track.clone();

    rsx! {
        div {
            class: if is_cur { "m-track-row active" } else { "m-track-row" },
            onclick: move |_| {
                if is_cur {
                    ctx.dispatch(UiCommand::TogglePlayPause);
                } else {
                    ctx.dispatch(UiCommand::PlayTrack {
                        track: track_for_play.clone(),
                        context_queue: queue.clone(),
                        start_index: Some(index),
                    });
                }
            },
            div { class: "m-track-art-wrap",
                if let Some(art) = &track.artwork_url {
                    img { class: "m-track-art", src: "{art}", alt: "{track.title}" }
                } else {
                    div { class: "m-track-art m-art-fallback" }
                }
                if is_cur {
                    div { class: "m-track-playing-dot" }
                }
            }
            div { class: "m-track-meta",
                div { class: if is_cur { "m-track-title active" } else { "m-track-title" },
                    "{track.title}"
                }
                div { class: "m-track-sub-row",
                    span { class: "m-track-sub", "{track.artists_display()}" }
                    span { class: "{badge_cls}", "{badge}" }
                    if is_lossless {
                        span { class: "m-badge m-badge-flac", "FLAC" }
                    }
                    if let Some(pct) = download_pct {
                        span { class: "m-badge m-badge-dl", "{pct}%" }
                    } else if is_offline {
                        span { class: "m-offline-dot", title: "Доступно оффлайн" }
                    }
                }
            }
            button {
                class: "m-icon-btn",
                aria_label: "Действия с треком",
                onclick: move |e| {
                    e.stop_propagation();
                    ctx.track_menu.set(Some(track_for_menu.clone()));
                },
                IconMoreVertical { size: 18 }
            }
        }
    }
}

/// Bottom action sheet for any track (`⋮`).
#[component]
pub fn TrackActionSheet() -> Element {
    let mut ctx = use_context::<MobileCtx>();
    let Some(track) = ctx.track_menu.read().clone() else {
        return rsx! {};
    };
    let app = ctx.app.read();
    let is_liked = app.library.liked_uris.contains(&track.uri);
    let is_offline = app.library.offline_uris.contains(&track.uri);
    drop(app);

    let t_next = track.clone();
    let t_end = track.clone();
    let t_pl = track.clone();
    let t_off = track.clone();
    let t_like = track.clone();

    rsx! {
        div {
            class: "m-modal-backdrop",
            onclick: move |_| ctx.track_menu.set(None),
            div {
                class: "m-bottom-sheet",
                onclick: move |e| e.stop_propagation(),
                div { class: "m-sheet-handle" }
                div { class: "m-sheet-track-head",
                    if let Some(art) = &track.artwork_url {
                        img { class: "m-track-art", src: "{art}", alt: "{track.title}" }
                    } else {
                        div { class: "m-track-art m-art-fallback" }
                    }
                    div { class: "m-track-meta",
                        div { class: "m-track-title", "{track.title}" }
                        div { class: "m-track-sub", "{track.artists_display()}" }
                    }
                    button {
                        class: "m-icon-btn",
                        onclick: move |_| ctx.track_menu.set(None),
                        IconClose { size: 18 }
                    }
                }

                div { class: "m-sheet-actions-list",
                    button {
                        class: "m-sheet-action-item",
                        onclick: move |_| {
                            ctx.dispatch(UiCommand::AddToQueueNext(t_next.clone()));
                            ctx.track_menu.set(None);
                        },
                        IconQueue { size: 18 }
                        span { "Играть следующим" }
                    }
                    button {
                        class: "m-sheet-action-item",
                        onclick: move |_| {
                            ctx.dispatch(UiCommand::AddToQueueEnd(t_end.clone()));
                            ctx.track_menu.set(None);
                        },
                        IconPlus { size: 18 }
                        span { "Добавить в конец очереди" }
                    }
                    button {
                        class: "m-sheet-action-item",
                        onclick: move |_| {
                            ctx.track_menu.set(None);
                            ctx.add_to_playlist_track.set(Some(t_pl.clone()));
                        },
                        IconPlus { size: 18 }
                        span { "Добавить в плейлист" }
                    }
                    button {
                        class: "m-sheet-action-item",
                        onclick: move |_| {
                            if is_offline {
                                ctx.dispatch(UiCommand::RemoveOfflineTrack(t_off.uri.clone()));
                            } else {
                                ctx.dispatch(UiCommand::DownloadTrackOffline(t_off.clone()));
                            }
                            ctx.track_menu.set(None);
                        },
                        if is_offline {
                            IconTrash { size: 18 }
                            span { "Удалить из оффлайна" }
                        } else {
                            IconDownload { size: 18 }
                            span { "Скачать оффлайн" }
                        }
                    }
                    button {
                        class: "m-sheet-action-item",
                        onclick: move |_| {
                            ctx.dispatch(UiCommand::ToggleLike(t_like.clone()));
                            ctx.track_menu.set(None);
                        },
                        span { class: if is_liked { "m-accent-ink" } else { "" },
                            IconHeart { size: 18, filled: is_liked }
                        }
                        span { if is_liked { "Убрать из избранного" } else { "Нравится" } }
                    }
                }
            }
        }
    }
}

/// Bottom sheet to choose which playlist receives the selected track.
#[component]
pub fn AddToPlaylistSheet() -> Element {
    let mut ctx = use_context::<MobileCtx>();
    let Some(track) = ctx.add_to_playlist_track.read().clone() else {
        return rsx! {};
    };
    let playlists = ctx.app.read().library.playlists.clone();

    rsx! {
        div {
            class: "m-modal-backdrop",
            onclick: move |_| ctx.add_to_playlist_track.set(None),
            div {
                class: "m-bottom-sheet",
                onclick: move |e| e.stop_propagation(),
                div { class: "m-sheet-handle" }
                div { class: "m-sheet-subhead",
                    span { class: "m-sheet-subhead-title", "Добавить в плейлист" }
                    button {
                        class: "m-icon-btn",
                        onclick: move |_| ctx.add_to_playlist_track.set(None),
                        IconClose { size: 18 }
                    }
                }
                if playlists.is_empty() {
                    p { class: "m-muted-note", "Пока нет плейлистов — создайте их в Медиатеке." }
                } else {
                    div { class: "m-sheet-actions-list m-scroll-sheet",
                        for pl in playlists {
                            {
                                let pid = pl.id.clone();
                                let tr = track.clone();
                                let origin_label = match pl.origin {
                                    PlaylistOrigin::DoreHybrid => "Гибридный",
                                    PlaylistOrigin::YandexCloud => "Яндекс Музыка",
                                };
                                rsx! {
                                    button {
                                        key: "{pl.id}",
                                        class: "m-sheet-action-item",
                                        onclick: move |_| {
                                            ctx.dispatch(UiCommand::AddTrackToPlaylist {
                                                playlist_id: pid.clone(),
                                                track: tr.clone(),
                                            });
                                            ctx.add_to_playlist_track.set(None);
                                        },
                                        IconCheck { size: 16 }
                                        div { class: "m-track-meta",
                                            div { class: "m-track-title", "{pl.title}" }
                                            div { class: "m-track-sub", "{origin_label} · {pl.track_count} треков" }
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
