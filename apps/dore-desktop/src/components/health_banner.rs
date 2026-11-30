//! Non-intrusive `HealthBanner` reflecting `ServiceHealth` (Safe Mode, previous crash report,
//! offline, degraded audio/providers, and auth required).

use dioxus::prelude::*;
use dore_core::{ProviderHealth, SubsystemHealth, UiCommand};
use dore_domain::ProviderKind;

use crate::components::icons::{IconAlert, IconClose, IconRefresh, IconTrash};
use crate::state::{AppRoute, UiContext};

#[component]
pub fn HealthBanner() -> Element {
    let mut ctx = use_context::<UiContext>();
    let health = ctx.health.read().clone();
    let route = ctx.route.read().clone();

    if health.safe_mode {
        return rsx! {
            div { class: "health-banner danger",
                div { class: "health-banner-text",
                    IconAlert {}
                    span {
                        "Безопасный режим: после повторных сбоев при старте отключены автосинхронизация и восстановление очереди."
                    }
                }
                div { class: "health-banner-actions",
                    button {
                        class: "btn btn-secondary btn-sm",
                        onclick: move |_| ctx.dispatch(UiCommand::ClearAudioCache),
                        IconTrash { size: 13 }
                        "Сбросить кеш"
                    }
                    button {
                        class: "btn btn-primary btn-sm",
                        onclick: move |_| ctx.dispatch(UiCommand::ExitSafeMode),
                        "Включить синхронизацию"
                    }
                }
            }
        };
    }

    if let Some(crash_path) = health.previous_crash_report.clone() {
        let filename = std::path::Path::new(&crash_path)
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("crash.log")
            .to_owned();
        return rsx! {
            div { class: "health-banner",
                div { class: "health-banner-text",
                    IconAlert {}
                    span {
                        "В прошлом запуске произошёл сбой. Сохранён отчёт {filename} (токены замаскированы)."
                    }
                }
                div { class: "health-banner-actions",
                    button {
                        class: "btn btn-primary btn-sm",
                        onclick: move |_| {
                            open_file_in_os(&crash_path);
                            ctx.dispatch(UiCommand::DismissCrashReport);
                        },
                        "Открыть отчёт"
                    }
                    button {
                        class: "icon-btn",
                        style: "width: 26px; height: 26px;",
                        title: "Закрыть уведомление",
                        onclick: move |_| ctx.dispatch(UiCommand::DismissCrashReport),
                        IconClose { size: 13 }
                    }
                }
            }
        };
    }

    if let SubsystemHealth::Degraded(msg) = &health.audio_engine {
        return rsx! {
            div { class: "health-banner",
                div { class: "health-banner-text",
                    IconAlert {}
                    span { "Восстановление фонового сервиса: {msg}" }
                }
            }
        };
    }

    if health.offline {
        return rsx! {
            div { class: "health-banner danger",
                div { class: "health-banner-text",
                    IconAlert {}
                    span { "Нет подключения к сети. Локальные гибридные плейлисты остаются доступны." }
                }
                div { class: "health-banner-actions",
                    button {
                        class: "btn btn-secondary btn-sm",
                        onclick: move |_| {
                            ctx.dispatch(UiCommand::RetryProvider(ProviderKind::Yandex));
                            ctx.dispatch(UiCommand::RetryProvider(ProviderKind::SoundCloud));
                        },
                        IconRefresh { size: 13 }
                        "Повторить"
                    }
                }
            }
        };
    }

    if let ProviderHealth::Degraded(msg) = &health.yandex {
        return rsx! {
            div { class: "health-banner",
                div { class: "health-banner-text",
                    IconAlert {}
                    span { "Яндекс Музыка временно деградирована: {msg}. SoundCloud и локальная медиатека работают." }
                }
                div { class: "health-banner-actions",
                    button {
                        class: "btn btn-secondary btn-sm",
                        onclick: move |_| ctx.dispatch(UiCommand::RetryProvider(ProviderKind::Yandex)),
                        IconRefresh { size: 13 }
                        "Проверить"
                    }
                }
            }
        };
    }

    if let ProviderHealth::Degraded(msg) = &health.soundcloud {
        return rsx! {
            div { class: "health-banner",
                div { class: "health-banner-text",
                    IconAlert {}
                    span { "SoundCloud временно недоступен: {msg}. Яндекс Музыка и локальная медиатека работают." }
                }
                div { class: "health-banner-actions",
                    button {
                        class: "btn btn-secondary btn-sm",
                        onclick: move |_| ctx.dispatch(UiCommand::RetryProvider(ProviderKind::SoundCloud)),
                        IconRefresh { size: 13 }
                        "Проверить"
                    }
                }
            }
        };
    }

    if health.yandex == ProviderHealth::AuthRequired && route != AppRoute::Login {
        return rsx! {
            div { class: "health-banner",
                div { class: "health-banner-text",
                    IconAlert {}
                    span { "Для «Моей волны», лайков ЯМ и FLAC выполните вход в Яндекс. SoundCloud доступен без входа." }
                }
                div { class: "health-banner-actions",
                    button {
                        class: "btn btn-primary btn-sm",
                        onclick: move |_| ctx.navigate(AppRoute::Login),
                        "Войти в Яндекс"
                    }
                }
            }
        };
    }

    rsx! {}
}

fn open_file_in_os(path: &str) {
    #[cfg(target_os = "windows")]
    {
        // Reveal or open the crash log cleanly without console flash
        let _ = std::process::Command::new("explorer")
            .args(["/select,", path])
            .spawn();
    }
    #[cfg(target_os = "macos")]
    {
        let _ = std::process::Command::new("open").arg(path).spawn();
    }
    #[cfg(target_os = "linux")]
    {
        let _ = std::process::Command::new("xdg-open").arg(path).spawn();
    }
}
