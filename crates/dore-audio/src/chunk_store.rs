//! Two-tier LRU `ChunkStore` (RAM ~64 MiB + Disk configurable 2 GiB) with coalescing byte-range maps.
//!
//! Enforces architecture section 10.2:
//! - Streams are divided into `256 KiB` chunks; downloaded ranges are tracked in a coalescing
//!   interval map so backward/forward seeking never re-downloads cached ranges.
//! - Encrypted streams are stored on disk **as-is (encrypted)**; decryption occurs only when reading
//!   bytes into the decoder thread.
//! - Readers block on a per-stream `Condvar` with a finite timeout (never waiting indefinitely).

use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use bytes::Bytes;
use sha2::{Digest, Sha256};

/// Default chunk granularity (`256 KiB`) per architecture section 10.2.
pub const CHUNK_SIZE: u64 = 256 * 1024;

/// Default hot RAM LRU budget (`64 MiB`).
pub const DEFAULT_RAM_CACHE_BYTES: u64 = 64 * 1024 * 1024;

/// Default disk chunk cache budget (`2 GiB`).
pub const DEFAULT_DISK_CACHE_BYTES: u64 = 2 * 1024 * 1024 * 1024;

/// Coalescing sorted map of half-open byte intervals `[start, end)` downloaded for a stream.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RangeMap {
    /// Strictly non-overlapping, non-adjacent sorted intervals `(start, end)` with `start < end`.
    intervals: Vec<(u64, u64)>,
}

impl RangeMap {
    /// Creates an empty range map.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            intervals: Vec::new(),
        }
    }

    /// Inserts half-open byte range `[start, end)` and merges overlapping or adjacent intervals.
    pub fn insert(&mut self, start: u64, end: u64) {
        if start >= end {
            return;
        }
        self.intervals.push((start, end));
        self.intervals.sort_unstable_by_key(|&(s, _)| s);

        let mut merged: Vec<(u64, u64)> = Vec::with_capacity(self.intervals.len());
        for (s, e) in self.intervals.drain(..) {
            if let Some(last) = merged.last_mut()
                && s <= last.1
            {
                last.1 = last.1.max(e);
                continue;
            }
            merged.push((s, e));
        }
        self.intervals = merged;
    }

    /// Removes half-open byte range `[start, end)` (e.g. when a chunk is evicted from both RAM and disk).
    pub fn remove(&mut self, start: u64, end: u64) {
        if start >= end || self.intervals.is_empty() {
            return;
        }
        let mut next = Vec::with_capacity(self.intervals.len());
        for (s, e) in self.intervals.drain(..) {
            if e <= start || s >= end {
                next.push((s, e));
            } else {
                if s < start {
                    next.push((s, start));
                }
                if e > end {
                    next.push((end, e));
                }
            }
        }
        self.intervals = next;
    }

    /// Clears all recorded ranges.
    pub fn clear(&mut self) {
        self.intervals.clear();
    }

    /// Returns `true` if `offset` falls within any downloaded interval.
    #[must_use]
    pub fn contains_offset(&self, offset: u64) -> bool {
        self.intervals
            .iter()
            .any(|&(s, e)| offset >= s && offset < e)
    }

    /// Returns `true` if the entire half-open range `[start, end)` is covered.
    #[must_use]
    pub fn contains_range(&self, start: u64, end: u64) -> bool {
        if start >= end {
            return true;
        }
        self.intervals.iter().any(|&(s, e)| s <= start && e >= end)
    }

    /// Returns the first byte offset `>= from` that is NOT covered yet (capped at `total_len`).
    #[must_use]
    pub fn next_missing_offset(&self, from: u64, total_len: Option<u64>) -> Option<u64> {
        let mut cursor = from;
        for &(s, e) in &self.intervals {
            if e <= cursor {
                continue;
            }
            if s > cursor {
                break;
            }
            cursor = e;
        }
        if let Some(total) = total_len
            && cursor >= total
        {
            return None;
        }
        Some(cursor)
    }

    /// Total number of covered bytes across all intervals.
    #[must_use]
    pub fn total_bytes(&self) -> u64 {
        self.intervals
            .iter()
            .fold(0u64, |acc, &(s, e)| acc.saturating_add(e.saturating_sub(s)))
    }

    /// Returns contiguous buffered bytes starting from `offset`.
    #[must_use]
    pub fn contiguous_ahead(&self, offset: u64) -> u64 {
        for &(s, e) in &self.intervals {
            if offset >= s && offset < e {
                return e.saturating_sub(offset);
            }
        }
        0
    }

    /// Exposes the sorted coalesced intervals (for diagnostics & tests).
    #[must_use]
    pub fn intervals(&self) -> &[(u64, u64)] {
        &self.intervals
    }
}

/// Configuration for [`ChunkStore`].
#[derive(Debug, Clone)]
pub struct ChunkStoreConfig {
    /// Maximum bytes kept in hot RAM LRU (default `64 MiB`).
    pub ram_limit_bytes: u64,
    /// Optional disk cache directory (when `None`, runs RAM-only).
    pub disk_dir: Option<PathBuf>,
    /// Maximum bytes kept in disk LRU (default `2 GiB`).
    pub disk_limit_bytes: u64,
}

impl Default for ChunkStoreConfig {
    fn default() -> Self {
        Self {
            ram_limit_bytes: DEFAULT_RAM_CACHE_BYTES,
            disk_dir: None,
            disk_limit_bytes: DEFAULT_DISK_CACHE_BYTES,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct ChunkKey {
    stream_hash: String,
    chunk_index: u64,
}

struct RamChunk {
    data: Bytes,
    last_access: u64,
}

struct DiskChunkMeta {
    path: PathBuf,
    size: u64,
    last_access: u64,
    stream_key: String,
    chunk_index: u64,
}

struct StreamSyncState {
    total_len: Option<u64>,
    ranges: RangeMap,
    terminal_error: Option<String>,
    closed: bool,
}

impl StreamSyncState {
    fn new() -> Self {
        Self {
            total_len: None,
            ranges: RangeMap::new(),
            terminal_error: None,
            closed: false,
        }
    }
}

struct StreamSlot {
    state: Mutex<StreamSyncState>,
    cv: Condvar,
}

struct CacheState {
    ram_limit_bytes: u64,
    ram_used_bytes: u64,
    ram_entries: HashMap<ChunkKey, RamChunk>,

    disk_dir: Option<PathBuf>,
    disk_limit_bytes: u64,
    disk_used_bytes: u64,
    disk_entries: HashMap<ChunkKey, DiskChunkMeta>,

    streams: HashMap<String, Arc<StreamSlot>>,
}

/// Thread-safe shared chunk cache supporting both progressive HTTP Range chunks and HLS segments.
#[derive(Clone)]
pub struct ChunkStore {
    access_clock: Arc<AtomicU64>,
    inner: Arc<Mutex<CacheState>>,
}

impl ChunkStore {
    /// Creates a new [`ChunkStore`], scanning any existing cached chunk files on disk to rebuild LRU accounting.
    #[must_use]
    pub fn new(config: ChunkStoreConfig) -> Self {
        let mut disk_entries = HashMap::new();
        let mut disk_used_bytes = 0u64;
        let mut clock_seed = 1u64;

        if let Some(dir) = &config.disk_dir {
            let _ = fs::create_dir_all(dir);
            if let Ok(stream_dirs) = fs::read_dir(dir) {
                for sdir in stream_dirs.flatten() {
                    let spath = sdir.path();
                    if !spath.is_dir() {
                        continue;
                    }
                    let Some(stream_hash) = spath
                        .file_name()
                        .and_then(|n| n.to_str())
                        .map(str::to_owned)
                    else {
                        continue;
                    };
                    if let Ok(files) = fs::read_dir(&spath) {
                        for fentry in files.flatten() {
                            let fpath = fentry.path();
                            let Some(stem) = fpath.file_stem().and_then(|s| s.to_str()) else {
                                continue;
                            };
                            let Ok(chunk_index) = stem.parse::<u64>() else {
                                continue;
                            };
                            let size = fentry.metadata().map_or(0, |m| m.len());
                            let key = ChunkKey {
                                stream_hash: stream_hash.clone(),
                                chunk_index,
                            };
                            disk_entries.insert(
                                key,
                                DiskChunkMeta {
                                    path: fpath,
                                    size,
                                    last_access: clock_seed,
                                    stream_key: String::new(),
                                    chunk_index,
                                },
                            );
                            disk_used_bytes = disk_used_bytes.saturating_add(size);
                            clock_seed = clock_seed.saturating_add(1);
                        }
                    }
                }
            }
        }

        let store = Self {
            access_clock: Arc::new(AtomicU64::new(clock_seed)),
            inner: Arc::new(Mutex::new(CacheState {
                ram_limit_bytes: config.ram_limit_bytes.max(CHUNK_SIZE * 4),
                ram_used_bytes: 0,
                ram_entries: HashMap::new(),
                disk_dir: config.disk_dir,
                disk_limit_bytes: config.disk_limit_bytes,
                disk_used_bytes,
                disk_entries,
                streams: HashMap::new(),
            })),
        };
        store.enforce_disk_limit();
        store
    }

    fn next_tick(&self) -> u64 {
        self.access_clock.fetch_add(1, Ordering::Relaxed)
    }

    fn hash_stream_key(stream_key: &str) -> String {
        let digest = Sha256::digest(stream_key.as_bytes());
        let encoded = hex::encode(digest);
        encoded.chars().take(24).collect()
    }

    fn stream_slot(&self, stream_key: &str) -> Arc<StreamSlot> {
        if let Ok(mut guard) = self.inner.lock() {
            return guard
                .streams
                .entry(stream_key.to_owned())
                .or_insert_with(|| {
                    Arc::new(StreamSlot {
                        state: Mutex::new(StreamSyncState::new()),
                        cv: Condvar::new(),
                    })
                })
                .clone();
        }
        Arc::new(StreamSlot {
            state: Mutex::new(StreamSyncState::new()),
            cv: Condvar::new(),
        })
    }

    /// Updates total known byte length of a progressive stream and wakes any waiting readers.
    pub fn set_stream_total_len(&self, stream_key: &str, total_len: u64) {
        let slot = self.stream_slot(stream_key);
        if let Ok(mut st) = slot.state.lock() {
            st.total_len = Some(total_len);
            slot.cv.notify_all();
        }
    }

    /// Returns total known byte length of a stream, if discovered.
    #[must_use]
    pub fn stream_total_len(&self, stream_key: &str) -> Option<u64> {
        let slot = self.stream_slot(stream_key);
        slot.state.lock().ok().and_then(|st| st.total_len)
    }

    /// Records a terminal fetch error for `stream_key` and wakes any blocked decoder readers.
    pub fn set_stream_error(&self, stream_key: &str, error: String) {
        let slot = self.stream_slot(stream_key);
        if let Ok(mut st) = slot.state.lock() {
            st.terminal_error = Some(error);
            slot.cv.notify_all();
        }
    }

    /// Clears a previous terminal error (e.g. when reopening or retrying a stream).
    pub fn reset_stream_flags(&self, stream_key: &str) {
        let slot = self.stream_slot(stream_key);
        if let Ok(mut st) = slot.state.lock() {
            st.terminal_error = None;
            st.closed = false;
            slot.cv.notify_all();
        }
    }

    /// Marks `stream_key` closed/cancelled so any blocked readers wake immediately.
    pub fn close_stream(&self, stream_key: &str) {
        let slot = self.stream_slot(stream_key);
        if let Ok(mut st) = slot.state.lock() {
            st.closed = true;
            slot.cv.notify_all();
        }
    }

    /// Wakes all readers waiting on `stream_key` (e.g. after URL/key rotation or manual retry).
    pub fn notify_stream(&self, stream_key: &str) {
        let slot = self.stream_slot(stream_key);
        if let Ok(_st) = slot.state.lock() {
            slot.cv.notify_all();
        }
    }

    /// Inserts a raw (possibly encrypted) chunk at `chunk_index` into RAM LRU and optional disk LRU,
    /// updating the byte-range map (`record_range = true` for progressive chunks) and waking readers.
    pub fn put_chunk(
        &self,
        stream_key: &str,
        chunk_index: u64,
        data: Bytes,
        record_progressive_range: bool,
    ) {
        let tick = self.next_tick();
        let stream_hash = Self::hash_stream_key(stream_key);
        let key = ChunkKey {
            stream_hash: stream_hash.clone(),
            chunk_index,
        };
        let len = data.len() as u64;

        let disk_write_target: Option<PathBuf> = {
            if let Ok(mut guard) = self.inner.lock() {
                if let Some(prev) = guard.ram_entries.remove(&key) {
                    guard.ram_used_bytes = guard
                        .ram_used_bytes
                        .saturating_sub(prev.data.len() as u64);
                }
                guard.ram_used_bytes = guard.ram_used_bytes.saturating_add(len);
                guard.ram_entries.insert(
                    key.clone(),
                    RamChunk {
                        data: data.clone(),
                        last_access: tick,
                    },
                );
                evict_ram_lru(&mut guard);

                guard.disk_dir.as_ref().and_then(|dir| {
                    if guard.disk_limit_bytes == 0 {
                        return None;
                    }
                    Some(
                        dir.join(&stream_hash)
                            .join(format!("{chunk_index}.chunk")),
                    )
                })
            } else {
                None
            }
        };

        // Write raw (encrypted-at-rest) chunk outside lock so readers never block on disk I/O
        if let Some(path) = disk_write_target {
            if let Some(parent) = path.parent() {
                let _ = fs::create_dir_all(parent);
            }
            if fs::write(&path, &data).is_ok()
                && let Ok(mut guard) = self.inner.lock()
            {
                if let Some(old) = guard.disk_entries.remove(&key) {
                    guard.disk_used_bytes = guard.disk_used_bytes.saturating_sub(old.size);
                }
                guard.disk_used_bytes = guard.disk_used_bytes.saturating_add(len);
                guard.disk_entries.insert(
                    key,
                    DiskChunkMeta {
                        path,
                        size: len,
                        last_access: tick,
                        stream_key: stream_key.to_owned(),
                        chunk_index,
                    },
                );
                let evicted = evict_disk_lru(&mut guard);
                drop(guard);
                for (ev_stream, ev_idx, ev_len) in evicted {
                    if !ev_stream.is_empty() {
                        let ev_slot = self.stream_slot(&ev_stream);
                        if let Ok(mut st) = ev_slot.state.lock() {
                            let start = ev_idx.saturating_mul(CHUNK_SIZE);
                            st.ranges.remove(start, start.saturating_add(ev_len));
                        }
                    }
                }
            }
        }

        let slot = self.stream_slot(stream_key);
        if let Ok(mut st) = slot.state.lock() {
            if record_progressive_range && len > 0 {
                let start = chunk_index.saturating_mul(CHUNK_SIZE);
                st.ranges.insert(start, start.saturating_add(len));
            }
            slot.cv.notify_all();
        }
    }

    /// Reads a cached chunk from RAM LRU (or promotes it from Disk LRU into RAM).
    #[must_use]
    pub fn get_chunk(&self, stream_key: &str, chunk_index: u64) -> Option<Bytes> {
        let tick = self.next_tick();
        let stream_hash = Self::hash_stream_key(stream_key);
        let key = ChunkKey {
            stream_hash,
            chunk_index,
        };

        let disk_path: Option<PathBuf> = {
            let mut guard = self.inner.lock().ok()?;
            if let Some(entry) = guard.ram_entries.get_mut(&key) {
                entry.last_access = tick;
                let data = entry.data.clone();
                if let Some(disk_meta) = guard.disk_entries.get_mut(&key) {
                    disk_meta.last_access = tick;
                }
                return Some(data);
            }
            if let Some(meta) = guard.disk_entries.get_mut(&key) {
                meta.last_access = tick;
                Some(meta.path.clone())
            } else {
                None
            }
        };

        let path = disk_path?;
        let raw = fs::read(&path).ok()?;
        let bytes = Bytes::from(raw);

        if let Ok(mut guard) = self.inner.lock() {
            let len = bytes.len() as u64;
            if !guard.ram_entries.contains_key(&key) {
                guard.ram_used_bytes = guard.ram_used_bytes.saturating_add(len);
                guard.ram_entries.insert(
                    key,
                    RamChunk {
                        data: bytes.clone(),
                        last_access: tick,
                    },
                );
                evict_ram_lru(&mut guard);
            }
        }
        Some(bytes)
    }

    /// Returns `true` if `chunk_index` is available either in RAM or on disk.
    #[must_use]
    pub fn has_chunk(&self, stream_key: &str, chunk_index: u64) -> bool {
        let key = ChunkKey {
            stream_hash: Self::hash_stream_key(stream_key),
            chunk_index,
        };
        let Ok(guard) = self.inner.lock() else {
            return false;
        };
        guard.ram_entries.contains_key(&key) || guard.disk_entries.contains_key(&key)
    }

    /// Blocks up to `timeout` waiting for `chunk_index` to arrive in RAM/disk, invoking
    /// `on_wait_state(true/false)` if the reader had to pause for buffering.
    pub fn wait_for_chunk<F>(
        &self,
        stream_key: &str,
        chunk_index: u64,
        timeout: Duration,
        on_wait_state: F,
    ) -> Result<Option<Bytes>, String>
    where
        F: FnMut(bool),
    {
        self.wait_for_chunk_cancellable(stream_key, chunk_index, timeout, || false, on_wait_state)
    }

    /// Blocks up to `timeout` waiting for `chunk_index` to arrive in RAM/disk, waking cleanly with
    /// `Ok(None)` if `should_abort()` returns `true` (e.g. track switch, stop, or key rotation).
    pub fn wait_for_chunk_cancellable<A, F>(
        &self,
        stream_key: &str,
        chunk_index: u64,
        timeout: Duration,
        should_abort: A,
        mut on_wait_state: F,
    ) -> Result<Option<Bytes>, String>
    where
        A: Fn() -> bool,
        F: FnMut(bool),
    {
        if let Some(hit) = self.get_chunk(stream_key, chunk_index) {
            return Ok(Some(hit));
        }
        if should_abort() {
            return Ok(None);
        }

        let slot = self.stream_slot(stream_key);
        let deadline = Instant::now() + timeout;
        let mut notified_waiting = false;

        let mut st = slot
            .state
            .lock()
            .map_err(|_| "chunk store mutex poisoned".to_owned())?;

        loop {
            if let Some(hit) = self.get_chunk(stream_key, chunk_index) {
                if notified_waiting {
                    on_wait_state(false);
                }
                return Ok(Some(hit));
            }
            if should_abort() {
                if notified_waiting {
                    on_wait_state(false);
                }
                return Ok(None);
            }
            if let Some(err) = &st.terminal_error {
                if notified_waiting {
                    on_wait_state(false);
                }
                return Err(err.clone());
            }
            if st.closed {
                if notified_waiting {
                    on_wait_state(false);
                }
                return Ok(None);
            }
            if let Some(total) = st.total_len
                && chunk_index.saturating_mul(CHUNK_SIZE) >= total
            {
                if notified_waiting {
                    on_wait_state(false);
                }
                return Ok(None);
            }

            let now = Instant::now();
            if now >= deadline {
                if notified_waiting {
                    on_wait_state(false);
                }
                return Err("таймаут ожидания аудио-чанка из сети".to_owned());
            }

            if !notified_waiting {
                notified_waiting = true;
                on_wait_state(true);
            }

            let wait_step = deadline
                .saturating_duration_since(now)
                .min(Duration::from_millis(50));
            let (next_st, _) = slot
                .cv
                .wait_timeout(st, wait_step)
                .map_err(|_| "chunk store condvar poisoned".to_owned())?;
            st = next_st;
        }
    }

    /// Returns a snapshot of the downloaded byte-range coverage map for `stream_key`.
    #[must_use]
    pub fn range_map_snapshot(&self, stream_key: &str) -> RangeMap {
        let slot = self.stream_slot(stream_key);
        slot.state
            .lock()
            .map(|st| st.ranges.clone())
            .unwrap_or_default()
    }

    /// Returns normalized buffered ratio (`0.0..=1.0`) for `stream_key`.
    #[must_use]
    pub fn buffered_ratio(&self, stream_key: &str) -> f32 {
        let slot = self.stream_slot(stream_key);
        let Ok(st) = slot.state.lock() else {
            return 0.0;
        };
        let Some(total) = st.total_len.filter(|&t| t > 0) else {
            return 0.0;
        };
        let covered = st.ranges.total_bytes().min(total);
        ((covered as f64) / (total as f64)).clamp(0.0, 1.0) as f32
    }

    /// Updates the disk cache limit dynamically and immediately evicts LRU entries if needed.
    pub fn set_disk_limit_bytes(&self, limit_bytes: u64) {
        if let Ok(mut guard) = self.inner.lock() {
            guard.disk_limit_bytes = limit_bytes;
        }
        self.enforce_disk_limit();
    }

    /// Current bytes occupied in RAM LRU.
    #[must_use]
    pub fn ram_used_bytes(&self) -> u64 {
        self.inner.lock().map_or(0, |g| g.ram_used_bytes)
    }

    /// Current bytes occupied in Disk LRU.
    #[must_use]
    pub fn disk_used_bytes(&self) -> u64 {
        self.inner.lock().map_or(0, |g| g.disk_used_bytes)
    }

    /// Deletes all cached chunks from RAM and Disk (invoked by Settings "Clear cache").
    pub fn clear_all(&self) {
        let (disk_dir, streams) = {
            let Ok(mut guard) = self.inner.lock() else {
                return;
            };
            guard.ram_entries.clear();
            guard.ram_used_bytes = 0;
            guard.disk_entries.clear();
            guard.disk_used_bytes = 0;
            (
                guard.disk_dir.clone(),
                guard.streams.values().cloned().collect::<Vec<_>>(),
            )
        };

        for slot in streams {
            if let Ok(mut st) = slot.state.lock() {
                st.ranges.clear();
            }
        }

        if let Some(dir) = disk_dir
            && dir.exists()
            && let Ok(entries) = fs::read_dir(&dir)
        {
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_dir() {
                    let _ = fs::remove_dir_all(&path);
                } else {
                    let _ = fs::remove_file(&path);
                }
            }
        }
    }

    /// Returns the on-disk file path for `(stream_key, chunk_index)` (used in tests to verify encryption at rest).
    #[must_use]
    pub fn disk_chunk_path(&self, stream_key: &str, chunk_index: u64) -> Option<PathBuf> {
        let guard = self.inner.lock().ok()?;
        let dir = guard.disk_dir.as_ref()?;
        Some(
            dir.join(Self::hash_stream_key(stream_key))
                .join(format!("{chunk_index}.chunk")),
        )
    }

    fn enforce_disk_limit(&self) {
        if let Ok(mut guard) = self.inner.lock() {
            let _ = evict_disk_lru(&mut guard);
        }
    }
}

fn evict_ram_lru(state: &mut CacheState) {
    while state.ram_used_bytes > state.ram_limit_bytes && !state.ram_entries.is_empty() {
        let oldest = state
            .ram_entries
            .iter()
            .min_by_key(|(_, v)| v.last_access)
            .map(|(k, _)| k.clone());
        let Some(victim) = oldest else {
            break;
        };
        if let Some(removed) = state.ram_entries.remove(&victim) {
            state.ram_used_bytes = state
                .ram_used_bytes
                .saturating_sub(removed.data.len() as u64);
        }
    }
}

fn evict_disk_lru(state: &mut CacheState) -> Vec<(String, u64, u64)> {
    let mut evicted_ranges = Vec::new();
    while state.disk_used_bytes > state.disk_limit_bytes && !state.disk_entries.is_empty() {
        let oldest = state
            .disk_entries
            .iter()
            .min_by_key(|(_, v)| v.last_access)
            .map(|(k, _)| k.clone());
        let Some(victim) = oldest else {
            break;
        };
        if let Some(removed) = state.disk_entries.remove(&victim) {
            state.disk_used_bytes = state.disk_used_bytes.saturating_sub(removed.size);
            let _ = fs::remove_file(&removed.path);
            if !state.ram_entries.contains_key(&victim) {
                evicted_ranges.push((removed.stream_key, removed.chunk_index, removed.size));
            }
        }
    }
    evicted_ranges
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use proptest::prelude::*;
    use tempfile::TempDir;

    use super::*;

    proptest! {
        #[test]
        fn range_map_matches_dense_byte_set_model(
            ops in prop::collection::vec((any::<bool>(), 0u64..128, 1u64..32), 1..60)
        ) {
            let mut map = RangeMap::new();
            let mut model = [false; 160];

            for (is_insert, start, len) in ops {
                let end = (start + len).min(model.len() as u64);
                if is_insert {
                    map.insert(start, end);
                    for slot in &mut model[start as usize..end as usize] {
                        *slot = true;
                    }
                } else {
                    map.remove(start, end);
                    for slot in &mut model[start as usize..end as usize] {
                        *slot = false;
                    }
                }

                // Invariant 1: intervals remain strictly sorted, non-empty, non-overlapping, non-adjacent
                for pair in map.intervals().windows(2) {
                    prop_assert!(pair[0].0 < pair[0].1);
                    prop_assert!(pair[0].1 < pair[1].0);
                }

                // Invariant 2: point queries & total byte count match reference model
                let expected_total = model.iter().filter(|&&b| b).count() as u64;
                prop_assert_eq!(map.total_bytes(), expected_total);
                for (idx, &present) in model.iter().enumerate() {
                    prop_assert_eq!(map.contains_offset(idx as u64), present);
                }
            }
        }
    }

    #[test]
    fn chunk_store_evicts_ram_and_disk_lru_and_preserves_encrypted_bytes_on_disk() {
        let tmp = TempDir::new().unwrap();
        let store = ChunkStore::new(ChunkStoreConfig {
            ram_limit_bytes: CHUNK_SIZE * 4,
            disk_dir: Some(tmp.path().to_path_buf()),
            disk_limit_bytes: 1024, // tiny disk limit to exercise LRU eviction
        });

        let ciphertext_0 = Bytes::from(vec![0xAAu8; 400]);
        let ciphertext_1 = Bytes::from(vec![0xBBu8; 400]);
        let ciphertext_2 = Bytes::from(vec![0xCCu8; 400]);

        store.put_chunk("stream-a", 0, ciphertext_0.clone(), true);
        store.put_chunk("stream-a", 1, ciphertext_1.clone(), true);
        // Disk now holds 800 bytes; check chunk 0 is stored verbatim (encrypted) on disk!
        let path0 = store.disk_chunk_path("stream-a", 0).unwrap();
        assert_eq!(fs::read(&path0).unwrap(), ciphertext_0.as_ref());

        // Touch chunk 0 so chunk 1 becomes least recently used
        assert_eq!(store.get_chunk("stream-a", 0), Some(ciphertext_0));

        // Insert chunk 2 (400 bytes -> 1200 > 1024) -> chunk 1 evicted from disk!
        store.put_chunk("stream-a", 2, ciphertext_2, true);
        assert!(store.disk_used_bytes() <= 1024);
        assert!(!store.disk_chunk_path("stream-a", 1).unwrap().exists());
        assert!(path0.exists());

        // Clear removes everything
        store.clear_all();
        assert_eq!(store.disk_used_bytes(), 0);
        assert_eq!(store.ram_used_bytes(), 0);
    }
}
