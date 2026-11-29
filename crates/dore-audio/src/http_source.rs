//! Prototype seekable HTTP Range `MediaSource` for Stage A7 network streaming verification
//! (including on-the-fly AES-128-CTR decryption for Yandex `encraw` streams).
//!
//! In Block C1 this prototype will be superseded by the full `ChunkStore` with RAM LRU and disk cache.

use std::collections::BTreeMap;
use std::io::{self, Read, Seek, SeekFrom};

use aes::Aes128;
use cipher::{KeyIvInit, StreamCipher};
use ctr::Ctr128BE;
use dore_domain::{ProviderKind, StreamEncryption};
use dore_net::{NetClient, NetRequest, TimeoutKind};
use http::HeaderValue;
use http::header::{CONTENT_LENGTH, CONTENT_RANGE, RANGE};
use symphonia::core::io::MediaSource;
use tokio::runtime::Handle;

use crate::decoder::AudioError;

type Aes128Ctr = Ctr128BE<Aes128>;

/// Chunk granularity used by the A7 prototype Range reader (`64 KiB`).
const RANGE_CHUNK_SIZE: u64 = 64 * 1024;

/// Seekable HTTP Range `MediaSource` backed by `dore-net::NetClient` and an in-memory block cache.
pub struct HttpRangeMediaSource {
    net: NetClient,
    runtime: Handle,
    provider: ProviderKind,
    url: String,
    encryption: Option<StreamEncryption>,
    total_len: u64,
    position: u64,
    chunks: BTreeMap<u64, Vec<u8>>,
    range_requests_made: u64,
}

impl HttpRangeMediaSource {
    /// Probes the remote HTTP stream using an initial `Range: bytes=0-65535` request to discover
    /// total length and populate the first chunk immediately.
    pub fn open(
        net: NetClient,
        runtime: Handle,
        provider: ProviderKind,
        url: impl Into<String>,
        encryption: Option<StreamEncryption>,
    ) -> Result<Self, AudioError> {
        let url = url.into();
        let initial_end = RANGE_CHUNK_SIZE.saturating_sub(1);

        let mut req = NetRequest::get(provider, &url).timeout_kind(TimeoutKind::StreamChunk);
        if let Ok(val) = HeaderValue::from_str(&format!("bytes=0-{initial_end}")) {
            req = req.header(RANGE, val);
        }

        let resp = runtime
            .block_on(net.send_bytes(req))
            .map_err(|err| AudioError::Io(format!("ошибка открытия HTTP-потока: {err}")))?;

        let total_len = parse_total_length(&resp.headers, resp.body.len() as u64);
        let mut first_block = resp.body.to_vec();
        apply_optional_decryption(encryption.as_ref(), 0, &mut first_block);

        let mut chunks = BTreeMap::new();
        if !first_block.is_empty() {
            chunks.insert(0, first_block);
        }

        Ok(Self {
            net,
            runtime,
            provider,
            url,
            encryption,
            total_len,
            position: 0,
            chunks,
            range_requests_made: 1,
        })
    }

    /// Number of HTTP Range fetches performed so far (useful for tests & diagnostics).
    #[must_use]
    pub const fn range_requests_made(&self) -> u64 {
        self.range_requests_made
    }

    fn fetch_chunk_for_offset(&mut self, offset: u64) -> io::Result<u64> {
        let chunk_start = (offset / RANGE_CHUNK_SIZE) * RANGE_CHUNK_SIZE;
        if self.chunks.contains_key(&chunk_start) {
            return Ok(chunk_start);
        }

        let chunk_end = chunk_start
            .saturating_add(RANGE_CHUNK_SIZE)
            .saturating_sub(1)
            .min(self.total_len.saturating_sub(1));

        let mut req =
            NetRequest::get(self.provider, &self.url).timeout_kind(TimeoutKind::StreamChunk);
        if let Ok(val) = HeaderValue::from_str(&format!("bytes={chunk_start}-{chunk_end}")) {
            req = req.header(RANGE, val);
        }

        let resp = self
            .runtime
            .block_on(self.net.send_bytes(req))
            .map_err(|err| io::Error::other(err.to_string()))?;

        let mut bytes = resp.body.to_vec();
        apply_optional_decryption(self.encryption.as_ref(), chunk_start, &mut bytes);

        self.range_requests_made = self.range_requests_made.saturating_add(1);
        self.chunks.insert(chunk_start, bytes);
        Ok(chunk_start)
    }
}

impl Read for HttpRangeMediaSource {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() || self.position >= self.total_len {
            return Ok(0);
        }

        let chunk_start = self.fetch_chunk_for_offset(self.position)?;
        let Some(chunk) = self.chunks.get(&chunk_start) else {
            return Ok(0);
        };

        let in_chunk_offset =
            usize::try_from(self.position.saturating_sub(chunk_start)).unwrap_or(usize::MAX);
        let Some(available) = chunk.get(in_chunk_offset..) else {
            return Ok(0);
        };
        if available.is_empty() {
            return Ok(0);
        }

        let to_copy = buf.len().min(available.len());
        if let (Some(dst), Some(src)) = (buf.get_mut(..to_copy), available.get(..to_copy)) {
            dst.copy_from_slice(src);
            self.position = self.position.saturating_add(to_copy as u64);
            Ok(to_copy)
        } else {
            Ok(0)
        }
    }
}

impl Seek for HttpRangeMediaSource {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        let next = match pos {
            SeekFrom::Start(offset) => offset,
            SeekFrom::End(delta) => {
                let target = i128::from(self.total_len).saturating_add(i128::from(delta));
                if target < 0 {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "seek before start of stream",
                    ));
                }
                u64::try_from(target).unwrap_or(self.total_len)
            }
            SeekFrom::Current(delta) => {
                let target = i128::from(self.position).saturating_add(i128::from(delta));
                if target < 0 {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "seek before start of stream",
                    ));
                }
                u64::try_from(target).unwrap_or(self.total_len)
            }
        };

        self.position = next.min(self.total_len);
        Ok(self.position)
    }
}

impl MediaSource for HttpRangeMediaSource {
    fn is_seekable(&self) -> bool {
        true
    }

    fn byte_len(&self) -> Option<u64> {
        Some(self.total_len)
    }
}

fn parse_total_length(headers: &http::HeaderMap, fallback_len: u64) -> u64 {
    if let Some(cr) = headers.get(CONTENT_RANGE).and_then(|v| v.to_str().ok())
        && let Some((_, total_str)) = cr.rsplit_once('/')
        && let Ok(total) = total_str.trim().parse::<u64>()
    {
        return total;
    }

    if let Some(cl) = headers.get(CONTENT_LENGTH).and_then(|v| v.to_str().ok())
        && let Ok(len) = cl.trim().parse::<u64>()
    {
        return len;
    }

    fallback_len
}

fn apply_optional_decryption(
    encryption: Option<&StreamEncryption>,
    byte_offset: u64,
    data: &mut [u8],
) {
    let Some(StreamEncryption::Aes128Ctr { key, iv }) = encryption else {
        return;
    };
    if data.is_empty() {
        return;
    }

    let block_offset = u128::from(byte_offset / 16);
    let intra_block_skip = usize::try_from(byte_offset % 16).unwrap_or(0);
    let shifted_counter = u128::from_be_bytes(*iv)
        .wrapping_add(block_offset)
        .to_be_bytes();

    let mut cipher = Aes128Ctr::new(key.into(), (&shifted_counter).into());
    if intra_block_skip > 0 {
        let mut discard = [0u8; 16];
        if let Some(skip_slice) = discard.get_mut(..intra_block_skip) {
            cipher.apply_keystream(skip_slice);
        }
    }
    cipher.apply_keystream(data);
}
