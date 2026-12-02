//! UI reactive state signals (`AppState`, `WaveState`, `ServiceHealth`, and isolated 12–60 Hz telemetry signals).

use std::sync::Arc;

use dioxus::prelude::*;
use dore_core::{
    AppState, CoreHandle, PlaybackProgress, ServiceHealth, SpectrumBins, UiCommand, WaveState,
};
use dore_domain::UnifiedTrack;

use crate::oauth::OAuthWindowBridge;

/// Active screen route in `dore-desktop`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum AppRoute {
    /// Home screen with "Моя волна", quick playlists, and recently played tracks.
    #[default]
    Home,
    /// Unified cross-provider search (`[Все / ЯМ / SC]`).
    Search,
    /// Unified library ("Мне нравится", hybrid Dore playlists, Yandex Cloud playlists).
    Library,
    /// Playlist detail view by ID (`"hybrid-1"` or `"yandex:<kind>"`).
    Playlist(String),
    /// Settings screen (quality, cache, proxy, normalization, logs, mock fault sim).
    Settings,
    /// Yandex Music login screen (WebView OAuth + manual token fallback).
    Login,
}

/// Shared reactive UI context provided at the root of the Dioxus tree.
///
/// Notice that `progress` (~12 Hz) and `spectrum` (60 Hz) are kept in **separate** `Signal`s
/// so high-frequency playback telemetry never triggers re-renders of track lists, sidebars, or views.
#[derive(Clone, Copy)]
pub struct UiContext {
    /// Main low-frequency application state snapshot.
    pub app: Signal<AppState>,
    /// Isolated "Моя волна" state snapshot.
    pub wave: Signal<WaveState>,
    /// Aggregated provider & subsystem health for `HealthBanner`.
    pub health: Signal<ServiceHealth>,
    /// Isolated ~12 Hz playback progress signal (read ONLY by seek bars).
    pub progress: Signal<PlaybackProgress>,
    /// Isolated 60 Hz 32-band spectrum signal (read ONLY by `<canvas>` spectrum & bass updater).
    pub spectrum: Signal<SpectrumBins>,

    /// Current screen route.
    pub route: Signal<AppRoute>,
    /// Whether the right-side `QueueDrawer` is open.
    pub queue_open: Signal<bool>,
    /// Whether the `FullscreenPlayer` overlay is open.
    pub fullscreen_open: Signal<bool>,
    /// Whether the "New Hybrid Playlist" modal is open.
    pub create_playlist_modal: Signal<bool>,
    /// Whether the 10-band Equalizer modal is open.
    pub eq_modal_open: Signal<bool>,
    /// Whether the "Import Playlist by URL" modal is open.
    pub import_playlist_modal: Signal<bool>,
    /// Track currently staged for the "Add to Playlist" picker modal.
    pub add_to_playlist_track: Signal<Option<UnifiedTrack>>,
    /// Hotkey action currently waiting for a new key press in Settings.
    pub recording_hotkey: Signal<Option<crate::hotkeys::HotkeyAction>>,

    /// Handle to the core runtime (`MockCore` in Block B, real `dore-core` in Block C).
    pub core: Signal<Arc<dyn CoreHandle>>,
    /// Bridge for launching the native Yandex OAuth WebView window.
    pub oauth: Signal<OAuthWindowBridge>,
}

impl UiContext {
    /// Sends a [`UiCommand`] to the core runtime without blocking the UI thread.
    pub fn dispatch(&self, cmd: UiCommand) {
        let handle = self.core.peek().clone();
        if let Err(err) = handle.send(cmd) {
            tracing::error!(error = %err, "failed to send UiCommand to core");
        }
    }

    /// Navigates to `target` route and closes fullscreen overlay if open.
    pub fn navigate(&mut self, target: AppRoute) {
        if let AppRoute::Playlist(ref id) = target {
            self.dispatch(UiCommand::OpenPlaylist(id.clone()));
        }
        self.fullscreen_open.set(false);
        self.route.set(target);
    }
}

/// Formats milliseconds into `M:SS` or `H:MM:SS` with zero panics.
#[must_use]
pub fn format_duration_ms(ms: u64) -> String {
    let total_secs = ms / 1_000;
    let hours = total_secs / 3_600;
    let minutes = (total_secs % 3_600) / 60;
    let seconds = total_secs % 60;
    if hours > 0 {
        format!("{hours}:{minutes:02}:{seconds:02}")
    } else {
        format!("{minutes}:{seconds:02}")
    }
}

/// RGB color triple `(r, g, b)`.
pub type Rgb = (u8, u8, u8);

/// Computes a deterministic warm/cool ambient RGB pair from any string seed (fallback when cover art has no URL or blocks canvas CORS).
#[must_use]
pub fn fallback_ambient_rgb(seed: &str) -> (Rgb, Rgb) {
    const PALETTES: &[(Rgb, Rgb)] = &[
        ((255, 130, 72), (118, 86, 255)),
        ((56, 189, 248), (139, 92, 246)),
        ((244, 63, 94), (245, 158, 11)),
        ((34, 197, 94), (14, 165, 233)),
        ((236, 72, 153), (99, 102, 241)),
        ((251, 191, 36), (239, 68, 68)),
    ];
    let mut hash: usize = 5381;
    for b in seed.bytes() {
        hash = hash.wrapping_mul(33).wrapping_add(usize::from(b));
    }
    PALETTES
        .get(hash % PALETTES.len())
        .copied()
        .unwrap_or(((255, 130, 72), (118, 86, 255)))
}
