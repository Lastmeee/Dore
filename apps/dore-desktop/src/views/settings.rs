//! `SettingsView`: audio quality, cache size, HTTP(S) proxy, R128 normalization, simplified visuals,
//! logs directory launcher, Yandex account logout, and MockCore fault-simulation controls.

use dioxus::prelude::*;
use dore_core::{
    AppSettings, AuthStatus, FaultSimulation, HotkeySettings, ServerReachability,
    ServerStatusSnapshot, UiCommand,
};
use dore_domain::QualityPreference;

use crate::components::EqualizerPanel;
use crate::hotkeys::{ALL_HOTKEY_ACTIONS, format_hotkey_label};
use crate::state::{AppRoute, UiContext};

#[component]
pub fn SettingsView() -> Element {
    let mut ctx = use_context::<UiContext>();
    let app = ctx.app.read();
    let settings = app.settings.clone();
    let auth = app.auth.clone();
    let offline_bytes = app.library.offline_total_bytes;
    let offline_count = app.library.offline_tracks.len();
    let is_mock = app.is_mock_audio;
    let fault_sim = app.fault_simulation;
    drop(app);
    let health = ctx.health.read().clone();

    let mut proxy_draft = use_signal(|| settings.proxy_url.clone());
    let mut discord_id_draft = use_signal(|| settings.discord_client_id.clone());

    let save_settings = move |next: AppSettings| {
        ctx.dispatch(UiCommand::UpdateSettings(next));
    };

    let fault_modes = [
        FaultSimulation::None,
        FaultSimulation::Offline,
        FaultSimulation::YandexAuthRequired,
        FaultSimulation::SoundCloudDegraded,
        FaultSimulation::YandexDegraded,
    ];

    rsx! {
        div { class: "view-enter",
            div { class: "section-header",
                h1 { class: "section-title", style: "font-size: 24px;", "Настройки" }
            }

            div { class: "settings-grid",
                // Account card
                section { class: "settings-card",
                    h3 { style: "margin: 0; font-size: 16px;", "Аккаунт Яндекс Музыки" }
                    match auth {
                        AuthStatus::Authenticated(info) => {
                            let name = info.display_name.unwrap_or_else(|| info.login.clone());
                            let uid = info.uid;
                            let plus = info.has_plus;
                            rsx! {
                                div { class: "settings-row",
                                    div { class: "settings-label",
                                        strong { "{name} (@{info.login})" }
                                        span {
                                            if plus {
                                                "UID: {uid} · Яндекс Плюс активен (FLAC Lossless доступен)"
                                            } else {
                                                "UID: {uid} · Без подписки Плюс (lossless автоматически отключён)"
                                            }
                                        }
                                    }
                                    button {
                                        class: "btn btn-danger btn-sm",
                                        onclick: move |_| ctx.dispatch(UiCommand::Logout),
                                        "Выйти из аккаунта"
                                    }
                                }
                            }
                        }
                        AuthStatus::Checking => rsx! {
                            div { class: "settings-row",
                                span { style: "color: var(--ink-secondary);", "Проверка сохранённой сессии…" }
                            }
                        },
                        AuthStatus::Expired { .. } | AuthStatus::SignedOut => rsx! {
                            div { class: "settings-row",
                                div { class: "settings-label",
                                    strong { "Вход не выполнен" }
                                    span { "Токен хранится в системном хранилище (keyring). SoundCloud работает без входа." }
                                }
                                button {
                                    class: "btn btn-primary btn-sm",
                                    onclick: move |_| ctx.navigate(AppRoute::Login),
                                    "Войти в Яндекс"
                                }
                            }
                        },
                    }
                }

                // Audio quality & normalization
                section { class: "settings-card",
                    h3 { style: "margin: 0; font-size: 16px;", "Звук и качество" }

                    div { class: "settings-row",
                        div { class: "settings-label",
                            strong { "Предпочтительное качество потока" }
                            span { "При недоступности FLAC автоматически выполняется откат на AAC/MP3 320 kbps." }
                        }
                        div { class: "segmented-tabs",
                            button {
                                class: if settings.quality == QualityPreference::Lossless { "seg-tab active" } else { "seg-tab" },
                                onclick: {
                                    let mut s = settings.clone();
                                    s.quality = QualityPreference::Lossless;
                                    move |_| save_settings(s.clone())
                                },
                                "Lossless (FLAC)"
                            }
                            button {
                                class: if settings.quality == QualityPreference::High { "seg-tab active" } else { "seg-tab" },
                                onclick: {
                                    let mut s = settings.clone();
                                    s.quality = QualityPreference::High;
                                    move |_| save_settings(s.clone())
                                },
                                "Высокое (320)"
                            }
                            button {
                                class: if settings.quality == QualityPreference::Economy { "seg-tab active" } else { "seg-tab" },
                                onclick: {
                                    let mut s = settings.clone();
                                    s.quality = QualityPreference::Economy;
                                    move |_| save_settings(s.clone())
                                },
                                "Экономия"
                            }
                        }
                    }

                    div { class: "settings-row",
                        div { class: "settings-label",
                            strong { "Нормализация громкости (EBU R128 + мягкий лимитер)" }
                            span { "Выравнивает громкость треков ЯМ (по полю r128) и SoundCloud без клиппинга." }
                        }
                        button {
                            class: if settings.normalization_enabled { "btn btn-primary btn-sm" } else { "btn btn-secondary btn-sm" },
                            onclick: {
                                let mut s = settings.clone();
                                s.normalization_enabled = !s.normalization_enabled;
                                move |_| save_settings(s.clone())
                            },
                            if settings.normalization_enabled { "Включена" } else { "Выключена" }
                        }
                    }

                    div { class: "settings-row",
                        div { class: "settings-label",
                            strong { "Плавный переход (Crossfade)" }
                            span { "0 мс — только gapless-переход без наложения." }
                        }
                        div { style: "display: flex; align-items: center; gap: 10px; width: 220px;",
                            input {
                                r#type: "range",
                                class: "range-slider",
                                min: "0",
                                max: "6000",
                                step: "500",
                                value: "{settings.crossfade_ms}",
                                onchange: {
                                    let s = settings.clone();
                                    move |e| {
                                        if let Ok(val) = e.value().parse::<u32>() {
                                            let mut next = s.clone();
                                            next.crossfade_ms = val;
                                            save_settings(next);
                                        }
                                    }
                                },
                            }
                            span { class: "tabular-nums", style: "font-size: 12px; min-width: 58px; text-align: right;",
                                "{settings.crossfade_ms} мс"
                            }
                        }
                    }
                }

                // Equalizer (10-band)
                section { class: "settings-card",
                    div { style: "display: flex; align-items: center; justify-content: space-between; gap: 8px;",
                        h3 { style: "margin: 0; font-size: 16px;", "Эквалайзер (10 полос)" }
                        button {
                            class: "btn btn-secondary btn-sm",
                            onclick: move |_| ctx.eq_modal_open.set(true),
                            "Открыть в окне"
                        }
                    }
                    EqualizerPanel { compact: true }
                }

                // Cache & Network Proxy
                section { class: "settings-card",
                    h3 { style: "margin: 0; font-size: 16px;", "Кеш и сеть" }

                    div { class: "settings-row",
                        div { class: "settings-label",
                            strong { "Лимит дискового аудио-кеша (зашифрованные чанки)" }
                            span { class: "tabular-nums",
                                "Использовано ~{settings.cache_used_mb} МБ из {settings.cache_limit_mb} МБ"
                            }
                        }
                        div { style: "display: flex; align-items: center; gap: 10px;",
                            div { style: "width: 160px;",
                                input {
                                    r#type: "range",
                                    class: "range-slider",
                                    min: "512",
                                    max: "8192",
                                    step: "512",
                                    value: "{settings.cache_limit_mb}",
                                    onchange: {
                                        let s = settings.clone();
                                        move |e| {
                                            if let Ok(mb) = e.value().parse::<u32>() {
                                                let mut next = s.clone();
                                                next.cache_limit_mb = mb;
                                                save_settings(next);
                                            }
                                        }
                                    },
                                }
                            }
                            button {
                                class: "btn btn-secondary btn-sm",
                                onclick: move |_| ctx.dispatch(UiCommand::ClearAudioCache),
                                "Очистить кеш"
                            }
                        }
                    }

                    div { class: "settings-row",
                        div { class: "settings-label",
                            strong { "Офлайн-загрузки" }
                            span { class: "tabular-nums",
                                "Скачано треков: {offline_count} · {((offline_bytes as f64) / (1024.0 * 1024.0)):.1} МБ"
                            }
                        }
                        button {
                            class: "btn btn-secondary btn-sm",
                            disabled: offline_count == 0,
                            onclick: move |_| ctx.dispatch(UiCommand::ClearAllOfflineDownloads),
                            "Удалить офлайн-треки"
                        }
                    }

                    div { class: "settings-row",
                        div { class: "settings-label",
                            strong { "HTTP(S) прокси (опционально)" }
                            span { "Например: http://127.0.0.1:8080 (оставьте пустым для прямого соединения)" }
                        }
                        div { style: "display: flex; align-items: center; gap: 8px; width: 320px;",
                            input {
                                class: "input-field",
                                style: "padding: 7px 11px;",
                                placeholder: "http://127.0.0.1:8080",
                                value: "{proxy_draft}",
                                oninput: move |e| proxy_draft.set(e.value()),
                            }
                            button {
                                class: "btn btn-secondary btn-sm",
                                onclick: {
                                    let s = settings.clone();
                                    move |_| {
                                        let mut next = s.clone();
                                        next.proxy_url = proxy_draft.read().trim().to_owned();
                                        save_settings(next);
                                    }
                                },
                                "Сохранить"
                            }
                        }
                    }
                }

                // Server Health & Latency
                section { class: "settings-card",
                    div { style: "display: flex; align-items: center; justify-content: space-between;",
                        h3 { style: "margin: 0; font-size: 16px;", "Состояние серверов" }
                        button {
                            class: "btn btn-secondary btn-sm",
                            disabled: health.yandex_server.status == ServerReachability::Checking
                                || health.soundcloud_server.status == ServerReachability::Checking,
                            onclick: move |_| ctx.dispatch(UiCommand::CheckServerHealth),
                            "Проверить сейчас"
                        }
                    }

                    div { class: "settings-row",
                        div { class: "settings-label",
                            strong {
                                span { class: server_dot_class(health.yandex_server.status), style: "margin-right: 8px;" }
                                "Яндекс Музыка (api.music.yandex.net)"
                            }
                            span { "{describe_server_status(&health.yandex_server, false)}" }
                        }
                        span { class: server_badge_class(health.yandex_server.status),
                            "{format_server_latency(&health.yandex_server)}"
                        }
                    }

                    div { class: "settings-row",
                        div { class: "settings-label",
                            strong {
                                span { class: server_dot_class(health.soundcloud_server.status), style: "margin-right: 8px;" }
                                "SoundCloud (api-v2.soundcloud.com)"
                            }
                            span { "{describe_server_status(&health.soundcloud_server, true)}" }
                        }
                        span { class: server_badge_class(health.soundcloud_server.status),
                            "{format_server_latency(&health.soundcloud_server)}"
                        }
                    }
                }

                // Visuals & Logs
                section { class: "settings-card",
                    h3 { style: "margin: 0; font-size: 16px;", "Интерфейс и диагностика" }

                    div { class: "settings-row",
                        div { class: "settings-label",
                            strong { "Упрощённый визуал (без blur / WebKitGTK)" }
                            span { "Отключает тяжёлые фильтры backdrop-filter и свечение для экономии GPU." }
                        }
                        button {
                            class: if settings.simplified_visuals { "btn btn-primary btn-sm" } else { "btn btn-secondary btn-sm" },
                            onclick: {
                                let mut s = settings.clone();
                                s.simplified_visuals = !s.simplified_visuals;
                                move |_| save_settings(s.clone())
                            },
                            if settings.simplified_visuals { "Упрощённый" } else { "Полный (стекло)" }
                        }
                    }

                    div { class: "settings-row",
                        div { class: "settings-label",
                            strong { "Сворачивать в трей при закрытии во время воспроизведения" }
                            span { "Если играет трек, крестик скроет окно в системный трей. Двойной клик ЛКМ по иконке в трее откроет Dore." }
                        }
                        button {
                            class: if settings.minimize_to_tray_on_close { "btn btn-primary btn-sm" } else { "btn btn-secondary btn-sm" },
                            onclick: {
                                let mut s = settings.clone();
                                s.minimize_to_tray_on_close = !s.minimize_to_tray_on_close;
                                move |_| save_settings(s.clone())
                            },
                            if settings.minimize_to_tray_on_close { "Включено" } else { "Выключено" }
                        }
                    }

                    div { class: "settings-row",
                        div { class: "settings-label",
                            strong { "Discord Rich Presence" }
                            span { "Показывает в профиле Discord «Слушает Dore» с текущим треком, обложкой и полоской прогресса." }
                        }
                        button {
                            class: if settings.discord_rpc_enabled { "btn btn-primary btn-sm" } else { "btn btn-secondary btn-sm" },
                            onclick: {
                                let mut s = settings.clone();
                                s.discord_rpc_enabled = !s.discord_rpc_enabled;
                                move |_| save_settings(s.clone())
                            },
                            if settings.discord_rpc_enabled { "Включено" } else { "Выключено" }
                        }
                    }

                    div { class: "settings-row",
                        div { class: "settings-label",
                            strong { "Discord Application ID (опционально)" }
                            span { "Оставьте пустым для ID по умолчанию или укажите свой из Discord Developer Portal." }
                        }
                        div { style: "display: flex; align-items: center; gap: 8px; width: 320px;",
                            input {
                                class: "input-field",
                                style: "padding: 7px 11px;",
                                placeholder: "ID приложения Discord",
                                value: "{discord_id_draft}",
                                oninput: move |e| discord_id_draft.set(e.value()),
                            }
                            button {
                                class: "btn btn-secondary btn-sm",
                                onclick: {
                                    let s = settings.clone();
                                    move |_| {
                                        let mut next = s.clone();
                                        next.discord_client_id = discord_id_draft.read().trim().to_owned();
                                        save_settings(next);
                                    }
                                },
                                "Сохранить"
                            }
                        }
                    }

                    div { class: "settings-row",
                        div { class: "settings-label",
                            strong { "Папка логов и crash-отчётов" }
                            span { style: "font-family: var(--font-mono); font-size: 11.5px;", "{settings.logs_dir}" }
                        }
                        button {
                            class: "btn btn-secondary btn-sm",
                            onclick: {
                                let dir = settings.logs_dir.clone();
                                move |_| open_logs_folder(&dir)
                            },
                            "Открыть папку логов"
                        }
                    }

                    if health.safe_mode {
                        div { class: "settings-row",
                            div { class: "settings-label",
                                strong { "Безопасный режим активен" }
                                span { "Автосинхронизация и восстановление очереди приостановлены после повторных сбоев старта." }
                            }
                            div { style: "display: flex; align-items: center; gap: 8px;",
                                button {
                                    class: "btn btn-secondary btn-sm",
                                    onclick: move |_| ctx.dispatch(UiCommand::ClearAudioCache),
                                    "Сбросить кеш"
                                }
                                button {
                                    class: "btn btn-primary btn-sm",
                                    onclick: move |_| ctx.dispatch(UiCommand::ExitSafeMode),
                                    "Выйти"
                                }
                            }
                        }
                    }

                    div { class: "settings-row",
                        div { class: "settings-label",
                            strong { "О приложении Dore" }
                            span {
                                "Версия v{env!(\"CARGO_PKG_VERSION\")} · Rust + Dioxus Desktop · Яндекс Музыка + SoundCloud"
                            }
                        }
                        span { class: "badge badge-lossless", "v{env!(\"CARGO_PKG_VERSION\")}" }
                    }
                }

                // Customizable Keyboard Shortcuts
                section { class: "settings-card",
                    div { style: "display: flex; align-items: center; justify-content: space-between; gap: 12px;",
                        div {
                            h3 { style: "margin: 0; font-size: 16px;", "Горячие клавиши" }
                            span { style: "font-size: 12px; color: var(--ink-muted);",
                                "Нажмите на кнопку и выберите комбинацию (работают в любой раскладке)."
                            }
                        }
                        button {
                            class: "btn btn-secondary btn-sm",
                            onclick: {
                                let mut next = settings.clone();
                                move |_| {
                                    next.hotkeys = HotkeySettings::default();
                                    ctx.recording_hotkey.set(None);
                                    save_settings(next.clone());
                                }
                            },
                            "Сбросить по умолчанию"
                        }
                    }

                    for action in ALL_HOTKEY_ACTIONS {
                        {
                            let is_recording = *ctx.recording_hotkey.read() == Some(action);
                            let label = action.label();
                            let combo_text = if is_recording {
                                "Нажмите клавишу… (Esc)".to_owned()
                            } else {
                                format_hotkey_label(action.get(&settings.hotkeys))
                            };
                            rsx! {
                                div { key: "{label}", class: "settings-row",
                                    div { class: "settings-label",
                                        strong { "{label}" }
                                    }
                                    button {
                                        class: if is_recording { "hotkey-kbd-btn recording" } else { "hotkey-kbd-btn" },
                                        onclick: move |_| {
                                            if is_recording {
                                                ctx.recording_hotkey.set(None);
                                            } else {
                                                ctx.recording_hotkey.set(Some(action));
                                            }
                                        },
                                        "{combo_text}"
                                    }
                                }
                            }
                        }
                    }
                }

                // MockCore fault-injection panel (Block B verification)
                if is_mock {
                    section { class: "settings-card", style: "border-color: rgba(255, 207, 77, 0.28);",
                        div { style: "display: flex; align-items: center; justify-content: space-between;",
                            h3 { style: "margin: 0; font-size: 16px;", "MockCore · проверка состояний ошибок (Блок B)" }
                            span { class: "badge badge-hybrid", "Имитация ядра" }
                        }
                        p { style: "margin: 0; font-size: 12.5px; color: var(--ink-secondary);",
                            "Переключайте режимы отказов, чтобы проверить HealthBanner, деградацию поиска и экран входа без отключения реального интернета."
                        }
                        div { class: "chip-row",
                            for mode in fault_modes {
                                button {
                                    key: "{mode.label()}",
                                    class: if fault_sim == mode { "chip active" } else { "chip" },
                                    onclick: move |_| ctx.dispatch(UiCommand::SetFaultSimulation(mode)),
                                    "{mode.label()}"
                                }
                            }
                        }
                    }
                }
            }
        }
    }
}

fn open_logs_folder(path: &str) {
    let _ = std::fs::create_dir_all(path);
    #[cfg(target_os = "windows")]
    {
        let _ = std::process::Command::new("explorer").arg(path).spawn();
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

fn server_dot_class(status: ServerReachability) -> &'static str {
    match status {
        ServerReachability::Online => "server-dot online",
        ServerReachability::HighLatency => "server-dot high-latency",
        ServerReachability::Unreachable => "server-dot unreachable",
        ServerReachability::Checking => "server-dot checking",
        ServerReachability::Unknown => "server-dot",
    }
}

fn server_badge_class(status: ServerReachability) -> &'static str {
    match status {
        ServerReachability::Online => "server-latency-badge online tabular-nums",
        ServerReachability::HighLatency => "server-latency-badge high-latency tabular-nums",
        ServerReachability::Unreachable => "server-latency-badge unreachable tabular-nums",
        ServerReachability::Checking | ServerReachability::Unknown => {
            "server-latency-badge tabular-nums"
        }
    }
}

fn format_server_latency(snap: &ServerStatusSnapshot) -> String {
    match snap.status {
        ServerReachability::Checking => "Проверка…".to_owned(),
        ServerReachability::Unreachable => "Недоступен".to_owned(),
        ServerReachability::Unknown => "Не проверялся".to_owned(),
        ServerReachability::Online | ServerReachability::HighLatency => snap
            .latency_ms
            .map_or_else(|| "Онлайн".to_owned(), |ms| format!("{ms} мс")),
    }
}

fn describe_server_status(snap: &ServerStatusSnapshot, suggest_vpn: bool) -> String {
    match snap.status {
        ServerReachability::Unknown => "Ожидает первой проверки доступности".to_owned(),
        ServerReachability::Checking => "Измерение задержки (HTTP HEAD)…".to_owned(),
        ServerReachability::Online => "Сервер отвечает стабильно".to_owned(),
        ServerReachability::HighLatency => {
            "Высокая задержка ответа (>= 500 мс) — возможны паузы буферизации".to_owned()
        }
        ServerReachability::Unreachable => {
            let err = snap
                .error
                .as_deref()
                .unwrap_or("нет ответа от сервера");
            if suggest_vpn {
                format!("Недоступен: {err}. Проверьте VPN или HTTP(S) прокси")
            } else {
                format!("Недоступен: {err}")
            }
        }
    }
}
