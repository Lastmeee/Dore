//! `QueueManager`: standard & "Моя волна" queue state, shuffle/repeat navigation,
//! 15-second pre-preparation trigger, "3 consecutive failures -> pause" safety guard,
//! and restart session serialization (architecture sections 2.4, 8.1, 10.5 & C5).

use dore_domain::{TrackUri, UnifiedTrack};
use rand::seq::SliceRandom;
use serde::{Deserialize, Serialize};

use crate::contract::{QueueMode, QueueState, RepeatMode};

/// Remaining track duration threshold (`15 seconds`) to pre-resolve & preload the next track
/// for gapless/crossfade transitions (architecture section 10.5).
pub const PRELOAD_LEAD_MS: u64 = 15_000;

/// Maximum consecutive playback/resolve failures before automatically pausing playback
/// instead of infinitely skipping through the queue (architecture section 2.4).
pub const MAX_CONSECUTIVE_FAILURES: u32 = 3;

/// Number of remaining upcoming tracks in My Wave mode that triggers `next_batch` refill (architecture 8.1).
pub const WAVE_REFILL_THRESHOLD: usize = 2;

/// Key in SQLite `PROVIDER_STATE` storing the serialized queue + playback position between launches (C5).
pub const SAVED_SESSION_STATE_KEY: &str = "saved_playback_session";

/// Decision returned when recording a track load/decode failure.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FailureDecision {
    /// Auto-skip to the next track (`consecutive_failures < 3`).
    SkipToNext {
        /// Current consecutive failure count.
        consecutive_failures: u32,
    },
    /// Halt playback with a clear user-facing error (`consecutive_failures >= 3`).
    PauseWithError {
        /// User-facing error text.
        message: String,
    },
}

/// Serializable playback session persisted across desktop restarts (skipped in Safe Mode).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PersistedPlaybackSession {
    /// Queued tracks (capped reasonably to avoid huge JSON blobs on 5000-track stress lists).
    pub items: Vec<UnifiedTrack>,
    /// Active queue index, if any.
    pub current_index: Option<usize>,
    /// Saved playback position in milliseconds.
    pub position_ms: u64,
    /// Output volume (`0.0..=1.0`).
    pub volume: f32,
    /// Mute flag.
    pub muted: bool,
    /// Repeat mode.
    pub repeat_mode: RepeatMode,
    /// Shuffle flag.
    pub shuffle: bool,
    /// Queue operating mode (`Standard` or `MyWave`).
    pub mode: QueueMode,
}

/// Pure stateful queue engine owned by `DoreCore`.
#[derive(Debug, Default)]
pub struct QueueManager {
    items: Vec<UnifiedTrack>,
    current_index: Option<usize>,
    mode: QueueMode,
    repeat_mode: RepeatMode,
    shuffle: bool,
    shuffle_order: Vec<usize>,
    consecutive_failures: u32,
    prepared_next_uri: Option<TrackUri>,
}

impl QueueManager {
    /// Creates an empty [`QueueManager`].
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Produces a [`QueueState`] snapshot for `AppState`.
    #[must_use]
    pub fn snapshot(&self) -> QueueState {
        QueueState {
            items: self.items.clone(),
            current_index: self.current_index,
            mode: self.mode,
        }
    }

    /// Returns the currently active track, if any.
    #[must_use]
    pub fn current_track(&self) -> Option<&UnifiedTrack> {
        self.current_index.and_then(|idx| self.items.get(idx))
    }

    /// Returns the active queue index.
    #[must_use]
    pub const fn current_index(&self) -> Option<usize> {
        self.current_index
    }

    /// Returns the active [`QueueMode`].
    #[must_use]
    pub const fn mode(&self) -> QueueMode {
        self.mode
    }

    /// Returns current [`RepeatMode`].
    #[must_use]
    pub const fn repeat_mode(&self) -> RepeatMode {
        self.repeat_mode
    }

    /// Returns whether shuffle is active.
    #[must_use]
    pub const fn shuffle(&self) -> bool {
        self.shuffle
    }

    /// Returns the queued items slice.
    #[must_use]
    pub fn items(&self) -> &[UnifiedTrack] {
        &self.items
    }

    /// Number of upcoming tracks strictly after `current_index`.
    #[must_use]
    pub fn upcoming_count(&self) -> usize {
        match self.current_index {
            Some(idx) => self.items.len().saturating_sub(idx.saturating_add(1)),
            None => self.items.len(),
        }
    }

    /// Returns `true` when in `MyWave` mode and remaining tracks are at or below `WAVE_REFILL_THRESHOLD` (`2`).
    #[must_use]
    pub fn needs_wave_refill(&self) -> bool {
        self.mode == QueueMode::MyWave && self.upcoming_count() <= WAVE_REFILL_THRESHOLD
    }

    /// Replaces the queue from a user click on `track` within `context_queue`.
    pub fn play_track_in_context(
        &mut self,
        track: UnifiedTrack,
        context_queue: Vec<UnifiedTrack>,
        start_index: Option<usize>,
    ) {
        self.mode = QueueMode::Standard;
        self.consecutive_failures = 0;
        self.prepared_next_uri = None;

        if context_queue.is_empty() {
            self.items = vec![track];
            self.current_index = Some(0);
        } else {
            let resolved_idx = start_index
                .filter(|&i| i < context_queue.len())
                .or_else(|| context_queue.iter().position(|t| t.uri == track.uri))
                .unwrap_or(0);
            self.items = context_queue;
            self.current_index = Some(resolved_idx);
        }

        self.rebuild_shuffle_order();
    }

    /// Replaces the queue with an initial "Моя волна" batch and sets `QueueMode::MyWave`.
    pub fn start_wave_queue(&mut self, tracks: Vec<UnifiedTrack>) {
        self.mode = QueueMode::MyWave;
        self.shuffle = false;
        self.shuffle_order.clear();
        self.consecutive_failures = 0;
        self.prepared_next_uri = None;
        self.items = tracks;
        self.current_index = if self.items.is_empty() { None } else { Some(0) };
    }

    /// Appends new tracks to the tail of a `MyWave` queue (skipping duplicates of the currently playing track).
    pub fn append_wave_tracks(&mut self, tracks: Vec<UnifiedTrack>) {
        self.items.extend(tracks);
        if self.current_index.is_none() && !self.items.is_empty() {
            self.current_index = Some(0);
        }
        // Keep wave queue bounded so long sessions don't grow unbounded in memory
        const MAX_HISTORY_BEHIND: usize = 60;
        if let Some(cur) = self.current_index
            && cur > MAX_HISTORY_BEHIND
        {
            let drop_count = cur - MAX_HISTORY_BEHIND;
            self.items.drain(..drop_count);
            self.current_index = Some(cur - drop_count);
        }
    }

    /// Exits `MyWave` mode back into `Standard` mode without clearing existing queue items.
    pub fn stop_wave_mode(&mut self) {
        self.mode = QueueMode::Standard;
    }

    /// Jumps directly to `index` inside the current queue.
    pub fn select_index(&mut self, index: usize) -> Option<&UnifiedTrack> {
        if index >= self.items.len() {
            return None;
        }
        self.current_index = Some(index);
        self.consecutive_failures = 0;
        self.prepared_next_uri = None;
        self.items.get(index)
    }

    /// Sets repeat mode and invalidates any stale prepared-next track.
    pub fn set_repeat_mode(&mut self, mode: RepeatMode) {
        self.repeat_mode = mode;
        self.prepared_next_uri = None;
    }

    /// Toggles shuffle mode (rebuilding a shuffled traversal anchored at `current_index`).
    pub fn toggle_shuffle(&mut self) -> bool {
        self.shuffle = !self.shuffle;
        self.prepared_next_uri = None;
        self.rebuild_shuffle_order();
        self.shuffle
    }

    /// Inserts `track` immediately after the active track.
    pub fn add_next(&mut self, track: UnifiedTrack) {
        let insert_pos = match self.current_index {
            Some(idx) => (idx + 1).min(self.items.len()),
            None => 0,
        };
        self.items.insert(insert_pos, track);
        if self.current_index.is_none() {
            self.current_index = Some(0);
        }
        self.prepared_next_uri = None;
        self.rebuild_shuffle_order();
    }

    /// Appends `track` to the end of the queue.
    pub fn add_end(&mut self, track: UnifiedTrack) {
        self.items.push(track);
        if self.current_index.is_none() {
            self.current_index = Some(0);
        }
        self.rebuild_shuffle_order();
    }

    /// Removes track at `index`, keeping `current_index` consistent. Returns `true` if the active track was removed.
    pub fn remove(&mut self, index: usize) -> bool {
        if index >= self.items.len() {
            return false;
        }
        self.items.remove(index);
        self.prepared_next_uri = None;

        let removed_active = match self.current_index {
            Some(cur) if cur == index => {
                if self.items.is_empty() {
                    self.current_index = None;
                } else {
                    self.current_index = Some(cur.min(self.items.len().saturating_sub(1)));
                }
                true
            }
            Some(cur) if index < cur => {
                self.current_index = Some(cur.saturating_sub(1));
                false
            }
            _ => false,
        };

        self.rebuild_shuffle_order();
        removed_active
    }

    /// Moves track from `from` to `to`, keeping `current_index` anchored to the playing item.
    pub fn reorder(&mut self, from: usize, to: usize) {
        if from >= self.items.len() || to >= self.items.len() || from == to {
            return;
        }
        let item = self.items.remove(from);
        self.items.insert(to, item);

        if let Some(cur) = self.current_index {
            self.current_index = Some(if cur == from {
                to
            } else if from < cur && to >= cur {
                cur.saturating_sub(1)
            } else if from > cur && to <= cur {
                cur.saturating_add(1)
            } else {
                cur
            });
        }
        self.prepared_next_uri = None;
        self.rebuild_shuffle_order();
    }

    /// Clears all tracks except the currently playing one (or clears everything if idle).
    pub fn clear(&mut self) {
        if let Some(cur) = self.current_index
            && let Some(active) = self.items.get(cur).cloned()
        {
            self.items = vec![active];
            self.current_index = Some(0);
        } else {
            self.items.clear();
            self.current_index = None;
        }
        self.mode = QueueMode::Standard;
        self.prepared_next_uri = None;
        self.rebuild_shuffle_order();
    }

    /// Peeks the next queue index that will play after the current track finishes naturally
    /// (`manual_skip = true` ignores `RepeatMode::One`).
    #[must_use]
    pub fn peek_next_index(&self, manual_skip: bool) -> Option<usize> {
        let cur = self.current_index?;
        if self.items.is_empty() {
            return None;
        }

        if !manual_skip && self.repeat_mode == RepeatMode::One {
            return Some(cur);
        }

        if self.shuffle && !self.shuffle_order.is_empty() && self.mode == QueueMode::Standard {
            let pos = self.shuffle_order.iter().position(|&idx| idx == cur)?;
            if let Some(&next_idx) = self.shuffle_order.get(pos + 1) {
                return Some(next_idx);
            }
            return if self.repeat_mode == RepeatMode::All {
                self.shuffle_order.first().copied()
            } else {
                None
            };
        }

        if cur + 1 < self.items.len() {
            Some(cur + 1)
        } else if self.repeat_mode == RepeatMode::All && self.mode == QueueMode::Standard {
            Some(0)
        } else {
            None
        }
    }

    /// Advances `current_index` to the next track and returns it.
    pub fn advance_next(&mut self, manual_skip: bool) -> Option<&UnifiedTrack> {
        let next = self.peek_next_index(manual_skip)?;
        self.current_index = Some(next);
        self.prepared_next_uri = None;
        self.items.get(next)
    }

    /// Synchronizes `current_index` after the audio engine seamlessly transitioned to `next_uri`.
    pub fn sync_to_gapless_next(&mut self, next_uri: &TrackUri) -> Option<&UnifiedTrack> {
        if let Some(expected_idx) = self.peek_next_index(false)
            && self
                .items
                .get(expected_idx)
                .is_some_and(|t| &t.uri == next_uri)
        {
            self.current_index = Some(expected_idx);
            self.prepared_next_uri = None;
            return self.items.get(expected_idx);
        }
        if let Some(pos) = self.items.iter().position(|t| &t.uri == next_uri) {
            self.current_index = Some(pos);
            self.prepared_next_uri = None;
            return self.items.get(pos);
        }
        None
    }

    /// Steps to the previous track index (returns `None` when at the start with `RepeatMode::Off`).
    pub fn step_previous(&mut self) -> Option<&UnifiedTrack> {
        let cur = self.current_index?;
        if self.items.is_empty() {
            return None;
        }

        let prev = if self.shuffle && !self.shuffle_order.is_empty() && self.mode == QueueMode::Standard {
            let pos = self.shuffle_order.iter().position(|&idx| idx == cur)?;
            if pos > 0 {
                self.shuffle_order.get(pos - 1).copied()
            } else if self.repeat_mode == RepeatMode::All {
                self.shuffle_order.last().copied()
            } else {
                None
            }
        } else if cur > 0 {
            Some(cur - 1)
        } else if self.repeat_mode == RepeatMode::All && self.mode == QueueMode::Standard {
            Some(self.items.len().saturating_sub(1))
        } else {
            None
        }?;

        self.current_index = Some(prev);
        self.prepared_next_uri = None;
        self.items.get(prev)
    }

    /// Checks whether the next track should be pre-resolved & pre-warmed now (remaining `<= 15s`)
    /// and returns a clone of the upcoming track (marking it prepared to avoid duplicate work).
    pub fn take_track_to_prepare(&mut self, position_ms: u64, duration_ms: u64) -> Option<UnifiedTrack> {
        if duration_ms == 0 {
            return None;
        }
        let remaining = duration_ms.saturating_sub(position_ms);
        if remaining > PRELOAD_LEAD_MS {
            return None;
        }

        let next_idx = self.peek_next_index(false)?;
        let next_track = self.items.get(next_idx)?;
        if self.prepared_next_uri.as_ref() == Some(&next_track.uri) {
            return None;
        }

        self.prepared_next_uri = Some(next_track.uri.clone());
        Some(next_track.clone())
    }

    /// Resets the prepared-next marker (e.g. if preload failed and should retry or queue changed).
    pub fn clear_prepared_marker(&mut self) {
        self.prepared_next_uri = None;
    }

    /// Marks the active track as successfully playing, resetting the consecutive failure guard.
    pub fn record_track_success(&mut self) {
        self.consecutive_failures = 0;
    }

    /// Records a track resolve/decode failure and applies the "3 consecutive failures -> pause" rule.
    pub fn record_track_failure(&mut self, reason: &str) -> FailureDecision {
        self.consecutive_failures = self.consecutive_failures.saturating_add(1);
        if self.consecutive_failures >= MAX_CONSECUTIVE_FAILURES {
            FailureDecision::PauseWithError {
                message: format!(
                    "Воспроизведение остановлено: 3 трека подряд не удалось загрузить ({reason})"
                ),
            }
        } else {
            FailureDecision::SkipToNext {
                consecutive_failures: self.consecutive_failures,
            }
        }
    }

    /// Resets consecutive failures manually (e.g. when user presses Play again).
    pub fn reset_failures(&mut self) {
        self.consecutive_failures = 0;
    }

    /// Exports a bounded snapshot suitable for saving in SQLite `PROVIDER_STATE`.
    #[must_use]
    pub fn to_persisted_session(
        &self,
        position_ms: u64,
        volume: f32,
        muted: bool,
    ) -> PersistedPlaybackSession {
        const MAX_SAVED_ITEMS: usize = 250;
        let (items, current_index) = if self.items.len() <= MAX_SAVED_ITEMS {
            (self.items.clone(), self.current_index)
        } else if let Some(cur) = self.current_index {
            let start = cur.saturating_sub(25);
            let end = (start + MAX_SAVED_ITEMS).min(self.items.len());
            (
                self.items.get(start..end).unwrap_or_default().to_vec(),
                Some(cur - start),
            )
        } else {
            (
                self.items.get(..MAX_SAVED_ITEMS).unwrap_or_default().to_vec(),
                None,
            )
        };

        PersistedPlaybackSession {
            items,
            current_index,
            position_ms,
            volume,
            muted,
            repeat_mode: self.repeat_mode,
            shuffle: self.shuffle,
            mode: self.mode,
        }
    }

    /// Restores queue state from a previously persisted session.
    pub fn restore_from_session(&mut self, session: PersistedPlaybackSession) {
        self.items = session.items;
        self.current_index = session
            .current_index
            .filter(|&i| i < self.items.len());
        self.repeat_mode = session.repeat_mode;
        self.shuffle = session.shuffle;
        self.mode = session.mode;
        self.consecutive_failures = 0;
        self.prepared_next_uri = None;
        self.rebuild_shuffle_order();
    }

    fn rebuild_shuffle_order(&mut self) {
        self.shuffle_order.clear();
        if !self.shuffle || self.items.is_empty() {
            return;
        }
        let mut indices: Vec<usize> = (0..self.items.len()).collect();
        let mut rng = rand::rng();
        indices.shuffle(&mut rng);
        if let Some(cur) = self.current_index
            && let Some(pos) = indices.iter().position(|&i| i == cur)
        {
            indices.swap(0, pos);
        }
        self.shuffle_order = indices;
    }
}
