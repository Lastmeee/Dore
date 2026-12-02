//! Settings view: Yandex OAuth Device Flow (+ manual token fallback), Audio quality/R128/Crossfade,
//! 10-band Equalizer, Proxy, Server Health RTT, and Cache/Offline management.

use std::time::Duration;

use dioxus::prelude::*;
use dore_core::{AuthStatus, ServerReachability, UiCommand};
use dore_domain::{QualityPreference, SecretToken};
use dore_provider_yandex::{
    DeviceTokenPoll, YandexDeviceAuthClient, format_user_code_display,
};

use crate::components::icons::{
    IconCheck, IconCopy, IconEqualizer, IconExternalLink, IconRefresh, IconTrash,
};
use crate::components::player::MobileEqualizerPanel;
use crate::state::{DeviceAuthState, MobileCtx, extract_token_from_input, format_bytes};

#[component]
pub fn MobileSettingsView() -> Element {
    let ctx = use_context::<MobileCtx>();
    let app = ctx.app.read();
    let settings = app.settings.clone();
    let auth = app.auth.clone();
    let offline_bytes = app.library.offline_total_bytes;
    let offline_count = app.library.offline_tracks.len();
    drop(app);

    let health = ctx.health.read().clone();

    let mut device_auth = use_signal(DeviceAuthState::default);
    let mut poll_gen = use_signal(|| 0u64);
    let mut show_manual = use_signal(|| false);
    let mut token_input = use_signal(String::new);
    let mut show_eq = use_signal(|| false);
    let mut proxy_input = use_signal(|| settings.proxy_url.clone());

    let start_device_flow = move |_| {
        let next_gen = *poll_gen.peek() + 1;
        poll_gen.set(next_gen);
        device_auth.set(DeviceAuthState::Requesting);
        let net = ctx.net.peek().clone();
        let client = YandexDeviceAuthClient::new(net);
        let device_id = format!("dore-mobile-{}", uuid::Uuid::new_v4());

        spawn(async move {
            match client.request_device_code(&device_id, "Dore Mobile").await {
                Ok(session) => {
                    if *poll_gen.peek() != next_gen {
                        return;
                    }
                    let mut interval_secs = session.interval.max(3);
                    let mut remaining = session.expires_in;
                    let device_code = session.device_code.clone();
                    device_auth.set(DeviceAuthState::Waiting {
                        session,
                        remaining_secs: remaining,
                        copied: false,
                    });

                    while remaining > 0 {
                        tokio::time::sleep(Duration::from_secs(interval_secs)).await;
                        if *poll_gen.peek() != next_gen {
                            return;
                        }
                        if ctx.app.peek().auth.is_authenticated() {
                            device_auth.set(DeviceAuthState::Idle);
                            return;
                        }
                        remaining = remaining.saturating_sub(interval_secs);

                        match client.poll_token(&device_code).await {
                            Ok(DeviceTokenPoll::Authorized { access_token, .. }) => {
                                ctx.dispatch(UiCommand::LoginWithToken(access_token));
                                device_auth.set(DeviceAuthState::Idle);
                                return;
                            }
                            Ok(DeviceTokenPoll::Pending) => {
                                let cur_waiting = device_auth.peek().clone();
                                if let DeviceAuthState::Waiting {
                                    session: s,
                                    copied,
                                    ..
                                } = cur_waiting
                                {
                                    device_auth.set(DeviceAuthState::Waiting {
                                        session: s,
                                        remaining_secs: remaining,
                                        copied,
                                    });
                                }
                            }
                            Ok(DeviceTokenPoll::SlowDown) => {
                                interval_secs = interval_secs.saturating_add(5).min(30);
                            }
                            Ok(DeviceTokenPoll::Expired) => {
                                device_auth.set(DeviceAuthState::Error(
                                    "Код устарел. Запросите новый код.".to_owned(),
                                ));
                                return;
                            }
                            Ok(DeviceTokenPoll::Denied) => {
                                device_auth.set(DeviceAuthState::Error(
                                    "Доступ отклонён пользователем.".to_owned(),
                                ));
                                return;
                            }
                            Err(err) => {
                                tracing::warn!(error = %err, "transient device flow poll error");
                            }
                        }
                    }

                    if *poll_gen.peek() == next_gen {
                        device_auth.set(DeviceAuthState::Error(
                            "Время ожидания подтверждения истекло.".to_owned(),
                        ));
                    }
                }
                Err(err) => {
                    if *poll_gen.peek() == next_gen {
                        device_auth.set(DeviceAuthState::Error(format!(
                            "Не удалось запросить код: {err}"
                        )));
                    }
                }
            }
        });
    };

    let crossfade_secs = settings.crossfade_ms / 1_000;

    let is_auth = auth.is_authenticated();

    rsx! {
        div { class: "m-page-stack",
            // Yandex Music Account (Device Flow)
            section { class: "m-card m-auth-card",
                div { class: "m-card-head-row",
                    div { class: "m-card-title-dot",
                        span { class: "m-dot m-dot-ym" }
                        h4 { class: "m-card-title", "Яндекс Музыка" }
                    }
                    span {
                        class: if is_auth { "m-badge m-badge-ok" } else { "m-badge m-badge-accent" },
                        if is_auth { "Подключено" } else { "Device Flow" }
                    }
                }

                match auth {
                    AuthStatus::Authenticated(acc) => rsx! {
                        div { class: "m-auth-profile-row",
                            div {
                                div { style: "font-size: 14px; font-weight: 700;",
                                    "{acc.display_name.clone().unwrap_or_else(|| acc.login.clone())}"
                                }
                                div { class: "m-track-sub",
                                    if acc.has_plus { "Яндекс Плюс активен · Lossless" } else { "@{acc.login}" }
                                }
                            }
                            button {
                                class: "m-btn-sm m-btn-danger-soft",
                                onclick: move |_| {
                                    let next_gen = *poll_gen.peek() + 1;
                                    poll_gen.set(next_gen);
                                    device_auth.set(DeviceAuthState::Idle);
                                    ctx.dispatch(UiCommand::Logout);
                                },
                                "Выйти"
                            }
                        }
                    },
                    _ => rsx! {
                        match device_auth.read().clone() {
                            DeviceAuthState::Idle => rsx! {
                                p { class: "m-muted-note",
                                    "Безопасный вход по коду устройства: не перекидывает в приложение Яндекс Музыки и не требует копировать ссылку."
                                }
                                button {
                                    class: "m-btn m-btn-primary",
                                    style: "width: 100%;",
                                    onclick: start_device_flow,
                                    "Войти через Яндекс"
                                }
                            },
                            DeviceAuthState::Requesting => rsx! {
                                p { class: "m-muted-note", "Запрашиваем одноразовый код у Яндекса…" }
                            },
                            DeviceAuthState::Waiting { session, remaining_secs, copied } => {
                                let formatted_code = format_user_code_display(&session.user_code);
                                let raw_code = session.user_code.clone();
                                let verify_url = session.verification_url.clone();
                                let mins = remaining_secs / 60;
                                let secs = remaining_secs % 60;
                                rsx! {
                                    div { class: "m-device-code-box",
                                        span { class: "m-device-code-hint",
                                            "1. Скопируйте код и подтвердите на ya.ru/device"
                                        }
                                        div { class: "m-device-code-value tabular-nums", "{formatted_code}" }
                                        div { class: "m-two-col-actions",
                                            button {
                                                class: "m-btn m-btn-glass",
                                                onclick: {
                                                    let s_copy = session.clone();
                                                    move |_| {
                                                        if let Ok(escaped) = serde_json::to_string(&raw_code) {
                                                            let js = format!(
                                                                "navigator.clipboard?.writeText({escaped}).catch(()=>{{}});"
                                                            );
                                                            let _ = document::eval(&js);
                                                        }
                                                        device_auth.set(DeviceAuthState::Waiting {
                                                            session: s_copy.clone(),
                                                            remaining_secs,
                                                            copied: true,
                                                        });
                                                    }
                                                },
                                                if copied {
                                                    IconCheck { size: 15 }
                                                    span { "Скопировано" }
                                                } else {
                                                    IconCopy { size: 15 }
                                                    span { "Копировать код" }
                                                }
                                            }
                                            a {
                                                class: "m-btn m-btn-primary",
                                                href: "{verify_url}",
                                                target: "_blank",
                                                rel: "noopener noreferrer",
                                                span { "ya.ru/device" }
                                                IconExternalLink { size: 14 }
                                            }
                                        }
                                    }
                                    div { class: "m-device-poll-row",
                                        span { class: "m-poll-status",
                                            span { class: "m-pulse-dot" }
                                            "Ждём подтверждения ({mins:02}:{secs:02})…"
                                        }
                                        button {
                                            class: "m-text-muted-btn",
                                            onclick: move |_| {
                                                let next_gen = *poll_gen.peek() + 1;
                                                poll_gen.set(next_gen);
                                                device_auth.set(DeviceAuthState::Idle);
                                            },
                                            "Отмена"
                                        }
                                    }
                                }
                            },
                            DeviceAuthState::Error(msg) => rsx! {
                                p { class: "m-danger-note", "{msg}" }
                                button {
                                    class: "m-btn m-btn-primary",
                                    style: "width: 100%;",
                                    onclick: start_device_flow,
                                    "Запросить код снова"
                                }
                            },
                        }

                        // Manual token fallback under spoiler
                        div { class: "m-manual-spoiler",
                            button {
                                class: "m-text-muted-btn",
                                onclick: move |_| {
                                    let cur = *show_manual.peek();
                                    show_manual.set(!cur);
                                },
                                if *show_manual.read() {
                                    "Скрыть ручной ввод токена"
                                } else {
                                    "Запасной способ: вставить токен вручную"
                                }
                            }
                            if *show_manual.read() {
                                div { style: "display: flex; gap: 8px; margin-top: 8px;",
                                    input {
                                        class: "m-input",
                                        placeholder: "y0_AgAAAA… или URL с #access_token=",
                                        value: "{token_input}",
                                        oninput: move |e| token_input.set(e.value()),
                                    }
                                    button {
                                        class: "m-btn m-btn-primary",
                                        disabled: token_input.read().trim().is_empty(),
                                        onclick: move |_| {
                                            let raw_input = token_input.read().clone();
                                            if let Some(tok_str) = extract_token_from_input(&raw_input)
                                                && let Ok(secret) = SecretToken::new(tok_str)
                                            {
                                                let next_gen = *poll_gen.peek() + 1;
                                                poll_gen.set(next_gen);
                                                device_auth.set(DeviceAuthState::Idle);
                                                ctx.dispatch(UiCommand::LoginWithToken(secret));
                                                token_input.set(String::new());
                                            }
                                        },
                                        "OK"
                                    }
                                }
                            }
                        }
                    },
                }
            }

            // Audio Quality, R128 & Crossfade
            section { class: "m-card m-settings-group",
                h4 { class: "m-card-title", "Звук и воспроизведение" }
                div { class: "m-three-col-grid",
                    for (q, label) in [
                        (QualityPreference::Lossless, "Lossless"),
                        (QualityPreference::High, "High"),
                        (QualityPreference::Economy, "Economy"),
                    ] {
                        {
                            let active = settings.quality == q;
                            let mut next = settings.clone();
                            rsx! {
                                button {
                                    key: "{label}",
                                    class: if active { "m-chip active" } else { "m-chip" },
                                    style: "justify-content: center;",
                                    onclick: move |_| {
                                        next.quality = q;
                                        ctx.dispatch(UiCommand::UpdateSettings(next.clone()));
                                    },
                                    "{label}"
                                }
                            }
                        }
                    }
                }

                div { class: "m-setting-row",
                    span { style: "font-size: 13px;", "Нормализация громкости (R128)" }
                    button {
                        class: if settings.normalization_enabled { "m-toggle on" } else { "m-toggle" },
                        onclick: {
                            let mut next = settings.clone();
                            move |_| {
                                next.normalization_enabled = !next.normalization_enabled;
                                ctx.dispatch(UiCommand::UpdateSettings(next.clone()));
                            }
                        },
                        span { class: "m-toggle-knob" }
                    }
                }

                div { class: "m-seek-wrap",
                    div { class: "m-setting-row",
                        span { style: "font-size: 13px;", "Кроссфейд" }
                        span { class: "m-track-sub tabular-nums", "{crossfade_secs} сек" }
                    }
                    input {
                        r#type: "range",
                        class: "m-seek",
                        min: "0",
                        max: "12",
                        step: "1",
                        value: "{crossfade_secs}",
                        onchange: {
                            let mut next = settings.clone();
                            move |e| {
                                if let Ok(secs) = e.value().parse::<u32>() {
                                    next.crossfade_ms = secs.min(12).saturating_mul(1_000);
                                    ctx.dispatch(UiCommand::UpdateSettings(next.clone()));
                                }
                            }
                        },
                    }
                }
            }

            // 10-band Equalizer
            section { class: "m-card m-settings-group",
                div {
                    class: "m-setting-row",
                    style: "cursor: pointer;",
                    onclick: move |_| {
                        let cur = *show_eq.peek();
                        show_eq.set(!cur);
                    },
                    div { style: "display: flex; align-items: center; gap: 10px;",
                        span { class: "m-accent-ink",
                            IconEqualizer { size: 18 }
                        }
                        div {
                            div { style: "font-size: 13px; font-weight: 700;", "10-полосный эквалайзер" }
                            div { class: "m-track-sub",
                                if settings.equalizer.enabled {
                                    "Включён · пресет {settings.equalizer.preset}"
                                } else {
                                    "Выключен"
                                }
                            }
                        }
                    }
                    span { class: "m-chevron-r", if *show_eq.read() { "▾" } else { "›" } }
                }
                if *show_eq.read() {
                    div { style: "padding-top: 8px; border-top: 1px solid var(--border);",
                        MobileEqualizerPanel {}
                    }
                }
            }

            // Proxy, Server Health & Cache
            section { class: "m-card m-settings-group",
                h4 { class: "m-card-title", "Сеть, прокси и кеш" }
                div { style: "display: flex; gap: 8px;",
                    input {
                        class: "m-input",
                        placeholder: "HTTP/SOCKS5 прокси (для SoundCloud)…",
                        value: "{proxy_input}",
                        oninput: move |e| proxy_input.set(e.value()),
                    }
                    button {
                        class: "m-btn m-btn-glass",
                        onclick: {
                            let mut next = settings.clone();
                            move |_| {
                                next.proxy_url = proxy_input.read().trim().to_owned();
                                ctx.dispatch(UiCommand::UpdateSettings(next.clone()));
                            }
                        },
                        "Применить"
                    }
                }

                div { class: "m-health-grid",
                    div { class: "m-health-pill",
                        span { "Яндекс API" }
                        span {
                            class: match health.yandex_server.status {
                                ServerReachability::Online => "m-status-ok tabular-nums",
                                ServerReachability::Checking => "m-track-sub",
                                _ => "m-status-err",
                            },
                            if let Some(ms) = health.yandex_server.latency_ms {
                                "{ms} мс"
                            } else if health.yandex_server.status == ServerReachability::Checking {
                                "…"
                            } else {
                                "нет связи"
                            }
                        }
                    }
                    div { class: "m-health-pill",
                        span { "SoundCloud" }
                        span {
                            class: match health.soundcloud_server.status {
                                ServerReachability::Online => "m-status-ok tabular-nums",
                                ServerReachability::Checking => "m-track-sub",
                                _ => "m-status-err",
                            },
                            if let Some(ms) = health.soundcloud_server.latency_ms {
                                "{ms} мс"
                            } else if health.soundcloud_server.status == ServerReachability::Checking {
                                "…"
                            } else {
                                "нет связи"
                            }
                        }
                    }
                }

                div { class: "m-track-sub",
                    "Аудио-кеш: {settings.cache_used_mb} / {settings.cache_limit_mb} МБ · Оффлайн: {offline_count} ({format_bytes(offline_bytes)})"
                }

                div { class: "m-two-col-actions",
                    button {
                        class: "m-btn m-btn-glass",
                        onclick: move |_| ctx.dispatch(UiCommand::CheckServerHealth),
                        IconRefresh { size: 15 }
                        span { "Проверить" }
                    }
                    button {
                        class: "m-btn m-btn-glass",
                        onclick: move |_| ctx.dispatch(UiCommand::ClearAudioCache),
                        IconTrash { size: 15 }
                        span { "Очистить кеш" }
                    }
                }
            }
        }
    }
}
