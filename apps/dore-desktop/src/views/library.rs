//! `LibraryView`: unified "Мне нравится" (Yandex + SoundCloud), hybrid Dore playlists, and Yandex Cloud playlists.

use dioxus::prelude::*;
use dore_core::{LoadStatus, UiCommand};
use dore_domain::{PlaylistOrigin, ProviderKind};

use crate::components::icons::{
    IconCloud, IconDownload, IconHeart, IconLayers, IconLink, IconMusic, IconPlus, IconRefresh,
    IconUpload,
};
use crate::components::VirtualizedTrackList;
use crate::state::{AppRoute, UiContext};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LibraryTab {
    Liked,
    HybridPlaylists,
    YandexPlaylists,
    Local,
    Offline,
}

fn format_bytes(bytes: u64) -> String {
    if bytes >= 1024 * 1024 * 1024 {
        format!("{:.2} ГБ", (bytes as f64) / (1024.0 * 1024.0 * 1024.0))
    } else {
        format!("{:.1} МБ", (bytes as f64) / (1024.0 * 1024.0))
    }
}

#[component]
pub fn LibraryView() -> Element {
    let mut ctx = use_context::<UiContext>();
    let mut tab = use_signal(|| LibraryTab::Liked);
    let mut filter_text = use_signal(String::new);
    let mut provider_filter = use_signal(|| Option::<ProviderKind>::None);

    let app = ctx.app.read();
    let library = app.library.clone();
    let is_auth = app.auth.is_authenticated();
    drop(app);

    let current_tab = *tab.read();
    let query_lower = filter_text.read().trim().to_lowercase();
    let pf = *provider_filter.read();

    let filtered_likes: Vec<_> = library
        .liked_tracks
        .iter()
        .filter(|t| pf.is_none_or(|p| t.provider() == p))
        .filter(|t| {
            if query_lower.is_empty() {
                return true;
            }
            t.title.to_lowercase().contains(&query_lower)
                || t.artists_display().to_lowercase().contains(&query_lower)
        })
        .cloned()
        .collect();

    let hybrid_playlists: Vec<_> = library
        .playlists
        .iter()
        .filter(|p| p.origin == PlaylistOrigin::DoreHybrid)
        .cloned()
        .collect();
    let cloud_playlists: Vec<_> = library
        .playlists
        .iter()
        .filter(|p| p.origin == PlaylistOrigin::YandexCloud)
        .cloned()
        .collect();
    let filtered_local: Vec<_> = library
        .local_tracks
        .iter()
        .filter(|t| {
            query_lower.is_empty()
                || t.title.to_lowercase().contains(&query_lower)
                || t.artists_display().to_lowercase().contains(&query_lower)
        })
        .cloned()
        .collect();
    let filtered_offline: Vec<_> = library
        .offline_tracks
        .iter()
        .filter(|t| {
            query_lower.is_empty()
                || t.title.to_lowercase().contains(&query_lower)
                || t.artists_display().to_lowercase().contains(&query_lower)
        })
        .cloned()
        .collect();

    let is_virtualized_likes = (current_tab == LibraryTab::Liked && filtered_likes.len() >= 60)
        || (current_tab == LibraryTab::Local && filtered_local.len() >= 60)
        || (current_tab == LibraryTab::Offline && filtered_offline.len() >= 60);

    rsx! {
        div { class: if is_virtualized_likes { "view-enter view-fill" } else { "view-enter" },
            div { class: "section-header",
                h1 { class: "section-title", style: "font-size: 24px;", "Медиатека" }
                div { style: "display: flex; align-items: center; gap: 8px;",
                    button {
                        class: "btn btn-ghost btn-sm",
                        title: "Создать плейлист на 1200 треков для проверки виртуализации",
                        onclick: move |_| {
                            ctx.dispatch(UiCommand::GenerateStressPlaylist { count: 1_200 });
                            ctx.navigate(AppRoute::Playlist("hybrid-stress-1200".to_owned()));
                        },
                        "Тест 1200 треков"
                    }
                    button {
                        class: "btn btn-secondary btn-sm",
                        onclick: move |_| {
                            spawn(async move {
                                if let Some(files) = rfd::AsyncFileDialog::new()
                                    .set_title("Выберите аудиофайлы")
                                    .add_filter(
                                        "Аудио",
                                        &["mp3", "flac", "m4a", "mp4", "aac", "ogg", "opus", "wav"],
                                    )
                                    .pick_files()
                                    .await
                                {
                                    let paths =
                                        files.into_iter().map(|f| f.path().to_path_buf()).collect();
                                    ctx.dispatch(UiCommand::ImportLocalFiles { paths });
                                    tab.set(LibraryTab::Local);
                                }
                            });
                        },
                        IconUpload { size: 14 }
                        "Загрузить треки"
                    }
                    button {
                        class: "btn btn-secondary btn-sm",
                        onclick: move |_| ctx.dispatch(UiCommand::RefreshLibrary),
                        IconRefresh { size: 14 }
                        "Синхронизировать"
                    }
                    button {
                        class: "btn btn-secondary btn-sm",
                        onclick: move |_| ctx.import_playlist_modal.set(true),
                        IconLink { size: 14 }
                        "Импорт по ссылке"
                    }
                    button {
                        class: "btn btn-primary btn-sm",
                        onclick: move |_| ctx.create_playlist_modal.set(true),
                        IconPlus { size: 14 }
                        "Новый гибрид"
                    }
                }
            }

            div { style: "display: flex; flex-wrap: wrap; align-items: center; justify-content: space-between; gap: 12px; margin-bottom: 18px;",
                div { class: "segmented-tabs",
                    button {
                        class: if current_tab == LibraryTab::Liked { "seg-tab active" } else { "seg-tab" },
                        onclick: move |_| tab.set(LibraryTab::Liked),
                        "Мне нравится ({library.liked_tracks.len()})"
                    }
                    button {
                        class: if current_tab == LibraryTab::HybridPlaylists { "seg-tab active" } else { "seg-tab" },
                        onclick: move |_| tab.set(LibraryTab::HybridPlaylists),
                        "Гибридные Dore ({hybrid_playlists.len()})"
                    }
                    button {
                        class: if current_tab == LibraryTab::YandexPlaylists { "seg-tab active" } else { "seg-tab" },
                        onclick: move |_| tab.set(LibraryTab::YandexPlaylists),
                        "Плейлисты ЯМ ({cloud_playlists.len()})"
                    }
                    button {
                        class: if current_tab == LibraryTab::Local { "seg-tab active" } else { "seg-tab" },
                        onclick: move |_| tab.set(LibraryTab::Local),
                        "Локальные ({library.local_tracks.len()})"
                    }
                    button {
                        class: if current_tab == LibraryTab::Offline { "seg-tab active" } else { "seg-tab" },
                        onclick: move |_| tab.set(LibraryTab::Offline),
                        "Офлайн ({library.offline_tracks.len()})"
                    }
                }

                if current_tab == LibraryTab::Liked
                    || current_tab == LibraryTab::Local
                    || current_tab == LibraryTab::Offline
                {
                    div { style: "display: flex; align-items: center; gap: 8px;",
                        input {
                            class: "input-field",
                            style: "width: 240px; padding: 7px 12px;",
                            placeholder: "Фильтр по названию или артисту…",
                            value: "{filter_text}",
                            oninput: move |e| filter_text.set(e.value()),
                        }
                        if current_tab == LibraryTab::Liked {
                            button {
                                class: if pf.is_none() { "chip active" } else { "chip" },
                                onclick: move |_| provider_filter.set(None),
                                "Все"
                            }
                            button {
                                class: if pf == Some(ProviderKind::Yandex) { "chip active" } else { "chip" },
                                onclick: move |_| provider_filter.set(Some(ProviderKind::Yandex)),
                                "ЯМ"
                            }
                            button {
                                class: if pf == Some(ProviderKind::SoundCloud) { "chip active" } else { "chip" },
                                onclick: move |_| provider_filter.set(Some(ProviderKind::SoundCloud)),
                                "SC"
                            }
                            button {
                                class: if pf == Some(ProviderKind::Local) { "chip active" } else { "chip" },
                                onclick: move |_| provider_filter.set(Some(ProviderKind::Local)),
                                "Лок"
                            }
                        } else if current_tab == LibraryTab::Local {
                            button {
                                class: "btn btn-secondary btn-sm",
                                onclick: move |_| {
                                    spawn(async move {
                                        if let Some(dir) = rfd::AsyncFileDialog::new()
                                            .set_title("Выберите папку с музыкой")
                                            .pick_folder()
                                            .await
                                        {
                                            ctx.dispatch(UiCommand::ImportLocalFiles {
                                                paths: vec![dir.path().to_path_buf()],
                                            });
                                        }
                                    });
                                },
                                "Добавить папку"
                            }
                        } else if !library.offline_tracks.is_empty() {
                            span { class: "tabular-nums", style: "font-size: 12px; color: var(--ink-secondary);",
                                "{format_bytes(library.offline_total_bytes)}"
                            }
                            button {
                                class: "btn btn-danger btn-sm",
                                onclick: move |_| ctx.dispatch(UiCommand::ClearAllOfflineDownloads),
                                "Очистить загрузки"
                            }
                        }
                    }
                }
            }

            match current_tab {
                LibraryTab::Liked => match &library.likes_status {
                    LoadStatus::Loading if library.liked_tracks.is_empty() => rsx! {
                        for i in 0..6 {
                            div { key: "like-sk-{i}", class: "skeleton-row" }
                        }
                    },
                    LoadStatus::Error(err) => rsx! {
                        div { class: "state-panel",
                            h3 { "Не удалось загрузить «Мне нравится»" }
                            p { "{err}" }
                            button {
                                class: "btn btn-primary btn-sm",
                                onclick: move |_| ctx.dispatch(UiCommand::RefreshLibrary),
                                "Повторить"
                            }
                        }
                    },
                    _ => {
                        if filtered_likes.is_empty() {
                            rsx! {
                                div { class: "state-panel",
                                    IconHeart { size: 32, filled: false }
                                    h3 { "Список «Мне нравится» пуст" }
                                    p { "Ставьте ❤️ трекам в поиске или войдите в Яндекс, чтобы синхронизировать облачную медиатеку." }
                                }
                            }
                        } else {
                            rsx! {
                                VirtualizedTrackList {
                                    tracks: filtered_likes,
                                    viewport_height_px: 520.0,
                                }
                            }
                        }
                    }
                },
                LibraryTab::HybridPlaylists => {
                    if hybrid_playlists.is_empty() {
                        rsx! {
                            div { class: "state-panel",
                                IconLayers { size: 32 }
                                h3 { "Гибридных плейлистов пока нет" }
                                p { "Создайте локальный плейлист Dore, чтобы смешивать треки Яндекс Музыки и SoundCloud." }
                                button {
                                    class: "btn btn-primary",
                                    onclick: move |_| ctx.create_playlist_modal.set(true),
                                    "Создать плейлист"
                                }
                            }
                        }
                    } else {
                        rsx! {
                            div { class: "cards-grid",
                                for pl in hybrid_playlists {
                                    {
                                        let pid = pl.id.clone();
                                        rsx! {
                                            button {
                                                key: "{pl.id}",
                                                class: "media-card",
                                                onclick: move |_| ctx.navigate(AppRoute::Playlist(pid.clone())),
                                                div { class: "card-art hybrid-art",
                                                    if let Some(cover) = &pl.cover_url {
                                                        img { src: "{cover}", alt: "{pl.title}" }
                                                    } else {
                                                        IconLayers { size: 40 }
                                                    }
                                                }
                                                span { class: "card-title", "{pl.title}" }
                                                div { class: "card-sub",
                                                    span { "Гибрид Dore" }
                                                    span { class: "tabular-nums", "{pl.track_count}" }
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
                LibraryTab::YandexPlaylists => {
                    if !is_auth {
                        rsx! {
                            div { class: "state-panel",
                                IconCloud { size: 32 }
                                h3 { "Войдите в Яндекс Музыку" }
                                p { "После входа ваши облачные плейлисты появятся здесь с синхронизацией по ревизиям." }
                                button {
                                    class: "btn btn-primary",
                                    onclick: move |_| ctx.navigate(AppRoute::Login),
                                    "Войти в Яндекс"
                                }
                            }
                        }
                    } else if library.playlists_status == LoadStatus::Loading && cloud_playlists.is_empty() {
                        rsx! {
                            div { class: "cards-grid",
                                for i in 0..4 {
                                    div { key: "ympl-sk-{i}", class: "skeleton-row", style: "height: 210px;" }
                                }
                            }
                        }
                    } else if cloud_playlists.is_empty() {
                        rsx! {
                            div { class: "state-panel",
                                IconCloud { size: 32 }
                                h3 { "Облачных плейлистов не найдено" }
                                p { "Нажмите «Синхронизировать», чтобы повторно запросить список у Яндекс Музыки." }
                            }
                        }
                    } else {
                        rsx! {
                            div { class: "cards-grid",
                                for pl in cloud_playlists {
                                    {
                                        let pid = pl.id.clone();
                                        rsx! {
                                            button {
                                                key: "{pl.id}",
                                                class: "media-card",
                                                onclick: move |_| ctx.navigate(AppRoute::Playlist(pid.clone())),
                                                div { class: "card-art",
                                                    if let Some(cover) = &pl.cover_url {
                                                        img { src: "{cover}", alt: "{pl.title}" }
                                                    } else {
                                                        IconCloud { size: 40 }
                                                    }
                                                }
                                                span { class: "card-title", "{pl.title}" }
                                                div { class: "card-sub",
                                                    span { "Яндекс · rev {pl.remote_revision.unwrap_or(0)}" }
                                                    span { class: "tabular-nums", "{pl.track_count}" }
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
                LibraryTab::Local => {
                    if filtered_local.is_empty() {
                        rsx! {
                            div { class: "state-panel",
                                IconMusic { size: 32 }
                                h3 { "Локальных треков пока нет" }
                                p { "Загрузите файлы MP3, FLAC, M4A, AAC, OGG, OPUS или WAV с вашего компьютера — они будут доступны без интернета и в гибридных плейлистах." }
                                button {
                                    class: "btn btn-primary",
                                    onclick: move |_| {
                                        spawn(async move {
                                            if let Some(files) = rfd::AsyncFileDialog::new()
                                                .set_title("Выберите аудиофайлы")
                                                .add_filter(
                                                    "Аудио",
                                                    &["mp3", "flac", "m4a", "mp4", "aac", "ogg", "opus", "wav"],
                                                )
                                                .pick_files()
                                                .await
                                            {
                                                let paths = files
                                                    .into_iter()
                                                    .map(|f| f.path().to_path_buf())
                                                    .collect();
                                                ctx.dispatch(UiCommand::ImportLocalFiles { paths });
                                            }
                                        });
                                    },
                                    IconUpload { size: 14 }
                                    "Выбрать файлы"
                                }
                            }
                        }
                    } else {
                        let play_all_queue = filtered_local.clone();
                        rsx! {
                            div { style: "display: flex; align-items: center; justify-content: flex-end; margin-bottom: 10px;",
                                button {
                                    class: "btn btn-primary btn-sm",
                                    onclick: move |_| {
                                        if let Some(first) = play_all_queue.first().cloned() {
                                            ctx.dispatch(UiCommand::PlayTrack {
                                                track: first,
                                                context_queue: play_all_queue.clone(),
                                                start_index: Some(0),
                                            });
                                        }
                                    },
                                    "Играть всё ({filtered_local.len()})"
                                }
                            }
                            VirtualizedTrackList {
                                tracks: filtered_local,
                                viewport_height_px: 520.0,
                                allow_remove_local: true,
                            }
                        }
                    }
                }
                LibraryTab::Offline => {
                    if filtered_offline.is_empty() {
                        rsx! {
                            div { class: "state-panel",
                                IconDownload { size: 32 }
                                h3 { "Офлайн-загрузок пока нет" }
                                p { "Нажмите иконку скачивания на любом треке или кнопку «Скачать офлайн» в плейлисте, чтобы слушать музыку без интернета." }
                            }
                        }
                    } else {
                        let play_all_queue = filtered_offline.clone();
                        rsx! {
                            div { style: "display: flex; align-items: center; justify-content: flex-end; margin-bottom: 10px;",
                                button {
                                    class: "btn btn-primary btn-sm",
                                    onclick: move |_| {
                                        if let Some(first) = play_all_queue.first().cloned() {
                                            ctx.dispatch(UiCommand::PlayTrack {
                                                track: first,
                                                context_queue: play_all_queue.clone(),
                                                start_index: Some(0),
                                            });
                                        }
                                    },
                                    "Играть всё ({filtered_offline.len()})"
                                }
                            }
                            VirtualizedTrackList {
                                tracks: filtered_offline,
                                viewport_height_px: 520.0,
                            }
                        }
                    }
                }
            }
        }
    }
}
