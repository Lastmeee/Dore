//! Shared reactive state, routing, and formatting helpers for Dore Mobile.

use std::sync::Arc;

use dioxus::prelude::*;
use dore_core::{
    AppState, CoreHandle, PlaybackProgress, ServiceHealth, SpectrumBins, UiCommand, WaveState,
};
use dore_domain::UnifiedTrack;
use dore_net::NetClient;
use dore_provider_yandex::DeviceCodeSession;

/// Active mobile screen route.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum MobileRoute {
    /// Home screen with My Wave vinyl orb, playlists carousel, and recent tracks.
    #[default]
    Home,
    /// Cross-provider search screen.
    Search,
    /// User library (Playlists / Liked / Offline).
    Library,
    /// Playlist detail view.
    Playlist(String),
    /// Settings, Yandex Device Flow login, equalizer, proxy, and diagnostics.
    Settings,
}

/// Active segment inside `MobileLibraryView`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum LibraryTab {
    #[default]
    Playlists,
    Liked,
    Offline,
}

/// Optional bottom sub-sheet opened inside `MobileFullscreenSheet`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlayerSubSheet {
    Queue,
    Equalizer,
    TrackActions,
}

/// Yandex OAuth Device Flow UI state inside Settings.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum DeviceAuthState {
    #[default]
    Idle,
    Requesting,
    Waiting {
        session: DeviceCodeSession,
        remaining_secs: u64,
        copied: bool,
    },
    Error(String),
}

/// Shared Dioxus context for all mobile views and components.
#[derive(Clone, Copy)]
pub struct MobileCtx {
    pub app: Signal<AppState>,
    pub wave: Signal<WaveState>,
    pub health: Signal<ServiceHealth>,
    pub progress: Signal<PlaybackProgress>,
    pub spectrum: Signal<SpectrumBins>,
    pub route: Signal<MobileRoute>,
    pub library_tab: Signal<LibraryTab>,
    pub player_open: Signal<bool>,
    pub player_sub_sheet: Signal<Option<PlayerSubSheet>>,
    pub track_menu: Signal<Option<UnifiedTrack>>,
    pub add_to_playlist_track: Signal<Option<UnifiedTrack>>,
    pub core: Signal<Arc<dyn CoreHandle>>,
    pub net: Signal<NetClient>,
}

impl MobileCtx {
    /// Dispatches a [`UiCommand`] to the core runtime.
    pub fn dispatch(&self, cmd: UiCommand) {
        let handle = self.core.peek().clone();
        if let Err(err) = handle.send(cmd) {
            tracing::warn!(error = %err, "failed sending mobile UiCommand");
        }
    }

    /// Opens a playlist detail view and triggers loading its tracks.
    pub fn open_playlist(&mut self, id: String) {
        self.dispatch(UiCommand::OpenPlaylist(id.clone()));
        self.route.set(MobileRoute::Playlist(id));
    }

    /// Opens the fullscreen player sheet (optionally focused on a sub-sheet).
    pub fn open_player(&mut self, sub: Option<PlayerSubSheet>) {
        self.player_sub_sheet.set(sub);
        self.player_open.set(true);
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

/// Formats a byte count into human-readable `Б` / `КБ` / `МБ` / `ГБ`.
#[must_use]
pub fn format_bytes(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = KB * 1024.0;
    const GB: f64 = MB * 1024.0;
    let b = bytes as f64;
    if b >= GB {
        format!("{:.1} ГБ", b / GB)
    } else if b >= MB {
        format!("{:.1} МБ", b / MB)
    } else if b >= KB {
        format!("{:.0} КБ", b / KB)
    } else {
        format!("{bytes} Б")
    }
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
