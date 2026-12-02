#![forbid(unsafe_code)]
//! Shared domain models, errors, stream descriptors, and provider traits for Dore.
//!
//! This crate intentionally performs **no I/O** and sits at the root of the dependency graph.

pub mod error;
pub mod models;
pub mod secret;
pub mod stream;
pub mod traits;
pub mod uri;
pub mod wave;

pub use error::{ProviderError, UnavailableReason};
pub use models::{
    AccountInfo, Album, Artist, ImportedPlaylist, LikedSyncSnapshot, LikedTrackEntry, Loudness,
    Playlist, PlaylistDiff, PlaylistDiffOp, PlaylistItem, PlaylistOrigin, PlaylistSummary,
    PlaylistTrackRef, QualityPreference, RemotePlaylistFull, RemotePlaylistSummary,
    TrackAvailability, UnifiedTrack,
};
pub use secret::{REDACTED_PLACEHOLDER, SecretToken, SecretTokenError};
pub use stream::{AudioCodec, ContainerHint, ResolvedStream, StreamEncryption, StreamSource};
pub use traits::{
    AuthProvider, MusicProvider, PlaylistImportProvider, RadioWaveProvider, UserLibraryProvider,
};
pub use uri::{DORE_URI_SCHEME, ProviderKind, TrackUri, TrackUriError};
pub use wave::{
    WaveBatch, WaveFeedbackEvent, WaveFeedbackKind, WaveSeed, WaveSession, WaveSettings,
    WaveTrackItem,
};
