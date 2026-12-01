//! HLS (`.m3u8`) streaming decoder with `#EXT-X-MAP` init segment caching, `#EXTINF` seek map,
//! segment prefetching via [`ChunkStore`], DRM rejection, and `403`/`410` / `expires_at` manifest
//! re-resolution continuing from the exact segment index (architecture section 10.4).

use std::io::Cursor;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use bytes::Bytes;
use chrono::{DateTime, Utc};
use dore_domain::{
    ContainerHint, ProviderError, ResolvedStream, StreamSource, TrackUri, UnavailableReason,
};
use dore_net::{NetClient, NetRequest, TimeoutKind};
use http::HeaderValue;
use http::header::RANGE;
use m3u8_rs::KeyMethod;
use tokio::runtime::Handle;
use url::Url;

use crate::chunk_store::ChunkStore;
use crate::decoder::{AudioDecoderSession, AudioError, DecodedStreamInfo};
use crate::fetcher::{StreamReResolver, StreamRuntimeHooks, is_transient_stream_error};

/// Reserved chunk index inside [`ChunkStore`] for caching an HLS stream's `#EXT-X-MAP` init segment.
const HLS_INIT_MAP_CHUNK_INDEX: u64 = u64::MAX;

/// Proactive manifest re-resolution safety margin before `expires_at`.
const HLS_EXPIRY_MARGIN: Duration = Duration::from_secs(30);

/// Optional byte range (`#EXT-X-BYTERANGE` / `BYTERANGE="length@offset"`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HlsByteRange {
    /// Slice length in bytes.
    pub length: u64,
    /// Optional byte offset from resource start.
    pub offset: Option<u64>,
}

/// `#EXT-X-MAP` initialization segment descriptor (for fMP4 `.m4s` streams).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HlsInitMap {
    /// Absolute URL of the init segment.
    pub url: String,
    /// Optional byte-range slice.
    pub byte_range: Option<HlsByteRange>,
}

/// Single timed media segment inside a parsed HLS media playlist.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HlsSegment {
    /// Zero-based index in the playlist.
    pub index: usize,
    /// Resolved absolute URL.
    pub url: String,
    /// Cumulative start timestamp computed from preceding `#EXTINF` tags.
    pub start_offset: Duration,
    /// Segment duration from `#EXTINF`.
    pub duration: Duration,
    /// Optional byte-range slice.
    pub byte_range: Option<HlsByteRange>,
    /// Active `#EXT-X-MAP` init header required before decoding this segment.
    pub init_map: Option<HlsInitMap>,
}

/// Parsed HLS media playlist ready for streaming and `#EXTINF` random seeking.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HlsManifest {
    /// Primary `#EXT-X-MAP` init header, if present.
    pub primary_init_map: Option<HlsInitMap>,
    /// Ordered timed segments.
    pub segments: Vec<HlsSegment>,
    /// Total duration across all `#EXTINF` tags.
    pub total_duration: Duration,
    /// Detected segment container format.
    pub container: ContainerHint,
}

impl HlsManifest {
    /// Finds the segment covering `target_position` (or the final segment if past the end).
    #[must_use]
    pub fn segment_for_position(&self, target_position: Duration) -> Option<&HlsSegment> {
        if self.segments.is_empty() {
            return None;
        }
        self.segments
            .iter()
            .find(|seg| target_position < seg.start_offset.saturating_add(seg.duration))
            .or_else(|| self.segments.last())
    }
}

/// Parses an HLS `.m3u8` media playlist, resolving relative URLs, extracting `#EXT-X-MAP`,
/// and rejecting any `#EXT-X-KEY` encrypted/DRM playlists.
pub fn parse_hls_playlist(
    m3u8_text: &str,
    manifest_url: &str,
    fallback_container: ContainerHint,
) -> Result<HlsManifest, ProviderError> {
    let (_, playlist) = m3u8_rs::parse_media_playlist(m3u8_text.as_bytes()).map_err(|err| {
        ProviderError::ApiChanged(format!("ошибка разбора HLS-манифеста m3u8: {err}"))
    })?;

    let base_url = Url::parse(manifest_url).ok();
    let mut active_map: Option<HlsInitMap> = None;
    let mut primary_init_map: Option<HlsInitMap> = None;
    let mut cumulative = Duration::ZERO;
    let mut segments = Vec::with_capacity(playlist.segments.len());

    for (index, seg) in playlist.segments.iter().enumerate() {
        if let Some(key) = &seg.key
            && !matches!(key.method, KeyMethod::None)
        {
            return Err(ProviderError::Unavailable(UnavailableReason::DrmProtected));
        }

        if let Some(map_tag) = &seg.map {
            let init = HlsInitMap {
                url: resolve_url(base_url.as_ref(), &map_tag.uri),
                byte_range: map_tag.byte_range.as_ref().map(|br| HlsByteRange {
                    length: br.length,
                    offset: br.offset,
                }),
            };
            if primary_init_map.is_none() {
                primary_init_map = Some(init.clone());
            }
            active_map = Some(init);
        }

        let dur_secs = f64::from(seg.duration).max(0.0);
        let duration = if dur_secs.is_finite() {
            Duration::from_secs_f64(dur_secs)
        } else {
            Duration::ZERO
        };

        segments.push(HlsSegment {
            index,
            url: resolve_url(base_url.as_ref(), &seg.uri),
            start_offset: cumulative,
            duration,
            byte_range: seg.byte_range.as_ref().map(|br| HlsByteRange {
                length: br.length,
                offset: br.offset,
            }),
            init_map: active_map.clone(),
        });

        cumulative = cumulative.saturating_add(duration);
    }

    if segments.is_empty() {
        return Err(ProviderError::ApiChanged(
            "HLS-манифест не содержит сегментов".to_owned(),
        ));
    }

    let container = infer_container(
        primary_init_map.as_ref(),
        segments.first().map(|s| s.url.as_str()),
        fallback_container,
    );

    Ok(HlsManifest {
        primary_init_map,
        segments,
        total_duration: cumulative,
        container,
    })
}

/// Stateful HLS segment decoder handling `#EXT-X-MAP` init injection, segment caching/prefetching,
/// `#EXTINF` random seeking, and mid-stream manifest re-resolution on `403`/`410` or `expires_at`.
pub struct HlsAudioStream {
    net: NetClient,
    runtime: Handle,
    store: ChunkStore,
    track_uri: TrackUri,
    stream_key: String,
    re_resolver: Arc<dyn StreamReResolver>,
    fallback_container: ContainerHint,
    manifest_url: String,
    expires_at: Option<DateTime<Utc>>,
    manifest: HlsManifest,
    cached_init_bytes: Option<Bytes>,
    current_segment_index: usize,
    active_decoder: Option<AudioDecoderSession>,
    pending_skip_frames: usize,
    info: DecodedStreamInfo,
    buffering: Arc<AtomicBool>,
    hooks: StreamRuntimeHooks,
    re_resolve_count: Arc<AtomicU64>,
    closed: bool,
}

impl HlsAudioStream {
    /// Opens an HLS stream with default runtime hooks.
    pub fn open(
        net: NetClient,
        runtime: Handle,
        store: ChunkStore,
        track_uri: TrackUri,
        resolved: ResolvedStream,
        re_resolver: Arc<dyn StreamReResolver>,
    ) -> Result<Self, AudioError> {
        Self::open_with_hooks(
            net,
            runtime,
            store,
            track_uri,
            resolved,
            re_resolver,
            StreamRuntimeHooks::default(),
        )
    }

    /// Opens an HLS stream, downloads & parses the `.m3u8` manifest, caches any `#EXT-X-MAP`
    /// init segment, and opens segment 0 to probe codec & PCM parameters.
    pub fn open_with_hooks(
        net: NetClient,
        runtime: Handle,
        store: ChunkStore,
        track_uri: TrackUri,
        resolved: ResolvedStream,
        re_resolver: Arc<dyn StreamReResolver>,
        hooks: StreamRuntimeHooks,
    ) -> Result<Self, AudioError> {
        let (manifest_url, fallback_container) = match &resolved.source {
            StreamSource::Hls {
                manifest_url,
                container,
            } => (manifest_url.clone(), *container),
            StreamSource::Progressive { .. } => {
                return Err(AudioError::ProbeFailed(
                    "HlsAudioStream получил Progressive-поток вместо HLS".to_owned(),
                ));
            }
        };

        let stream_key = format!(
            "hls|{}|{:?}|{:?}",
            track_uri, resolved.codec, resolved.bitrate_kbps
        );
        let buffering = Arc::new(AtomicBool::new(false));
        let re_resolve_count = Arc::new(AtomicU64::new(0));

        let manifest = fetch_and_parse_manifest(
            &net,
            &runtime,
            &track_uri,
            &manifest_url,
            fallback_container,
            &re_resolver,
            &re_resolve_count,
            &hooks,
        )?;

        let mut hls = Self {
            net,
            runtime,
            store,
            track_uri,
            stream_key,
            re_resolver,
            fallback_container,
            manifest_url,
            expires_at: resolved.expires_at,
            manifest,
            cached_init_bytes: None,
            current_segment_index: 0,
            active_decoder: None,
            pending_skip_frames: 0,
            info: DecodedStreamInfo {
                format_name: "hls".to_owned(),
                decoder_name: "unknown".to_owned(),
                sample_rate: 44_100,
                channels: 2,
                duration: None,
            },
            buffering,
            hooks,
            re_resolve_count,
            closed: false,
        };

        // Cache `#EXT-X-MAP` init segment once if present
        if let Some(init_map) = hls.manifest.primary_init_map.clone() {
            let init_bytes = hls.load_init_map_bytes(&init_map)?;
            hls.cached_init_bytes = Some(init_bytes);
        }

        // Open segment 0 to discover exact decoder sample rate and channel count
        hls.open_segment(0)?;
        if let Some(dec) = &hls.active_decoder {
            let mut info = dec.info().clone();
            info.duration = Some(hls.manifest.total_duration);
            hls.info = info;
        }
        hls.prefetch_ahead(1);

        Ok(hls)
    }

    /// Returns probed format/decoder metadata and total `#EXTINF` duration.
    #[must_use]
    pub fn info(&self) -> &DecodedStreamInfo {
        &self.info
    }

    /// Total duration computed from the HLS `#EXTINF` map.
    #[must_use]
    pub const fn total_duration(&self) -> Duration {
        self.manifest.total_duration
    }

    /// Approximate fraction (`0.0..=1.0`) of HLS segments cached in [`ChunkStore`].
    #[must_use]
    pub fn buffered_ratio(&self) -> f32 {
        let total = self.manifest.segments.len();
        if total == 0 {
            return 0.0;
        }
        let mut cached = 0usize;
        for idx in 0..total {
            if self.store.has_chunk(&self.stream_key, idx as u64) {
                cached = cached.saturating_add(1);
            }
        }
        ((cached as f32) / (total as f32)).clamp(0.0, 1.0)
    }

    /// Returns `true` while downloading an uncached HLS segment.
    #[must_use]
    pub fn is_buffering(&self) -> bool {
        self.buffering.load(Ordering::Acquire)
    }

    /// Number of mid-stream manifest re-resolutions performed.
    #[must_use]
    pub fn re_resolve_count(&self) -> u64 {
        self.re_resolve_count.load(Ordering::Acquire)
    }

    /// Seeks directly to `target` using the `#EXTINF` cumulative timestamp map, prepending the
    /// cached `#EXT-X-MAP` init segment before the target segment and skipping the intra-segment offset.
    pub fn seek(&mut self, target: Duration) -> Result<Duration, AudioError> {
        let clamped = target.min(self.manifest.total_duration);
        let seg = self
            .manifest
            .segment_for_position(clamped)
            .cloned()
            .ok_or_else(|| AudioError::SeekFailed("HLS-манифест пуст".to_owned()))?;

        let intra_delta = clamped.saturating_sub(seg.start_offset);
        self.open_segment(seg.index)?;
        self.prefetch_ahead(seg.index.saturating_add(1));

        // Compute frames to trim from the start of the opened segment for accurate intra-segment seek
        let rate = self.info.sample_rate.max(8_000);
        let skip_frames = ((intra_delta.as_secs_f64()) * f64::from(rate)).round() as usize;
        self.pending_skip_frames = skip_frames;

        Ok(clamped)
    }

    /// Decodes the next interleaved `f32` PCM chunk across seamless HLS segment boundaries.
    pub fn next_pcm_f32(&mut self, out: &mut Vec<f32>) -> Result<bool, AudioError> {
        out.clear();
        if self.closed {
            return Ok(false);
        }

        loop {
            if self.active_decoder.is_none() {
                if self.current_segment_index >= self.manifest.segments.len() {
                    return Ok(false);
                }
                self.open_segment(self.current_segment_index)?;
                self.prefetch_ahead(self.current_segment_index.saturating_add(1));
            }

            let Some(dec) = &mut self.active_decoder else {
                return Ok(false);
            };

            if dec.next_pcm_f32(out)? {
                self.info.sample_rate = dec.info().sample_rate;
                self.info.channels = dec.info().channels;

                if self.pending_skip_frames > 0 {
                    let ch = self.info.channels.max(1);
                    let frames_here = out.len() / ch;
                    if frames_here <= self.pending_skip_frames {
                        self.pending_skip_frames =
                            self.pending_skip_frames.saturating_sub(frames_here);
                        out.clear();
                        continue;
                    }
                    let drop_samples = self.pending_skip_frames.saturating_mul(ch);
                    out.drain(..drop_samples);
                    self.pending_skip_frames = 0;
                }

                if out.is_empty() {
                    continue;
                }
                return Ok(true);
            }

            // Current segment reached EOF; seamlessly advance to next segment!
            self.active_decoder = None;
            self.pending_skip_frames = 0;
            self.current_segment_index = self.current_segment_index.saturating_add(1);
            if self.current_segment_index >= self.manifest.segments.len() {
                return Ok(false);
            }
        }
    }

    /// Marks the HLS stream closed.
    pub fn close(&mut self) {
        self.closed = true;
        self.set_buffering(false);
        self.active_decoder = None;
    }

    /// Replaces the active HTTP client (e.g. after live proxy reconfiguration).
    pub fn update_net(&mut self, net: NetClient) {
        self.net = net;
    }

    fn set_buffering(&self, waiting: bool) {
        let prev = self.buffering.swap(waiting, Ordering::AcqRel);
        if prev != waiting
            && let Some(cb) = &self.hooks.on_buffering
        {
            cb(waiting);
        }
    }

    fn is_aborted(&self) -> bool {
        self.closed || self.hooks.should_abort.as_ref().is_some_and(|cb| cb())
    }

    fn load_init_map_bytes(&mut self, init_map: &HlsInitMap) -> Result<Bytes, AudioError> {
        if let Some(hit) = self
            .store
            .get_chunk(&self.stream_key, HLS_INIT_MAP_CHUNK_INDEX)
        {
            return Ok(hit);
        }

        self.set_buffering(true);
        let bytes = self.fetch_url_with_manifest_refresh(&init_map.url, init_map.byte_range, None);
        self.set_buffering(false);
        let data = bytes?;
        self.store.put_chunk(
            &self.stream_key,
            HLS_INIT_MAP_CHUNK_INDEX,
            data.clone(),
            false,
        );
        Ok(data)
    }

    fn open_segment(&mut self, index: usize) -> Result<(), AudioError> {
        let seg = self
            .manifest
            .segments
            .get(index)
            .cloned()
            .ok_or_else(|| AudioError::Io("индекс HLS-сегмента вне диапазона".to_owned()))?;

        let seg_bytes = if let Some(hit) = self.store.get_chunk(&self.stream_key, index as u64) {
            hit
        } else {
            self.set_buffering(true);
            let fetched =
                self.fetch_url_with_manifest_refresh(&seg.url, seg.byte_range, Some(index));
            self.set_buffering(false);
            let data = fetched?;
            self.store
                .put_chunk(&self.stream_key, index as u64, data.clone(), false);
            data
        };

        // If this segment requires `#EXT-X-MAP` (fMP4), prepend cached init segment bytes!
        let combined: Vec<u8> = if let Some(init_spec) = &seg.init_map {
            let init_bytes = if let Some(cached) = &self.cached_init_bytes {
                cached.clone()
            } else {
                let loaded = self.load_init_map_bytes(init_spec)?;
                self.cached_init_bytes = Some(loaded.clone());
                loaded
            };
            let mut buf = Vec::with_capacity(init_bytes.len().saturating_add(seg_bytes.len()));
            buf.extend_from_slice(&init_bytes);
            buf.extend_from_slice(&seg_bytes);
            buf
        } else {
            seg_bytes.to_vec()
        };

        let container = if seg.init_map.is_some() {
            ContainerHint::Mp4
        } else {
            self.manifest.container
        };

        let session =
            AudioDecoderSession::open(Box::new(Cursor::new(combined)), Some(container), None)?;
        self.current_segment_index = index;
        self.active_decoder = Some(session);
        Ok(())
    }

    fn fetch_url_with_manifest_refresh(
        &mut self,
        initial_url: &str,
        byte_range: Option<HlsByteRange>,
        segment_index: Option<usize>,
    ) -> Result<Bytes, AudioError> {
        // Proactive manifest refresh when `expires_at` is near
        let expired_soon = self.expires_at.is_some_and(|exp| {
            let threshold = chrono::Duration::from_std(HLS_EXPIRY_MARGIN)
                .ok()
                .and_then(|m| Utc::now().checked_add_signed(m))
                .unwrap_or_else(Utc::now);
            exp <= threshold
        });

        let mut target_url = initial_url.to_owned();
        if expired_soon && self.refresh_manifest().is_ok() {
            target_url = self.lookup_refreshed_url(segment_index, &target_url);
        }

        let deadline = Instant::now() + self.hooks.chunk_wait_timeout;
        let mut refreshed_for_expiry = false;
        let mut transient_attempts = 0u32;

        loop {
            if self.is_aborted() {
                return Err(AudioError::Io("загрузка HLS-сегмента отменена".to_owned()));
            }

            let req = build_hls_request(self.track_uri.provider(), &target_url, byte_range);
            match self.runtime.block_on(self.net.send_bytes(req)) {
                Ok(resp) => return Ok(resp.body),
                Err(ProviderError::StreamExpired) if !refreshed_for_expiry => {
                    refreshed_for_expiry = true;
                    tracing::info!(
                        track = %self.track_uri,
                        segment_index = ?segment_index,
                        "HLS segment returned 403/410; re-resolving manifest and continuing"
                    );
                    if let Err(refresh_err) = self.refresh_manifest() {
                        if Instant::now() >= deadline {
                            return Err(refresh_err);
                        }
                        refreshed_for_expiry = false;
                        self.sleep_backoff_interruptible(&mut transient_attempts, deadline);
                    } else {
                        target_url = self.lookup_refreshed_url(segment_index, &target_url);
                    }
                }
                Err(err) if is_transient_stream_error(&err) && Instant::now() < deadline => {
                    tracing::warn!(
                        track = %self.track_uri,
                        segment_index = ?segment_index,
                        error = %err,
                        "transient HLS segment fetch failure; retrying until network recovers"
                    );
                    self.sleep_backoff_interruptible(&mut transient_attempts, deadline);
                }
                Err(err) => {
                    return Err(AudioError::Io(format!(
                        "ошибка загрузки HLS-сегмента: {err}"
                    )));
                }
            }
        }
    }

    fn sleep_backoff_interruptible(&self, attempts: &mut u32, deadline: Instant) {
        let shift = (*attempts).min(3);
        *attempts = attempts.saturating_add(1);
        let backoff = Duration::from_millis(400)
            .saturating_mul(1u32 << shift)
            .min(Duration::from_secs(3));
        let wake_at = (Instant::now() + backoff).min(deadline);
        while Instant::now() < wake_at {
            if self.is_aborted() {
                return;
            }
            let step = wake_at
                .saturating_duration_since(Instant::now())
                .min(Duration::from_millis(50));
            std::thread::sleep(step);
        }
    }

    fn lookup_refreshed_url(&self, segment_index: Option<usize>, fallback: &str) -> String {
        if let Some(idx) = segment_index {
            self.manifest
                .segments
                .get(idx)
                .map_or_else(|| fallback.to_owned(), |s| s.url.clone())
        } else {
            self.manifest
                .primary_init_map
                .as_ref()
                .map_or_else(|| fallback.to_owned(), |m| m.url.clone())
        }
    }

    fn refresh_manifest(&mut self) -> Result<(), AudioError> {
        let fresh = self
            .runtime
            .block_on(self.re_resolver.re_resolve(&self.track_uri))
            .map_err(|err| AudioError::Io(format!("не удалось перерезолвить HLS-поток: {err}")))?;

        let StreamSource::Hls {
            manifest_url,
            container,
        } = fresh.source
        else {
            return Err(AudioError::Io(
                "перерезолв HLS вернул не-HLS источник".to_owned(),
            ));
        };

        let resp = self
            .runtime
            .block_on(
                self.net.send_bytes(
                    NetRequest::get(self.track_uri.provider(), &manifest_url)
                        .timeout_kind(TimeoutKind::StreamChunk)
                        .bypass_circuit_breaker(),
                ),
            )
            .map_err(|err| AudioError::Io(format!("ошибка загрузки HLS-манифеста: {err}")))?;
        let text = String::from_utf8_lossy(&resp.body);
        let parsed = parse_hls_playlist(&text, &manifest_url, container)
            .map_err(|err| AudioError::Io(err.to_string()))?;

        self.manifest_url = manifest_url;
        self.fallback_container = container;
        self.expires_at = fresh.expires_at;
        self.manifest = parsed;
        self.re_resolve_count.fetch_add(1, Ordering::AcqRel);
        Ok(())
    }

    /// Asynchronously prefetches the next 2 uncached HLS segments into [`ChunkStore`].
    fn prefetch_ahead(&self, start_idx: usize) {
        for idx in start_idx..start_idx.saturating_add(2) {
            let Some(seg) = self.manifest.segments.get(idx).cloned() else {
                break;
            };
            if self.store.has_chunk(&self.stream_key, idx as u64) {
                continue;
            }
            let net = self.net.clone();
            let store = self.store.clone();
            let key = self.stream_key.clone();
            let provider = self.track_uri.provider();
            self.runtime.spawn(async move {
                let req = build_hls_request(provider, &seg.url, seg.byte_range);
                if let Ok(resp) = net.send_bytes(req).await {
                    store.put_chunk(&key, idx as u64, resp.body, false);
                }
            });
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn fetch_and_parse_manifest(
    net: &NetClient,
    runtime: &Handle,
    track_uri: &TrackUri,
    initial_url: &str,
    fallback_container: ContainerHint,
    re_resolver: &Arc<dyn StreamReResolver>,
    re_resolve_count: &Arc<AtomicU64>,
    hooks: &StreamRuntimeHooks,
) -> Result<HlsManifest, AudioError> {
    let mut url = initial_url.to_owned();
    let mut container = fallback_container;
    let mut re_resolved = false;
    let max_transient_attempts = 3u32;

    for attempt in 0..max_transient_attempts {
        if hooks.should_abort.as_ref().is_some_and(|cb| cb()) {
            return Err(AudioError::Io("загрузка HLS-манифеста отменена".to_owned()));
        }

        let req = NetRequest::get(track_uri.provider(), &url)
            .timeout_kind(TimeoutKind::StreamChunk)
            .bypass_circuit_breaker();
        match runtime.block_on(net.send_bytes(req)) {
            Ok(resp) => {
                let text = String::from_utf8_lossy(&resp.body);
                return parse_hls_playlist(&text, &url, container)
                    .map_err(|err| AudioError::ProbeFailed(err.to_string()));
            }
            Err(ProviderError::StreamExpired) if !re_resolved => {
                re_resolved = true;
                let fresh = runtime
                    .block_on(re_resolver.re_resolve(track_uri))
                    .map_err(|err| AudioError::Io(err.to_string()))?;
                if let StreamSource::Hls {
                    manifest_url,
                    container: c,
                } = fresh.source
                {
                    url = manifest_url;
                    container = c;
                    re_resolve_count.fetch_add(1, Ordering::AcqRel);
                    continue;
                }
                return Err(AudioError::Io("перерезолв вернул не-HLS поток".to_owned()));
            }
            Err(err) if is_transient_stream_error(&err) && attempt + 1 < max_transient_attempts => {
                let backoff = Duration::from_millis(300).saturating_mul(1u32 << attempt);
                let wake_at = Instant::now() + backoff;
                while Instant::now() < wake_at {
                    if hooks.should_abort.as_ref().is_some_and(|cb| cb()) {
                        return Err(AudioError::Io("загрузка HLS-манифеста отменена".to_owned()));
                    }
                    let step = wake_at
                        .saturating_duration_since(Instant::now())
                        .min(Duration::from_millis(50));
                    std::thread::sleep(step);
                }
            }
            Err(err) => {
                return Err(AudioError::Io(format!(
                    "ошибка загрузки HLS-манифеста: {err}"
                )));
            }
        }
    }

    Err(AudioError::Io(
        "не удалось загрузить HLS-манифест".to_owned(),
    ))
}

fn build_hls_request(
    provider: dore_domain::ProviderKind,
    url: &str,
    byte_range: Option<HlsByteRange>,
) -> NetRequest {
    let mut req = NetRequest::get(provider, url)
        .timeout_kind(TimeoutKind::StreamChunk)
        .bypass_circuit_breaker();
    if let Some(br) = byte_range {
        let start = br.offset.unwrap_or(0);
        let end = start.saturating_add(br.length).saturating_sub(1);
        if let Ok(val) = HeaderValue::from_str(&format!("bytes={start}-{end}")) {
            req = req.header(RANGE, val);
        }
    }
    req
}

fn resolve_url(base: Option<&Url>, raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.starts_with("https://") || trimmed.starts_with("http://") {
        return trimmed.to_owned();
    }
    base.and_then(|b| b.join(trimmed).ok())
        .map_or_else(|| trimmed.to_owned(), Into::into)
}

fn infer_container(
    init_map: Option<&HlsInitMap>,
    first_seg_url: Option<&str>,
    fallback: ContainerHint,
) -> ContainerHint {
    if init_map.is_some() {
        return ContainerHint::Mp4;
    }
    if let Some(url) = first_seg_url {
        let path = url.split('?').next().unwrap_or(url).to_ascii_lowercase();
        if path.ends_with(".m4s") || path.ends_with(".mp4") || path.ends_with(".m4a") {
            return ContainerHint::Mp4;
        }
        if path.ends_with(".aac") {
            return ContainerHint::Adts;
        }
        if path.ends_with(".mp3") {
            return ContainerHint::Mp3;
        }
        if path.ends_with(".opus") || path.ends_with(".ogg") {
            return ContainerHint::Ogg;
        }
    }
    fallback
}
