//! Progressive HTTP Range stream fetcher backed by [`ChunkStore`], prioritized prefetch window,
//! out-of-window seek cancellation, transparent `403`/`410` & `expires_at` re-resolution,
//! and on-the-fly AES-128-CTR decryption on read (architecture sections 10.2 & 10.3).

use std::io::{self, Read, Seek, SeekFrom};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, RwLock};
use std::time::Duration;

use async_trait::async_trait;
use bytes::Bytes;
use chrono::{DateTime, Utc};
use dore_domain::{
    ContainerHint, ProviderError, ProviderKind, ResolvedStream, StreamEncryption, StreamSource,
    TrackUri,
};
use dore_net::{NetClient, NetRequest, TimeoutKind};
use http::HeaderValue;
use http::header::{CONTENT_LENGTH, CONTENT_RANGE, RANGE};
use sha2::{Digest, Sha256};
use symphonia::core::io::MediaSource;
use tokio::runtime::Handle;
use tokio::sync::Notify;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use crate::chunk_store::{CHUNK_SIZE, ChunkStore};
use crate::crypto::apply_optional_decryption;
use crate::decoder::AudioError;

/// Number of `256 KiB` chunks prefetched ahead of the active decoder read offset (`1.5 MiB`).
const PREFETCH_AHEAD_CHUNKS: u64 = 6;

/// Proactive URL re-resolution safety margin before `expires_at`.
const EXPIRY_SAFETY_MARGIN: Duration = Duration::from_secs(30);

/// Default maximum time the decoder thread waits on `ChunkStore` for a single chunk before surfacing
/// an I/O timeout (`45s` allows brief Wi-Fi/internet drops to recover seamlessly without dropping the track).
pub const DEFAULT_CHUNK_WAIT_TIMEOUT: Duration = Duration::from_secs(45);

/// Maximum backoff between transient prefetch retries during an offline outage.
const MAX_TRANSIENT_RETRY_BACKOFF: Duration = Duration::from_secs(3);

/// Optional runtime callbacks wired by [`crate::AudioEngineHandle`] for immediate buffering
/// notifications, responsive cancellation during offline stalls, and configurable chunk wait timeouts.
#[derive(Clone)]
pub struct StreamRuntimeHooks {
    /// Maximum time the decoder blocks waiting for an uncached chunk/segment during an outage.
    pub chunk_wait_timeout: Duration,
    /// Invoked immediately when a blocking wait starts (`true`) or finishes (`false`).
    pub on_buffering: Option<Arc<dyn Fn(bool) + Send + Sync>>,
    /// Polled during blocking waits so track switch / stop / shutdown wakes within ≤50 ms.
    pub should_abort: Option<Arc<dyn Fn() -> bool + Send + Sync>>,
}

impl Default for StreamRuntimeHooks {
    fn default() -> Self {
        Self {
            chunk_wait_timeout: DEFAULT_CHUNK_WAIT_TIMEOUT,
            on_buffering: None,
            should_abort: None,
        }
    }
}

/// Returns `true` if `err` represents a transient/offline connectivity failure where the
/// streaming layer should keep retrying rather than permanently killing the track.
#[must_use]
pub(crate) const fn is_transient_stream_error(err: &ProviderError) -> bool {
    err.is_retryable() || matches!(err, ProviderError::CircuitOpen)
}

/// Callback trait implemented by `dore-core::StreamResolver` allowing `dore-audio` to refresh
/// expired (`403`/`410` or `expires_at`) stream URLs mid-playback without interrupting the track.
#[async_trait]
pub trait StreamReResolver: Send + Sync {
    /// Resolves a fresh [`ResolvedStream`] for `track_uri` (invalidating any stale cached URL).
    async fn re_resolve(&self, track_uri: &TrackUri) -> Result<ResolvedStream, ProviderError>;
}

/// No-op [`StreamReResolver`] for tests or local playback where URLs do not expire.
pub struct NoopReResolver;

#[async_trait]
impl StreamReResolver for NoopReResolver {
    async fn re_resolve(&self, _track_uri: &TrackUri) -> Result<ResolvedStream, ProviderError> {
        Err(ProviderError::StreamExpired)
    }
}

/// Computes a deterministic cache stream key from track URI, codec/bitrate, and optional key hash
/// (so URL rotation reuses cached encrypted chunks whenever the cipher key is unchanged).
#[must_use]
pub fn build_progressive_stream_key(track_uri: &TrackUri, stream: &ResolvedStream) -> String {
    let enc_fp = match &stream.source {
        StreamSource::Progressive {
            encryption: Some(StreamEncryption::Aes128Ctr { key, iv }),
            ..
        } => {
            let mut hasher = Sha256::new();
            hasher.update(key);
            hasher.update(iv);
            let h = hex::encode(hasher.finalize());
            h.chars().take(12).collect::<String>()
        }
        _ => "plain".to_owned(),
    };
    format!(
        "prog|{}|{:?}|{:?}|{}",
        track_uri, stream.codec, stream.bitrate_kbps, enc_fp
    )
}

#[derive(Clone)]
struct ActiveProgressiveTarget {
    url: String,
    encryption: Option<StreamEncryption>,
    expires_at: Option<DateTime<Utc>>,
    stream_key: String,
}

struct FetchControl {
    focus_offset: AtomicU64,
    seek_generation: AtomicU64,
    target_generation: AtomicU64,
    buffering: AtomicBool,
    notify: Notify,
    cancel: CancellationToken,
    net: RwLock<NetClient>,
    target: RwLock<ActiveProgressiveTarget>,
    hooks: StreamRuntimeHooks,
    re_resolve_count: AtomicU64,
}

impl FetchControl {
    fn set_buffering(&self, waiting: bool) {
        let prev = self.buffering.swap(waiting, Ordering::AcqRel);
        if prev != waiting
            && let Some(cb) = &self.hooks.on_buffering
        {
            cb(waiting);
        }
    }

    fn is_aborted(&self) -> bool {
        self.cancel.is_cancelled()
            || self
                .hooks
                .should_abort
                .as_ref()
                .is_some_and(|cb| cb())
    }

    fn current_net(&self) -> Option<NetClient> {
        self.net.read().ok().map(|g| g.clone())
    }
}

/// Handle to a running progressive stream backed by [`ChunkStore`] and background prefetch worker.
///
/// Cloning creates a fresh seekable [`MediaSource`] cursor sharing the exact same cached chunks
/// and prefetch worker (allowing instant `isomp4` post-EOF reopen with zero network traffic).
pub struct ProgressiveStreamSession {
    store: ChunkStore,
    ctrl: Arc<FetchControl>,
    container: ContainerHint,
    prefetch_task: Option<JoinHandle<()>>,
}

impl ProgressiveStreamSession {
    /// Opens a progressive HTTP Range stream with default runtime hooks.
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

    /// Opens a progressive HTTP Range stream, ensuring chunk 0 is present (from cache or network)
    /// and launching the prioritized background prefetch task.
    pub fn open_with_hooks(
        net: NetClient,
        runtime: Handle,
        store: ChunkStore,
        track_uri: TrackUri,
        resolved: ResolvedStream,
        re_resolver: Arc<dyn StreamReResolver>,
        hooks: StreamRuntimeHooks,
    ) -> Result<Self, AudioError> {
        let (url, encryption, container, content_length) = match &resolved.source {
            StreamSource::Progressive {
                url,
                encryption,
                container,
                content_length,
            } => (url.clone(), encryption.clone(), *container, *content_length),
            StreamSource::Hls { .. } => {
                return Err(AudioError::ProbeFailed(
                    "ProgressiveStreamSession получил HLS-поток вместо Progressive".to_owned(),
                ));
            }
        };

        let initial_key = build_progressive_stream_key(&track_uri, &resolved);
        store.reset_stream_flags(&initial_key);
        if let Some(len) = content_length
            && len > 0
        {
            store.set_stream_total_len(&initial_key, len);
        }

        let ctrl = Arc::new(FetchControl {
            focus_offset: AtomicU64::new(0),
            seek_generation: AtomicU64::new(0),
            target_generation: AtomicU64::new(0),
            buffering: AtomicBool::new(false),
            notify: Notify::new(),
            cancel: CancellationToken::new(),
            net: RwLock::new(net),
            target: RwLock::new(ActiveProgressiveTarget {
                url,
                encryption,
                expires_at: resolved.expires_at,
                stream_key: initial_key.clone(),
            }),
            hooks,
            re_resolve_count: AtomicU64::new(0),
        });

        // Probe / warm chunk 0 synchronously before handing to Symphonia so container headers exist immediately
        if !store.has_chunk(&initial_key, 0) || store.stream_total_len(&initial_key).is_none() {
            let probe_res = runtime.block_on(fetch_chunk_with_reresolve(
                &store,
                &track_uri,
                &ctrl,
                &re_resolver,
                0,
            ));
            if let Err(err) = probe_res {
                return Err(AudioError::Io(format!(
                    "ошибка открытия аудиопотока: {err}"
                )));
            }
        }

        // Launch background prefetch worker
        let bg_store = store.clone();
        let bg_ctrl = Arc::clone(&ctrl);
        let bg_uri = track_uri;
        let bg_resolver = re_resolver;
        let prefetch_task = runtime.spawn(async move {
            run_prefetch_loop(bg_store, bg_uri, bg_ctrl, bg_resolver).await;
        });

        Ok(Self {
            store,
            ctrl,
            container,
            prefetch_task: Some(prefetch_task),
        })
    }

    /// Replaces the active HTTP client (e.g. after proxy reconfiguration) and wakes prefetch immediately.
    pub fn update_net(&self, net: NetClient) {
        if let Ok(mut guard) = self.ctrl.net.write() {
            *guard = net;
        }
        self.ctrl.notify.notify_waiters();
    }

    /// Wakes the background prefetch worker immediately (e.g. after manual Retry / network recovery).
    pub fn wake_prefetch(&self) {
        self.ctrl.notify.notify_waiters();
    }

    /// Creates a seekable Symphonia [`MediaSource`] cursor starting at byte `0`.
    #[must_use]
    pub fn create_media_source(&self) -> ChunkedProgressiveMediaSource {
        ChunkedProgressiveMediaSource {
            store: self.store.clone(),
            ctrl: Arc::clone(&self.ctrl),
            position: 0,
        }
    }

    /// Demuxer container hint for this stream.
    #[must_use]
    pub const fn container(&self) -> ContainerHint {
        self.container
    }

    /// Current buffered fraction (`0.0..=1.0`).
    #[must_use]
    pub fn buffered_ratio(&self) -> f32 {
        let key = self.current_stream_key();
        self.store.buffered_ratio(&key)
    }

    /// Returns `true` while the decoder is actively blocked waiting for a network chunk.
    #[must_use]
    pub fn is_buffering(&self) -> bool {
        self.ctrl.buffering.load(Ordering::Acquire)
    }

    /// Number of mid-stream URL re-resolutions performed (useful for diagnostics & tests).
    #[must_use]
    pub fn re_resolve_count(&self) -> u64 {
        self.ctrl.re_resolve_count.load(Ordering::Acquire)
    }

    /// Cancels background prefetch and wakes any blocked reader immediately.
    pub fn close(&mut self) {
        self.ctrl.cancel.cancel();
        self.ctrl.notify.notify_waiters();
        let key = self.current_stream_key();
        self.store.close_stream(&key);
        if let Some(handle) = self.prefetch_task.take() {
            handle.abort();
        }
    }

    fn current_stream_key(&self) -> String {
        self.ctrl
            .target
            .read()
            .map(|t| t.stream_key.clone())
            .unwrap_or_default()
    }
}

impl Drop for ProgressiveStreamSession {
    fn drop(&mut self) {
        self.close();
    }
}

/// Seekable `symphonia::core::io::MediaSource` reading raw (possibly encrypted) chunks from
/// [`ChunkStore`] and decrypting `AES-128-CTR` on-the-fly into the decoder's buffer.
pub struct ChunkedProgressiveMediaSource {
    store: ChunkStore,
    ctrl: Arc<FetchControl>,
    position: u64,
}

impl ChunkedProgressiveMediaSource {
    fn current_target(&self) -> Option<(u64, String, Option<StreamEncryption>)> {
        let guard = self.ctrl.target.read().ok()?;
        let target_gen = self.ctrl.target_generation.load(Ordering::Acquire);
        Some((target_gen, guard.stream_key.clone(), guard.encryption.clone()))
    }
}

impl Read for ChunkedProgressiveMediaSource {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() || self.ctrl.is_aborted() {
            return Ok(0);
        }

        loop {
            let Some((gen_before, stream_key, encryption)) = self.current_target() else {
                return Ok(0);
            };

            if let Some(total) = self.store.stream_total_len(&stream_key)
                && self.position >= total
            {
                return Ok(0);
            }

            // Keep prefetch window focused on the current playback offset
            self.ctrl
                .focus_offset
                .store(self.position, Ordering::Release);
            self.ctrl.notify.notify_one();

            let chunk_idx = self.position / CHUNK_SIZE;
            let ctrl_wait = Arc::clone(&self.ctrl);
            let ctrl_abort = Arc::clone(&self.ctrl);
            let chunk_opt = self
                .store
                .wait_for_chunk_cancellable(
                    &stream_key,
                    chunk_idx,
                    self.ctrl.hooks.chunk_wait_timeout,
                    move || {
                        ctrl_abort.is_aborted()
                            || ctrl_abort.target_generation.load(Ordering::Acquire) != gen_before
                    },
                    move |waiting| {
                        ctrl_wait.set_buffering(waiting);
                    },
                )
                .map_err(io::Error::other)?;

            let Some(chunk) = chunk_opt else {
                // If woken because a URL/encryption re-resolve rotated `stream_key`, retry immediately
                // against the newly rotated target without failing or dropping a single byte!
                if !self.ctrl.is_aborted()
                    && self.ctrl.target_generation.load(Ordering::Acquire) != gen_before
                {
                    continue;
                }
                return Ok(0);
            };

            let chunk_start = chunk_idx.saturating_mul(CHUNK_SIZE);
            let in_chunk =
                usize::try_from(self.position.saturating_sub(chunk_start)).unwrap_or(usize::MAX);
            let Some(available) = chunk.get(in_chunk..) else {
                return Ok(0);
            };
            if available.is_empty() {
                return Ok(0);
            }

            let to_copy = buf.len().min(available.len());
            let (Some(dst), Some(src)) = (buf.get_mut(..to_copy), available.get(..to_copy)) else {
                return Ok(0);
            };

            dst.copy_from_slice(src);
            // Decrypt using the EXACT cipher paired with the `stream_key` from which `chunk` was read —
            // ChunkStore keeps raw encrypted bytes on disk, and key rotation never mixes old/new keys.
            apply_optional_decryption(encryption.as_ref(), self.position, dst);
            self.position = self.position.saturating_add(to_copy as u64);
            return Ok(to_copy);
        }
    }
}

impl Seek for ChunkedProgressiveMediaSource {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        let Some((_, stream_key, _)) = self.current_target() else {
            return Ok(self.position);
        };
        let total_len = self.store.stream_total_len(&stream_key).unwrap_or(u64::MAX);

        let next = match pos {
            SeekFrom::Start(offset) => offset,
            SeekFrom::End(delta) => {
                if total_len == u64::MAX {
                    return Err(io::Error::new(
                        io::ErrorKind::Unsupported,
                        "stream length unknown for SeekFrom::End",
                    ));
                }
                let target = i128::from(total_len).saturating_add(i128::from(delta));
                if target < 0 {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "seek before start of stream",
                    ));
                }
                u64::try_from(target).unwrap_or(total_len)
            }
            SeekFrom::Current(delta) => {
                let target = i128::from(self.position).saturating_add(i128::from(delta));
                if target < 0 {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "seek before start of stream",
                    ));
                }
                u64::try_from(target).unwrap_or(total_len)
            }
        };

        let clamped = next.min(total_len);
        let old_chunk = self.position / CHUNK_SIZE;
        let new_chunk = clamped / CHUNK_SIZE;
        self.position = clamped;

        if new_chunk != old_chunk {
            self.ctrl.focus_offset.store(clamped, Ordering::Release);
            self.ctrl.seek_generation.fetch_add(1, Ordering::AcqRel);
            self.ctrl.notify.notify_one();
        }

        Ok(self.position)
    }
}

impl MediaSource for ChunkedProgressiveMediaSource {
    fn is_seekable(&self) -> bool {
        true
    }

    fn byte_len(&self) -> Option<u64> {
        let (_, stream_key, _) = self.current_target()?;
        self.store.stream_total_len(&stream_key)
    }
}

async fn run_prefetch_loop(
    store: ChunkStore,
    track_uri: TrackUri,
    ctrl: Arc<FetchControl>,
    re_resolver: Arc<dyn StreamReResolver>,
) {
    let mut consecutive_errors = 0u32;

    while !ctrl.cancel.is_cancelled() {
        let stream_key = match ctrl.target.read() {
            Ok(t) => t.stream_key.clone(),
            Err(_) => break,
        };
        let total_len = store.stream_total_len(&stream_key);
        let focus = ctrl.focus_offset.load(Ordering::Acquire);
        let focus_chunk = focus / CHUNK_SIZE;
        let max_chunk = total_len.map(|t| t.saturating_sub(1) / CHUNK_SIZE);

        let window_end = focus_chunk.saturating_add(PREFETCH_AHEAD_CHUNKS);
        let mut next_missing: Option<u64> = None;
        for c in focus_chunk..=window_end {
            if let Some(mc) = max_chunk
                && c > mc
            {
                break;
            }
            if !store.has_chunk(&stream_key, c) {
                next_missing = Some(c);
                break;
            }
        }

        let Some(target_chunk) = next_missing else {
            tokio::select! {
                () = ctrl.cancel.cancelled() => break,
                () = ctrl.notify.notified() => continue,
                () = tokio::time::sleep(Duration::from_millis(500)) => continue,
            }
        };

        let gen_before = ctrl.seek_generation.load(Ordering::Acquire);

        let fetch_fut =
            fetch_chunk_with_reresolve(&store, &track_uri, &ctrl, &re_resolver, target_chunk);
        tokio::pin!(fetch_fut);

        let result = loop {
            tokio::select! {
                () = ctrl.cancel.cancelled() => return,
                res = &mut fetch_fut => break Some(res),
                () = ctrl.notify.notified() => {
                    let cur_gen = ctrl.seek_generation.load(Ordering::Acquire);
                    if cur_gen != gen_before {
                        let new_focus_chunk = ctrl.focus_offset.load(Ordering::Acquire) / CHUNK_SIZE;
                        let new_end = new_focus_chunk.saturating_add(PREFETCH_AHEAD_CHUNKS);
                        if target_chunk < new_focus_chunk || target_chunk > new_end {
                            tracing::debug!(
                                cancelled_chunk = target_chunk,
                                new_focus_chunk,
                                "cancelling out-of-window chunk download after seek"
                            );
                            break None;
                        }
                    }
                }
            }
        };

        match result {
            None => continue, // Cancelled due to out-of-window seek; loop immediately prioritizes new window
            Some(Ok(())) => {
                consecutive_errors = 0;
            }
            Some(Err(err)) => {
                consecutive_errors = consecutive_errors.saturating_add(1);
                tracing::warn!(
                    track = %track_uri,
                    chunk = target_chunk,
                    consecutive_errors,
                    error = %err,
                    "chunk prefetch failed"
                );
                // Non-transient terminal errors (404, DRM, 401, exhausted 403/410) terminate the stream.
                // Transient offline/network/timeout/circuit-open errors keep retrying with capped
                // backoff so turning internet off and back on mid-track resumes seamlessly!
                if !is_transient_stream_error(&err) {
                    store.set_stream_error(&stream_key, err.to_string());
                    break;
                }
                let shift = consecutive_errors.saturating_sub(1).min(4);
                let backoff = Duration::from_millis(400)
                    .saturating_mul(1u32 << shift)
                    .min(MAX_TRANSIENT_RETRY_BACKOFF);
                tokio::select! {
                    () = ctrl.cancel.cancelled() => break,
                    () = ctrl.notify.notified() => {}
                    () = tokio::time::sleep(backoff) => {}
                }
            }
        }
    }
}

async fn fetch_chunk_with_reresolve(
    store: &ChunkStore,
    track_uri: &TrackUri,
    ctrl: &Arc<FetchControl>,
    re_resolver: &Arc<dyn StreamReResolver>,
    chunk_index: u64,
) -> Result<(), ProviderError> {
    let Some(net) = ctrl.current_net() else {
        return Err(ProviderError::Network("net client lock poisoned".to_owned()));
    };

    // Proactive check: refresh signed URL before `expires_at` elapses
    let needs_proactive_refresh = ctrl.target.read().ok().is_some_and(|t| {
        t.expires_at.is_some_and(|exp| {
            let threshold = chrono::Duration::from_std(EXPIRY_SAFETY_MARGIN)
                .ok()
                .and_then(|m| Utc::now().checked_add_signed(m))
                .unwrap_or_else(Utc::now);
            exp <= threshold
        })
    });

    if needs_proactive_refresh {
        tracing::info!(track = %track_uri, "proactively re-resolving expiring stream URL");
        refresh_progressive_target(track_uri, ctrl, store, re_resolver).await?;
    }

    for attempt in 0..2 {
        let (url, stream_key) = match ctrl.target.read() {
            Ok(t) => (t.url.clone(), t.stream_key.clone()),
            Err(_) => return Err(ProviderError::Network("target lock poisoned".to_owned())),
        };

        match fetch_single_range_chunk(&net, store, track_uri.provider(), &url, &stream_key, chunk_index).await {
            Ok(()) => return Ok(()),
            Err(ProviderError::StreamExpired) if attempt == 0 => {
                tracing::info!(
                    track = %track_uri,
                    chunk = chunk_index,
                    "stream URL returned 403/410; re-resolving and continuing from exact chunk"
                );
                refresh_progressive_target(track_uri, ctrl, store, re_resolver).await?;
            }
            Err(err) => return Err(err),
        }
    }

    Err(ProviderError::StreamExpired)
}

async fn refresh_progressive_target(
    track_uri: &TrackUri,
    ctrl: &Arc<FetchControl>,
    store: &ChunkStore,
    re_resolver: &Arc<dyn StreamReResolver>,
) -> Result<(), ProviderError> {
    let fresh = re_resolver.re_resolve(track_uri).await?;
    let StreamSource::Progressive {
        url,
        encryption,
        content_length,
        ..
    } = &fresh.source
    else {
        return Err(ProviderError::StreamExpired);
    };

    let new_key = build_progressive_stream_key(track_uri, &fresh);
    if let Some(len) = *content_length
        && len > 0
    {
        store.set_stream_total_len(&new_key, len);
    }

    let rotated_from_key = if let Ok(mut guard) = ctrl.target.write() {
        let old_key = guard.stream_key.clone();
        if let Some(prev_len) = store.stream_total_len(&old_key) {
            store.set_stream_total_len(&new_key, prev_len);
        }
        let key_changed = old_key != new_key;
        guard.url = url.clone();
        guard.encryption = encryption.clone();
        guard.expires_at = fresh.expires_at;
        guard.stream_key = new_key;
        if key_changed {
            ctrl.target_generation.fetch_add(1, Ordering::AcqRel);
            Some(old_key)
        } else {
            None
        }
    } else {
        None
    };

    if let Some(old_key) = rotated_from_key {
        store.notify_stream(&old_key);
    }

    ctrl.re_resolve_count.fetch_add(1, Ordering::AcqRel);
    Ok(())
}

async fn fetch_single_range_chunk(
    net: &NetClient,
    store: &ChunkStore,
    provider: ProviderKind,
    url: &str,
    stream_key: &str,
    chunk_index: u64,
) -> Result<(), ProviderError> {
    let start = chunk_index.saturating_mul(CHUNK_SIZE);
    let total_known = store.stream_total_len(stream_key);
    let end = match total_known {
        Some(total) if total > 0 => start
            .saturating_add(CHUNK_SIZE)
            .saturating_sub(1)
            .min(total.saturating_sub(1)),
        _ => start.saturating_add(CHUNK_SIZE).saturating_sub(1),
    };

    if let Some(total) = total_known
        && start >= total
    {
        return Ok(());
    }

    let mut req = NetRequest::get(provider, url).timeout_kind(TimeoutKind::StreamChunk);
    if let Ok(val) = HeaderValue::from_str(&format!("bytes={start}-{end}")) {
        req = req.header(RANGE, val);
    }

    let resp = net.send_bytes(req).await?;

    // If server ignored Range and returned full 200 OK body from byte 0, split into 256 KiB chunks!
    let is_partial = resp.status == http::StatusCode::PARTIAL_CONTENT;
    if !is_partial && chunk_index == 0 {
        let total = resp.body.len() as u64;
        store.set_stream_total_len(stream_key, total);
        let chunk_sz = usize::try_from(CHUNK_SIZE).unwrap_or(262_144);
        let mut idx = 0u64;
        let mut offset = 0usize;
        while offset < resp.body.len() {
            let slice_end = (offset + chunk_sz).min(resp.body.len());
            store.put_chunk(stream_key, idx, resp.body.slice(offset..slice_end), true);
            offset = slice_end;
            idx = idx.saturating_add(1);
        }
        return Ok(());
    }

    if let Some(total) = parse_total_length(&resp.headers) {
        store.set_stream_total_len(stream_key, total);
    } else if !is_partial {
        store.set_stream_total_len(stream_key, start.saturating_add(resp.body.len() as u64));
    } else if (resp.body.len() as u64) < CHUNK_SIZE {
        // Short final partial chunk reveals EOF even without Content-Range total
        store.set_stream_total_len(stream_key, start.saturating_add(resp.body.len() as u64));
    }

    store.put_chunk(stream_key, chunk_index, resp.body, true);
    Ok(())
}

fn parse_total_length(headers: &http::HeaderMap) -> Option<u64> {
    if let Some(cr) = headers.get(CONTENT_RANGE).and_then(|v| v.to_str().ok())
        && let Some((_, total_str)) = cr.rsplit_once('/')
        && let Ok(total) = total_str.trim().parse::<u64>()
    {
        return Some(total);
    }

    if let Some(cl) = headers.get(CONTENT_LENGTH).and_then(|v| v.to_str().ok())
        && let Ok(len) = cl.trim().parse::<u64>()
    {
        return Some(len);
    }

    None
}

/// Convenience helper for converting `Bytes` chunks into a single `Vec<u8>` slice copy.
#[allow(dead_code)]
pub(crate) fn _bytes_len(b: &Bytes) -> usize {
    b.len()
}
