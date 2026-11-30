//! Outbox models, coalescing algebra, and backoff rules (`SYNC_OUTBOX`).
//!
//! Enforces architecture section 8.2:
//! - Opposite like operations on the same track cancel out before hitting the network (`like_add` + `like_remove` = no-op).
//! - Operations are executed FIFO per `coalesce_key` (`track_uri` or `playlist_id`), never blocking unrelated keys.
//! - Stuck `in_flight` rows are reset back to `pending` on startup.
//! - Exponential backoff on retry; transitions to `failed` after 10 failures.

use dore_domain::PlaylistTrackRef;
use serde::{Deserialize, Serialize};

/// Maximum retry attempts before an outbox entry moves to `failed` (architecture section 8.2).
pub const MAX_OUTBOX_RETRIES: u32 = 10;

/// Sync outbox action discriminator (`SYNC_OUTBOX.action_type`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OutboxActionType {
    /// Add a Yandex track to cloud likes.
    LikeAdd,
    /// Remove a Yandex track from cloud likes.
    LikeRemove,
    /// Add a track to a Yandex cloud playlist.
    PlaylistAdd,
    /// Remove a track from a Yandex cloud playlist.
    PlaylistRemove,
}

impl OutboxActionType {
    /// Stable SQLite column string.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::LikeAdd => "like_add",
            Self::LikeRemove => "like_remove",
            Self::PlaylistAdd => "playlist_add",
            Self::PlaylistRemove => "playlist_remove",
        }
    }

    /// Parses a stored SQLite `action_type` string.
    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "like_add" => Some(Self::LikeAdd),
            "like_remove" => Some(Self::LikeRemove),
            "playlist_add" => Some(Self::PlaylistAdd),
            "playlist_remove" => Some(Self::PlaylistRemove),
            _ => None,
        }
    }
}

/// Lifecycle state of an outbox row (`SYNC_OUTBOX.status`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OutboxStatus {
    /// Waiting to be sent when `next_attempt_at <= now`.
    Pending,
    /// Currently claimed by the background sync worker (reset to `Pending` on restart).
    InFlight,
    /// Permanently failed after retry exhaustion or unresolvable revision conflict.
    Failed,
}

impl OutboxStatus {
    /// Stable SQLite column string.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::InFlight => "in_flight",
            Self::Failed => "failed",
        }
    }

    /// Parses a stored SQLite `status` string.
    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "pending" => Some(Self::Pending),
            "in_flight" => Some(Self::InFlight),
            "failed" => Some(Self::Failed),
            _ => None,
        }
    }
}

/// Typed JSON payload stored in `SYNC_OUTBOX.payload_json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum OutboxPayload {
    /// Yandex cloud like add/remove.
    Like {
        /// Canonical `dore://yandex/<id>`.
        track_uri: String,
        /// Provider-native Yandex track ID.
        native_id: String,
    },
    /// Insert track into a Yandex cloud playlist.
    PlaylistAdd {
        /// Local playlist ID (`"yandex:<kind>"`).
        playlist_id: String,
        /// Remote Yandex playlist `kind`.
        remote_kind: String,
        /// Zero-based insertion index at the time of local mutation.
        insert_at: usize,
        /// Track reference (`native_id` + `album_id`) for diff & conflict recomputation.
        track: PlaylistTrackRef,
    },
    /// Delete track from a Yandex cloud playlist.
    PlaylistRemove {
        /// Local playlist ID (`"yandex:<kind>"`).
        playlist_id: String,
        /// Remote Yandex playlist `kind`.
        remote_kind: String,
        /// Zero-based deletion index at the time of local mutation.
        remove_at: usize,
        /// Track reference (`native_id` + `album_id`) so conflicts recompute by track ID, never stale index!
        track: PlaylistTrackRef,
    },
}

/// Concrete row fetched from `SYNC_OUTBOX`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutboxEntry {
    /// Monotonic FIFO row ID.
    pub id: i64,
    /// Action discriminator.
    pub action_type: OutboxActionType,
    /// Per-target FIFO ordering key (`track_uri` or `playlist_id`).
    pub coalesce_key: String,
    /// Target playlist ID for playlist mutations.
    pub target_playlist_id: Option<String>,
    /// Base remote playlist revision at mutation time.
    pub base_revision: Option<u64>,
    /// Typed JSON payload.
    pub payload: OutboxPayload,
    /// Current status.
    pub status: OutboxStatus,
    /// Number of previous failed attempts.
    pub retry_count: u32,
    /// Unix timestamp (seconds) after which the next attempt is allowed.
    pub next_attempt_at: i64,
    /// Sanitized error message from the last attempt, if any.
    pub last_error: Option<String>,
    /// Creation timestamp (Unix seconds).
    pub created_at: i64,
}

/// Outcome of coalescing a new like toggle against the latest pending like action for the same track.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LikeCoalesceDecision {
    /// Insert a new pending outbox entry.
    InsertNew(OutboxActionType),
    /// Delete the existing pending entry with `existing_id` because the new action cancels it out!
    CancelExisting(i64),
    /// Keep the existing pending entry untouched (duplicate idempotent action).
    KeepExisting,
}

/// Pure coalescing rule for pending like operations on the same track (`coalesce_key`).
#[must_use]
pub const fn decide_like_coalesce(
    existing_pending: Option<(i64, OutboxActionType)>,
    incoming: OutboxActionType,
) -> LikeCoalesceDecision {
    match (existing_pending, incoming) {
        (Some((id, OutboxActionType::LikeAdd)), OutboxActionType::LikeRemove)
        | (Some((id, OutboxActionType::LikeRemove)), OutboxActionType::LikeAdd) => {
            LikeCoalesceDecision::CancelExisting(id)
        }
        (Some((_, OutboxActionType::LikeAdd)), OutboxActionType::LikeAdd)
        | (Some((_, OutboxActionType::LikeRemove)), OutboxActionType::LikeRemove) => {
            LikeCoalesceDecision::KeepExisting
        }
        _ => LikeCoalesceDecision::InsertNew(incoming),
    }
}

/// Exponential retry delay in seconds for outbox attempt `retry_count` (`2, 4, 8, 16, ..., capped at 300s`).
#[must_use]
pub const fn outbox_backoff_secs(retry_count: u32) -> i64 {
    let shift = if retry_count > 8 { 8 } else { retry_count };
    let secs = 2i64.saturating_mul(1i64 << shift);
    if secs > 300 { 300 } else { secs }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    // Reference model: starting from server state `initial_liked`, applying a sequence of toggles
    // yields the exact same final state whether evaluated directly or reduced via `decide_like_coalesce`.
    proptest! {
        #[test]
        fn like_coalescing_matches_final_desired_state(
            initial_liked in any::<bool>(),
            toggles in prop::collection::vec(any::<bool>(), 0..64)
        ) {
            let mut desired = initial_liked;
            let mut pending: Option<(i64, OutboxActionType)> = None;
            let mut next_id = 1i64;

            for target_liked in toggles {
                if target_liked == desired {
                    continue;
                }
                desired = target_liked;
                let incoming = if desired {
                    OutboxActionType::LikeAdd
                } else {
                    OutboxActionType::LikeRemove
                };

                match decide_like_coalesce(pending, incoming) {
                    LikeCoalesceDecision::InsertNew(act) => {
                        pending = Some((next_id, act));
                        next_id += 1;
                    }
                    LikeCoalesceDecision::CancelExisting(id) => {
                        prop_assert_eq!(pending.map(|p| p.0), Some(id));
                        pending = None;
                    }
                    LikeCoalesceDecision::KeepExisting => {}
                }
            }

            // Applying the coalesced pending op (if any) to `initial_liked` MUST match `desired`!
            let effective = match pending.map(|p| p.1) {
                Some(OutboxActionType::LikeAdd) => true,
                Some(OutboxActionType::LikeRemove) => false,
                None => initial_liked,
                Some(OutboxActionType::PlaylistAdd | OutboxActionType::PlaylistRemove) => unreachable!(),
            };
            prop_assert_eq!(effective, desired);

            // And if we returned to `initial_liked`, nothing should be queued at all!
            if desired == initial_liked {
                prop_assert!(pending.is_none());
            }
        }
    }

    #[test]
    fn backoff_grows_exponentially_and_caps_at_300s() {
        assert_eq!(outbox_backoff_secs(0), 2);
        assert_eq!(outbox_backoff_secs(1), 4);
        assert_eq!(outbox_backoff_secs(2), 8);
        assert_eq!(outbox_backoff_secs(5), 64);
        assert_eq!(outbox_backoff_secs(8), 300);
        assert_eq!(outbox_backoff_secs(20), 300);
    }
}
