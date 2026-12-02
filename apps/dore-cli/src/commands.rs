//! Implementation of `dore-cli` subcommands for Stage 0 / Block A API diagnostics.

use std::fs::File;
use std::io::{self, BufRead, Cursor, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use chrono::Utc;
use dore_audio::{AudioDecoderSession, HttpRangeMediaSource, PlayOptions, play_session_blocking};
use dore_domain::{
    AuthProvider, ContainerHint, LikedSyncSnapshot, MusicProvider, ProviderKind, QualityPreference,
    RadioWaveProvider, SecretToken, StreamSource, TrackAvailability, TrackUri, UnifiedTrack,
    UserLibraryProvider, WaveFeedbackEvent, WaveFeedbackKind, WaveSeed, WaveSettings,
};
use dore_net::{NetClient, NetRequest, TimeoutKind};
use dore_provider_sc::SoundCloudProvider;
use dore_provider_yandex::YandexMusicProvider;
use dore_search::{ProviderSearchStatus, SearchAggregator, SearchConfig, SearchScope};

use crate::download::download_resolved_stream;
use crate::token_store::{delete_yandex_token, save_yandex_token};

/// Shared runtime services constructed from CLI global flags.
pub struct CliContext {
    pub net: NetClient,
    pub yandex: Arc<YandexMusicProvider>,
    pub soundcloud: Arc<SoundCloudProvider>,
}

/// Validates and stores a Yandex OAuth token via `--token` or interactive stdin input.
pub async fn cmd_login(ctx: &CliContext, token_arg: Option<String>, no_save: bool) -> Result<()> {
    let raw_token = match token_arg {
        Some(t) if !t.trim().is_empty() => t,
        _ => {
            print!("Вставьте OAuth-токен Яндекс Музыки и нажмите Enter: ");
            let _ = io::stdout().flush();
            let mut line = String::new();
            io::stdin()
                .lock()
                .read_line(&mut line)
                .context("не удалось прочитать токен из stdin")?;
            line
        }
    };

    let secret =
        SecretToken::new(raw_token).context("токен пуст или содержит недопустимые символы")?;
    let account = ctx
        .yandex
        .set_token(secret.clone())
        .await
        .context("проверка токена в Яндекс Музыке не удалась")?;

    println!("Вход выполнен успешно:");
    print_account(&account);

    if no_save {
        println!("Токен не сохранён в системное хранилище (--no-save).");
        return Ok(());
    }

    match save_yandex_token(&secret) {
        Ok(()) => println!("Токен сохранён в системное хранилище ключей (keyring)."),
        Err(err) => {
            eprintln!("Предупреждение: не удалось сохранить токен в keyring ({err}).");
            eprintln!("Вы можете передавать его через переменную окружения DORE_YANDEX_TOKEN.");
        }
    }

    Ok(())
}

/// Removes the stored Yandex token from keyring.
pub async fn cmd_logout(ctx: &CliContext) -> Result<()> {
    ctx.yandex.logout().await?;
    match delete_yandex_token() {
        Ok(true) => println!("Токен удалён из системного хранилища."),
        Ok(false) => println!("Сохранённый токен в системном хранилище не найден."),
        Err(err) => eprintln!("Предупреждение: ошибка очистки keyring ({err})."),
    }
    Ok(())
}

/// Checks the active Yandex token and prints `uid`, `login`, and `has_plus`.
pub async fn cmd_whoami(ctx: &CliContext) -> Result<()> {
    let account = ctx
        .yandex
        .validate_token()
        .await
        .context("токен отсутствует или недействителен (выполните `dore-cli login`)")?;
    print_account(&account);
    Ok(())
}

/// Runs unified parallel search across Yandex Music and SoundCloud via `dore-search`.
pub async fn cmd_search(
    ctx: &CliContext,
    query: &str,
    scope: SearchScope,
    limit: usize,
    timeout_ms: u64,
) -> Result<()> {
    let providers: Vec<Arc<dyn MusicProvider>> = vec![
        Arc::clone(&ctx.yandex) as Arc<dyn MusicProvider>,
        Arc::clone(&ctx.soundcloud) as Arc<dyn MusicProvider>,
    ];
    let aggregator = SearchAggregator::new(
        providers,
        SearchConfig {
            per_provider_timeout: Duration::from_millis(timeout_ms.max(200)),
            per_provider_limit: limit.max(10),
            max_results: limit.max(1),
        },
    );

    let response = aggregator
        .search_latest(query, scope)
        .await
        .context("поиск был прерван")?;

    println!(
        "Запрос: \"{}\" ({} результатов)",
        response.query,
        response.hits.len()
    );
    for report in &response.providers {
        let status_label = match &report.status {
            ProviderSearchStatus::Ok { fetched } => format!("OK ({fetched})"),
            ProviderSearchStatus::TimedOut => "TIMEOUT".to_owned(),
            ProviderSearchStatus::Degraded(err) => format!("DEGRADED ({err})"),
            ProviderSearchStatus::Skipped => "SKIPPED".to_owned(),
        };
        println!(
            "  [{}] {} ({} мс)",
            report.provider,
            status_label,
            report.elapsed.as_millis()
        );
    }

    if response.hits.is_empty() {
        println!("Ничего не найдено.");
        return Ok(());
    }

    println!();
    for (idx, hit) in response.hits.iter().enumerate() {
        let t = &hit.track;
        let alt_note = if hit.alternates.is_empty() {
            String::new()
        } else {
            format!(" [+{} alt]", hit.alternates.len())
        };
        println!(
            "{:>2}. [{}] {} — {} ({}) | {}{} | {}",
            idx + 1,
            t.uri,
            t.artists_display(),
            t.title,
            format_duration_ms(t.duration_ms),
            format_availability(t.availability),
            alt_note,
            format_loudness(t),
        );
    }

    Ok(())
}

/// Resolves a `TrackUri` to a playable stream descriptor and optionally inspects HLS `#EXT-X-MAP`.
pub async fn cmd_resolve(
    ctx: &CliContext,
    uri: &TrackUri,
    quality: QualityPreference,
    inspect_hls: bool,
) -> Result<()> {
    let resolved = resolve_for_uri(ctx, uri, quality).await?;

    println!("URI:      {uri}");
    println!("Кодек:    {:?}", resolved.codec);
    println!(
        "Битрейт:  {}",
        resolved.bitrate_kbps.map_or_else(
            || "переменный/неизвестно".to_owned(),
            |b| format!("{b} kbps")
        )
    );
    if let Some(exp) = resolved.expires_at {
        println!("Истекает: {}", exp.to_rfc3339());
    }

    match &resolved.source {
        StreamSource::Progressive {
            url,
            encryption,
            container,
            content_length,
        } => {
            println!("Транспорт: progressive ({container:?})");
            println!(
                "Шифрование: {}",
                if encryption.is_some() {
                    "AES-128-CTR (encraw, ключ скрыт)"
                } else {
                    "нет"
                }
            );
            if let Some(len) = content_length {
                println!("Размер:    {len} байт");
            }
            println!("URL:       {}", dore_net::redact_url_str(url, None));
        }
        StreamSource::Hls {
            manifest_url,
            container,
        } => {
            println!("Транспорт: HLS ({container:?})");
            println!(
                "Манифест:  {}",
                dore_net::redact_url_str(manifest_url, None)
            );

            if inspect_hls {
                let parsed = ctx
                    .soundcloud
                    .fetch_hls_manifest(manifest_url, *container)
                    .await
                    .context("не удалось разобрать HLS-манифест")?;
                println!("HLS контейнер: {:?}", parsed.detected_container);
                println!("HLS сегментов: {}", parsed.segments.len());
                println!(
                    "HLS длительность: {}",
                    format_duration_ms(parsed.total_duration.as_millis() as u64)
                );
                println!(
                    "#EXT-X-MAP: {}",
                    parsed
                        .primary_init_map
                        .as_ref()
                        .map_or("нет", |m| m.url.as_str())
                );
            }
        }
    }

    Ok(())
}

/// Resolves and saves a decrypted (or HLS-assembled) audio file to disk.
pub async fn cmd_download(
    ctx: &CliContext,
    uri: &TrackUri,
    output: PathBuf,
    quality: QualityPreference,
) -> Result<()> {
    let resolved = resolve_for_uri(ctx, uri, quality).await?;
    let summary = download_resolved_stream(
        &ctx.net,
        &ctx.soundcloud,
        uri.provider(),
        &resolved,
        &output,
    )
    .await?;

    println!("Файл сохранён: {}", summary.output_path.display());
    println!("Размер:        {} байт", summary.bytes_written);
    println!(
        "Кодек:         {:?} ({:?})",
        summary.codec, summary.container
    );
    if summary.decrypted_encraw {
        println!("Расшифровка:   AES-128-CTR (encraw) выполнена на лету");
    }
    if summary.hls_segments > 0 {
        println!(
            "HLS сборка:    {} сегментов (#EXT-X-MAP: {})",
            summary.hls_segments,
            if summary.used_init_map {
                "да"
            } else {
                "нет"
            }
        );
    }

    Ok(())
}

/// Inspects or modifies Yandex liked tracks (`fetch_liked_tracks`, `set_tracks_liked`).
pub async fn cmd_likes(
    ctx: &CliContext,
    limit: usize,
    since_revision: Option<u64>,
    add_ids: &[String],
    remove_ids: &[String],
) -> Result<()> {
    if !add_ids.is_empty() {
        let rev = ctx
            .yandex
            .set_tracks_liked(add_ids, true)
            .await
            .context("не удалось добавить треки в «Мне нравится»")?;
        println!(
            "Добавлено {} трек(ов). Новая ревизия лайков: {rev}",
            add_ids.len()
        );
    }

    if !remove_ids.is_empty() {
        let rev = ctx
            .yandex
            .set_tracks_liked(remove_ids, false)
            .await
            .context("не удалось удалить треки из «Мне нравится»")?;
        println!(
            "Удалено {} трек(ов). Новая ревизия лайков: {rev}",
            remove_ids.len()
        );
    }

    if !add_ids.is_empty() || !remove_ids.is_empty() {
        return Ok(());
    }

    let snapshot = ctx
        .yandex
        .fetch_liked_tracks(since_revision)
        .await
        .context("не удалось получить список лайков Яндекс Музыки")?;

    match snapshot {
        LikedSyncSnapshot::Unchanged { revision } => {
            println!("Лайки не изменились (ревизия {revision}).");
        }
        LikedSyncSnapshot::Updated { revision, entries } => {
            println!(
                "Ревизия лайков: {revision} (всего треков: {})",
                entries.len()
            );
            let sample_ids: Vec<String> = entries
                .iter()
                .take(limit)
                .map(|e| e.native_id.clone())
                .collect();

            if !sample_ids.is_empty() {
                let tracks = ctx
                    .yandex
                    .get_tracks(&sample_ids)
                    .await
                    .context("не удалось загрузить метаданные лайкнутых треков")?;
                for (idx, t) in tracks.iter().enumerate() {
                    println!(
                        "{:>2}. [{}] {} — {} ({}) | {}",
                        idx + 1,
                        t.uri,
                        t.artists_display(),
                        t.title,
                        format_duration_ms(t.duration_ms),
                        format_loudness(t),
                    );
                }
            }
        }
    }

    Ok(())
}

/// Lists user cloud playlists or fetches the full track list of one playlist (`--kind`).
pub async fn cmd_playlists(ctx: &CliContext, kind: Option<&str>) -> Result<()> {
    if let Some(playlist_kind) = kind {
        let full = ctx
            .yandex
            .fetch_playlist(playlist_kind)
            .await
            .with_context(|| format!("не удалось загрузить плейлист kind={playlist_kind}"))?;

        println!(
            "Плейлист \"{}\" (kind={}, ревизия={}, треков={})",
            full.summary.title,
            full.summary.playlist_kind,
            full.summary.revision,
            full.tracks.len()
        );
        for (idx, t) in full.tracks.iter().enumerate() {
            println!(
                "{:>2}. [{}] {} — {} ({})",
                idx + 1,
                t.uri,
                t.artists_display(),
                t.title,
                format_duration_ms(t.duration_ms),
            );
        }
        return Ok(());
    }

    let playlists = ctx
        .yandex
        .fetch_user_playlists()
        .await
        .context("не удалось получить список плейлистов")?;

    println!("Облачные плейлисты Яндекс Музыки ({}):", playlists.len());
    for pl in &playlists {
        println!(
            "  kind={:<6} rev={:<4} ({:>3} трек.) — {}",
            pl.playlist_kind, pl.revision, pl.track_count, pl.title
        );
    }

    Ok(())
}

/// Runs a multi-batch "Моя волна" session (`start_wave` + `next_batch` + Rotor feedback).
pub async fn cmd_wave(
    ctx: &CliContext,
    raw_seed: &str,
    batches: usize,
    settings: WaveSettings,
    send_feedback: bool,
) -> Result<()> {
    let total_batches = batches.max(1);
    let seed = parse_wave_seed(raw_seed);
    let session = ctx
        .yandex
        .start_wave(&[seed], &settings)
        .await
        .context("не удалось запустить сессию «Моей волны»")?;

    println!(
        "Сессия волны запущена: session_id={} (station={})",
        session.session_id, session.station_id
    );

    if send_feedback {
        ctx.yandex
            .send_feedback(
                &session,
                WaveFeedbackEvent {
                    timestamp: Utc::now(),
                    from: "dore-cli".to_owned(),
                    kind: WaveFeedbackKind::RadioStarted,
                },
            )
            .await
            .context("не удалось отправить feedback RadioStarted")?;
        println!("  -> feedback: RadioStarted OK");
    }

    let mut recent_queue: Vec<String> = Vec::new();
    let mut current_batch = session.initial_batch.clone();

    for batch_num in 1..=total_batches {
        println!(
            "\n--- Батч {batch_num}/{total_batches} (batch_id={}, треков={}) ---",
            current_batch.batch_id,
            current_batch.tracks.len()
        );

        for (idx, item) in current_batch.tracks.iter().enumerate() {
            let t = &item.track;
            let heart = if item.liked { "♥" } else { " " };
            println!(
                "  {:>2}. {heart} [{}] {} — {} ({})",
                idx + 1,
                t.uri,
                t.artists_display(),
                t.title,
                format_duration_ms(t.duration_ms),
            );
            recent_queue.push(t.native_id().to_owned());
        }

        if send_feedback && let Some(first_item) = current_batch.tracks.first() {
            let track_id = first_item.track.native_id().to_owned();
            let batch_id = current_batch.batch_id.clone();

            ctx.yandex
                .send_feedback(
                    &session,
                    WaveFeedbackEvent {
                        timestamp: Utc::now(),
                        from: "dore-cli".to_owned(),
                        kind: WaveFeedbackKind::TrackStarted {
                            track_id: track_id.clone(),
                            batch_id: batch_id.clone(),
                        },
                    },
                )
                .await
                .context("не удалось отправить feedback TrackStarted")?;

            ctx.yandex
                .send_feedback(
                    &session,
                    WaveFeedbackEvent {
                        timestamp: Utc::now(),
                        from: "dore-cli".to_owned(),
                        kind: WaveFeedbackKind::TrackFinished {
                            track_id: track_id.clone(),
                            batch_id,
                            total_played: first_item.track.duration(),
                        },
                    },
                )
                .await
                .context("не удалось отправить feedback TrackFinished")?;

            println!("  -> feedback: TrackStarted + TrackFinished ({track_id}) OK");
        }

        if batch_num < total_batches {
            current_batch = ctx
                .yandex
                .next_batch(&session, &recent_queue)
                .await
                .with_context(|| format!("не удалось получить батч #{}", batch_num + 1))?;
        }
    }

    Ok(())
}

/// Plays a local audio file (`MP3`/`AAC`/`FLAC`/`flac-mp4`/`Ogg Opus`), direct HTTP URL,
/// or `TrackUri` directly over the network with optional seeking through `dore-audio` (`symphonia` + `libopus` + `cpal`).
pub async fn cmd_play(
    ctx: &CliContext,
    target: &str,
    quality: QualityPreference,
    seek_secs: Option<f64>,
    max_secs: Option<f64>,
    volume: f32,
) -> Result<()> {
    let options = PlayOptions {
        seek_to: seek_secs
            .filter(|&s| s.is_finite() && s >= 0.0)
            .map(Duration::from_secs_f64),
        max_duration: max_secs
            .filter(|&s| s.is_finite() && s > 0.0)
            .map(Duration::from_secs_f64),
        volume: volume.clamp(0.0, 1.0),
    };

    let rt_handle = tokio::runtime::Handle::current();

    if target.starts_with("dore://") {
        let uri = parse_track_uri(target)?;
        let resolved = resolve_for_uri(ctx, &uri, quality).await?;
        let net = ctx.net.clone();
        let sc = Arc::clone(&ctx.soundcloud);
        let provider = uri.provider();

        let report = match resolved.source {
            StreamSource::Progressive {
                url,
                encryption,
                container,
                ..
            } => tokio::task::spawn_blocking(move || -> Result<_> {
                let source = HttpRangeMediaSource::open(net, rt_handle, provider, url, encryption)
                    .context("не удалось открыть сетевой поток")?;
                let session = AudioDecoderSession::open(Box::new(source), Some(container), None)
                    .context("не удалось инициализировать декодер потока")?;
                play_session_blocking(session, options).context("ошибка воспроизведения потока")
            })
            .await
            .context("поток воспроизведения аварийно завершился")??,
            StreamSource::Hls {
                manifest_url,
                container,
            } => {
                // Prototype A7 HLS playback: buffer `#EXT-X-MAP` + segments and feed Symphonia
                let manifest = sc
                    .fetch_hls_manifest(&manifest_url, container)
                    .await
                    .context("не удалось загрузить HLS-манифест")?;
                let mut assembled = Vec::new();
                if let Some(init_map) = &manifest.primary_init_map {
                    let init = net
                        .send_bytes(
                            NetRequest::get(ProviderKind::SoundCloud, &init_map.url)
                                .timeout_kind(TimeoutKind::StreamChunk),
                        )
                        .await
                        .context("не удалось скачать init-сегмент #EXT-X-MAP")?;
                    assembled.extend_from_slice(&init.body);
                }
                for seg in &manifest.segments {
                    let part = net
                        .send_bytes(
                            NetRequest::get(ProviderKind::SoundCloud, &seg.url)
                                .timeout_kind(TimeoutKind::StreamChunk),
                        )
                        .await
                        .with_context(|| {
                            format!("не удалось скачать HLS-сегмент #{}", seg.index)
                        })?;
                    assembled.extend_from_slice(&part.body);
                }
                let detected = manifest.detected_container;
                tokio::task::spawn_blocking(move || -> Result<_> {
                    let session = AudioDecoderSession::open(
                        Box::new(Cursor::new(assembled)),
                        Some(detected),
                        None,
                    )
                    .context("не удалось декодировать собранный HLS-поток")?;
                    play_session_blocking(session, options).context("ошибка воспроизведения HLS")
                })
                .await
                .context("поток воспроизведения аварийно завершился")??
            }
        };

        print_playback_report(&report);
        return Ok(());
    }

    if target.starts_with("http://") || target.starts_with("https://") {
        let net = ctx.net.clone();
        let url = target.to_owned();
        let hint = infer_container_from_path(target);
        let report = tokio::task::spawn_blocking(move || -> Result<_> {
            let source =
                HttpRangeMediaSource::open(net, rt_handle, ProviderKind::Yandex, url, None)
                    .context("не удалось открыть HTTP-поток")?;
            let session = AudioDecoderSession::open(Box::new(source), hint, None)
                .context("не удалось открыть декодер HTTP-потока")?;
            play_session_blocking(session, options).context("ошибка воспроизведения HTTP-потока")
        })
        .await
        .context("поток воспроизведения аварийно завершился")??;
        print_playback_report(&report);
        return Ok(());
    }

    let path = PathBuf::from(target);
    let ext_hint = path
        .extension()
        .and_then(|e| e.to_str())
        .map(ToOwned::to_owned);
    let hint = infer_container_from_path(target);
    let report = tokio::task::spawn_blocking(move || -> Result<_> {
        let file = File::open(&path)
            .with_context(|| format!("не удалось открыть локальный файл {}", path.display()))?;
        let session = AudioDecoderSession::open(Box::new(file), hint, ext_hint.as_deref())
            .context("не удалось открыть декодер локального файла")?;
        play_session_blocking(session, options).context("ошибка воспроизведения файла")
    })
    .await
    .context("поток воспроизведения аварийно завершился")??;

    print_playback_report(&report);
    Ok(())
}

fn infer_container_from_path(raw: &str) -> Option<ContainerHint> {
    let clean = raw.split('?').next().unwrap_or(raw);
    let ext = Path::new(clean)
        .extension()
        .and_then(|e| e.to_str())?
        .to_ascii_lowercase();
    match ext.as_str() {
        "mp3" => Some(ContainerHint::Mp3),
        "aac" => Some(ContainerHint::Adts),
        "flac" => Some(ContainerHint::Flac),
        "mp4" | "m4a" | "m4s" => Some(ContainerHint::Mp4),
        "ogg" | "opus" => Some(ContainerHint::Ogg),
        _ => None,
    }
}

fn print_playback_report(report: &dore_audio::PlaybackReport) {
    println!(
        "Воспроизведение завершено: формат={}, декодер={}, {} Гц / {} кан.",
        report.stream_info.format_name,
        report.stream_info.decoder_name,
        report.stream_info.sample_rate,
        report.stream_info.channels,
    );
    println!(
        "Устройство вывода: {} ({} Гц / {} кан., выведено {} фреймов)",
        report.output_device,
        report.output_sample_rate,
        report.output_channels,
        report.frames_played,
    );
}

async fn resolve_for_uri(
    ctx: &CliContext,
    uri: &TrackUri,
    quality: QualityPreference,
) -> Result<dore_domain::ResolvedStream> {
    match uri.provider() {
        ProviderKind::Yandex => ctx
            .yandex
            .resolve_stream(uri.native_id(), quality)
            .await
            .with_context(|| format!("ошибка резолва потока Яндекс Музыки для {uri}")),
        ProviderKind::SoundCloud => ctx
            .soundcloud
            .resolve_stream(uri.native_id(), quality)
            .await
            .with_context(|| format!("ошибка резолва потока SoundCloud для {uri}")),
        ProviderKind::Local => anyhow::bail!("локальные треки ({uri}) не требуют сетевого резолва"),
    }
}

fn parse_wave_seed(raw: &str) -> WaveSeed {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("user:onyourwave") {
        return WaveSeed::OnYourWave;
    }
    if let Some(rest) = trimmed.strip_prefix("genre:") {
        return WaveSeed::Genre(rest.to_owned());
    }
    if let Some(rest) = trimmed.strip_prefix("mood:") {
        return WaveSeed::Mood(rest.to_owned());
    }
    if let Some(rest) = trimmed.strip_prefix("track:") {
        return WaveSeed::Track(rest.to_owned());
    }
    if let Some(rest) = trimmed.strip_prefix("artist:") {
        return WaveSeed::Artist(rest.to_owned());
    }
    WaveSeed::Custom(trimmed.to_owned())
}

fn print_account(acc: &dore_domain::AccountInfo) {
    println!("  Провайдер: {}", acc.provider);
    println!("  UID:       {}", acc.uid);
    println!("  Логин:     {}", acc.login);
    if let Some(name) = &acc.display_name {
        println!("  Имя:       {name}");
    }
    println!(
        "  Плюс:      {}",
        if acc.has_plus {
            "активен (lossless FLAC доступен)"
        } else {
            "нет (откат на AAC/MP3)"
        }
    );
}

fn format_duration_ms(ms: u64) -> String {
    let total_secs = ms / 1000;
    let mins = total_secs / 60;
    let secs = total_secs % 60;
    format!("{mins:02}:{secs:02}")
}

fn format_availability(avail: TrackAvailability) -> String {
    match avail {
        TrackAvailability::Available => "OK".to_owned(),
        TrackAvailability::Unavailable(reason) => format!("UNAVAILABLE:{reason}"),
    }
}

fn format_loudness(track: &UnifiedTrack) -> String {
    match track.loudness {
        Some(l) => format!("r128={:.2} LUFS", l.integrated_lufs),
        None => "r128=—".to_owned(),
    }
}

/// Helper validating a non-empty `TrackUri` parsed from CLI input.
pub fn parse_track_uri(raw: &str) -> Result<TrackUri> {
    let uri: TrackUri = raw
        .trim()
        .parse()
        .with_context(|| format!("некорректный TrackUri '{raw}' (ожидается dore://yandex/<id> или dore://soundcloud/<id>)"))?;
    if uri.native_id().is_empty() {
        bail!("пустой идентификатор трека в URI");
    }
    Ok(uri)
}
