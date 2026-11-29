//! Stream downloader for `dore-cli download`:
//! - Progressive HTTP streams with transparent on-the-fly `encraw` AES-128-CTR decryption
//! - HLS streams assembling `#EXT-X-MAP` initialization header + ordered `#EXTINF` media segments

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use dore_domain::{
    AudioCodec, ContainerHint, ProviderKind, ResolvedStream, StreamEncryption, StreamSource,
};
use dore_net::{NetClient, NetRequest, TimeoutKind};
use dore_provider_sc::{ByteRangeSpec, SoundCloudProvider};
use dore_provider_yandex::decrypt_aes128_ctr_at_offset;
use futures_util::StreamExt;
use http::{HeaderValue, header::RANGE};
use tokio::io::AsyncWriteExt;

/// Summary returned after successfully saving a decrypted/assembled media stream to disk.
#[derive(Debug, Clone)]
pub struct DownloadSummary {
    /// Final output file path.
    pub output_path: PathBuf,
    /// Total bytes written to disk.
    pub bytes_written: u64,
    /// Audio codec of the saved stream.
    pub codec: AudioCodec,
    /// Container format of the saved file.
    pub container: ContainerHint,
    /// Whether AES-128-CTR (`encraw`) decryption was performed on the fly.
    pub decrypted_encraw: bool,
    /// Number of HLS segments downloaded (`0` for progressive downloads).
    pub hls_segments: usize,
    /// Whether an `#EXT-X-MAP` initialization segment was prepended.
    pub used_init_map: bool,
}

/// Downloads a [`ResolvedStream`] into `output_path`, decrypting `encraw` or assembling HLS segments.
pub async fn download_resolved_stream(
    net: &NetClient,
    sc_provider: &SoundCloudProvider,
    provider_kind: ProviderKind,
    resolved: &ResolvedStream,
    output_path: &Path,
) -> Result<DownloadSummary> {
    if let Some(parent) = output_path.parent()
        && !parent.as_os_str().is_empty()
    {
        tokio::fs::create_dir_all(parent)
            .await
            .with_context(|| format!("не удалось создать каталог {}", parent.display()))?;
    }

    match &resolved.source {
        StreamSource::Progressive {
            url,
            encryption,
            container,
            ..
        } => {
            download_progressive(
                net,
                provider_kind,
                url,
                encryption.as_ref(),
                resolved.codec,
                *container,
                output_path,
            )
            .await
        }
        StreamSource::Hls {
            manifest_url,
            container,
        } => {
            download_hls(
                net,
                sc_provider,
                manifest_url,
                resolved.codec,
                *container,
                output_path,
            )
            .await
        }
    }
}

async fn download_progressive(
    net: &NetClient,
    provider_kind: ProviderKind,
    url: &str,
    encryption: Option<&StreamEncryption>,
    codec: AudioCodec,
    container: ContainerHint,
    output_path: &Path,
) -> Result<DownloadSummary> {
    let req = NetRequest::get(provider_kind, url).timeout_kind(TimeoutKind::StreamChunk);
    let response = net
        .open_stream(req)
        .await
        .context("не удалось открыть HTTP-поток для скачивания")?;

    let mut file = tokio::fs::File::create(output_path)
        .await
        .with_context(|| format!("не удалось создать файл {}", output_path.display()))?;

    let mut stream = response.bytes_stream();
    let mut offset: u64 = 0;

    while let Some(chunk_res) = stream.next().await {
        let chunk = chunk_res.context("обрыв соединения при чтении потока")?;
        if chunk.is_empty() {
            continue;
        }

        match encryption {
            Some(StreamEncryption::Aes128Ctr { key, iv }) => {
                let mut plain = chunk.to_vec();
                decrypt_aes128_ctr_at_offset(key, iv, offset, &mut plain);
                file.write_all(&plain)
                    .await
                    .context("ошибка записи расшифрованных данных на диск")?;
                offset = offset.saturating_add(plain.len() as u64);
            }
            None => {
                file.write_all(&chunk)
                    .await
                    .context("ошибка записи данных потока на диск")?;
                offset = offset.saturating_add(chunk.len() as u64);
            }
        }
    }

    file.flush().await.context("ошибка сброса буфера файла")?;

    Ok(DownloadSummary {
        output_path: output_path.to_path_buf(),
        bytes_written: offset,
        codec,
        container,
        decrypted_encraw: encryption.is_some(),
        hls_segments: 0,
        used_init_map: false,
    })
}

async fn download_hls(
    net: &NetClient,
    sc_provider: &SoundCloudProvider,
    manifest_url: &str,
    codec: AudioCodec,
    fallback_container: ContainerHint,
    output_path: &Path,
) -> Result<DownloadSummary> {
    let manifest = sc_provider
        .fetch_hls_manifest(manifest_url, fallback_container)
        .await
        .context("не удалось загрузить и разобрать HLS-манифест")?;

    let mut file = tokio::fs::File::create(output_path)
        .await
        .with_context(|| format!("не удалось создать файл {}", output_path.display()))?;

    let mut total_bytes: u64 = 0;
    let mut used_init_map = false;

    if let Some(init_map) = &manifest.primary_init_map {
        let init_req = build_range_request(&init_map.url, init_map.byte_range);
        let init_resp = net
            .send_bytes(init_req)
            .await
            .context("не удалось скачать init-сегмент #EXT-X-MAP")?;
        file.write_all(&init_resp.body)
            .await
            .context("ошибка записи init-сегмента #EXT-X-MAP")?;
        total_bytes = total_bytes.saturating_add(init_resp.body.len() as u64);
        used_init_map = true;
    }

    for seg in &manifest.segments {
        let seg_req = build_range_request(&seg.url, seg.byte_range);
        let seg_resp = net
            .send_bytes(seg_req)
            .await
            .with_context(|| format!("не удалось скачать HLS-сегмент #{}", seg.index))?;
        file.write_all(&seg_resp.body)
            .await
            .with_context(|| format!("ошибка записи HLS-сегмента #{}", seg.index))?;
        total_bytes = total_bytes.saturating_add(seg_resp.body.len() as u64);
    }

    file.flush().await.context("ошибка сброса буфера файла")?;

    Ok(DownloadSummary {
        output_path: output_path.to_path_buf(),
        bytes_written: total_bytes,
        codec,
        container: manifest.detected_container,
        decrypted_encraw: false,
        hls_segments: manifest.segments.len(),
        used_init_map,
    })
}

fn build_range_request(url: &str, byte_range: Option<ByteRangeSpec>) -> NetRequest {
    let mut req =
        NetRequest::get(ProviderKind::SoundCloud, url).timeout_kind(TimeoutKind::StreamChunk);
    if let Some(br) = byte_range
        && br.length > 0
    {
        let start = br.offset.unwrap_or(0);
        let end = start.saturating_add(br.length).saturating_sub(1);
        if let Ok(val) = HeaderValue::from_str(&format!("bytes={start}-{end}")) {
            req = req.header(RANGE, val);
        }
    }
    req
}
