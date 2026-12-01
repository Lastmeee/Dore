#![forbid(unsafe_code)]
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

//! Dore Desktop application entry point (Dioxus 0.7 Desktop).
//!
//! Bootstraps `dore-platform` (paths, rotating redacted logs, single-instance guard,
//! panic crash reports & Safe Mode, OS keyring, SMTC/MPRIS2 media controls),
//! `dore-storage` (WAL SQLite + integrity checks + backups + sync outbox),
//! `dore-audio` (ChunkStore, HTTP Range/AES-CTR, HLS `#EXT-X-MAP`, rubato, rtrb+cpal, FFT),
//! and `dore-core::DoreCore` behind the stable [`CoreHandle`] contract.

pub mod components;
pub mod hotkeys;
pub mod oauth;
pub mod state;
pub mod token_store;
pub mod tray;
pub mod views;

use std::sync::{Arc, RwLock};
use std::time::Duration;

use dioxus::desktop::{
    Config, LogicalSize, WindowBuilder,
    tao::dpi::PhysicalPosition,
    tao::event::{Event, WindowEvent},
    tao::window::{Icon, WindowId},
};
use dioxus::prelude::*;
use dore_audio::AudioEngineConfig;
use dore_core::{
    AppSettings, CoreHandle, CrashAckFn, DoreCore, DoreCoreConfig, DoreCoreDependencies, MockCore,
    MockCoreProviders, ProviderBundle, ProxyRebuildFn, SoundCloudClientIdGetter,
    SoundCloudClientIdInvalidator, ToastKind, TokenPersistence, UiCommand,
};
use dore_domain::{
    AuthProvider, MusicProvider, PlaylistImportProvider, RadioWaveProvider, SecretToken,
    UserLibraryProvider,
};
use dore_net::{NetClient, NetClientConfig};
use dore_platform::{
    AppPaths, CredentialStore, DEFAULT_INSTANCE_ID, JsonLoadStatus, PlatformMediaControls,
    SingleInstanceOutcome, StartupCrashTracker, acquire_single_instance, init_rotating_logging,
    load_json_or_default,
};
use dore_provider_sc::{SoundCloudProvider, SoundCloudProviderConfig};
use dore_provider_yandex::{YandexMusicProvider, YandexProviderConfig};
use dore_search::{SearchAggregator, SearchConfig};
use dore_storage::{Storage, StorageConfig};

use crate::components::{
    AddToPlaylistModal, AmbientBackground, CreatePlaylistModal, EqualizerModal, FullscreenPlayer,
    HealthBanner, ImportPlaylistModal, PlayerBar, QueueDrawer, Sidebar, SpectrumTelemetryDriver,
    TitleBar, ToastStack, TrayMiniPlayer, TrayMiniPlayerProps, render_boundary_fallback,
};
use crate::oauth::OAuthWindowBridge;
use crate::state::{AppRoute, UiContext};
use crate::views::{HomeView, LibraryView, LoginView, PlaylistView, SearchView, SettingsView};

const MAIN_CSS: Asset = asset!("/assets/main.css");
const WINDOW_ICON_RGBA: &[u8] = include_bytes!("../assets/icon_64.rgba");

fn load_window_icon() -> Option<Icon> {
    Icon::from_rgba(WINDOW_ICON_RGBA.to_vec(), 64, 64).ok()
}

#[derive(Clone)]
struct LaunchServices {
    core: Arc<dyn CoreHandle>,
    live_core: Option<Arc<DoreCore>>,
    oauth: OAuthWindowBridge,
    mini_window_id: Arc<std::sync::Mutex<Option<WindowId>>>,
    tray_action_tx: Arc<std::sync::Mutex<Option<tokio::sync::mpsc::UnboundedSender<tray::TrayAction>>>>,
}

fn main() {
    let paths = AppPaths::resolve();
    if let Err(err) = paths.ensure_dirs() {
        eprintln!("Failed to create Dore application directories: {err}");
    }

    let _logging_guard = init_rotating_logging(&paths.logs_dir);

    // Enforce single running instance (architecture section 2.6)
    let _instance_guard = match acquire_single_instance(DEFAULT_INSTANCE_ID) {
        SingleInstanceOutcome::Primary(guard) => Some(guard),
        SingleInstanceOutcome::AlreadyRunning => {
            tracing::info!("another Dore instance is already running; exiting secondary process");
            return;
        }
        SingleInstanceOutcome::Unavailable(reason) => {
            tracing::warn!(reason, "single-instance lock unavailable; proceeding");
            None
        }
    };

    // Install redacted crash-report panic hook & evaluate startup Safe Mode counter
    let crash_tracker =
        StartupCrashTracker::new(paths.startup_state_file(), paths.logs_dir.clone());
    crash_tracker.install_panic_hook();
    let startup_report = crash_tracker.begin_startup();

    let (oauth_bridge, mut oauth_controller) = OAuthWindowBridge::create();

    let rt = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .thread_name("dore-core")
        .build()
    {
        Ok(rt) => rt,
        Err(err) => {
            tracing::error!(error = %err, "failed to initialize Tokio runtime");
            return;
        }
    };

    // Mark startup stable after 15s of healthy operation so future restarts stay in normal mode
    {
        let tracker_bg = crash_tracker.clone();
        rt.spawn(async move {
            tokio::time::sleep(Duration::from_secs(15)).await;
            tracker_bg.mark_stable();
        });
    }

    let use_mock = std::env::var("DORE_USE_MOCK_CORE")
        .ok()
        .is_some_and(|v| v == "1" || v.eq_ignore_ascii_case("true"));

    let (core_handle, live_core): (Arc<dyn CoreHandle>, Option<Arc<DoreCore>>) = if use_mock {
        tracing::info!("DORE_USE_MOCK_CORE=1 set; launching with MockCore");
        (rt.block_on(async { build_mock_core() }), None)
    } else {
        match rt.block_on(async { build_live_core(&paths, &crash_tracker, &startup_report).await }) {
            Ok(live) => {
                let handle: Arc<dyn CoreHandle> = live.clone();
                (handle, Some(live))
            }
            Err(err) => {
                tracing::error!(
                    error = %err,
                    "failed initializing live DoreCore; falling back to standalone MockCore"
                );
                (rt.block_on(async { build_mock_core() }), None)
            }
        }
    };

    let visibility_core = Arc::clone(&core_handle);
    let shutdown_live_core = live_core.clone();
    let mini_window_id: Arc<std::sync::Mutex<Option<WindowId>>> = Arc::new(std::sync::Mutex::new(None));
    let tray_action_tx: Arc<
        std::sync::Mutex<Option<tokio::sync::mpsc::UnboundedSender<tray::TrayAction>>>,
    > = Arc::new(std::sync::Mutex::new(None));

    let services = LaunchServices {
        core: core_handle,
        live_core,
        oauth: oauth_bridge,
        mini_window_id: Arc::clone(&mini_window_id),
        tray_action_tx: Arc::clone(&tray_action_tx),
    };

    let mut window_builder = WindowBuilder::new()
        .with_title("Dore")
        .with_decorations(false)
        .with_inner_size(LogicalSize::new(1320.0, 840.0))
        .with_min_inner_size(LogicalSize::new(960.0, 620.0));
    if let Some(icon) = load_window_icon() {
        window_builder = window_builder.with_window_icon(Some(icon));
    }

    let desktop_cfg = Config::new()
        .with_window(window_builder)
        .with_background_color((8, 9, 13, 255))
        .with_custom_event_handler(move |event, target| {
            oauth_controller.handle_event(event, target);

            // Pause 60 Hz spectrum telemetry whenever the main window is minimized.
            if let Event::WindowEvent {
                window_id,
                event: ref win_event,
                ..
            } = *event
            {
                match win_event {
                    WindowEvent::Resized(size) => {
                        let is_mini = mini_window_id
                            .lock()
                            .ok()
                            .is_some_and(|g| *g == Some(window_id));
                        if !is_mini {
                            let visible = size.width > 0 && size.height > 0;
                            let _ = visibility_core.send(UiCommand::SetWindowVisible(visible));
                        }
                    }
                    WindowEvent::Focused(false) => {
                        let is_mini = mini_window_id
                            .lock()
                            .ok()
                            .is_some_and(|g| *g == Some(window_id));
                        if is_mini
                            && let Ok(guard) = tray_action_tx.lock()
                            && let Some(tx) = guard.as_ref()
                        {
                            let _ = tx.send(tray::TrayAction::HideMiniPlayer);
                        }
                    }
                    _ => {}
                }
            }
        });

    dioxus::LaunchBuilder::desktop()
        .with_cfg(desktop_cfg)
        .with_context(services)
        .launch(App);

    // Clean shutdown: persist queue/position, mark clean exit, then drop runtime cleanly
    if let Some(live) = shutdown_live_core {
        live.shutdown();
        std::thread::sleep(Duration::from_millis(120));
    }
    crash_tracker.mark_stable();
    drop(rt);
}

async fn build_live_core(
    paths: &AppPaths,
    crash_tracker: &StartupCrashTracker,
    startup_report: &dore_platform::StartupReport,
) -> Result<Arc<DoreCore>, String> {
    let mut startup_toasts: Vec<(ToastKind, String)> = Vec::new();

    // Load settings atomically with graceful fallback on corruption
    let settings_path = paths.settings_file();
    let (mut settings, settings_status) = load_json_or_default::<AppSettings>(&settings_path);
    settings.logs_dir = paths.logs_dir.to_string_lossy().into_owned();
    if let JsonLoadStatus::RecoveredCorrupted { .. } = settings_status {
        startup_toasts.push((
            ToastKind::Error,
            "Файл настроек был повреждён и сброшен к значениям по умолчанию.".to_owned(),
        ));
    }

    // Open persistent WAL SQLite storage with startup integrity check & backup recovery
    let storage = Storage::open(StorageConfig::in_data_dir(&paths.data_dir))
        .map_err(|err| format!("SQLite init error: {err}"))?;
    if storage.open_report().recovered_from_corruption {
        let restored_msg = if storage.open_report().restored_from_backup.is_some() {
            "Повреждённая БД отправлена в карантин; гибридные плейлисты восстановлены из резервной копии."
        } else {
            "Повреждённая БД отправлена в карантин; создана чистая БД (облачные данные пересинхронизируются)."
        };
        startup_toasts.push((ToastKind::Error, restored_msg.to_owned()));
    }

    // OS keyring credential store with volatile memory fallback
    let credentials = CredentialStore::os_with_memory_fallback();
    let saved_token = credentials.load_yandex_token();
    let has_initial_token = saved_token.is_some();
    if credentials.is_memory_only() {
        startup_toasts.push((
            ToastKind::Info,
            "Системное хранилище ключей недоступно: токен хранится только в памяти до перезапуска."
                .to_owned(),
        ));
    }

    let cached_sc_client_id = storage
        .get_provider_state("sc_client_id".to_owned())
        .await
        .ok()
        .flatten();

    let proxy_opt = (!settings.proxy_url.trim().is_empty())
        .then(|| settings.proxy_url.trim().to_owned());

    let (providers, sc_handle) =
        match build_provider_bundle(proxy_opt.clone(), saved_token.clone(), cached_sc_client_id.clone()) {
            Ok(pair) => pair,
            Err(err) => {
                startup_toasts.push((
                    ToastKind::Error,
                    format!("Некорректный прокси в настройках ({err}); используется прямое соединение."),
                ));
                settings.proxy_url.clear();
                build_provider_bundle(None, saved_token, cached_sc_client_id)?
            }
        };

    // Shared handle to active SoundCloudProvider so proxy rebuilds update getter & invalidator too
    let sc_slot = Arc::new(RwLock::new(sc_handle));
    let sc_slot_for_getter = Arc::clone(&sc_slot);
    let sc_client_id_getter: SoundCloudClientIdGetter = Arc::new(move || {
        let sc = sc_slot_for_getter.read().ok().map(|g| g.clone());
        Box::pin(async move {
            match sc {
                Some(provider) => provider.cached_client_id().await,
                None => None,
            }
        })
    });

    let sc_slot_for_invalidator = Arc::clone(&sc_slot);
    let sc_client_id_invalidator: SoundCloudClientIdInvalidator = Arc::new(move || {
        let sc = sc_slot_for_invalidator.read().ok().map(|g| g.clone());
        Box::pin(async move {
            if let Some(provider) = sc {
                provider.invalidate_client_id().await;
            }
        })
    });

    let tracker_for_ack = crash_tracker.clone();
    let on_acknowledge_crash_report: CrashAckFn = Arc::new(move |report_path| {
        tracker_for_ack.acknowledge_crash_report(report_path.as_deref());
    });

    let sc_slot_for_rebuild = Arc::clone(&sc_slot);
    let proxy_rebuild: ProxyRebuildFn = Arc::new(move |next_proxy, token| {
        let (bundle, next_sc) = build_provider_bundle(next_proxy, token, None)?;
        if let Ok(mut guard) = sc_slot_for_rebuild.write() {
            *guard = next_sc;
        }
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
        // Attached right after Dioxus window creation when HWND is available
        media_controls: PlatformMediaControls::disabled(),
        proxy_rebuild: Some(proxy_rebuild),
        sc_client_id_getter: Some(sc_client_id_getter),
        sc_client_id_invalidator: Some(sc_client_id_invalidator),
        on_acknowledge_crash_report: Some(on_acknowledge_crash_report),
    };

    let core_config = DoreCoreConfig {
        initial_settings: settings,
        settings_path: Some(settings_path),
        audio_config,
        offline_dir: Some(paths.data_dir.join("offline")),
        has_initial_token,
        safe_mode: startup_report.safe_mode,
        previous_crash_report: startup_report.previous_crash_report.clone(),
        startup_toasts,
    };

    let core = DoreCore::spawn(deps, core_config)
        .map_err(|err| format!("AudioEngine/DoreCore init error: {err}"))?;
    Ok(Arc::new(core))
}

fn build_provider_bundle(
    proxy_url: Option<String>,
    saved_token: Option<SecretToken>,
    seed_sc_client_id: Option<String>,
) -> Result<(ProviderBundle, SoundCloudProvider), String> {
    let net_cfg = NetClientConfig {
        proxy_url,
        ..NetClientConfig::default()
    };
    let net = NetClient::new(net_cfg).map_err(|err| err.to_string())?;

    let yandex = Arc::new(match saved_token {
        Some(tok) => {
            YandexMusicProvider::with_token(net.clone(), YandexProviderConfig::default(), tok)
        }
        None => YandexMusicProvider::new(net.clone(), YandexProviderConfig::default()),
    });

    let soundcloud = SoundCloudProvider::with_cached_client_id(
        net.clone(),
        SoundCloudProviderConfig::default(),
        seed_sc_client_id,
    );
    let soundcloud_arc = Arc::new(soundcloud.clone());

    let search_providers: Vec<Arc<dyn MusicProvider>> = vec![
        yandex.clone() as Arc<dyn MusicProvider>,
        soundcloud_arc.clone() as Arc<dyn MusicProvider>,
    ];
    let search = Arc::new(SearchAggregator::new(
        search_providers,
        SearchConfig::default(),
    ));

    let bundle = ProviderBundle {
        net,
        yandex_music: Some(yandex.clone() as Arc<dyn MusicProvider>),
        yandex_auth: Some(yandex.clone() as Arc<dyn AuthProvider>),
        yandex_library: Some(yandex.clone() as Arc<dyn UserLibraryProvider>),
        yandex_wave: Some(yandex.clone() as Arc<dyn RadioWaveProvider>),
        soundcloud: Some(soundcloud_arc.clone() as Arc<dyn MusicProvider>),
        yandex_playlist_import: Some(yandex as Arc<dyn PlaylistImportProvider>),
        sc_playlist_import: Some(soundcloud_arc as Arc<dyn PlaylistImportProvider>),
        search,
    };
    Ok((bundle, soundcloud))
}

fn build_mock_core() -> Arc<dyn CoreHandle> {
    let credentials = CredentialStore::os_with_memory_fallback();
    let saved_token = token_store::load_saved_yandex_token(&credentials);
    let has_initial_token = saved_token.is_some();

    let providers = match build_provider_bundle(None, saved_token, None) {
        Ok((bundle, _)) => {
            let cred_save = credentials.clone();
            let cred_del = credentials;
            MockCoreProviders {
                yandex_music: bundle.yandex_music,
                yandex_auth: bundle.yandex_auth,
                yandex_library: bundle.yandex_library,
                yandex_wave: bundle.yandex_wave,
                soundcloud: bundle.soundcloud,
                search: bundle.search,
                token_persistence: Some(TokenPersistence {
                    save: Arc::new(move |tok| token_store::save_yandex_token(&cred_save, tok)),
                    delete: Arc::new(move || token_store::delete_yandex_token(&cred_del)),
                }),
                has_initial_token,
            }
        }
        Err(err) => {
            tracing::error!(error = %err, "failed to create NetClient; running standalone MockCore");
            MockCoreProviders::standalone()
        }
    };

    Arc::new(MockCore::spawn(providers))
}

#[cfg(target_os = "windows")]
fn extract_raw_hwnd(desktop: &dioxus::desktop::DesktopContext) -> Option<isize> {
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    let handle = desktop.window.window_handle().ok()?;
    match handle.as_raw() {
        RawWindowHandle::Win32(win32) => Some(win32.hwnd.get()),
        _ => None,
    }
}

#[cfg(not(target_os = "windows"))]
fn extract_raw_hwnd(_desktop: &dioxus::desktop::DesktopContext) -> Option<isize> {
    None
}

#[component]
fn App() -> Element {
    let services = use_context::<LaunchServices>();
    let core_handle = services.core.clone();
    let live_core = services.live_core.clone();
    let oauth_bridge = services.oauth.clone();

    // Attach Windows SMTC / Linux MPRIS2 once the native window handle exists (non-fatal)
    use_hook(move || {
        if let Some(live) = live_core {
            let desktop = dioxus::desktop::window();
            let hwnd = extract_raw_hwnd(&desktop);
            live.attach_media_controls(hwnd);
        }
    });

    let initial_app = core_handle.subscribe_app_state().borrow().clone();
    let initial_wave = core_handle.subscribe_wave_state().borrow().clone();
    let initial_health = core_handle.subscribe_health().borrow().clone();
    let initial_progress = *core_handle.subscribe_progress().borrow();
    let initial_spectrum = *core_handle.subscribe_spectrum().borrow();

    let mut app_sig = use_signal(|| initial_app);
    let mut wave_sig = use_signal(|| initial_wave);
    let mut health_sig = use_signal(|| initial_health);
    let mut progress_sig = use_signal(|| initial_progress);
    let mut spectrum_sig = use_signal(|| initial_spectrum);

    let route_sig = use_signal(AppRoute::default);
    let queue_open = use_signal(|| false);
    let fullscreen_open = use_signal(|| false);
    let create_playlist_modal = use_signal(|| false);
    let eq_modal_open = use_signal(|| false);
    let import_playlist_modal = use_signal(|| false);
    let add_to_playlist_track = use_signal(|| None);
    let mut recording_hotkey = use_signal(|| Option::<hotkeys::HotkeyAction>::None);
    let core_sig = use_signal(|| Arc::clone(&core_handle));
    let oauth_sig = use_signal(|| oauth_bridge);

    // Sync active hotkey bindings & recording state into the WebView global listener
    let active_hotkeys_memo = use_memo(move || app_sig.read().settings.hotkeys.clone());
    use_effect(move || {
        let codes = hotkeys::active_hotkey_codes(&active_hotkeys_memo.read());
        let recording = recording_hotkey.read().is_some();
        if let Ok(codes_json) = serde_json::to_string(&codes) {
            let script = format!(
                "window.__doreActiveHotkeys = {codes_json}; window.__doreRecordingHotkey = {recording};"
            );
            let _ = document::eval(&script);
        }
    });

    // Global keyboard shortcut listener (layout-independent KeyboardEvent.code)
    use_future(move || async move {
        let mut eval = document::eval(hotkeys::HOTKEY_LISTENER_JS);
        while let Ok(msg) = eval.recv::<String>().await {
            if msg == "REC:Escape" {
                recording_hotkey.set(None);
                continue;
            }
            if let Some(combo) = msg.strip_prefix("REC:") {
                let rec_opt = *recording_hotkey.read();
                if let Some(action) = rec_opt {
                    let mut next = app_sig.read().settings.clone();
                    hotkeys::assign_hotkey(&mut next.hotkeys, action, combo.to_owned());
                    let _ = core_sig.read().send(UiCommand::UpdateSettings(next));
                    recording_hotkey.set(None);
                }
                continue;
            }
            if let Some(combo) = msg.strip_prefix("ACT:") {
                let app = app_sig.read().clone();
                let Some(action) = hotkeys::match_hotkey(combo, &app.settings.hotkeys) else {
                    continue;
                };
                let progress = *progress_sig.read();
                let dur_ms = progress
                    .duration_ms
                    .max(app.current_track.as_ref().map_or(0, |t| t.duration_ms));
                let pos_ms = progress.position_ms;
                let cmd = match action {
                    hotkeys::HotkeyAction::PlayPause => UiCommand::TogglePlayPause,
                    hotkeys::HotkeyAction::NextTrack => UiCommand::NextTrack,
                    hotkeys::HotkeyAction::PrevTrack => UiCommand::PreviousTrack,
                    hotkeys::HotkeyAction::SeekForward => {
                        let target = pos_ms.saturating_add(5_000).min(dur_ms);
                        UiCommand::Seek(Duration::from_millis(target))
                    }
                    hotkeys::HotkeyAction::SeekBackward => {
                        let target = pos_ms.saturating_sub(5_000);
                        UiCommand::Seek(Duration::from_millis(target))
                    }
                    hotkeys::HotkeyAction::VolumeUp => {
                        UiCommand::SetVolume((app.volume + 0.05).clamp(0.0, 1.0))
                    }
                    hotkeys::HotkeyAction::VolumeDown => {
                        UiCommand::SetVolume((app.volume - 0.05).clamp(0.0, 1.0))
                    }
                    hotkeys::HotkeyAction::ToggleMute => UiCommand::ToggleMute,
                };
                let _ = core_sig.read().send(cmd);
            }
        }
    });

    // Initialize OS system tray icon and handle LMB double-click / RMB mini-player / quit actions
    let mini_window_id_ref = services.mini_window_id.clone();
    let tray_action_tx_ref = services.tray_action_tx.clone();
    let tray_rx_slot = use_hook(|| {
        let initialized = tray::init_system_tray(WINDOW_ICON_RGBA);
        match initialized {
            Some((handle, tx, rx)) => {
                if let Ok(mut guard) = tray_action_tx_ref.lock() {
                    *guard = Some(tx.clone());
                }
                (
                    Some(std::rc::Rc::new(handle)),
                    Some(tx),
                    Arc::new(std::sync::Mutex::new(Some(rx))),
                )
            }
            None => (None, None, Arc::new(std::sync::Mutex::new(None))),
        }
    });
    let _keep_tray_alive = &tray_rx_slot.0;

    let tray_event_tx = tray_rx_slot.1.clone();
    dioxus::desktop::use_tray_icon_event_handler(move |event| {
        if let Some(action) = tray::map_tray_icon_event(event)
            && let Some(tx) = &tray_event_tx
        {
            let _ = tx.send(action);
        }
    });

    let tray_menu_tx = tray_rx_slot.1.clone();
    dioxus::desktop::use_muda_event_handler(move |event| {
        if let Some(action) = tray::map_tray_menu_id(event.id.as_ref())
            && let Some(tx) = &tray_menu_tx
        {
            let _ = tx.send(action);
        }
    });

    use_future({
        let core = Arc::clone(&core_handle);
        let tx_opt = tray_rx_slot.1.clone();
        let rx_slot = Arc::clone(&tray_rx_slot.2);
        let mini_id_slot = Arc::clone(&mini_window_id_ref);
        move || {
            let core = Arc::clone(&core);
            let tx_opt = tx_opt.clone();
            let rx_opt = rx_slot.lock().ok().and_then(|mut g| g.take());
            let mini_id_slot = Arc::clone(&mini_id_slot);
            async move {
                let Some(mut rx) = rx_opt else {
                    return;
                };
                let mut mini_window: Option<std::rc::Rc<dioxus::desktop::DesktopService>> = None;
                let mut last_mini_shown_at: Option<std::time::Instant> = None;
                let mut last_mini_hidden_at: Option<std::time::Instant> = None;

                while let Some(action) = rx.recv().await {
                    match action {
                        tray::TrayAction::ShowWindow => {
                            if let Some(mini) = &mini_window {
                                mini.set_visible(false);
                                last_mini_hidden_at = Some(std::time::Instant::now());
                            }
                            let win = dioxus::desktop::window();
                            win.set_visible(true);
                            win.set_minimized(false);
                            win.set_focus();
                            let _ = core.send(UiCommand::SetWindowVisible(true));
                        }
                        tray::TrayAction::HideMiniPlayer => {
                            if last_mini_shown_at
                                .is_some_and(|t| t.elapsed() < Duration::from_millis(300))
                            {
                                continue;
                            }
                            if let Some(mini) = &mini_window
                                && mini.is_visible()
                            {
                                mini.set_visible(false);
                                last_mini_hidden_at = Some(std::time::Instant::now());
                            }
                        }
                        tray::TrayAction::ToggleMiniPlayer { x, y } => {
                            if last_mini_hidden_at
                                .is_some_and(|t| t.elapsed() < Duration::from_millis(250))
                            {
                                continue;
                            }

                            let main_win = dioxus::desktop::window();
                            let scale = main_win.scale_factor().max(1.0);
                            let phys_w = 324.0 * scale;
                            let phys_h = 196.0 * scale;
                            let margin = 12.0 * scale;
                            let raw_x = x - phys_w * 0.5;
                            let raw_y = y - phys_h - margin;
                            let (clamped_x, clamped_y) = if let Some(mon) =
                                main_win.current_monitor().or_else(|| main_win.primary_monitor())
                            {
                                let mon_pos = mon.position();
                                let mon_size = mon.size();
                                let min_x = f64::from(mon_pos.x) + margin;
                                let max_x = (f64::from(mon_pos.x) + f64::from(mon_size.width)
                                    - phys_w
                                    - margin)
                                    .max(min_x);
                                let min_y = f64::from(mon_pos.y) + margin;
                                let max_y = (f64::from(mon_pos.y) + f64::from(mon_size.height)
                                    - phys_h
                                    - margin)
                                    .max(min_y);
                                (raw_x.clamp(min_x, max_x), raw_y.clamp(min_y, max_y))
                            } else {
                                (raw_x.max(margin), raw_y.max(margin))
                            };
                            let target_pos = PhysicalPosition::new(
                                clamped_x.round() as i32,
                                clamped_y.round() as i32,
                            );

                            if let Some(mini) = &mini_window {
                                if mini.is_visible() {
                                    mini.set_visible(false);
                                    last_mini_hidden_at = Some(std::time::Instant::now());
                                } else {
                                    mini.set_outer_position(target_pos);
                                    mini.set_visible(true);
                                    mini.set_focus();
                                    last_mini_shown_at = Some(std::time::Instant::now());
                                }
                            } else if let Some(tx) = &tx_opt {
                                let mut wb = WindowBuilder::new()
                                    .with_title("Dore Mini Player")
                                    .with_decorations(false)
                                    .with_resizable(false)
                                    .with_always_on_top(true)
                                    .with_inner_size(LogicalSize::new(324.0, 196.0))
                                    .with_position(target_pos);
                                #[cfg(target_os = "windows")]
                                {
                                    use dioxus::desktop::tao::platform::windows::WindowBuilderExtWindows;
                                    wb = wb.with_skip_taskbar(true);
                                }
                                let cfg = Config::new()
                                    .with_window(wb)
                                    .with_background_color((13, 15, 24, 255));
                                let props = TrayMiniPlayerProps {
                                    core: Arc::clone(&core),
                                    tray_tx: tx.clone(),
                                    main_css: MAIN_CSS,
                                };
                                let dom = VirtualDom::new_with_props(TrayMiniPlayer, props);
                                let created = main_win.new_window(dom, cfg).await;
                                if let Ok(mut guard) = mini_id_slot.lock() {
                                    *guard = Some(created.id());
                                }
                                created.set_focus();
                                last_mini_shown_at = Some(std::time::Instant::now());
                                mini_window = Some(created);
                            }
                        }
                        tray::TrayAction::PlayPause => {
                            let _ = core.send(UiCommand::TogglePlayPause);
                        }
                        tray::TrayAction::NextTrack => {
                            let _ = core.send(UiCommand::NextTrack);
                        }
                        tray::TrayAction::PrevTrack => {
                            let _ = core.send(UiCommand::PreviousTrack);
                        }
                        tray::TrayAction::Quit => {
                            if let Some(mini) = mini_window.take() {
                                mini.close();
                            }
                            dioxus::desktop::window().close();
                        }
                    }
                }
            }
        }
    });

    // Bridge watch channels into isolated Dioxus signals so high-frequency signals stay decoupled.
    use_future({
        let core = Arc::clone(&core_handle);
        move || {
            let mut rx = core.subscribe_app_state();
            async move {
                while rx.changed().await.is_ok() {
                    app_sig.set(rx.borrow_and_update().clone());
                }
            }
        }
    });

    use_future({
        let core = Arc::clone(&core_handle);
        move || {
            let mut rx = core.subscribe_wave_state();
            async move {
                while rx.changed().await.is_ok() {
                    wave_sig.set(rx.borrow_and_update().clone());
                }
            }
        }
    });

    use_future({
        let core = Arc::clone(&core_handle);
        move || {
            let mut rx = core.subscribe_health();
            async move {
                while rx.changed().await.is_ok() {
                    health_sig.set(rx.borrow_and_update().clone());
                }
            }
        }
    });

    use_future({
        let core = Arc::clone(&core_handle);
        move || {
            let mut rx = core.subscribe_progress();
            async move {
                while rx.changed().await.is_ok() {
                    progress_sig.set(*rx.borrow_and_update());
                }
            }
        }
    });

    use_future({
        let core = Arc::clone(&core_handle);
        move || {
            let mut rx = core.subscribe_spectrum();
            async move {
                while rx.changed().await.is_ok() {
                    spectrum_sig.set(*rx.borrow_and_update());
                }
            }
        }
    });

    let ui_ctx = UiContext {
        app: app_sig,
        wave: wave_sig,
        health: health_sig,
        progress: progress_sig,
        spectrum: spectrum_sig,
        route: route_sig,
        queue_open,
        fullscreen_open,
        create_playlist_modal,
        eq_modal_open,
        import_playlist_modal,
        add_to_playlist_track,
        recording_hotkey,
        core: core_sig,
        oauth: oauth_sig,
    };
    use_context_provider(|| ui_ctx);

    let simplified_visuals = use_memo(move || app_sig.read().settings.simplified_visuals);
    let active_route = route_sig.read().clone();

    rsx! {
        document::Stylesheet { href: MAIN_CSS }

        div {
            class: "dore-shell",
            "data-visuals": if *simplified_visuals.read() { "simplified" } else { "full" },

            AmbientBackground {}
            SpectrumTelemetryDriver {}

            TitleBar {}

            div { class: "dore-body",
                Sidebar {}

                div { class: "main-column",
                    HealthBanner {}

                    main { class: "view-scroll",
                        ErrorBoundary {
                            handle_error: move |errors| render_boundary_fallback("Основной экран", errors),
                            match active_route {
                                AppRoute::Home => rsx! { HomeView {} },
                                AppRoute::Search => rsx! { SearchView {} },
                                AppRoute::Library => rsx! { LibraryView {} },
                                AppRoute::Playlist(id) => rsx! { PlaylistView { playlist_id: id } },
                                AppRoute::Settings => rsx! { SettingsView {} },
                                AppRoute::Login => rsx! { LoginView {} },
                            }
                        }
                    }
                }
            }

            PlayerBar {}
            QueueDrawer {}
            FullscreenPlayer {}
            CreatePlaylistModal {}
            EqualizerModal {}
            ImportPlaylistModal {}
            AddToPlaylistModal {}
            ToastStack {}
        }
    }
}
