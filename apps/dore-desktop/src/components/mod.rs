//! Reusable UI components for Dore Desktop.

pub mod ambient_background;
pub mod equalizer_panel;
pub mod fullscreen_player;
pub mod health_banner;
pub mod icons;
pub mod modals;
pub mod my_wave_hero;
pub mod player_bar;
pub mod queue_drawer;
pub mod sidebar;
pub mod spectrum_canvas;
pub mod title_bar;
pub mod track_row;
pub mod tray_mini_player;

pub use ambient_background::AmbientBackground;
pub use equalizer_panel::{EqualizerModal, EqualizerPanel};
pub use fullscreen_player::FullscreenPlayer;
pub use health_banner::HealthBanner;
pub use modals::{
    AddToPlaylistModal, CreatePlaylistModal, ImportPlaylistModal, ToastStack,
    render_boundary_fallback,
};
pub use my_wave_hero::MyWaveHeroButton;
pub use player_bar::{IsolatedSeekBar, PlayerBar};
pub use queue_drawer::QueueDrawer;
pub use sidebar::Sidebar;
pub use spectrum_canvas::{SpectrumCanvas, SpectrumSize, SpectrumTelemetryDriver};
pub use title_bar::TitleBar;
pub use track_row::{SharedTrackQueue, TrackRow, TrackRowEditActions, VirtualizedTrackList};
pub use tray_mini_player::{TrayMiniPlayer, TrayMiniPlayerProps};
