//! Library (Playlists / Liked / Offline) and Playlist detail view.

use dioxus::prelude::*;
use dore_core::{LoadStatus, UiCommand, detect_playlist_url_provider};
use dore_domain::{PlaylistOrigin, ProviderKind, UnifiedTrack};

use crate::components::icons::{
    IconClose, IconDownload, IconLink, IconPlay, IconPlus, IconRefresh, IconShuffle, IconTrash,
};
use crate::components::track_row::MobileTrackRow;
use crate::state::{LibraryTab, MobileCtx, MobileRoute, format_bytes};

#[component]
pub fn MobileLibraryView() -> Element {
    let mut ctx = use_context::<MobileCtx>();
    let lib = ctx.app.read().library.clone();
    let active_tab = *ctx.library_tab.read();

    let mut show_create_modal = use_signal(|| false);
    let mut new_pl_title = use_signal(String::new);
    let mut show_import_modal = use_signal(|| false);
    let mut import_url = use_signal(String::new);

    let detected_import = detect_playlist_url_provider(&import_url.read());

    rsx! {
        div { class: "m-page-stack",
            // Segmented control + Refresh
            div { class: "m-lib-top-row",
                div { class: "m-segmented",
                    button {
                        class: if active_tab == LibraryTab::Playlists { "m-seg-btn active" } else { "m-seg-btn" },
                        onclick: move |_| ctx.library_tab.set(LibraryTab::Playlists),
                        "Плейлисты"
                    }
                    button {
                        class: if active_tab == LibraryTab::Liked { "m-seg-btn active" } else { "m-seg-btn" },
                        onclick: move |_| ctx.library_tab.set(LibraryTab::Liked),
                        "Избранное"
                    }
                    button {
                        class: if active_tab == LibraryTab::Offline { "m-seg-btn active" } else { "m-seg-btn" },
                        onclick: move |_| ctx.library_tab.set(LibraryTab::Offline),
                        "Оффлайн"
                    }
                }
                button {
                    class: "m-icon-btn m-glass-pill-btn",
                    title: "Обновить медиатеку",
                    onclick: move |_| ctx.dispatch(UiCommand::RefreshLibrary),
                    IconRefresh { size: 17 }
                }
            }

            match active_tab {
                LibraryTab::Playlists => rsx! {
                    div { class: "m-two-col-actions",
                        button {
                            class: "m-btn m-btn-glass",
                            onclick: move |_| show_create_modal.set(true),
                            IconPlus { size: 17 }
                            span { "Создать" }
                        }
                        button {
                            class: "m-btn m-btn-accent-soft",
                            onclick: move |_| show_import_modal.set(true),
                            IconLink { size: 16 }
                            span { "Импорт URL" }
                        }
                    }

                    if lib.playlists.is_empty() {
                        div { class: "m-card",
                            p { class: "m-muted-note",
                                "Плейлистов пока нет. Создайте гибридный плейлист или импортируйте ссылку из ЯМ / SoundCloud."
                            }
                        }
                    } else {
                        div { class: "m-pl-list",
                            for (idx, pl) in lib.playlists.into_iter().enumerate() {
                                {
                                    let pid = pl.id.clone();
                                    let kind_label = match pl.origin {
                                        PlaylistOrigin::DoreHybrid => "Гибридный",
                                        PlaylistOrigin::YandexCloud => "Яндекс Музыка",
                                    };
                                    let grad_cls = match idx % 4 {
                                        0 => "m-pl-thumb m-grad-1",
                                        1 => "m-pl-thumb m-grad-2",
                                        2 => "m-pl-thumb m-grad-3",
                                        _ => "m-pl-thumb m-grad-4",
                                    };
                                    rsx! {
                                        div {
                                            key: "{pl.id}",
                                            class: "m-card m-pl-row",
                                            onclick: move |_| ctx.open_playlist(pid.clone()),
                                            if let Some(cover) = &pl.cover_url {
                                                img { class: "m-pl-thumb", src: "{cover}", alt: "{pl.title}" }
                                            } else {
                                                div { class: "{grad_cls}" }
                                            }
                                            div { class: "m-track-meta",
                                                div { class: "m-track-title", "{pl.title}" }
                                                div { class: "m-track-sub", "{kind_label} · {pl.track_count} треков" }
                                            }
                                            span { class: "m-chevron-r", "›" }
                                        }
                                    }
                                }
                            }
                        }
                    }
                },
                LibraryTab::Liked => rsx! {
                    if lib.liked_tracks.is_empty() {
                        div { class: "m-card",
                            p { class: "m-muted-note", "Избранных треков пока нет." }
                        }
                    } else {
                        div { class: "m-card m-list-card",
                            div { class: "m-list-head-meta",
                                span { "Мне нравится: {lib.liked_tracks.len()}" }
                                button {
                                    class: "m-text-accent-btn",
                                    onclick: {
                                        let q = lib.liked_tracks.clone();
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
                                    "Играть всё"
                                }
                            }
                            for (idx, track) in lib.liked_tracks.iter().cloned().enumerate() {
                                MobileTrackRow {
                                    key: "{track.uri}-{idx}",
                                    track,
                                    queue: lib.liked_tracks.clone(),
                                    index: idx,
                                }
                            }
                        }
                    }
                },
                LibraryTab::Offline => rsx! {
                    div { class: "m-card m-offline-summary",
                        div {
                            div { style: "font-size: 13px; font-weight: 700;", "Скачано оффлайн" }
                            div { class: "m-track-sub",
                                "{lib.offline_tracks.len()} треков · {format_bytes(lib.offline_total_bytes)}"
                            }
                        }
                        if !lib.offline_tracks.is_empty() {
                            button {
                                class: "m-btn-sm m-btn-danger-soft",
                                onclick: move |_| ctx.dispatch(UiCommand::ClearAllOfflineDownloads),
                                IconTrash { size: 14 }
                                span { "Очистить" }
                            }
                        }
                    }
                    if lib.offline_tracks.is_empty() {
                        div { class: "m-card",
                            p { class: "m-muted-note",
                                "Оффлайн-треков пока нет. Нажмите «⋮» на любом треке или кнопку скачивания в плейлисте."
                            }
                        }
                    } else {
                        div { class: "m-card m-list-card",
                            for (idx, track) in lib.offline_tracks.iter().cloned().enumerate() {
                                MobileTrackRow {
                                    key: "{track.uri}-{idx}",
                                    track,
                                    queue: lib.offline_tracks.clone(),
                                    index: idx,
                                }
                            }
                        }
                    }
                },
            }

            // Create Hybrid Playlist Modal
            if *show_create_modal.read() {
                div {
                    class: "m-modal-backdrop",
                    onclick: move |_| show_create_modal.set(false),
                    div {
                        class: "m-bottom-sheet",
                        onclick: move |e| e.stop_propagation(),
                        div { class: "m-sheet-handle" }
                        div { class: "m-sheet-subhead",
                            span { class: "m-sheet-subhead-title", "Новый гибридный плейлист" }
                            button {
                                class: "m-icon-btn",
                                onclick: move |_| show_create_modal.set(false),
                                IconClose { size: 18 }
                            }
                        }
                        input {
                            class: "m-input",
                            placeholder: "Название плейлиста…",
                            value: "{new_pl_title}",
                            oninput: move |e| new_pl_title.set(e.value()),
                        }
                        button {
                            class: "m-btn m-btn-primary",
                            style: "width: 100%; margin-top: 10px;",
                            disabled: new_pl_title.read().trim().is_empty(),
                            onclick: move |_| {
                                let title = new_pl_title.read().trim().to_owned();
                                if !title.is_empty() {
                                    ctx.dispatch(UiCommand::CreateHybridPlaylist {
                                        title,
                                        description: None,
                                    });
                                    new_pl_title.set(String::new());
                                    show_create_modal.set(false);
                                }
                            },
                            "Создать плейлист"
                        }
                    }
                }
            }

            // Import Playlist by URL Modal
            if *show_import_modal.read() {
                div {
                    class: "m-modal-backdrop",
                    onclick: move |_| show_import_modal.set(false),
                    div {
                        class: "m-bottom-sheet",
                        onclick: move |e| e.stop_propagation(),
                        div { class: "m-sheet-handle" }
                        div { class: "m-sheet-subhead",
                            span { class: "m-sheet-subhead-title", "Импорт плейлиста по URL" }
                            button {
                                class: "m-icon-btn",
                                onclick: move |_| show_import_modal.set(false),
                                IconClose { size: 18 }
                            }
                        }
                        p { class: "m-muted-note",
                            "Поддерживаются публичные ссылки Яндекс Музыки и SoundCloud."
                        }
                        input {
                            class: "m-input",
                            placeholder: "https://music.yandex.ru/... или https://soundcloud.com/...",
                            value: "{import_url}",
                            oninput: move |e| import_url.set(e.value()),
                        }
                        if let Some(prov) = detected_import {
                            p { class: "m-accent-note",
                                match prov {
                                    ProviderKind::Yandex => "Определён провайдер: Яндекс Музыка",
                                    ProviderKind::SoundCloud => "Определён провайдер: SoundCloud",
                                    ProviderKind::Local => "Локальный источник",
                                }
                            }
                        }
                        button {
                            class: "m-btn m-btn-primary",
                            style: "width: 100%; margin-top: 10px;",
                            disabled: import_url.read().trim().is_empty()
                                || lib.playlist_import_status == LoadStatus::Loading,
                            onclick: move |_| {
                                let url = import_url.read().trim().to_owned();
                                if !url.is_empty() {
                                    ctx.dispatch(UiCommand::ImportPlaylistByUrl {
                                        url,
                                        custom_title: None,
                                    });
                                    import_url.set(String::new());
                                    show_import_modal.set(false);
                                }
                            },
                            if lib.playlist_import_status == LoadStatus::Loading {
                                "Импортируем…"
                            } else {
                                "Импортировать"
                            }
                        }
                    }
                }
            }
        }
    }
}

/// Playlist detail view with large cover header and Play / Shuffle / Download Offline actions.
#[component]
pub fn MobilePlaylistView(playlist_id: String) -> Element {
    let mut ctx = use_context::<MobileCtx>();
    let active = ctx.app.read().library.active_playlist.clone();

    let Some(state) = active.filter(|a| a.playlist_id == playlist_id) else {
        return rsx! {
            div { class: "m-card",
                p { class: "m-muted-note", "Загрузка плейлиста…" }
            }
        };
    };
    let Some(pl) = state.playlist else {
        return rsx! {
            div { class: "m-card",
                p { class: "m-muted-note", "Плейлист пуст или недоступен." }
                button {
                    class: "m-btn",
                    onclick: move |_| ctx.route.set(MobileRoute::Library),
                    "Вернуться в Медиатеку"
                }
            }
        };
    };

    let tracks: Vec<UnifiedTrack> = pl.items.iter().map(|i| i.track.clone()).collect();
    let origin_label = match pl.summary.origin {
        PlaylistOrigin::DoreHybrid => "Гибридный плейлист",
        PlaylistOrigin::YandexCloud => "Яндекс Музыка",
    };
    let pid_dl = playlist_id.clone();

    rsx! {
        div { class: "m-page-stack",
            div { class: "m-pl-hero",
                if let Some(cover) = &pl.summary.cover_url {
                    img { class: "m-pl-hero-cover", src: "{cover}", alt: "{pl.summary.title}" }
                } else {
                    div { class: "m-pl-hero-cover m-grad-1" }
                }
                h2 { class: "m-pl-hero-title", "{pl.summary.title}" }
                p { class: "m-pl-hero-sub", "{origin_label} · {tracks.len()} треков" }

                div { class: "m-pl-hero-actions",
                    button {
                        class: "m-btn m-btn-primary",
                        style: "flex: 1;",
                        disabled: tracks.is_empty(),
                        onclick: {
                            let q = tracks.clone();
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
                        IconPlay { size: 17 }
                        span { "Играть" }
                    }
                    button {
                        class: "m-btn m-btn-glass",
                        title: "Перемешать",
                        disabled: tracks.is_empty(),
                        onclick: {
                            let q = tracks.clone();
                            let shuffle_now = ctx.app.read().shuffle;
                            move |_| {
                                if !shuffle_now {
                                    ctx.dispatch(UiCommand::ToggleShuffle);
                                }
                                if let Some(first) = q.first().cloned() {
                                    ctx.dispatch(UiCommand::PlayTrack {
                                        track: first,
                                        context_queue: q.clone(),
                                        start_index: Some(0),
                                    });
                                }
                            }
                        },
                        IconShuffle { size: 18 }
                    }
                    button {
                        class: "m-btn m-btn-glass",
                        title: "Скачать плейлист оффлайн",
                        disabled: tracks.is_empty(),
                        onclick: move |_| {
                            ctx.dispatch(UiCommand::DownloadPlaylistOffline(pid_dl.clone()));
                        },
                        IconDownload { size: 18 }
                    }
                }
            }

            div { class: "m-card m-list-card",
                for (idx, track) in tracks.iter().cloned().enumerate() {
                    MobileTrackRow {
                        key: "{track.uri}-{idx}",
                        track,
                        queue: tracks.clone(),
                        index: idx,
                    }
                }
            }
        }
    }
}
