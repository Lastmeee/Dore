//! Glassmorphic navigation sidebar with primary routes, unified playlists, and Yandex account card.

use dioxus::prelude::*;
use dore_core::AuthStatus;
use dore_domain::PlaylistOrigin;

use crate::components::icons::{
    IconCloud, IconHeart, IconHome, IconLayers, IconLibrary, IconLink, IconPlus, IconSearch,
    IconSettings,
};
use crate::state::{AppRoute, UiContext};

#[component]
pub fn Sidebar() -> Element {
    let mut ctx = use_context::<UiContext>();
    let current_route = ctx.route.read().clone();
    let app = ctx.app.read();
    let playlists = app.library.playlists.clone();
    let liked_count = app.library.liked_tracks.len();
    let auth = app.auth.clone();
    drop(app);

    rsx! {
        aside { class: "sidebar",
            nav { class: "nav-group",
                button {
                    class: if current_route == AppRoute::Home { "nav-item active" } else { "nav-item" },
                    onclick: move |_| ctx.navigate(AppRoute::Home),
                    IconHome {}
                    span { "Главная" }
                }
                button {
                    class: if current_route == AppRoute::Search { "nav-item active" } else { "nav-item" },
                    onclick: move |_| ctx.navigate(AppRoute::Search),
                    IconSearch {}
                    span { "Поиск" }
                }
                button {
                    class: if current_route == AppRoute::Library { "nav-item active" } else { "nav-item" },
                    onclick: move |_| ctx.navigate(AppRoute::Library),
                    IconLibrary {}
                    span { "Медиатека" }
                }
                button {
                    class: if current_route == AppRoute::Settings { "nav-item active" } else { "nav-item" },
                    onclick: move |_| ctx.navigate(AppRoute::Settings),
                    IconSettings {}
                    span { "Настройки" }
                }
            }

            div { class: "sidebar-section-header",
                span { "Плейлисты" }
                div { style: "display: flex; align-items: center; gap: 4px;",
                    button {
                        class: "icon-btn",
                        style: "width: 24px; height: 24px;",
                        title: "Импортировать плейлист по ссылке",
                        onclick: move |_| ctx.import_playlist_modal.set(true),
                        IconLink { size: 13 }
                    }
                    button {
                        class: "icon-btn",
                        style: "width: 24px; height: 24px;",
                        title: "Создать гибридный плейлист",
                        onclick: move |_| ctx.create_playlist_modal.set(true),
                        IconPlus { size: 14 }
                    }
                }
            }

            div { class: "sidebar-playlists",
                button {
                    class: if current_route == AppRoute::Library { "sidebar-pl-item active" } else { "sidebar-pl-item" },
                    onclick: move |_| ctx.navigate(AppRoute::Library),
                    span { style: "color: #ff5b77; display: flex;",
                        IconHeart { size: 14, filled: true }
                    }
                    span { class: "sidebar-pl-title", "Мне нравится" }
                    span { class: "tabular-nums", style: "font-size: 11px; color: var(--ink-muted);", "{liked_count}" }
                }

                for pl in playlists {
                    {
                        let pid = pl.id.clone();
                        let is_active = current_route == AppRoute::Playlist(pid.clone());
                        let is_hybrid = pl.origin == PlaylistOrigin::DoreHybrid;
                        rsx! {
                            button {
                                key: "{pl.id}",
                                class: if is_active { "sidebar-pl-item active" } else { "sidebar-pl-item" },
                                onclick: move |_| ctx.navigate(AppRoute::Playlist(pid.clone())),
                                span {
                                    style: if is_hybrid { "color: #c4b5fd; display: flex;" } else { "color: #ffd84d; display: flex;" },
                                    if is_hybrid {
                                        IconLayers { size: 14 }
                                    } else {
                                        IconCloud { size: 14 }
                                    }
                                }
                                span { class: "sidebar-pl-title", "{pl.title}" }
                                span { class: "tabular-nums", style: "font-size: 11px; color: var(--ink-muted);", "{pl.track_count}" }
                            }
                        }
                    }
                }
            }

            {render_account_card(ctx, &auth)}
        }
    }
}

fn render_account_card(mut ctx: UiContext, auth: &AuthStatus) -> Element {
    match auth {
        AuthStatus::Authenticated(info) => {
            let name = info
                .display_name
                .clone()
                .unwrap_or_else(|| info.login.clone());
            let initial = name
                .chars()
                .next()
                .map(|c| c.to_uppercase().to_string())
                .unwrap_or_else(|| "Я".to_owned());
            let plus_text = if info.has_plus {
                "Яндекс Плюс · FLAC"
            } else {
                "Без Плюса · 320 kbps"
            };
            rsx! {
                button {
                    class: "sidebar-account",
                    onclick: move |_| ctx.navigate(AppRoute::Settings),
                    div { class: "avatar-circle", "{initial}" }
                    div { class: "account-meta",
                        span { class: "account-name", "{name}" }
                        span { class: "account-sub", "{plus_text}" }
                    }
                }
            }
        }
        AuthStatus::Checking => rsx! {
            div { class: "sidebar-account",
                div { class: "avatar-circle", "…" }
                div { class: "account-meta",
                    span { class: "account-name", "Проверка сессии…" }
                    span { class: "account-sub", "Яндекс Музыка" }
                }
            }
        },
        AuthStatus::Expired { .. } => rsx! {
            button {
                class: "sidebar-account",
                style: "border-color: rgba(245, 158, 11, 0.45);",
                onclick: move |_| ctx.navigate(AppRoute::Login),
                div { class: "avatar-circle", "!" }
                div { class: "account-meta",
                    span { class: "account-name", "Сессия истекла" }
                    span { class: "account-sub", style: "color: #fcd34d;", "Войти повторно" }
                }
            }
        },
        AuthStatus::SignedOut => rsx! {
            button {
                class: "sidebar-account",
                onclick: move |_| ctx.navigate(AppRoute::Login),
                div { class: "avatar-circle", "Я" }
                div { class: "account-meta",
                    span { class: "account-name", "Войти в Яндекс" }
                    span { class: "account-sub", "Волна, лайки и FLAC" }
                }
            }
        },
    }
}
