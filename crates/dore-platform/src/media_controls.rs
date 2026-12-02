//! OS media controls integration (Windows SMTC / Linux MPRIS2 via `souvlaki`, architecture section 11).
//!
//! Strictly non-fatal: if OS media controls cannot be initialized (e.g. headless environment,
//! missing HWND, or D-Bus error), logs a warning and degrades cleanly to a no-op handle so
//! application startup is never obstructed.

#[cfg(any(target_os = "windows", target_os = "macos", target_os = "linux"))]
use std::ffi::c_void;
#[cfg(any(target_os = "windows", target_os = "macos", target_os = "linux"))]
use std::sync::{Arc, Mutex};
use std::time::Duration;

#[cfg(any(target_os = "windows", target_os = "macos", target_os = "linux"))]
use souvlaki::{
    MediaControlEvent, MediaControls, MediaMetadata, MediaPlayback, MediaPosition, PlatformConfig,
    SeekDirection,
};

/// Platform-agnostic media control commands received from OS media overlay / hardware keys.
#[derive(Debug, Clone, PartialEq)]
pub enum MediaControlCommand {
    /// Start or resume playback.
    Play,
    /// Pause playback.
    Pause,
    /// Toggle play/pause.
    Toggle,
    /// Skip to next track.
    Next,
    /// Skip to previous track.
    Previous,
    /// Stop/pause playback.
    Stop,
    /// Seek to absolute position.
    SeekTo(Duration),
    /// Relative seek in milliseconds (positive = forward, negative = backward).
    SeekByMs(i64),
    /// Volume update (`0.0..=1.0`).
    SetVolume(f32),
}

/// Track metadata pushed to Windows SMTC / Linux MPRIS2.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct MediaTrackMetadata {
    /// Track title.
    pub title: String,
    /// Display artist string.
    pub artist: String,
    /// Optional album title.
    pub album: Option<String>,
    /// Optional artwork URL.
    pub cover_url: Option<String>,
    /// Total track duration.
    pub duration: Option<Duration>,
}

/// Playback transport state pushed to the OS media overlay.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum MediaPlaybackState {
    /// No active track.
    #[default]
    Stopped,
    /// Playing at the specified position.
    Playing(Duration),
    /// Paused at the specified position.
    Paused(Duration),
}

/// Non-fatal OS media controls wrapper (no-op when disabled or unsupported).
#[cfg(any(target_os = "windows", target_os = "macos", target_os = "linux"))]
#[derive(Clone)]
pub struct PlatformMediaControls {
    controls: Option<Arc<Mutex<MediaControls>>>,
}

/// Mobile stub for OS media controls (until JNI `MediaSession` bridge is wired).
#[cfg(not(any(target_os = "windows", target_os = "macos", target_os = "linux")))]
#[derive(Clone)]
pub struct PlatformMediaControls;

#[cfg(not(any(target_os = "windows", target_os = "macos", target_os = "linux")))]
impl PlatformMediaControls {
    /// Creates a disabled no-op handle.
    #[must_use]
    pub const fn disabled() -> Self {
        Self
    }

    /// Mobile stub returning an inactive handle without error.
    #[must_use]
    pub fn try_new<F>(_raw_hwnd: Option<isize>, _on_command: F) -> Self
    where
        F: Fn(MediaControlCommand) + Send + 'static,
    {
        Self
    }

    /// Returns `false` on mobile until `MediaSession` JNI bridge is attached.
    #[must_use]
    pub const fn is_active(&self) -> bool {
        false
    }

    /// No-op metadata update on mobile stub.
    pub fn set_metadata(&self, _meta: &MediaTrackMetadata) {}

    /// No-op playback state update on mobile stub.
    pub fn set_playback(&self, _state: MediaPlaybackState) {}
}

#[cfg(any(target_os = "windows", target_os = "macos", target_os = "linux"))]
impl PlatformMediaControls {
    /// Creates a disabled no-op handle (used in tests or headless environments).
    #[must_use]
    pub const fn disabled() -> Self {
        Self { controls: None }
    }

    /// Attempts to attach to OS media controls (SMTC on Windows, MPRIS2 on Linux).
    ///
    /// On Windows, `raw_hwnd` must be a valid non-zero `HWND` cast to `isize`; if `None` or `0`,
    /// safely returns a disabled handle without panicking inside `souvlaki`.
    #[must_use]
    pub fn try_new<F>(raw_hwnd: Option<isize>, on_command: F) -> Self
    where
        F: Fn(MediaControlCommand) + Send + 'static,
    {
        #[cfg(target_os = "windows")]
        let hwnd_ptr: Option<*mut c_void> = match raw_hwnd.filter(|&h| h != 0) {
            Some(h) => Some(h as *mut c_void),
            None => {
                tracing::warn!(
                    "Windows SMTC skipped: no valid HWND provided (non-fatal degradation)"
                );
                return Self::disabled();
            }
        };

        #[cfg(not(target_os = "windows"))]
        let hwnd_ptr: Option<*mut c_void> = {
            let _ = raw_hwnd;
            None
        };

        let config = PlatformConfig {
            display_name: "Dore",
            dbus_name: "app.dore.desktop",
            hwnd: hwnd_ptr,
        };

        let mut controls = match MediaControls::new(config) {
            Ok(ctrl) => ctrl,
            Err(err) => {
                tracing::warn!(
                    error = %err,
                    "failed to initialize OS media controls (SMTC/MPRIS2); continuing without media overlay"
                );
                return Self::disabled();
            }
        };

        let attach_res = controls.attach(move |event| {
            if let Some(cmd) = map_souvlaki_event(event) {
                on_command(cmd);
            }
        });

        if let Err(err) = attach_res {
            tracing::warn!(
                error = %err,
                "failed attaching OS media controls listener; continuing without media overlay"
            );
            return Self::disabled();
        }

        tracing::info!("OS media controls (SMTC/MPRIS2) initialized");
        Self {
            controls: Some(Arc::new(Mutex::new(controls))),
        }
    }

    /// Returns `true` if OS media controls are actively attached.
    #[must_use]
    pub fn is_active(&self) -> bool {
        self.controls.is_some()
    }

    /// Updates track metadata shown in the OS media overlay.
    pub fn set_metadata(&self, meta: &MediaTrackMetadata) {
        let Some(ctrl) = &self.controls else {
            return;
        };
        let Ok(mut guard) = ctrl.lock() else {
            return;
        };
        let payload = MediaMetadata {
            title: Some(meta.title.as_str()),
            artist: Some(meta.artist.as_str()),
            album: meta.album.as_deref(),
            cover_url: meta.cover_url.as_deref(),
            duration: meta.duration,
        };
        if let Err(err) = guard.set_metadata(payload) {
            tracing::debug!(error = %err, "failed updating OS media metadata");
        }
    }

    /// Updates playback state and progress shown in the OS media overlay.
    pub fn set_playback(&self, state: MediaPlaybackState) {
        let Some(ctrl) = &self.controls else {
            return;
        };
        let Ok(mut guard) = ctrl.lock() else {
            return;
        };
        let payload = match state {
            MediaPlaybackState::Stopped => MediaPlayback::Stopped,
            MediaPlaybackState::Playing(pos) => MediaPlayback::Playing {
                progress: Some(MediaPosition(pos)),
            },
            MediaPlaybackState::Paused(pos) => MediaPlayback::Paused {
                progress: Some(MediaPosition(pos)),
            },
        };
        if let Err(err) = guard.set_playback(payload) {
            tracing::debug!(error = %err, "failed updating OS media playback state");
        }
    }
}

#[cfg(any(target_os = "windows", target_os = "macos", target_os = "linux"))]
fn map_souvlaki_event(event: MediaControlEvent) -> Option<MediaControlCommand> {
    match event {
        MediaControlEvent::Play => Some(MediaControlCommand::Play),
        MediaControlEvent::Pause => Some(MediaControlCommand::Pause),
        MediaControlEvent::Toggle => Some(MediaControlCommand::Toggle),
        MediaControlEvent::Next => Some(MediaControlCommand::Next),
        MediaControlEvent::Previous => Some(MediaControlCommand::Previous),
        MediaControlEvent::Stop => Some(MediaControlCommand::Stop),
        MediaControlEvent::SetPosition(MediaPosition(pos)) => {
            Some(MediaControlCommand::SeekTo(pos))
        }
        MediaControlEvent::SeekBy(dir, dur) => {
            let ms = i64::try_from(dur.as_millis()).unwrap_or(10_000);
            let signed = match dir {
                SeekDirection::Forward => ms,
                SeekDirection::Backward => -ms,
            };
            Some(MediaControlCommand::SeekByMs(signed))
        }
        MediaControlEvent::Seek(dir) => {
            let signed = match dir {
                SeekDirection::Forward => 10_000,
                SeekDirection::Backward => -10_000,
            };
            Some(MediaControlCommand::SeekByMs(signed))
        }
        MediaControlEvent::SetVolume(vol) => {
            Some(MediaControlCommand::SetVolume((vol as f32).clamp(0.0, 1.0)))
        }
        _ => None,
    }
}
