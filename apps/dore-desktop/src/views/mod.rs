//! Application views (Home, Search, Library, Playlist, Settings, Login).

pub mod home;
pub mod library;
pub mod login;
pub mod playlist;
pub mod search;
pub mod settings;

pub use home::HomeView;
pub use library::LibraryView;
pub use login::LoginView;
pub use playlist::PlaylistView;
pub use search::SearchView;
pub use settings::SettingsView;
