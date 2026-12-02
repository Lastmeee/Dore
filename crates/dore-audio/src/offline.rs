//! Offline track downloader supporting Progressive (including Yandex `encraw` AES-128-CTR)
//! and HLS (`#EXT-X-MAP` + segments) streams with atomic `.part` file writes.

use std::path::{Path, PathBuf};

use dore_domain::{
    AudioCodec, ContainerHint, ProviderKind, ResolvedStream, StreamEncryption, StreamSource,
};
use dore_net::{NetClient, NetRequest, TimeoutKind};
use http::HeaderValue;
use http::header::RANGE;
use tokio::io::AsyncWriteExt;

use crate::crypto::apply_optional_decryption;
use crate::hls::{HlsByteRange, parse_hls_playlist};

/// Result of a completed offline track download.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OfflineDownloadResult {
    /// Final file path on disk.
    pub file_path: PathBuf,
    /// Total decrypted/assembled bytes written.
    pub bytes_written: u64,
    /// Container format of the saved file.
    pub container: ContainerHint,
    /// Audio codec of the saved file.
    pub codec: AudioCodec,
    /// Optional stream bitrate in kbps.
    pub bitrate_kbps: Option<u32>,
}

/// Returns the canonical file extension for a [`ContainerHint`].
#[must_use]
pub const fn offline_file_extension(container: ContainerHint) -> &'static str {
    match container {
        ContainerHint::Flac => "flac",
        ContainerHint::Mp3 => "mp3",
        ContainerHint::Adts => "aac",
        ContainerHint::Mp4 => "m4a",
        ContainerHint::Ogg => "ogg",
    }
}

/// Downloads `resolved` into `target_path` (writing to a `.part` temp file and renaming atomically).
pub async fn download_resolved_stream_to_file<F>(
    net: &NetClient,
    provider: ProviderKind,
    resolved: &ResolvedStream,
    target_path: &Path,
    mut on_progress: F,
) -> Result<OfflineDownloadResult, String>
where
    F: FnMut(u8) + Send,
{
    if let Some(parent) = target_path.parent() {
        tokio::fs::create_dir_all(parent)
            .await
            .map_err(|e| format!("не удалось создать папку загрузок: {e}"))?;
    }

    let part_path = PathBuf::from(format!("{}.part", target_path.display()));
    let res = match &resolved.source {
        StreamSource::Progressive {
            url,
            encryption,
            container,
            content_length,
        } => {
            download_progressive_to_part(
                net,
                provider,
                url,
                encryption.as_ref(),
                *container,
                *content_length,
                &part_path,
                &mut on_progress,
            )
            .await
        }
        StreamSource::Hls {
            manifest_url,
            container,
        } => {
            download_hls_to_part(
                net,
                provider,
                manifest_url,
                *container,
                &part_path,
                &mut on_progress,
            )
            .await
        }
    };

    match res {
        Ok((bytes_written, final_container)) => {
            tokio::fs::rename(&part_path, target_path)
                .await
                .map_err(|e| format!("не удалось сохранить файл загрузки: {e}"))?;
            on_progress(100);
            Ok(OfflineDownloadResult {
                file_path: target_path.to_path_buf(),
                bytes_written,
                container: final_container,
                codec: resolved.codec,
                bitrate_kbps: resolved.bitrate_kbps,
            })
        }
        Err(err) => {
            let _ = tokio::fs::remove_file(&part_path).await;
            Err(err)
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn download_progressive_to_part<F>(
    net: &NetClient,
    provider: ProviderKind,
    url: &str,
    encryption: Option<&StreamEncryption>,
    container: ContainerHint,
    content_length: Option<u64>,
    part_path: &Path,
    on_progress: &mut F,
) -> Result<(u64, ContainerHint), String>
where
    F: FnMut(u8) + Send,
{
    let req = NetRequest::get(provider, url)
        .timeout_kind(TimeoutKind::StreamChunk)
        .bypass_circuit_breaker();
    let mut response = net.open_stream(req).await.map_err(|e| e.to_string())?;
    let total_len = content_length.or_else(|| response.content_length());

    let mut file = tokio::fs::File::create(part_path)
        .await
        .map_err(|e| format!("ошибка создания файла: {e}"))?;

    let mut written: u64 = 0;
    let mut last_pct: u8 = 0;

    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|e| format!("ошибка чтения потока: {e}"))?
    {
        if encryption.is_some() {
            let mut plain = chunk.to_vec();
            apply_optional_decryption(encryption, written, &mut plain);
            file.write_all(&plain)
                .await
                .map_err(|e| format!("ошибка записи на диск: {e}"))?;
        } else {
            file.write_all(&chunk)
                .await
                .map_err(|e| format!("ошибка записи на диск: {e}"))?;
        }
        written = written.saturating_add(chunk.len() as u64);
        if let Some(total) = total_len
            && total > 0
        {
            let pct = u8::try_from((written.saturating_mul(100) / total).min(99)).unwrap_or(99);
            if pct >= last_pct.saturating_add(5) {
                last_pct = pct;
                on_progress(pct);
            }
        }
    }

    file.flush()
        .await
        .map_err(|e| format!("ошибка сброса буфера файла: {e}"))?;
    Ok((written, container))
}

async fn download_hls_to_part<F>(
    net: &NetClient,
    provider: ProviderKind,
    manifest_url: &str,
    fallback_container: ContainerHint,
    part_path: &Path,
    on_progress: &mut F,
) -> Result<(u64, ContainerHint), String>
where
    F: FnMut(u8) + Send,
{
    let manifest_req = NetRequest::get(provider, manifest_url)
        .timeout_kind(TimeoutKind::StreamChunk)
        .bypass_circuit_breaker();
    let manifest_bytes = net
        .send_bytes(manifest_req)
        .await
        .map_err(|e| format!("не удалось скачать HLS-манифест: {e}"))?;
    let manifest_text = String::from_utf8(manifest_bytes.body.to_vec())
        .map_err(|e| format!("некорректный UTF-8 в HLS-манифесте: {e}"))?;
    let manifest = parse_hls_playlist(&manifest_text, manifest_url, fallback_container)
        .map_err(|e| e.to_string())?;

    if manifest.segments.is_empty() {
        return Err("HLS-манифест не содержит сегментов".to_owned());
    }

    let mut file = tokio::fs::File::create(part_path)
        .await
        .map_err(|e| format!("ошибка создания файла: {e}"))?;
    let mut written: u64 = 0;

    if let Some(init_map) = &manifest.primary_init_map {
        let req = build_range_request(provider, &init_map.url, init_map.byte_range);
        let bytes = net
            .send_bytes(req)
            .await
            .map_err(|e| format!("ошибка загрузки init-сегмента: {e}"))?;
        file.write_all(&bytes.body)
            .await
            .map_err(|e| format!("ошибка записи init-сегмента: {e}"))?;
        written = written.saturating_add(bytes.body.len() as u64);
    }

    let total_segments = manifest.segments.len();
    for (idx, seg) in manifest.segments.iter().enumerate() {
        let req = build_range_request(provider, &seg.url, seg.byte_range);
        let bytes = net
            .send_bytes(req)
            .await
            .map_err(|e| format!("ошибка загрузки сегмента {idx}: {e}"))?;
        file.write_all(&bytes.body)
            .await
            .map_err(|e| format!("ошибка записи сегмента {idx}: {e}"))?;
        written = written.saturating_add(bytes.body.len() as u64);

        let pct = u8::try_from(
            ((idx + 1)
                .saturating_mul(99)
                .checked_div(total_segments)
                .unwrap_or(99))
            .min(99),
        )
        .unwrap_or(99);
        on_progress(pct);
    }

    file.flush()
        .await
        .map_err(|e| format!("ошибка сброса буфера файла: {e}"))?;
    Ok((written, manifest.container))
}

fn build_range_request(
    provider: ProviderKind,
    url: &str,
    range: Option<HlsByteRange>,
) -> NetRequest {
    let mut req = NetRequest::get(provider, url)
        .timeout_kind(TimeoutKind::StreamChunk)
        .bypass_circuit_breaker();
    if let Some(r) = range {
        let header_val = match r.offset {
            Some(start) => format!(
                "bytes={start}-{}",
                start.saturating_add(r.length).saturating_sub(1)
            ),
            None => format!("bytes=0-{}", r.length.saturating_sub(1)),
        };
        if let Ok(val) = HeaderValue::from_str(&header_val) {
            req = req.header(RANGE, val);
        }
    }
    req
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use chrono::Utc;
    use dore_net::NetClientConfig;
    use tempfile::TempDir;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    use super::*;
    use crate::crypto::decrypt_aes128_ctr_at_offset;

    #[tokio::test]
    async fn downloads_and_decrypts_encraw_progressive_stream_atomically() {
        let plaintext = b"Dore Offline FLAC Payload 1234567890!".to_vec();
        let key = [0x42u8; 16];
        let iv = [0x11u8; 16];
        let mut encrypted = plaintext.clone();
        decrypt_aes128_ctr_at_offset(&key, &iv, 0, &mut encrypted);

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let body = encrypted.clone();
        tokio::spawn(async move {
            if let Ok((mut sock, _)) = listener.accept().await {
                let mut req_buf = [0u8; 1024];
                let _ = sock.read(&mut req_buf).await;
                let header = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = sock.write_all(header.as_bytes()).await;
                let _ = sock.write_all(&body).await;
            }
        });

        let tmp = TempDir::new().unwrap();
        let target = tmp.path().join("track.flac");
        let net = NetClient::new(NetClientConfig::default()).unwrap();
        let resolved = ResolvedStream {
            source: StreamSource::Progressive {
                url: format!("http://{addr}/track.flac"),
                encryption: Some(StreamEncryption::Aes128Ctr { key, iv }),
                container: ContainerHint::Flac,
                content_length: Some(encrypted.len() as u64),
            },
            codec: AudioCodec::Flac,
            bitrate_kbps: Some(1000),
            expires_at: Some(Utc::now() + chrono::Duration::minutes(5)),
            loudness: None,
        };

        let mut progress_vals = Vec::new();
        let out = download_resolved_stream_to_file(
            &net,
            ProviderKind::Yandex,
            &resolved,
            &target,
            |pct| progress_vals.push(pct),
        )
        .await
        .unwrap();

        assert_eq!(out.bytes_written, plaintext.len() as u64);
        assert_eq!(progress_vals.last().copied(), Some(100));
        assert_eq!(std::fs::read(&target).unwrap(), plaintext);
        assert!(!PathBuf::from(format!("{}.part", target.display())).exists());
    }
}
