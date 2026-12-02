#![forbid(unsafe_code)]
//! Dore Mobile application (Dioxus Mobile for Android, with desktop phone-sized preview target).

use std::sync::{Arc, RwLock};
use std::time::Duration;

use dioxus::prelude::*;
use dore_audio::AudioEngineConfig;
use dore_core::{
    AppSettings, AppState, AuthStatus, CoreHandle, DoreCore, DoreCoreConfig, DoreCoreDependencies,
    LoadStatus, MockCore, MockCoreProviders, PlaybackProgress, PlaybackStatus, ProviderBundle,
    QueueMode, RepeatMode, TokenPersistence, UiCommand, WaveState,
};
use dore_domain::{
    AuthProvider, MusicProvider, ProviderKind, QualityPreference, RadioWaveProvider, SecretToken,
    UnifiedTrack, UserLibraryProvider, WaveSeed, WaveSettings,
};
use dore_net::{NetClient, NetClientConfig};
use dore_platform::{
    AppPaths, CredentialStore, JsonLoadStatus, PlatformMediaControls, load_json_or_default,
};
use dore_provider_sc::{SoundCloudProvider, SoundCloudProviderConfig};
use dore_provider_yandex::{YandexMusicProvider, YandexProviderConfig};
use dore_search::{SearchAggregator, SearchConfig, SearchScope};
use dore_storage::{Storage, StorageConfig};

const MOBILE_CSS: Asset = asset!("/assets/mobile.css");
const YANDEX_OAUTH_URL: &str = "https://oauth.yandex.ru/authorize?response_type=token&client_id=23cabbbdc6cd418abb4b39c32c41195d";

/// Active mobile screen route.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum MobileRoute {
    #[default]
    Home,
    Search,
    Library,
    Playlist(String),
    Settings,
}

#[derive(Clone, Copy)]
struct MobileCtx {
    app: Signal<AppState>,
    wave: Signal<WaveState>,
    progress: Signal<PlaybackProgress>,
    route: Signal<MobileRoute>,
    player_open: Signal<bool>,
    core: Signal<Arc<dyn CoreHandle>>,
}

impl MobileCtx {
    fn dispatch(&self, cmd: UiCommand) {
        let handle = self.core.peek().clone();
        if let Err(err) = handle.send(cmd) {
            tracing::warn!(error = %err, "failed sending mobile UiCommand");
        }
    }
}

/// Formats `ms` as `m:ss`.
#[must_use]
pub fn format_duration_ms(ms: u64) -> String {
    let total_secs = ms / 1_000;
    let mins = total_secs / 60;
    let secs = total_secs % 60;
    format!("{mins}:{secs:02}")
}

/// Extracts a Yandex OAuth token from either a raw token string or a redirected `#access_token=...` URL.
#[must_use]
pub fn extract_token_from_input(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Ok(parsed) = url::Url::parse(trimmed) {
        if let Some(frag) = parsed.fragment() {
            for pair in frag.split('&') {
                if let Some((k, v)) = pair.split_once('=')
                    && k == "access_token"
                    && !v.trim().is_empty()
                {
                    return Some(v.trim().to_owned());
                }
            }
        }
        for (k, v) in parsed.query_pairs() {
            if k == "access_token" && !v.trim().is_empty() {
                return Some(v.trim().to_owned());
            }
        }
    }
    Some(trimmed.to_owned())
}

/// Launches the Dore Mobile Dioxus application (Android native or desktop phone preview).
pub fn run_mobile_app() {
    let paths = AppPaths::resolve();
    let _ = paths.ensure_dirs();

    let Ok(runtime) = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .thread_name("dore-mobile-core")
        .build()
    else {
        tracing::error!("tokio runtime initialization failed");
        return;
    };

    let use_mock = std::env::var("DORE_USE_MOCK_CORE")
        .ok()
        .is_some_and(|v| v == "1" || v.eq_ignore_ascii_case("true"));
    let core_handle: Arc<dyn CoreHandle> = if use_mock {
        runtime.block_on(async { build_mock_core() })
    } else {
        runtime.block_on(async {
            match build_live_core(&paths) {
                Ok(live) => live as Arc<dyn CoreHandle>,
                Err(err) => {
                    tracing::error!(error = %err, "failed starting live mobile core; falling back to MockCore");
                    build_mock_core()
                }
            }
        })
    };

    #[cfg(target_os = "android")]
    {
        dioxus::LaunchBuilder::mobile()
            .with_context(core_handle)
            .launch(MobileApp);
    }

    #[cfg(not(target_os = "android"))]
    {
        use dioxus::desktop::{Config, LogicalSize, WindowBuilder};
        let cfg = Config::new().with_window(
            WindowBuilder::new()
                .with_title("Dore Mobile Preview")
                .with_inner_size(LogicalSize::new(412.0, 915.0))
                .with_resizable(true),
        );
        dioxus::LaunchBuilder::desktop()
            .with_cfg(cfg)
            .with_context(core_handle)
            .launch(MobileApp);
    }
}

fn build_live_core(paths: &AppPaths) -> Result<Arc<DoreCore>, String> {
    let settings_path = paths.settings_file();
    let (settings, load_status) = load_json_or_default::<AppSettings>(&settings_path);
    let mut startup_toasts = Vec::new();
    if matches!(load_status, JsonLoadStatus::RecoveredCorrupted { .. }) {
        startup_toasts.push((
            dore_core::ToastKind::Info,
            "Файл настроек повреждён — восстановлены значения по умолчанию".to_owned(),
        ));
    }

    let storage = Storage::open(StorageConfig::in_data_dir(&paths.data_dir))
        .map_err(|e| format!("SQLite error: {e}"))?;
    let credentials = CredentialStore::os_with_memory_fallback();
    let saved_token = credentials.load_yandex_token();
    let has_initial_token = saved_token.is_some();

    let net_cfg = NetClientConfig {
        proxy_url: (!settings.proxy_url.trim().is_empty()).then(|| settings.proxy_url.clone()),
        ..NetClientConfig::default()
    };
    let net = NetClient::new(net_cfg).map_err(|e| format!("NetClient error: {e}"))?;
    let yandex = Arc::new(YandexMusicProvider::new(
        net.clone(),
        YandexProviderConfig::default(),
    ));
    if let Some(tok) = saved_token {
        let ym_init = Arc::clone(&yandex);
        tokio::spawn(async move {
            let _ = ym_init.set_token(tok).await;
        });
    }
    let soundcloud = Arc::new(SoundCloudProvider::new(
        net.clone(),
        SoundCloudProviderConfig::default(),
    ));
    let search = Arc::new(SearchAggregator::new(
        vec![
            yandex.clone() as Arc<dyn MusicProvider>,
            soundcloud.clone() as Arc<dyn MusicProvider>,
        ],
        SearchConfig::default(),
    ));
    let providers = ProviderBundle {
        net,
        yandex_music: Some(yandex.clone() as Arc<dyn MusicProvider>),
        yandex_auth: Some(yandex.clone() as Arc<dyn AuthProvider>),
        yandex_library: Some(yandex.clone() as Arc<dyn UserLibraryProvider>),
        yandex_wave: Some(yandex.clone() as Arc<dyn RadioWaveProvider>),
        yandex_playlist_import: Some(yandex as Arc<dyn dore_domain::PlaylistImportProvider>),
        soundcloud: Some(soundcloud.clone() as Arc<dyn MusicProvider>),
        sc_playlist_import: Some(soundcloud as Arc<dyn dore_domain::PlaylistImportProvider>),
        search,
    };

    let audio_config = AudioEngineConfig {
        cache_dir: Some(paths.audio_cache_dir()),
        disk_cache_bytes: u64::from(settings.cache_limit_mb).saturating_mul(1024 * 1024),
        normalization_enabled: settings.normalization_enabled,
        crossfade_ms: settings.crossfade_ms,
        headless: false,
        ..AudioEngineConfig::default()
    };

    let deps = DoreCoreDependencies {
        providers,
        storage,
        credentials,
        media_controls: PlatformMediaControls::disabled(),
        proxy_rebuild: None,
        sc_client_id_getter: None,
        sc_client_id_invalidator: None,
        on_acknowledge_crash_report: None,
    };

    let core_config = DoreCoreConfig {
        initial_settings: settings,
        settings_path: Some(settings_path),
        audio_config,
        offline_dir: Some(paths.data_dir.join("offline")),
        has_initial_token,
        safe_mode: false,
        previous_crash_report: None,
        startup_toasts,
    };

    let core = DoreCore::spawn(deps, core_config).map_err(|e| e.to_string())?;
    Ok(Arc::new(core))
}

fn build_mock_core() -> Arc<dyn CoreHandle> {
    let credentials = CredentialStore::os_with_memory_fallback();
    let saved_token = credentials.load_yandex_token();
    let has_initial_token = saved_token.is_some();
    let cred_save = credentials.clone();
    let cred_del = credentials;
    let net = NetClient::new(NetClientConfig::default()).ok();
    let _ = net;
    let providers = MockCoreProviders {
        token_persistence: Some(TokenPersistence {
            save: Arc::new(move |tok| {
                let out = cred_save.save_yandex_token(tok);
                if let Some(w) = out.warning {
                    tracing::warn!("{w}");
                }
                Ok(())
            }),
            delete: Arc::new(move || cred_del.delete_yandex_token()),
        }),
        has_initial_token,
        ..MockCoreProviders::standalone()
    };
    let _ = Arc::new(RwLock::new(()));
    Arc::new(MockCore::spawn(providers))
}

#[component]
fn MobileApp() -> Element {
    let core_handle = use_context::<Arc<dyn CoreHandle>>();
    let mut app_sig = use_signal(|| core_handle.subscribe_app_state().borrow().clone());
    let mut wave_sig = use_signal(|| core_handle.subscribe_wave_state().borrow().clone());
    let mut progress_sig = use_signal(|| *core_handle.subscribe_progress().borrow());
    let route = use_signal(MobileRoute::default);
    let player_open = use_signal(|| false);
    let core_sig = use_signal(|| Arc::clone(&core_handle));

    use_future({
        let handle = Arc::clone(&core_handle);
        move || {
            let mut rx = handle.subscribe_app_state();
            async move {
                while rx.changed().await.is_ok() {
                    app_sig.set(rx.borrow_and_update().clone());
                }
            }
        }
    });
    use_future({
        let handle = Arc::clone(&core_handle);
        move || {
            let mut rx = handle.subscribe_wave_state();
            async move {
                while rx.changed().await.is_ok() {
                    wave_sig.set(rx.borrow_and_update().clone());
                }
            }
        }
    });
    use_future({
        let handle = Arc::clone(&core_handle);
        move || {
            let mut rx = handle.subscribe_progress();
            async move {
                while rx.changed().await.is_ok() {
                    progress_sig.set(*rx.borrow_and_update());
                }
            }
        }
    });

    let ctx = MobileCtx {
        app: app_sig,
        wave: wave_sig,
        progress: progress_sig,
        route,
        player_open,
        core: core_sig,
    };
    use_context_provider(|| ctx);

    let active_route = route.read().clone();
    let toasts = app_sig.read().toasts.clone();

    rsx! {
        document::Stylesheet { href: MOBILE_CSS }
        div { class: "mobile-shell",
            header { class: "mobile-header",
                span { class: "mobile-brand", "Dore" }
                span { style: "font-size: 12px; color: var(--ink-muted);",
                    match &app_sig.read().auth {
                        AuthStatus::Authenticated(acc) => acc.display_name.clone().unwrap_or_else(|| acc.login.clone()),
                        AuthStatus::Checking => "Проверка входа...".to_owned(),
                        _ => "Гость".to_owned(),
                    }
                }
            }

            if !toasts.is_empty() {
                div { class: "m-toasts",
                    for toast in toasts {
                        div {
                            key: "{toast.id}",
                            class: "m-toast",
                            onclick: move |_| ctx.dispatch(UiCommand::DismissToast(toast.id)),
                            "{toast.message}"
                        }
                    }
                }
            }

            main { class: "mobile-scroll",
                match active_route {
                    MobileRoute::Home => rsx! { MobileHomeView {} },
                    MobileRoute::Search => rsx! { MobileSearchView {} },
                    MobileRoute::Library => rsx! { MobileLibraryView {} },
                    MobileRoute::Playlist(id) => rsx! { MobilePlaylistView { playlist_id: id } },
                    MobileRoute::Settings => rsx! { MobileSettingsView {} },
                }
            }

            MobileMiniPlayer {}
            MobileTabBar {}
            MobileFullscreenSheet {}
        }
    }
}

#[component]
fn MobileHomeView() -> Element {
    let ctx = use_context::<MobileCtx>();
    let wave = ctx.wave.read().clone();
    let app = ctx.app.read();
    let recent = app.library.recent_tracks.clone();
    let playlists = app.library.playlists.clone();
    let is_auth = app.auth.is_authenticated();
    drop(app);

    let vibe_summary = wave
        .vibe_summary
        .clone()
        .unwrap_or_else(|| "Бесконечный поток под ваш вкус".to_owned());
    rsx! {
        div { class: "m-card",
            h3 { style: "margin: 0 0 6px; font-size: 17px;", "Моя волна" }
            p { style: "margin: 0 0 12px; font-size: 13px; color: var(--ink-muted);",
                "{vibe_summary}"
            }
            button {
                class: "m-btn m-btn-primary",
                style: "width: 100%;",
                onclick: move |_| {
                    if wave.active {
                        ctx.dispatch(UiCommand::TogglePlayPause);
                    } else if is_auth {
                        ctx.dispatch(UiCommand::StartWave {
                            seeds: vec![WaveSeed::OnYourWave],
                            settings: WaveSettings::default(),
                        });
                    } else {
                        ctx.dispatch(UiCommand::StartDemoWave {
                            settings: WaveSettings::default(),
                        });
                    }
                },
                if wave.active { "Пауза / Продолжить волну" } else { "Запустить Мою волну" }
            }
        }

        if !playlists.is_empty() {
            div { class: "m-card",
                h4 { style: "margin: 0 0 10px; font-size: 15px;", "Плейлисты" }
                for pl in playlists.into_iter().take(6) {
                    {
                        let pid = pl.id.clone();
                        rsx! {
                            div {
                                key: "{pl.id}",
                                class: "m-track-row",
                                onclick: move |_| {
                                    ctx.dispatch(UiCommand::OpenPlaylist(pid.clone()));
                                    let mut r = ctx.route;
                                    r.set(MobileRoute::Playlist(pid.clone()));
                                },
                                div { class: "m-track-meta",
                                    div { class: "m-track-title", "{pl.title}" }
                                    div { class: "m-track-sub", "{pl.track_count} треков" }
                                }
                            }
                        }
                    }
                }
            }
        }

        if !recent.is_empty() {
            div { class: "m-card",
                h4 { style: "margin: 0 0 10px; font-size: 15px;", "Недавно прослушано" }
                for (idx, track) in recent.iter().take(12).cloned().enumerate() {
                    MobileTrackRow { key: "{track.uri}-{idx}", track, queue: recent.clone(), index: idx }
                }
            }
        }
    }
}

#[component]
fn MobileSearchView() -> Element {
    let ctx = use_context::<MobileCtx>();
    let mut query = use_signal(String::new);
    let search = ctx.app.read().search.clone();
    let queue: Vec<UnifiedTrack> = search.hits.iter().map(|h| h.track.clone()).collect();

    rsx! {
        div { style: "display: flex; gap: 8px; margin-bottom: 12px;",
            input {
                class: "m-input",
                placeholder: "Поиск в ЯМ и SoundCloud...",
                value: "{query}",
                oninput: move |e| query.set(e.value()),
            }
            button {
                class: "m-btn m-btn-primary",
                onclick: move |_| {
                    ctx.dispatch(UiCommand::Search {
                        query: query.read().clone(),
                        scope: SearchScope::All,
                    });
                },
                "Найти"
            }
        }

        if search.status == LoadStatus::Loading {
            p { style: "color: var(--ink-muted); font-size: 13px;", "Ищем треки..." }
        }

        for (idx, hit) in search.hits.iter().enumerate() {
            MobileTrackRow {
                key: "{hit.track.uri}-{idx}",
                track: hit.track.clone(),
                queue: queue.clone(),
                index: idx,
            }
        }
    }
}

#[component]
fn MobileLibraryView() -> Element {
    let ctx = use_context::<MobileCtx>();
    let lib = ctx.app.read().library.clone();

    rsx! {
        div { style: "display: flex; justify-content: space-between; align-items: center; margin-bottom: 12px;",
            h3 { style: "margin: 0;", "Медиатека" }
            button {
                class: "m-btn",
                onclick: move |_| ctx.dispatch(UiCommand::RefreshLibrary),
                "Обновить"
            }
        }

        div { class: "m-card",
            h4 { style: "margin: 0 0 8px;", "Плейлисты ({lib.playlists.len()})" }
            for pl in lib.playlists {
                {
                    let pid = pl.id.clone();
                    rsx! {
                        div {
                            key: "{pl.id}",
                            class: "m-track-row",
                            onclick: move |_| {
                                ctx.dispatch(UiCommand::OpenPlaylist(pid.clone()));
                                let mut r = ctx.route;
                                r.set(MobileRoute::Playlist(pid.clone()));
                            },
                            div { class: "m-track-meta",
                                div { class: "m-track-title", "{pl.title}" }
                                div { class: "m-track-sub", "{pl.track_count} треков" }
                            }
                        }
                    }
                }
            }
        }

        div { class: "m-card",
            h4 { style: "margin: 0 0 8px;", "Мне нравится ({lib.liked_tracks.len()})" }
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
}

#[component]
fn MobilePlaylistView(playlist_id: String) -> Element {
    let mut ctx = use_context::<MobileCtx>();
    let active = ctx.app.read().library.active_playlist.clone();

    let Some(state) = active.filter(|a| a.playlist_id == playlist_id) else {
        return rsx! { p { "Загрузка плейлиста..." } };
    };
    let Some(pl) = state.playlist else {
        return rsx! { p { "Плейлист пуст или недоступен." } };
    };
    let tracks: Vec<UnifiedTrack> = pl.items.iter().map(|i| i.track.clone()).collect();

    rsx! {
        div { style: "display: flex; align-items: center; gap: 10px; margin-bottom: 12px;",
            button {
                class: "m-btn",
                onclick: move |_| ctx.route.set(MobileRoute::Library),
                "← Назад"
            }
            h3 { style: "margin: 0; font-size: 16px;", "{pl.summary.title}" }
        }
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

#[component]
fn MobileSettingsView() -> Element {
    let ctx = use_context::<MobileCtx>();
    let app = ctx.app.read();
    let settings = app.settings.clone();
    let auth = app.auth.clone();
    drop(app);
    let mut token_input = use_signal(String::new);

    rsx! {
        div { class: "m-card",
            h4 { style: "margin: 0 0 8px;", "Аккаунт Яндекс Музыки" }
            match auth {
                AuthStatus::Authenticated(acc) => rsx! {
                    p { style: "margin: 0 0 10px; font-size: 13px; color: var(--ink-muted);",
                        "Выполнен вход: {acc.login}"
                    }
                    button {
                        class: "m-btn",
                        onclick: move |_| ctx.dispatch(UiCommand::Logout),
                        "Выйти"
                    }
                },
                _ => rsx! {
                    p { style: "margin: 0 0 8px; font-size: 12px; color: var(--ink-muted);",
                        "Откройте ссылку OAuth в браузере и вставьте токен или URL редиректа:"
                    }
                    p { style: "margin: 0 0 8px; font-size: 11px; word-break: break-all; color: var(--accent);",
                        "{YANDEX_OAUTH_URL}"
                    }
                    input {
                        class: "m-input",
                        style: "margin-bottom: 8px;",
                        placeholder: "Токен или URL с #access_token=...",
                        value: "{token_input}",
                        oninput: move |e| token_input.set(e.value()),
                    }
                    button {
                        class: "m-btn m-btn-primary",
                        onclick: move |_| {
                            let raw_input = token_input.read().clone();
                            if let Some(tok_str) = extract_token_from_input(&raw_input)
                                && let Ok(secret) = SecretToken::new(tok_str)
                            {
                                ctx.dispatch(UiCommand::LoginWithToken(secret));
                                token_input.set(String::new());
                            }
                        },
                        "Войти"
                    }
                },
            }
        }

        div { class: "m-card",
            h4 { style: "margin: 0 0 10px;", "Качество звука" }
            div { style: "display: flex; gap: 8px; flex-wrap: wrap;",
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
                                class: if active { "m-btn m-btn-primary" } else { "m-btn" },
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
        }

        div { class: "m-card",
            div { style: "display: flex; justify-content: space-between; align-items: center;",
                span { "Нормализация громкости (R128)" }
                button {
                    class: if settings.normalization_enabled { "m-btn m-btn-primary" } else { "m-btn" },
                    onclick: move |_| {
                        let mut next = settings.clone();
                        next.normalization_enabled = !next.normalization_enabled;
                        ctx.dispatch(UiCommand::UpdateSettings(next));
                    },
                    if settings.normalization_enabled { "Вкл" } else { "Выкл" }
                }
            }
        }

        div { class: "m-card",
            button {
                class: "m-btn",
                style: "width: 100%; margin-bottom: 8px;",
                onclick: move |_| ctx.dispatch(UiCommand::CheckServerHealth),
                "Проверить серверы"
            }
            button {
                class: "m-btn",
                style: "width: 100%;",
                onclick: move |_| ctx.dispatch(UiCommand::ClearAudioCache),
                "Очистить аудио-кеш"
            }
        }
    }
}

#[component]
fn MobileTrackRow(track: UnifiedTrack, queue: Vec<UnifiedTrack>, index: usize) -> Element {
    let ctx = use_context::<MobileCtx>();
    let current = ctx.app.read().current_track.clone();
    let is_cur = current.as_ref().is_some_and(|c| c.uri == track.uri);
    let badge = match track.provider() {
        ProviderKind::Yandex => "ЯМ",
        ProviderKind::SoundCloud => "SC",
        ProviderKind::Local => "ЛОК",
    };

    rsx! {
        div {
            class: if is_cur { "m-track-row active" } else { "m-track-row" },
            onclick: move |_| {
                if is_cur {
                    ctx.dispatch(UiCommand::TogglePlayPause);
                } else {
                    ctx.dispatch(UiCommand::PlayTrack {
                        track: track.clone(),
                        context_queue: queue.clone(),
                        start_index: Some(index),
                    });
                }
            },
            if let Some(art) = &track.artwork_url {
                img { class: "m-track-art", src: "{art}", alt: "{track.title}" }
            } else {
                div { class: "m-track-art" }
            }
            div { class: "m-track-meta",
                div { class: "m-track-title", "{track.title}" }
                div { class: "m-track-sub", "{track.artists_display()}" }
            }
            span { class: "m-badge", "{badge}" }
        }
    }
}

#[component]
fn MobileMiniPlayer() -> Element {
    let mut ctx = use_context::<MobileCtx>();
    let app = ctx.app.read();
    let Some(track) = app.current_track.clone() else {
        return rsx! {};
    };
    let playing = app.playback == PlaybackStatus::Playing;
    drop(app);

    rsx! {
        div {
            class: "m-mini-player",
            onclick: move |_| ctx.player_open.set(true),
            if let Some(art) = &track.artwork_url {
                img { class: "m-track-art", src: "{art}", alt: "{track.title}" }
            } else {
                div { class: "m-track-art" }
            }
            div { class: "m-track-meta",
                div { class: "m-track-title", "{track.title}" }
                div { class: "m-track-sub", "{track.artists_display()}" }
            }
            button {
                class: "m-btn",
                onclick: move |e| {
                    e.stop_propagation();
                    ctx.dispatch(UiCommand::TogglePlayPause);
                },
                if playing { "Пауза" } else { "Играть" }
            }
        }
    }
}

#[component]
fn MobileIsolatedSeekBar() -> Element {
    let ctx = use_context::<MobileCtx>();
    let prog = *ctx.progress.read();
    let dur = prog.duration_ms.max(1);
    let pos = prog.position_ms.min(dur);

    rsx! {
        div {
            input {
                r#type: "range",
                class: "m-seek",
                min: "0",
                max: "{dur}",
                value: "{pos}",
                onchange: move |e| {
                    if let Ok(ms) = e.value().parse::<u64>() {
                        ctx.dispatch(UiCommand::Seek(Duration::from_millis(ms)));
                    }
                },
            }
            div { style: "display: flex; justify-content: space-between; font-size: 12px; color: var(--ink-muted);",
                span { "{format_duration_ms(pos)}" }
                span { "{format_duration_ms(prog.duration_ms)}" }
            }
        }
    }
}

#[component]
fn MobileFullscreenSheet() -> Element {
    let mut ctx = use_context::<MobileCtx>();
    if !*ctx.player_open.read() {
        return rsx! {};
    }
    let app = ctx.app.read();
    let Some(track) = app.current_track.clone() else {
        return rsx! {};
    };
    let playing = app.playback == PlaybackStatus::Playing;
    let is_liked = app.library.liked_uris.contains(&track.uri);
    let shuffle = app.shuffle;
    let repeat_mode = app.repeat_mode;
    let is_wave = app.queue.mode == QueueMode::MyWave;
    drop(app);

    rsx! {
        div { class: "m-sheet",
            div { style: "display: flex; justify-content: space-between; align-items: center;",
                button { class: "m-btn", onclick: move |_| ctx.player_open.set(false), "↓ Свернуть" }
                if is_wave { span { class: "m-badge", "Моя волна" } }
            }

            div { style: "text-align: center;",
                if let Some(art) = &track.artwork_url {
                    img {
                        style: "width: 240px; height: 240px; border-radius: 20px; object-fit: cover; margin: 0 auto 18px;",
                        src: "{art}",
                        alt: "{track.title}",
                    }
                }
                h2 { style: "margin: 0 0 6px; font-size: 20px;", "{track.title}" }
                p { style: "margin: 0; font-size: 14px; color: var(--ink-muted);", "{track.artists_display()}" }
            }

            div {
                MobileIsolatedSeekBar {}
                div { style: "display: flex; justify-content: space-between; align-items: center; margin-top: 14px;",
                    button {
                        class: if shuffle { "m-btn m-btn-primary" } else { "m-btn" },
                        onclick: move |_| ctx.dispatch(UiCommand::ToggleShuffle),
                        "Перем."
                    }
                    button { class: "m-btn", onclick: move |_| ctx.dispatch(UiCommand::PreviousTrack), "⏮" }
                    button {
                        class: "m-btn m-btn-primary",
                        onclick: move |_| ctx.dispatch(UiCommand::TogglePlayPause),
                        if playing { "Пауза" } else { "Играть" }
                    }
                    button { class: "m-btn", onclick: move |_| ctx.dispatch(UiCommand::NextTrack), "⏭" }
                    button {
                        class: if repeat_mode != RepeatMode::Off { "m-btn m-btn-primary" } else { "m-btn" },
                        onclick: move |_| ctx.dispatch(UiCommand::SetRepeatMode(repeat_mode.next())),
                        "Повт."
                    }
                }
                div { style: "margin-top: 12px; text-align: center;",
                    button {
                        class: if is_liked { "m-btn m-btn-primary" } else { "m-btn" },
                        onclick: move |_| ctx.dispatch(UiCommand::ToggleLike(track.clone())),
                        if is_liked { "♥ В избранном" } else { "♡ Нравится" }
                    }
                }
            }
        }
    }
}

#[component]
fn MobileTabBar() -> Element {
    let mut ctx = use_context::<MobileCtx>();
    let cur = ctx.route.read().clone();

    rsx! {
        nav { class: "m-tabbar",
            button {
                class: if cur == MobileRoute::Home { "m-tab active" } else { "m-tab" },
                onclick: move |_| ctx.route.set(MobileRoute::Home),
                "Главная"
            }
            button {
                class: if cur == MobileRoute::Search { "m-tab active" } else { "m-tab" },
                onclick: move |_| ctx.route.set(MobileRoute::Search),
                "Поиск"
            }
            button {
                class: if matches!(cur, MobileRoute::Library | MobileRoute::Playlist(_)) { "m-tab active" } else { "m-tab" },
                onclick: move |_| ctx.route.set(MobileRoute::Library),
                "Медиатека"
            }
            button {
                class: if cur == MobileRoute::Settings { "m-tab active" } else { "m-tab" },
                onclick: move |_| ctx.route.set(MobileRoute::Settings),
                "Настройки"
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_duration_cleanly() {
        assert_eq!(format_duration_ms(0), "0:00");
        assert_eq!(format_duration_ms(65_000), "1:05");
        assert_eq!(format_duration_ms(205_900), "3:25");
    }

    #[test]
    fn extracts_oauth_token_from_fragment_query_or_raw() {
        assert_eq!(
            extract_token_from_input("https://music.yandex.ru/#access_token=y0_abc123&token_type=bearer"),
            Some("y0_abc123".to_owned())
        );
        assert_eq!(
            extract_token_from_input("https://music.yandex.ru/?access_token=y0_q999"),
            Some("y0_q999".to_owned())
        );
        assert_eq!(
            extract_token_from_input("  raw_token_xyz  "),
            Some("raw_token_xyz".to_owned())
        );
        assert_eq!(extract_token_from_input("   "), None);
    }

    #[test]
    fn default_mobile_route_is_home() {
        assert_eq!(MobileRoute::default(), MobileRoute::Home);
    }
}
