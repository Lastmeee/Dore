//! `StreamResolver`: quality fallback chain (`Lossless -> High -> Economy`), Yandex Plus gating,
//! TTL resolved-stream cache, and [`StreamReResolver`] implementation for mid-playback `403`/`410`
//! and `expires_at` recovery (architecture sections 10.2 & 10.3).

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock};
use std::time::Duration;

use async_trait::async_trait;
use chrono::Utc;
use dore_audio::StreamReResolver;
use dore_domain::{
    AudioCodec, MusicProvider, ProviderError, ProviderKind, QualityPreference, ResolvedStream,
    TrackUri, UnavailableReason,
};

/// Safety margin subtracted from `expires_at` when serving a cached stream URL (`45s`).
const CACHE_EXPIRY_SAFETY_MARGIN: Duration = Duration::from_secs(45);

/// Maximum cached stream entries kept in RAM.
const MAX_CACHED_STREAMS: usize = 64;

/// Resolves canonical [`TrackUri`]s into playable [`ResolvedStream`]s with automatic quality
/// fallback and TTL caching.
pub struct StreamResolver {
    yandex: RwLock<Option<Arc<dyn MusicProvider>>>,
    soundcloud: RwLock<Option<Arc<dyn MusicProvider>>>,
    quality: RwLock<QualityPreference>,
    yandex_has_plus: AtomicBool,
    cache: RwLock<HashMap<(TrackUri, QualityPreference), ResolvedStream>>,
}

impl StreamResolver {
    /// Creates a new [`StreamResolver`] with optional Yandex and SoundCloud providers.
    #[must_use]
    pub fn new(
        yandex: Option<Arc<dyn MusicProvider>>,
        soundcloud: Option<Arc<dyn MusicProvider>>,
        initial_quality: QualityPreference,
    ) -> Self {
        Self {
            yandex: RwLock::new(yandex),
            soundcloud: RwLock::new(soundcloud),
            quality: RwLock::new(initial_quality),
            yandex_has_plus: AtomicBool::new(true),
            cache: RwLock::new(HashMap::new()),
        }
    }

    /// Replaces the underlying provider trait objects (e.g. after proxy reconfiguration).
    pub fn replace_providers(
        &self,
        yandex: Option<Arc<dyn MusicProvider>>,
        soundcloud: Option<Arc<dyn MusicProvider>>,
    ) {
        if let Ok(mut g) = self.yandex.write() {
            *g = yandex;
        }
        if let Ok(mut g) = self.soundcloud.write() {
            *g = soundcloud;
        }
        self.clear_cache();
    }

    /// Updates the user's preferred streaming quality.
    pub fn set_quality(&self, quality: QualityPreference) {
        if let Ok(mut g) = self.quality.write() {
            *g = quality;
        }
    }

    /// Returns the currently configured preferred quality.
    #[must_use]
    pub fn quality(&self) -> QualityPreference {
        self.quality
            .read()
            .map_or(QualityPreference::Lossless, |g| *g)
    }

    /// Updates whether the authenticated Yandex account has an active Plus subscription.
    /// Without Plus, Yandex lossless is automatically stepped down to `High` (architecture 7.1).
    pub fn set_yandex_has_plus(&self, has_plus: bool) {
        self.yandex_has_plus.store(has_plus, Ordering::Release);
    }

    /// Removes all cached URLs for `track_uri` (e.g. after `403`/`410`).
    pub fn invalidate(&self, track_uri: &TrackUri) {
        if let Ok(mut cache) = self.cache.write() {
            cache.retain(|(uri, _), _| uri != track_uri);
        }
    }

    /// Clears the entire resolved stream cache.
    pub fn clear_cache(&self) {
        if let Ok(mut cache) = self.cache.write() {
            cache.clear();
        }
    }

    /// Resolves `track_uri` using the currently configured preferred quality and fallback ladder.
    pub async fn resolve(&self, track_uri: &TrackUri) -> Result<ResolvedStream, ProviderError> {
        let pref = self.quality();
        self.resolve_with_quality(track_uri, pref, false).await
    }

    /// Resolves `track_uri` at a stepped-down quality (used when 15s gapless preload fails at higher tier).
    pub async fn resolve_lower_quality(
        &self,
        track_uri: &TrackUri,
    ) -> Result<ResolvedStream, ProviderError> {
        let fallback_start = match self.quality() {
            QualityPreference::Lossless => QualityPreference::High,
            QualityPreference::High | QualityPreference::Economy => QualityPreference::Economy,
        };
        self.resolve_with_quality(track_uri, fallback_start, true)
            .await
    }

    /// Resolves `track_uri` starting from `requested_quality` and stepping down through fallback tiers.
    pub async fn resolve_with_quality(
        &self,
        track_uri: &TrackUri,
        requested_quality: QualityPreference,
        bypass_cache: bool,
    ) -> Result<ResolvedStream, ProviderError> {
        let provider = self
            .provider_for(track_uri.provider())
            .ok_or(ProviderError::CircuitOpen)?;

        let effective_start = if track_uri.provider() == ProviderKind::Yandex
            && !self.yandex_has_plus.load(Ordering::Acquire)
            && requested_quality == QualityPreference::Lossless
        {
            QualityPreference::High
        } else {
            requested_quality
        };

        if !bypass_cache
            && let Some(cached) = self.lookup_fresh_cache(track_uri, effective_start)
        {
            return Ok(cached);
        }

        let ladder = quality_fallback_ladder(effective_start);
        let mut last_err: Option<ProviderError> = None;

        for (idx, &tier) in ladder.iter().enumerate() {
            match provider.resolve_stream(track_uri.native_id(), tier).await {
                Ok(stream) => {
                    self.store_cache(track_uri.clone(), effective_start, stream.clone());
                    return Ok(stream);
                }
                Err(err) => {
                    let can_fallback = idx + 1 < ladder.len() && is_quality_fallback_error(&err);
                    if can_fallback {
                        tracing::info!(
                            track = %track_uri,
                            failed_quality = ?tier,
                            error = %err,
                            "quality tier unavailable; stepping down quality fallback chain"
                        );
                        last_err = Some(err);
                        continue;
                    }
                    return Err(err);
                }
            }
        }

        Err(last_err.unwrap_or(ProviderError::Unavailable(UnavailableReason::Removed)))
    }

    fn provider_for(&self, kind: ProviderKind) -> Option<Arc<dyn MusicProvider>> {
        match kind {
            ProviderKind::Yandex => self.yandex.read().ok().and_then(|g| g.clone()),
            ProviderKind::SoundCloud => self.soundcloud.read().ok().and_then(|g| g.clone()),
            ProviderKind::Local => None,
        }
    }

    fn lookup_fresh_cache(
        &self,
        track_uri: &TrackUri,
        quality: QualityPreference,
    ) -> Option<ResolvedStream> {
        let cache = self.cache.read().ok()?;
        let entry = cache.get(&(track_uri.clone(), quality))?;
        if entry.is_expired_at(Utc::now(), CACHE_EXPIRY_SAFETY_MARGIN) {
            return None;
        }
        Some(entry.clone())
    }

    fn store_cache(
        &self,
        track_uri: TrackUri,
        quality: QualityPreference,
        stream: ResolvedStream,
    ) {
        if let Ok(mut cache) = self.cache.write() {
            if cache.len() >= MAX_CACHED_STREAMS {
                // Evict expired entries first, or clear oldest half
                let now = Utc::now();
                cache.retain(|_, v| !v.is_expired_at(now, CACHE_EXPIRY_SAFETY_MARGIN));
                if cache.len() >= MAX_CACHED_STREAMS {
                    cache.clear();
                }
            }
            cache.insert((track_uri, quality), stream);
        }
    }
}

#[async_trait]
impl StreamReResolver for StreamResolver {
    async fn re_resolve(&self, track_uri: &TrackUri) -> Result<ResolvedStream, ProviderError> {
        self.invalidate(track_uri);
        self.resolve_with_quality(track_uri, self.quality(), true)
            .await
    }
}

/// Returns the ordered quality fallback ladder starting at `start`.
#[must_use]
pub const fn quality_fallback_ladder(start: QualityPreference) -> &'static [QualityPreference] {
    match start {
        QualityPreference::Lossless => &[
            QualityPreference::Lossless,
            QualityPreference::High,
            QualityPreference::Economy,
        ],
        QualityPreference::High => &[QualityPreference::High, QualityPreference::Economy],
        QualityPreference::Economy => &[QualityPreference::Economy],
    }
}

fn is_quality_fallback_error(err: &ProviderError) -> bool {
    matches!(
        err,
        ProviderError::Unavailable(UnavailableReason::SubscriptionRequired)
            | ProviderError::NotFound
            | ProviderError::ApiChanged(_)
            | ProviderError::ServerError { .. }
    )
}

/// Formats a compact human-readable codec badge label for `PlayerBar` (`"FLAC · Lossless"` etc.).
#[must_use]
pub fn format_codec_label(stream: &ResolvedStream) -> String {
    let codec = match stream.codec {
        AudioCodec::Flac => "FLAC",
        AudioCodec::AacLc => "AAC",
        AudioCodec::Mp3 => "MP3",
        AudioCodec::Opus => "Opus",
        AudioCodec::Vorbis => "Vorbis",
    };
    match (stream.codec, stream.bitrate_kbps) {
        (AudioCodec::Flac, _) => "FLAC · Lossless".to_owned(),
        (_, Some(kbps)) => format!("{codec} · {kbps} kbps"),
        (_, None) => codec.to_owned(),
    }
}
