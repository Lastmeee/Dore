//! Modals (Create Hybrid Playlist, Add Track to Playlist), `ToastStack`, and `ErrorBoundary` fallback cards.

use dioxus::prelude::*;
use dore_core::{LoadStatus, ToastKind, UiCommand, detect_playlist_url_provider};
use dore_domain::{PlaylistOrigin, ProviderKind};

use crate::components::icons::{IconAlert, IconClose, IconCloud, IconLayers};
use crate::state::UiContext;

#[component]
pub fn CreatePlaylistModal() -> Element {
    let mut ctx = use_context::<UiContext>();
    if !*ctx.create_playlist_modal.read() {
        return rsx! {};
    }

    let mut title = use_signal(String::new);
    let mut description = use_signal(String::new);

    rsx! {
        div {
            class: "modal-backdrop",
            onclick: move |_| ctx.create_playlist_modal.set(false),
            div {
                class: "modal-card",
                onclick: move |e| e.stop_propagation(),
                div { style: "display: flex; align-items: center; justify-content: space-between;",
                    h3 { style: "margin: 0; font-size: 18px;", "Новый гибридный плейлист" }
                    button {
                        class: "icon-btn",
                        onclick: move |_| ctx.create_playlist_modal.set(false),
                        IconClose {}
                    }
                }
                p { style: "margin: 0; font-size: 12.5px; color: var(--ink-secondary);",
                    "Гибридные плейлисты Dore хранятся локально и позволяют смешивать треки Яндекс Музыки и SoundCloud."
                }
                input {
                    class: "input-field",
                    placeholder: "Название плейлиста",
                    value: "{title}",
                    oninput: move |e| title.set(e.value()),
                }
                input {
                    class: "input-field",
                    placeholder: "Описание (необязательно)",
                    value: "{description}",
                    oninput: move |e| description.set(e.value()),
                }
                div { style: "display: flex; justify-content: flex-end; gap: 10px; margin-top: 6px;",
                    button {
                        class: "btn btn-secondary",
                        onclick: move |_| ctx.create_playlist_modal.set(false),
                        "Отмена"
                    }
                    button {
                        class: "btn btn-primary",
                        disabled: title.read().trim().is_empty(),
                        onclick: move |_| {
                            let t = title.read().trim().to_owned();
                            let d = description.read().trim().to_owned();
                            if !t.is_empty() {
                                ctx.dispatch(UiCommand::CreateHybridPlaylist {
                                    title: t,
                                    description: if d.is_empty() { None } else { Some(d) },
                                });
                                ctx.create_playlist_modal.set(false);
                            }
                        },
                        "Создать"
                    }
                }
            }
        }
    }
}

#[component]
pub fn ImportPlaylistModal() -> Element {
    let mut ctx = use_context::<UiContext>();
    if !*ctx.import_playlist_modal.read() {
        return rsx! {};
    }

    let mut url_input = use_signal(String::new);
    let mut custom_title = use_signal(String::new);
    let import_status = ctx.app.read().library.playlist_import_status.clone();
    let is_loading = import_status == LoadStatus::Loading;
    let detected = detect_playlist_url_provider(&url_input.read());

    rsx! {
        div {
            class: "modal-backdrop",
            onclick: move |_| {
                if !is_loading {
                    ctx.import_playlist_modal.set(false);
                }
            },
            div {
                class: "modal-card",
                onclick: move |e| e.stop_propagation(),
                div { style: "display: flex; align-items: center; justify-content: space-between;",
                    h3 { style: "margin: 0; font-size: 18px;", "Импорт плейлиста по ссылке" }
                    button {
                        class: "icon-btn",
                        disabled: is_loading,
                        onclick: move |_| ctx.import_playlist_modal.set(false),
                        IconClose {}
                    }
                }
                p { style: "margin: 0; font-size: 12.5px; color: var(--ink-secondary);",
                    "Вставьте ссылку на публичный плейлист Яндекс Музыки или SoundCloud — он сохранится как гибридный плейлист Dore."
                }
                input {
                    class: "input-field",
                    placeholder: "https://music.yandex.ru/users/.../playlists/... или soundcloud.com/.../sets/...",
                    value: "{url_input}",
                    disabled: is_loading,
                    oninput: move |e| url_input.set(e.value()),
                }
                if let Some(prov) = detected {
                    div { style: "display: flex; align-items: center; gap: 8px;",
                        span { class: "badge badge-accent",
                            match prov {
                                ProviderKind::Yandex => "Определён: Яндекс Музыка",
                                ProviderKind::SoundCloud => "Определён: SoundCloud",
                                ProviderKind::Local => "Локальные файлы",
                            }
                        }
                    }
                }
                input {
                    class: "input-field",
                    placeholder: "Своё название (необязательно)",
                    value: "{custom_title}",
                    disabled: is_loading,
                    oninput: move |e| custom_title.set(e.value()),
                }
                if let LoadStatus::Error(err) = &import_status {
                    p { style: "margin: 0; font-size: 12px; color: var(--danger);", "{err}" }
                }
                div { style: "display: flex; justify-content: flex-end; gap: 10px; margin-top: 6px;",
                    button {
                        class: "btn btn-secondary",
                        disabled: is_loading,
                        onclick: move |_| ctx.import_playlist_modal.set(false),
                        "Отмена"
                    }
                    button {
                        class: "btn btn-primary",
                        disabled: is_loading || detected.is_none(),
                        onclick: move |_| {
                            let u = url_input.read().trim().to_owned();
                            let t = custom_title.read().trim().to_owned();
                            if !u.is_empty() {
                                ctx.dispatch(UiCommand::ImportPlaylistByUrl {
                                    url: u,
                                    custom_title: if t.is_empty() { None } else { Some(t) },
                                });
                                ctx.import_playlist_modal.set(false);
                            }
                        },
                        if is_loading { "Импортируем..." } else { "Импортировать" }
                    }
                }
            }
        }
    }
}

#[component]
pub fn AddToPlaylistModal() -> Element {
    let mut ctx = use_context::<UiContext>();
    let Some(track) = ctx.add_to_playlist_track.read().clone() else {
        return rsx! {};
    };
    let playlists = ctx.app.read().library.playlists.clone();

    rsx! {
        div {
            class: "modal-backdrop",
            onclick: move |_| ctx.add_to_playlist_track.set(None),
            div {
                class: "modal-card",
                onclick: move |e| e.stop_propagation(),
                div { style: "display: flex; align-items: center; justify-content: space-between;",
                    h3 { style: "margin: 0; font-size: 17px;", "Добавить в плейлист" }
                    button {
                        class: "icon-btn",
                        onclick: move |_| ctx.add_to_playlist_track.set(None),
                        IconClose {}
                    }
                }
                div { style: "font-size: 12.5px; color: var(--ink-secondary);",
                    "Трек: "
                    strong { style: "color: var(--ink-primary);", "{track.title}" }
                    " — {track.artists_display()}"
                }

                div { style: "display: flex; flex-direction: column; gap: 6px; max-height: 280px; overflow-y: auto;",
                    for pl in playlists {
                        {
                            let pid = pl.id.clone();
                            let t = track.clone();
                            let is_hybrid = pl.origin == PlaylistOrigin::DoreHybrid;
                            rsx! {
                                button {
                                    key: "{pl.id}",
                                    class: "btn btn-secondary",
                                    style: "justify-content: space-between; width: 100%;",
                                    onclick: move |_| {
                                        ctx.dispatch(UiCommand::AddTrackToPlaylist {
                                            playlist_id: pid.clone(),
                                            track: t.clone(),
                                        });
                                        ctx.add_to_playlist_track.set(None);
                                    },
                                    span { style: "display: inline-flex; align-items: center; gap: 8px;",
                                        if is_hybrid { IconLayers { size: 14 } } else { IconCloud { size: 14 } }
                                        "{pl.title}"
                                    }
                                    span { class: "tabular-nums", style: "font-size: 11px; color: var(--ink-muted);", "{pl.track_count}" }
                                }
                            }
                        }
                    }
                }

                div { style: "display: flex; justify-content: space-between; margin-top: 6px;",
                    button {
                        class: "btn btn-ghost btn-sm",
                        onclick: move |_| {
                            ctx.add_to_playlist_track.set(None);
                            ctx.create_playlist_modal.set(true);
                        },
                        "+ Новый гибридный плейлист"
                    }
                    button {
                        class: "btn btn-secondary btn-sm",
                        onclick: move |_| ctx.add_to_playlist_track.set(None),
                        "Закрыть"
                    }
                }
            }
        }
    }
}

#[component]
pub fn ToastStack() -> Element {
    let ctx = use_context::<UiContext>();
    let toasts = ctx.app.read().toasts.clone();
    if toasts.is_empty() {
        return rsx! {};
    }

    rsx! {
        div { class: "toast-stack",
            for toast in toasts {
                {
                    let id = toast.id;
                    let cls = match toast.kind {
                        ToastKind::Info => "toast-item",
                        ToastKind::Success => "toast-item success",
                        ToastKind::Error => "toast-item error",
                    };
                    rsx! {
                        div { key: "{id}", class: "{cls}",
                            span { "{toast.message}" }
                            button {
                                class: "icon-btn",
                                style: "width: 22px; height: 22px;",
                                onclick: move |_| ctx.dispatch(UiCommand::DismissToast(id)),
                                IconClose { size: 12 }
                            }
                        }
                    }
                }
            }
        }
    }
}

/// Reusable fallback rendered inside Dioxus `ErrorBoundary` when a UI section fails.
pub fn render_boundary_fallback(section_name: &'static str, errors: ErrorContext) -> Element {
    let msg = errors
        .error()
        .map(|e| e.to_string())
        .unwrap_or_else(|| "Непредвиденная ошибка рендера".to_owned());

    rsx! {
        div { class: "state-panel", style: "margin: 12px 0;",
            span { style: "color: #fca5a5;", IconAlert { size: 26 } }
            h3 { "Сбой блока «{section_name}»" }
            p { "{msg}" }
            button {
                class: "btn btn-secondary btn-sm",
                onclick: move |_| errors.clear_errors(),
                "Повторить отрисовку"
            }
        }
    }
}
