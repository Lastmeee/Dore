//! `RotorWaveController` & `FeedbackSender` ("Моя волна", architecture section 8.1).
//!
//! - `FeedbackSender`: dedicated async in-memory FIFO queue sending Rotor events with retries,
//!   dropping events older than 5 minutes so stale feedback never stalls delivery or playback.
//! - `RotorWaveController`: manages Rotor session lifecycle, `track_id -> batch_id` attribution,
//!   3-retry `next_batch` refill, and transparent `start_wave` restart when a session expires.

use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use std::time::{Duration, Instant};

use chrono::Utc;
use dore_domain::{
    ProviderError, RadioWaveProvider, UnifiedTrack, WaveBatch, WaveFeedbackEvent,
    WaveFeedbackKind, WaveSeed, WaveSession, WaveSettings,
};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

/// Maximum age of an unsent Rotor feedback event before it is discarded (`5 minutes`, architecture 8.1).
pub const FEEDBACK_MAX_AGE: Duration = Duration::from_secs(300);

/// Maximum `next_batch` retry attempts before pausing with an error banner (architecture 8.1).
pub const WAVE_BATCH_MAX_RETRIES: u32 = 3;

/// Key in SQLite `PROVIDER_STATE` storing the persistent Rotor client `from` identifier.
pub const WAVE_CLIENT_FROM_KEY: &str = "wave_client_from";

/// Single queued feedback payload waiting for asynchronous delivery to Rotor.
#[derive(Debug, Clone)]
pub struct QueuedFeedback {
    /// Target Rotor session.
    pub session: WaveSession,
    /// Structured feedback event.
    pub event: WaveFeedbackEvent,
    /// Enqueue timestamp for 5-minute TTL enforcement.
    pub enqueued_at: Instant,
}

/// Callback notified when feedback delivery encounters `401 Unauthorized`.
pub type FeedbackAuthCallback = Arc<dyn Fn() + Send + Sync>;

/// Non-blocking handle for enqueuing Rotor feedback events.
#[derive(Clone)]
pub struct FeedbackSender {
    tx: mpsc::UnboundedSender<QueuedFeedback>,
}

impl FeedbackSender {
    /// Creates a `(FeedbackSender, receiver)` pair; pass `receiver` to [`run_feedback_worker`]
    /// inside [`crate::supervisor::Supervisor`].
    #[must_use]
    pub fn channel() -> (Self, mpsc::UnboundedReceiver<QueuedFeedback>) {
        let (tx, rx) = mpsc::unbounded_channel();
        (Self { tx }, rx)
    }

    /// Enqueues a Rotor feedback event asynchronously without ever blocking playback.
    pub fn enqueue(&self, session: WaveSession, event: WaveFeedbackEvent) {
        let _ = self.tx.send(QueuedFeedback {
            session,
            event,
            enqueued_at: Instant::now(),
        });
    }
}

/// Supervised worker loop draining queued Rotor feedback events in FIFO order with retries and 5-minute TTL.
pub async fn run_feedback_worker(
    mut rx: mpsc::UnboundedReceiver<QueuedFeedback>,
    provider: Option<Arc<dyn RadioWaveProvider>>,
    on_unauthorized: Option<FeedbackAuthCallback>,
    cancel: CancellationToken,
) {
    loop {
        let item = tokio::select! {
            () = cancel.cancelled() => break,
            maybe = rx.recv() => match maybe {
                Some(it) => it,
                None => break,
            }
        };

        let Some(ref wave_provider) = provider else {
            continue;
        };

        if item.enqueued_at.elapsed() >= FEEDBACK_MAX_AGE {
            tracing::debug!("dropping stale Rotor feedback event older than 5 minutes");
            continue;
        }

        let mut attempt: u32 = 0;
        loop {
            if cancel.is_cancelled() || item.enqueued_at.elapsed() >= FEEDBACK_MAX_AGE {
                break;
            }

            match wave_provider
                .send_feedback(&item.session, item.event.clone())
                .await
            {
                Ok(()) => break,
                Err(ProviderError::Unauthorized) => {
                    tracing::warn!("Rotor feedback received 401 Unauthorized");
                    if let Some(cb) = &on_unauthorized {
                        cb();
                    }
                    break;
                }
                Err(err) if err.is_retryable() && attempt < 4 => {
                    let delay = Duration::from_secs(1u64 << attempt.min(3));
                    tracing::debug!(
                        attempt,
                        delay_secs = delay.as_secs(),
                        error = %err,
                        "retrying Rotor feedback event"
                    );
                    attempt = attempt.saturating_add(1);
                    tokio::select! {
                        () = cancel.cancelled() => break,
                        () = tokio::time::sleep(delay) => {}
                    }
                }
                Err(err) => {
                    tracing::warn!(error = %err, "dropping unrecoverable Rotor feedback event");
                    break;
                }
            }
        }
    }
}

/// Stateful controller managing a live Rotor "Моя волна" session.
pub struct RotorWaveController {
    client_from: String,
    active_session: Option<WaveSession>,
    seeds: Vec<WaveSeed>,
    settings: WaveSettings,
    /// Maps Yandex `native_id` -> `batch_id` from the batch that supplied that track.
    track_batches: HashMap<String, String>,
    /// Ring buffer of recent track native IDs sent to `next_batch` to prevent repeats.
    recent_queue: VecDeque<String>,
    current_batch_id: Option<String>,
    feedback: FeedbackSender,
}

impl RotorWaveController {
    /// Creates a new [`RotorWaveController`] with a persistent `client_from` tag and [`FeedbackSender`].
    #[must_use]
    pub fn new(client_from: String, feedback: FeedbackSender) -> Self {
        Self {
            client_from,
            active_session: None,
            seeds: vec![WaveSeed::OnYourWave],
            settings: WaveSettings::default(),
            track_batches: HashMap::new(),
            recent_queue: VecDeque::with_capacity(64),
            current_batch_id: None,
            feedback,
        }
    }

    /// Returns whether a Rotor wave session is currently active.
    #[must_use]
    pub fn is_active(&self) -> bool {
        self.active_session.is_some()
    }

    /// Returns active Rotor session ID, if any.
    #[must_use]
    pub fn session_id(&self) -> Option<&str> {
        self.active_session.as_ref().map(|s| s.session_id.as_str())
    }

    /// Returns the most recent Rotor `batch_id`.
    #[must_use]
    pub fn current_batch_id(&self) -> Option<&str> {
        self.current_batch_id.as_deref()
    }

    /// Returns active wave seeds.
    #[must_use]
    pub fn seeds(&self) -> &[WaveSeed] {
        &self.seeds
    }

    /// Returns active wave tuning settings.
    #[must_use]
    pub fn settings(&self) -> &WaveSettings {
        &self.settings
    }

    /// Updates tuning settings without changing active state.
    pub fn set_settings(&mut self, settings: WaveSettings) {
        self.settings = settings;
    }

    /// Clears the active wave session.
    pub fn stop(&mut self) {
        self.active_session = None;
        self.current_batch_id = None;
        self.track_batches.clear();
        self.recent_queue.clear();
    }

    /// Starts a new Rotor session, records batch metadata, enqueues `RadioStarted` feedback,
    /// and returns the initial tracks.
    pub async fn start_wave(
        &mut self,
        provider: &dyn RadioWaveProvider,
        seeds: Vec<WaveSeed>,
        settings: WaveSettings,
    ) -> Result<Vec<UnifiedTrack>, ProviderError> {
        let effective_seeds = if seeds.is_empty() {
            vec![WaveSeed::OnYourWave]
        } else {
            seeds
        };

        let session = provider.start_wave(&effective_seeds, &settings).await?;
        let batch = session.initial_batch.clone();

        self.seeds = effective_seeds;
        self.settings = settings;
        self.track_batches.clear();
        self.recent_queue.clear();
        self.active_session = Some(session.clone());

        let tracks = self.ingest_batch(&batch);
        self.send_event(WaveFeedbackKind::RadioStarted);

        Ok(tracks)
    }

    /// Fetches the next batch of wave tracks with up to 3 retries and transparent session restart
    /// if the server reports an expired session (architecture section 8.1).
    pub async fn fetch_next_batch(
        &mut self,
        provider: &dyn RadioWaveProvider,
    ) -> Result<Vec<UnifiedTrack>, ProviderError> {
        let Some(session) = self.active_session.clone() else {
            return Err(ProviderError::NotFound);
        };
        let recent: Vec<String> = self.recent_queue.iter().cloned().collect();

        let mut last_err = ProviderError::Timeout;
        for attempt in 0..WAVE_BATCH_MAX_RETRIES {
            match provider.next_batch(&session, &recent).await {
                Ok(batch) if !batch.tracks.is_empty() => {
                    return Ok(self.ingest_batch(&batch));
                }
                Ok(_) => {
                    // Empty batch -> treat as stale session and restart cleanly
                    return self.restart_expired_session(provider).await;
                }
                Err(ProviderError::Unauthorized) => return Err(ProviderError::Unauthorized),
                Err(
                    ProviderError::NotFound
                    | ProviderError::StreamExpired
                    | ProviderError::ApiChanged(_),
                ) => {
                    tracing::info!(
                        session_id = %session.session_id,
                        "Rotor wave session expired; restarting transparently with identical settings"
                    );
                    return self.restart_expired_session(provider).await;
                }
                Err(err) => {
                    last_err = err;
                    if attempt + 1 < WAVE_BATCH_MAX_RETRIES {
                        let delay = Duration::from_millis(400 * u64::from(attempt + 1));
                        tokio::time::sleep(delay).await;
                    }
                }
            }
        }

        Err(last_err)
    }

    async fn restart_expired_session(
        &mut self,
        provider: &dyn RadioWaveProvider,
    ) -> Result<Vec<UnifiedTrack>, ProviderError> {
        let seeds = self.seeds.clone();
        let settings = self.settings.clone();
        let session = provider.start_wave(&seeds, &settings).await?;
        let batch = session.initial_batch.clone();
        self.active_session = Some(session);
        let tracks = self.ingest_batch(&batch);
        self.send_event(WaveFeedbackKind::RadioStarted);
        Ok(tracks)
    }

    /// Sends `TrackStarted` feedback for `track_native_id` if a wave session is active.
    pub fn notify_track_started(&mut self, track_native_id: &str) -> Option<String> {
        let batch_id = self.batch_id_for(track_native_id)?;
        self.send_event(WaveFeedbackKind::TrackStarted {
            track_id: track_native_id.to_owned(),
            batch_id,
        });
        Some(format!("trackStarted ({track_native_id})"))
    }

    /// Sends `TrackFinished` feedback with actual listened duration.
    pub fn notify_track_finished(
        &mut self,
        track_native_id: &str,
        total_played: Duration,
    ) -> Option<String> {
        let batch_id = self.batch_id_for(track_native_id)?;
        self.send_event(WaveFeedbackKind::TrackFinished {
            track_id: track_native_id.to_owned(),
            batch_id,
            total_played,
        });
        Some(format!(
            "trackFinished ({track_native_id}, {}s)",
            total_played.as_secs()
        ))
    }

    /// Sends `Skip` feedback with actual listened duration prior to skipping.
    pub fn notify_skip(
        &mut self,
        track_native_id: &str,
        total_played: Duration,
    ) -> Option<String> {
        let batch_id = self.batch_id_for(track_native_id)?;
        self.send_event(WaveFeedbackKind::Skip {
            track_id: track_native_id.to_owned(),
            batch_id,
            total_played,
        });
        Some(format!(
            "skip ({track_native_id}, {}s)",
            total_played.as_secs()
        ))
    }

    /// Sends `Like` feedback for a wave track.
    pub fn notify_like(&mut self, track_native_id: &str) -> Option<String> {
        let batch_id = self.batch_id_for(track_native_id)?;
        self.send_event(WaveFeedbackKind::Like {
            track_id: track_native_id.to_owned(),
            batch_id,
        });
        Some(format!("like ({track_native_id})"))
    }

    /// Sends `Dislike` feedback for a wave track.
    pub fn notify_dislike(&mut self, track_native_id: &str) -> Option<String> {
        let batch_id = self.batch_id_for(track_native_id)?;
        self.send_event(WaveFeedbackKind::Dislike {
            track_id: track_native_id.to_owned(),
            batch_id,
        });
        Some(format!("dislike ({track_native_id})"))
    }

    fn batch_id_for(&self, track_native_id: &str) -> Option<String> {
        self.active_session.as_ref()?;
        self.track_batches
            .get(track_native_id)
            .cloned()
            .or_else(|| self.current_batch_id.clone())
    }

    fn send_event(&self, kind: WaveFeedbackKind) {
        let Some(session) = self.active_session.clone() else {
            return;
        };
        let event = WaveFeedbackEvent {
            timestamp: Utc::now(),
            from: self.client_from.clone(),
            kind,
        };
        self.feedback.enqueue(session, event);
    }

    fn ingest_batch(&mut self, batch: &WaveBatch) -> Vec<UnifiedTrack> {
        self.current_batch_id = Some(batch.batch_id.clone());
        let mut tracks = Vec::with_capacity(batch.tracks.len());
        for item in &batch.tracks {
            let native_id = item.track.native_id().to_owned();
            self.track_batches
                .insert(native_id.clone(), batch.batch_id.clone());
            self.recent_queue.push_back(native_id);
            while self.recent_queue.len() > 50 {
                let _ = self.recent_queue.pop_front();
            }
            tracks.push(item.track.clone());
        }
        tracks
    }
}

/// Human-readable Russian vibe summary describing active wave tuning.
#[must_use]
pub fn format_wave_vibe_summary(settings: &WaveSettings) -> String {
    let mut parts = Vec::new();
    if let Some(div) = &settings.diversity {
        let label = match div.as_str() {
            "favorite" => "Любимое",
            "discover" => "Открытия",
            "popular" => "Популярное",
            _ => "Баланс",
        };
        parts.push(label);
    }
    if let Some(mood) = &settings.mood_energy {
        let label = match mood.as_str() {
            "active" => "Бодрое",
            "calm" => "Спокойное",
            "sad" => "Грустное",
            "happy" => "Радостное",
            _ => "Любое настроение",
        };
        parts.push(label);
    }
    if let Some(lang) = &settings.language {
        let label = match lang.as_str() {
            "russian" => "На русском",
            "not-russian" => "Иностранное",
            "without-words" => "Без слов",
            _ => "Любой язык",
        };
        parts.push(label);
    }
    if parts.is_empty() {
        "Подстраивается под ваш вкус в реальном времени".to_owned()
    } else {
        parts.join(" · ")
    }
}
