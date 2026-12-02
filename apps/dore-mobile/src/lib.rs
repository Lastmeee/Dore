#![forbid(unsafe_code)]
//! Dore Mobile application (Dioxus Mobile for Android, with desktop phone-sized preview target).

pub mod components;
pub mod state;
pub mod views;

use std::fmt::Write as _;
use std::sync::{Arc, RwLock};

use dioxus::prelude::*;
use dore_audio::AudioEngineConfig;
use dore_core::{
    AppSettings, AuthStatus, CoreHandle, DoreCore, DoreCoreConfig, DoreCoreDependencies,
    MockCore, MockCoreProviders, ProviderBundle, ProxyRebuildFn, ToastKind, TokenPersistence,
    UiCommand,
};
use dore_domain::{
    AuthProvider, MusicProvider, PlaylistImportProvider, RadioWaveProvider, SecretToken,
    UserLibraryProvider,
};
use dore_net::{NetClient, NetClientConfig};
use dore_platform::{
    AppPaths, CredentialStore, JsonLoadStatus, PlatformMediaControls, load_json_or_default,
};
use dore_provider_sc::{SoundCloudProvider, SoundCloudProviderConfig};
use dore_provider_yandex::{YandexMusicProvider, YandexProviderConfig};
use dore_search::{SearchAggregator, SearchConfig};
use dore_storage::{Storage, StorageConfig};

use crate::components::icons::{IconBack, IconHome, IconLibrary, IconSearch, IconSettings};
use crate::components::player::{MobileFullscreenSheet, MobileMiniPlayer};
use crate::components::track_row::{AddToPlaylistSheet, TrackActionSheet};
use crate::state::{LibraryTab, MobileCtx};
use crate::views::home::MobileHomeView;
use crate::views::library::{MobileLibraryView, MobilePlaylistView};
use crate::views::search::MobileSearchView;
use crate::views::settings::MobileSettingsView;

pub use crate::state::{MobileRoute, extract_token_from_input, format_duration_ms};

const MOBILE_CSS: Asset = asset!("/assets/mobile.css");

const BASS_TELEMETRY_JS: &str = r#"
(function() {
    if (window.__doreMobileBass) return;
    let pending = 0;
    let rafId = 0;
    function apply() {
        rafId = 0;
        document.documentElement.style.setProperty('--bass-energy', (pending / 1000).toFixed(3));
    }
    window.__doreMobileBass = function(bassQ) {
        pending = bassQ;
        if (!rafId) {
            rafId = requestAnimationFrame(apply);
        }
    };
})();
"#;

#[derive(Clone)]
struct MobileLaunchContext {
    core: Arc<dyn CoreHandle>,
    net: NetClient,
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

    let launch_ctx = if use_mock {
        runtime.block_on(async {
            MobileLaunchContext {
                core: build_mock_core(),
                net: NetClient::new(NetClientConfig::default())
                    .unwrap_or_else(|_| panic_fallback_net_client()),
            }
        })
    } else {
        runtime.block_on(async {
            match build_live_core(&paths) {
                Ok((live, net)) => MobileLaunchContext {
                    core: live as Arc<dyn CoreHandle>,
                    net,
                },
                Err(err) => {
                    tracing::error!(error = %err, "failed starting live mobile core; falling back to MockCore");
                    MobileLaunchContext {
                        core: build_mock_core(),
                        net: NetClient::new(NetClientConfig::default())
                            .unwrap_or_else(|_| panic_fallback_net_client()),
                    }
                }
            }
        })
    };

    #[cfg(target_os = "android")]
    {
        dioxus::LaunchBuilder::mobile()
            .with_context(launch_ctx)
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
            .with_context(launch_ctx)
            .launch(MobileApp);
    }
}

fn panic_fallback_net_client() -> NetClient {
    // Only reached if default NetClientConfig somehow fails; build with minimal config.
    match NetClient::new(NetClientConfig::default()) {
        Ok(c) => c,
        Err(err) => {
            tracing::error!(error = %err, "default NetClient failed");
            std::process::abort()
        }
    }
}

fn build_provider_bundle(
    proxy_url: Option<String>,
    saved_token: Option<SecretToken>,
) -> Result<(ProviderBundle, NetClient), String> {
    let net_cfg = NetClientConfig {
        proxy_url: proxy_url.filter(|p| !p.trim().is_empty()),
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
    let bundle = ProviderBundle {
        net: net.clone(),
        yandex_music: Some(yandex.clone() as Arc<dyn MusicProvider>),
        yandex_auth: Some(yandex.clone() as Arc<dyn AuthProvider>),
        yandex_library: Some(yandex.clone() as Arc<dyn UserLibraryProvider>),
        yandex_wave: Some(yandex.clone() as Arc<dyn RadioWaveProvider>),
        yandex_playlist_import: Some(yandex as Arc<dyn PlaylistImportProvider>),
        soundcloud: Some(soundcloud.clone() as Arc<dyn MusicProvider>),
        sc_playlist_import: Some(soundcloud as Arc<dyn PlaylistImportProvider>),
        search,
    };
    Ok((bundle, net))
}

fn build_live_core(paths: &AppPaths) -> Result<(Arc<DoreCore>, NetClient), String> {
    let settings_path = paths.settings_file();
    let (settings, load_status) = load_json_or_default::<AppSettings>(&settings_path);
    let mut startup_toasts = Vec::new();
    if matches!(load_status, JsonLoadStatus::RecoveredCorrupted { .. }) {
        startup_toasts.push((
            ToastKind::Info,
            "Файл настроек повреждён — восстановлены значения по умолчанию".to_owned(),
        ));
    }

    let storage = Storage::open(StorageConfig::in_data_dir(&paths.data_dir))
        .map_err(|e| format!("SQLite error: {e}"))?;
    let credentials = CredentialStore::os_with_memory_fallback();
    let saved_token = credentials.load_yandex_token();
    let has_initial_token = saved_token.is_some();

    let proxy_opt = (!settings.proxy_url.trim().is_empty()).then(|| settings.proxy_url.clone());
    let (providers, net) = build_provider_bundle(proxy_opt, saved_token)?;

    let proxy_rebuild: ProxyRebuildFn = Arc::new(move |next_proxy, token| {
        let (bundle, _next_net) = build_provider_bundle(next_proxy, token)?;
        Ok(bundle)
    });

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
        proxy_rebuild: Some(proxy_rebuild),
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
    Ok((Arc::new(core), net))
}

fn build_mock_core() -> Arc<dyn CoreHandle> {
    let credentials = CredentialStore::os_with_memory_fallback();
    let saved_token = credentials.load_yandex_token();
    let has_initial_token = saved_token.is_some();
    let cred_save = credentials.clone();
    let cred_del = credentials;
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

/// Invisible 60 Hz driver that updates `--bass-energy` on `:root` without re-rendering any VDOM nodes.
#[component]
fn MobileSpectrumDriver() -> Element {
    let ctx = use_context::<MobileCtx>();
    let mut initialized = use_signal(|| false);
    let mut last_was_idle = use_signal(|| false);

    use_effect(move || {
        if !*initialized.peek() {
            initialized.set(true);
            let _ = document::eval(BASS_TELEMETRY_JS);
        }

        let spectrum = *ctx.spectrum.read();
        if !spectrum.is_active {
            if *last_was_idle.peek() {
                return;
            }
            last_was_idle.set(true);
            let _ = document::eval("window.__doreMobileBass&&window.__doreMobileBass(0)");
            return;
        }

        last_was_idle.set(false);
        let bass_q = (spectrum.bass_energy.clamp(0.0, 1.0) * 1000.0).round() as u32;
        let mut call = String::with_capacity(40);
        let _ = write!(
            &mut call,
            "window.__doreMobileBass&&window.__doreMobileBass({bass_q})"
        );
        let _ = document::eval(&call);
    });

    rsx! {}
}

#[component]
fn MobileApp() -> Element {
    let launch = use_context::<MobileLaunchContext>();
    let core_handle = launch.core;

    let mut app_sig = use_signal(|| core_handle.subscribe_app_state().borrow().clone());
    let mut wave_sig = use_signal(|| core_handle.subscribe_wave_state().borrow().clone());
    let mut health_sig = use_signal(|| core_handle.subscribe_health().borrow().clone());
    let mut progress_sig = use_signal(|| *core_handle.subscribe_progress().borrow());
    let mut spectrum_sig = use_signal(|| *core_handle.subscribe_spectrum().borrow());

    let route = use_signal(MobileRoute::default);
    let library_tab = use_signal(LibraryTab::default);
    let player_open = use_signal(|| false);
    let player_sub_sheet = use_signal(|| None);
    let track_menu = use_signal(|| None);
    let add_to_playlist_track = use_signal(|| None);
    let core_sig = use_signal(|| Arc::clone(&core_handle));
    let net_sig = use_signal(|| launch.net.clone());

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
            let mut rx = handle.subscribe_health();
            async move {
                while rx.changed().await.is_ok() {
                    health_sig.set(rx.borrow_and_update().clone());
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
    use_future({
        let handle = Arc::clone(&core_handle);
        move || {
            let mut rx = handle.subscribe_spectrum();
            async move {
                while rx.changed().await.is_ok() {
                    spectrum_sig.set(*rx.borrow_and_update());
                }
            }
        }
    });

    let mut ctx = MobileCtx {
        app: app_sig,
        wave: wave_sig,
        health: health_sig,
        progress: progress_sig,
        spectrum: spectrum_sig,
        route,
        library_tab,
        player_open,
        player_sub_sheet,
        track_menu,
        add_to_playlist_track,
        core: core_sig,
        net: net_sig,
    };
    use_context_provider(|| ctx);

    let active_route = route.read().clone();
    let is_player_open = *player_open.read();
    let app_read = app_sig.read();
    let toasts = app_read.toasts.clone();
    let auth = app_read.auth.clone();
    let active_playlist_title = app_read
        .library
        .active_playlist
        .as_ref()
        .and_then(|ap| ap.playlist.as_ref().map(|p| p.summary.title.clone()));
    drop(app_read);

    let header_title = match &active_route {
        MobileRoute::Home => "Dore".to_owned(),
        MobileRoute::Search => "Поиск".to_owned(),
        MobileRoute::Library => "Медиатека".to_owned(),
        MobileRoute::Playlist(_) => active_playlist_title.unwrap_or_else(|| "Плейлист".to_owned()),
        MobileRoute::Settings => "Настройки".to_owned(),
    };
    let is_home_route = active_route == MobileRoute::Home;
    let is_settings_route = active_route == MobileRoute::Settings;
    let is_sub_route = matches!(
        active_route,
        MobileRoute::Playlist(_) | MobileRoute::Settings
    );

    rsx! {
        document::Stylesheet { href: MOBILE_CSS }
        MobileSpectrumDriver {}

        div { class: "mobile-shell",
            div { class: "m-ambient-backdrop", aria_hidden: "true",
                div { class: "m-ambient-blob m-blob-1" }
                div { class: "m-ambient-blob m-blob-2" }
            }

            // Entire background stage blurs when fullscreen player is open
            div { class: if is_player_open { "m-app-stage blurred" } else { "m-app-stage" },
                header { class: "mobile-header",
                    div { class: "m-header-left",
                        if is_sub_route {
                            button {
                                class: "m-icon-btn",
                                aria_label: "Назад",
                                onclick: {
                                    let r = active_route.clone();
                                    move |_| {
                                        if matches!(r, MobileRoute::Playlist(_)) {
                                            ctx.route.set(MobileRoute::Library);
                                        } else {
                                            ctx.route.set(MobileRoute::Home);
                                        }
                                    }
                                },
                                IconBack { size: 20 }
                            }
                        }
                        span {
                            class: if is_home_route { "mobile-brand" } else { "mobile-header-title" },
                            "{header_title}"
                        }
                    }

                    if !is_settings_route {
                        button {
                            class: "m-header-profile-pill",
                            onclick: move |_| ctx.route.set(MobileRoute::Settings),
                            span {
                                class: if auth.is_authenticated() { "m-dot m-dot-ok" } else { "m-dot m-dot-accent" },
                            }
                            span {
                                match &auth {
                                    AuthStatus::Authenticated(_) => "ЯМ",
                                    AuthStatus::Checking => "…",
                                    _ => "Войти",
                                }
                            }
                            IconSettings { size: 16 }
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
            }

            if !toasts.is_empty() {
                div { class: "m-toasts",
                    for toast in toasts {
                        {
                            let cls = match toast.kind {
                                ToastKind::Error => "m-toast m-toast-err",
                                ToastKind::Success => "m-toast m-toast-ok",
                                ToastKind::Info => "m-toast",
                            };
                            rsx! {
                                div {
                                    key: "{toast.id}",
                                    class: "{cls}",
                                    onclick: move |_| ctx.dispatch(UiCommand::DismissToast(toast.id)),
                                    "{toast.message}"
                                }
                            }
                        }
                    }
                }
            }

            MobileFullscreenSheet {}
            TrackActionSheet {}
            AddToPlaylistSheet {}
        }
    }
}

#[component]
fn MobileTabBar() -> Element {
    let mut ctx = use_context::<MobileCtx>();
    let cur = ctx.route.read().clone();

    let is_home = cur == MobileRoute::Home;
    let is_search = cur == MobileRoute::Search;
    let is_lib = matches!(cur, MobileRoute::Library | MobileRoute::Playlist(_));

    rsx! {
        nav { class: "m-tabbar",
            button {
                class: if is_home { "m-tab active" } else { "m-tab" },
                onclick: move |_| ctx.route.set(MobileRoute::Home),
                IconHome { size: 20 }
                span { "Главная" }
            }
            button {
                class: if is_search { "m-tab active" } else { "m-tab" },
                onclick: move |_| ctx.route.set(MobileRoute::Search),
                IconSearch { size: 20 }
                span { "Поиск" }
            }
            button {
                class: if is_lib { "m-tab active" } else { "m-tab" },
                onclick: move |_| ctx.route.set(MobileRoute::Library),
                IconLibrary { size: 20 }
                span { "Медиатека" }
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
            extract_token_from_input(
                "https://music.yandex.ru/#access_token=y0_abc123&token_type=bearer"
            ),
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
