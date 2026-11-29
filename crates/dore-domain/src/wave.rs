//! Rotor ("Моя волна") session, seed, settings, batch, and feedback models.

use std::borrow::Cow;
use std::time::Duration;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::models::UnifiedTrack;

/// Seed descriptor used to start or steer a Rotor radio wave session.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WaveSeed {
    /// Personal "Моя волна" station (`user:onyourwave`).
    #[default]
    OnYourWave,
    /// Genre seed (e.g. `"genre:electronics"`).
    Genre(String),
    /// Mood/activity seed (e.g. `"mood:calm"`, `"activity:work"`).
    Mood(String),
    /// Seeded from a specific track (`"track:<id>"`).
    Track(String),
    /// Seeded from a specific artist (`"artist:<id>"`).
    Artist(String),
    /// Arbitrary raw Rotor station/seed tag.
    Custom(String),
}

impl WaveSeed {
    /// Formats the seed into a Rotor station/seed identifier string.
    #[must_use]
    pub fn as_rotor_tag(&self) -> Cow<'_, str> {
        match self {
            Self::OnYourWave => Cow::Borrowed("user:onyourwave"),
            Self::Genre(v) => Cow::Owned(format!("genre:{v}")),
            Self::Mood(v) => Cow::Owned(format!("mood:{v}")),
            Self::Track(v) => Cow::Owned(format!("track:{v}")),
            Self::Artist(v) => Cow::Owned(format!("artist:{v}")),
            Self::Custom(v) => Cow::Borrowed(v.as_str()),
        }
    }
}

/// Optional Rotor wave tuning parameters (character, mood/energy, vocal language).
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct WaveSettings {
    /// Character / discovery mode (e.g. `"favorite"`, `"discover"`, `"popular"`, `"default"`).
    #[serde(default)]
    pub diversity: Option<String>,
    /// Mood or energy preset (e.g. `"active"`, `"calm"`, `"sad"`, `"happy"`, `"all"`).
    #[serde(default)]
    pub mood_energy: Option<String>,
    /// Language filter (e.g. `"russian"`, `"not-russian"`, `"without-words"`, `"any"`).
    #[serde(default)]
    pub language: Option<String>,
}

/// Single recommended track entry inside a Rotor [`WaveBatch`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WaveTrackItem {
    /// Recommended track metadata.
    pub track: UnifiedTrack,
    /// Whether the track is already liked by the user according to Rotor.
    #[serde(default)]
    pub liked: bool,
}

/// Batch of tracks returned by `start_wave` or `next_batch`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WaveBatch {
    /// Server-assigned `batchId` required when sending feedback events for tracks in this batch.
    pub batch_id: String,
    /// Recommended tracks in playback order.
    pub tracks: Vec<WaveTrackItem>,
}

/// Active Rotor wave session handle opaque enough to back either the session-based
/// (`/rotor/session/{id}/...`) or fallback station-based (`/rotor/station/...`) protocol.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WaveSession {
    /// Rotor `radioSessionId` (or station fallback token).
    pub session_id: String,
    /// Primary station identifier (e.g. `"user:onyourwave"`).
    pub station_id: String,
    /// Initial batch returned alongside session creation.
    pub initial_batch: WaveBatch,
}

/// Feedback event sent asynchronously to Rotor to adapt real-time recommendations.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WaveFeedbackEvent {
    /// Event occurrence UTC timestamp.
    pub timestamp: DateTime<Utc>,
    /// Stable Dore client identifier (`from` field in Rotor payloads).
    pub from: String,
    /// Concrete feedback event payload.
    pub kind: WaveFeedbackKind,
}

/// Concrete Rotor feedback event types.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WaveFeedbackKind {
    /// Wave playback started (`radioStarted`).
    RadioStarted,
    /// A wave track started playing (`trackStarted`).
    TrackStarted {
        /// Provider track ID (e.g. `"12345:6789"` or `"12345"`).
        track_id: String,
        /// `batch_id` from the [`WaveBatch`] that supplied this track.
        batch_id: String,
    },
    /// A wave track played to natural completion (`trackFinished`).
    TrackFinished {
        /// Provider track ID.
        track_id: String,
        /// `batch_id` from the [`WaveBatch`] that supplied this track.
        batch_id: String,
        /// Actual listened duration.
        total_played: Duration,
    },
    /// User skipped the wave track before completion (`skip`).
    Skip {
        /// Provider track ID.
        track_id: String,
        /// `batch_id` from the [`WaveBatch`] that supplied this track.
        batch_id: String,
        /// Actual listened duration prior to skipping.
        total_played: Duration,
    },
    /// User liked the track during wave playback (`like`).
    Like {
        /// Provider track ID.
        track_id: String,
        /// `batch_id` from the [`WaveBatch`] that supplied this track.
        batch_id: String,
    },
    /// User disliked/skipped the track during wave playback (`dislike`).
    Dislike {
        /// Provider track ID.
        track_id: String,
        /// `batch_id` from the [`WaveBatch`] that supplied this track.
        batch_id: String,
    },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_wave_seeds_to_rotor_tags() {
        assert_eq!(WaveSeed::default().as_rotor_tag(), "user:onyourwave");
        assert_eq!(
            WaveSeed::Genre("rock".to_owned()).as_rotor_tag(),
            "genre:rock"
        );
        assert_eq!(
            WaveSeed::Track("12345".to_owned()).as_rotor_tag(),
            "track:12345"
        );
        assert_eq!(
            WaveSeed::Custom("epoch:nineties".to_owned()).as_rotor_tag(),
            "epoch:nineties"
        );
    }
}
