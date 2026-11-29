#![forbid(unsafe_code)]

//! Dore CLI tool for Stage 0 / Block A API verification, stream resolution,
//! `encraw`/HLS downloading, likes/playlists sync checks, and "Моя волна" diagnostics.

mod commands;
mod download;
mod token_store;

use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{Context, Result};
use clap::{Parser, Subcommand, ValueEnum};
use dore_domain::{ProviderKind, QualityPreference, WaveSettings};
use dore_net::{NetClient, NetClientConfig, RedactingWriter};
use dore_provider_sc::{SoundCloudProvider, SoundCloudProviderConfig};
use dore_provider_yandex::{YandexMusicProvider, YandexProviderConfig};
use dore_search::SearchScope;

use crate::commands::{
    CliContext, cmd_download, cmd_likes, cmd_login, cmd_logout, cmd_play, cmd_playlists,
    cmd_resolve, cmd_search, cmd_wave, cmd_whoami, parse_track_uri,
};
use crate::token_store::load_yandex_token;

#[derive(Debug, Parser)]
#[command(
    name = "dore-cli",
    version,
    about = "Консольный инструмент проверки API, потоков и «Моей волны» Dore"
)]
struct Cli {
    /// Yandex OAuth token override (also read from `DORE_YANDEX_TOKEN` or OS keyring).
    #[arg(long, env = "DORE_YANDEX_TOKEN", hide_env_values = true, global = true)]
    yandex_token: Option<String>,

    /// Optional HTTP(S) proxy URL (e.g. `http://127.0.0.1:8080`).
    #[arg(long, env = "DORE_PROXY_URL", global = true)]
    proxy: Option<String>,

    /// Allow requesting `flac-mp4` from Yandex `/get-file-info` (enabled by default after Stage A7 verification).
    #[arg(long, default_value_t = true, global = true)]
    allow_flac_mp4: bool,

    /// Enable verbose debug logs (tokens and signatures remain masked).
    #[arg(short, long, global = true)]
    verbose: bool,

    /// Advanced override for Yandex API base URL (used for local testing).
    #[arg(long, hide = true, global = true)]
    yandex_base_url: Option<String>,

    /// Advanced override for SoundCloud API base URL (used for local testing).
    #[arg(long, hide = true, global = true)]
    sc_api_base_url: Option<String>,

    /// Advanced override for SoundCloud web base URL (used for local testing).
    #[arg(long, hide = true, global = true)]
    sc_web_base_url: Option<String>,

    #[command(subcommand)]
    command: Commands,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum SourceArg {
    All,
    Yandex,
    Soundcloud,
}

impl From<SourceArg> for SearchScope {
    fn from(value: SourceArg) -> Self {
        match value {
            SourceArg::All => Self::All,
            SourceArg::Yandex => Self::Only(ProviderKind::Yandex),
            SourceArg::Soundcloud => Self::Only(ProviderKind::SoundCloud),
        }
    }
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum QualityArg {
    Lossless,
    High,
    Economy,
}

impl From<QualityArg> for QualityPreference {
    fn from(value: QualityArg) -> Self {
        match value {
            QualityArg::Lossless => Self::Lossless,
            QualityArg::High => Self::High,
            QualityArg::Economy => Self::Economy,
        }
    }
}

#[derive(Debug, Subcommand)]
enum Commands {
    /// Ручной вход по OAuth-токену Яндекс Музыки (валидация + сохранение в keyring).
    Login {
        /// Токен (если не указан, будет запрошен из stdin).
        #[arg(long)]
        token: Option<String>,
        /// Только проверить токен, не сохраняя его в системное хранилище.
        #[arg(long)]
        no_save: bool,
    },
    /// Удалить сохранённый токен Яндекс Музыки из системного хранилища.
    Logout,
    /// Проверить текущий токен Яндекс Музыки (`uid`, логин, наличие Плюса).
    Whoami,
    /// Единый параллельный поиск треков по Яндекс Музыке и SoundCloud.
    Search {
        /// Поисковый запрос.
        query: String,
        /// Фильтр источника (`all`, `yandex`, `soundcloud`).
        #[arg(long, value_enum, default_value_t = SourceArg::All)]
        source: SourceArg,
        /// Максимальное количество результатов.
        #[arg(long, default_value_t = 15)]
        limit: usize,
        /// Таймаут на каждый провайдер в миллисекундах.
        #[arg(long, default_value_t = 2500)]
        timeout_ms: u64,
    },
    /// Получить ссылку и метаданные аудиопотока для `TrackUri` (`dore://yandex/...` или `dore://soundcloud/...`).
    Resolve {
        /// Универсальный URI трека (`dore://yandex/123` или `dore://soundcloud/456`).
        uri: String,
        /// Предпочитаемое качество потока.
        #[arg(long, value_enum, default_value_t = QualityArg::Lossless)]
        quality: QualityArg,
        /// Пропустить разбор HLS-манифеста `#EXT-X-MAP` (по умолчанию включён для HLS).
        #[arg(long)]
        no_inspect_hls: bool,
    },
    /// Скачать трек и сохранить расшифрованный (`encraw`) / собранный (`HLS`) аудиофайл на диск.
    Download {
        /// Универсальный URI трека.
        uri: String,
        /// Путь к выходному аудиофайлу.
        #[arg(short, long)]
        output: PathBuf,
        /// Предпочитаемое качество потока.
        #[arg(long, value_enum, default_value_t = QualityArg::Lossless)]
        quality: QualityArg,
    },
    /// Просмотреть «Мне нравится» Яндекс Музыки (по ревизии) или добавить/удалить треки пачкой.
    Likes {
        /// Сколько треков отобразить с метаданными.
        #[arg(long, default_value_t = 20)]
        limit: usize,
        /// Текущая локальная ревизия для проверки изменений.
        #[arg(long)]
        since_revision: Option<u64>,
        /// Добавить указанные ID треков в лайки.
        #[arg(long)]
        add: Vec<String>,
        /// Удалить указанные ID треков из лайков.
        #[arg(long)]
        remove: Vec<String>,
    },
    /// Список облачных плейлистов Яндекс Музыки или состав конкретного плейлиста (`--kind`).
    Playlists {
        /// Идентификатор (`kind`) плейлиста для загрузки его треков.
        #[arg(long)]
        kind: Option<String>,
    },
    /// Воспроизвести локальный файл (MP3/AAC/FLAC/flac-mp4/Opus), HTTP-ссылку или `TrackUri` с перемоткой.
    Play {
        /// Локальный путь к файлу, HTTP(S) URL или `dore://...` URI.
        target: String,
        /// Предпочитаемое качество (для `TrackUri`).
        #[arg(long, value_enum, default_value_t = QualityArg::Lossless)]
        quality: QualityArg,
        /// Начальная позиция перемотки в секундах.
        #[arg(long)]
        seek: Option<f64>,
        /// Ограничить длительность воспроизведения в секундах (удобно для быстрой проверки).
        #[arg(long)]
        max_secs: Option<f64>,
        /// Громкость вывода (`0.0..=1.0`).
        #[arg(long, default_value_t = 0.85)]
        volume: f32,
    },
    /// Запустить «Мою волну» (несколько батчей подряд с отправкой feedback в Rotor).
    Wave {
        /// Сид волны (`user:onyourwave`, `genre:rock`, `mood:calm`, `track:123` и т.д.).
        #[arg(long, default_value = "user:onyourwave")]
        seed: String,
        /// Сколько батчей запросить подряд.
        #[arg(long, default_value_t = 3)]
        batches: usize,
        /// Настройка характера (`favorite`, `discover`, `popular`, `default`).
        #[arg(long)]
        diversity: Option<String>,
        /// Настройка настроения (`active`, `calm`, `sad`, `happy`, `all`).
        #[arg(long)]
        mood: Option<String>,
        /// Настройка языка (`russian`, `not-russian`, `without-words`, `any`).
        #[arg(long)]
        language: Option<String>,
        /// Отключить отправку feedback-событий (`RadioStarted`, `TrackStarted`, `TrackFinished`).
        #[arg(long)]
        no_feedback: bool,
    },
}

fn init_tracing(verbose: bool) {
    let max_level = if verbose {
        tracing::Level::DEBUG
    } else {
        tracing::Level::WARN
    };

    let subscriber = tracing_subscriber::fmt()
        .with_max_level(max_level)
        .with_target(verbose)
        .with_writer(|| RedactingWriter::new(std::io::stderr()))
        .finish();
    let _ = tracing::subscriber::set_global_default(subscriber);
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    init_tracing(cli.verbose);

    let net_cfg = NetClientConfig {
        proxy_url: cli.proxy.clone(),
        ..Default::default()
    };
    let net = NetClient::new(net_cfg).context("не удалось инициализировать сетевой клиент")?;

    let mut ym_cfg = YandexProviderConfig {
        allow_flac_mp4: cli.allow_flac_mp4,
        ..Default::default()
    };
    if let Some(url) = cli.yandex_base_url {
        ym_cfg.base_url = url;
    }

    let mut sc_cfg = SoundCloudProviderConfig::default();
    if let Some(url) = cli.sc_api_base_url {
        sc_cfg.api_base_url = url;
    }
    if let Some(url) = cli.sc_web_base_url {
        sc_cfg.web_base_url = url;
    }

    let loaded_token = load_yandex_token(cli.yandex_token.as_deref())?;
    let yandex = match loaded_token {
        Some(tok) => Arc::new(YandexMusicProvider::with_token(net.clone(), ym_cfg, tok)),
        None => Arc::new(YandexMusicProvider::new(net.clone(), ym_cfg)),
    };
    let soundcloud = Arc::new(SoundCloudProvider::new(net.clone(), sc_cfg));

    let ctx = CliContext {
        net,
        yandex,
        soundcloud,
    };

    match cli.command {
        Commands::Login { token, no_save } => cmd_login(&ctx, token, no_save).await,
        Commands::Logout => cmd_logout(&ctx).await,
        Commands::Whoami => cmd_whoami(&ctx).await,
        Commands::Search {
            query,
            source,
            limit,
            timeout_ms,
        } => cmd_search(&ctx, &query, source.into(), limit, timeout_ms).await,
        Commands::Resolve {
            uri,
            quality,
            no_inspect_hls,
        } => {
            let parsed = parse_track_uri(&uri)?;
            cmd_resolve(&ctx, &parsed, quality.into(), !no_inspect_hls).await
        }
        Commands::Download {
            uri,
            output,
            quality,
        } => {
            let parsed = parse_track_uri(&uri)?;
            cmd_download(&ctx, &parsed, output, quality.into()).await
        }
        Commands::Likes {
            limit,
            since_revision,
            add,
            remove,
        } => cmd_likes(&ctx, limit, since_revision, &add, &remove).await,
        Commands::Playlists { kind } => cmd_playlists(&ctx, kind.as_deref()).await,
        Commands::Play {
            target,
            quality,
            seek,
            max_secs,
            volume,
        } => cmd_play(&ctx, &target, quality.into(), seek, max_secs, volume).await,
        Commands::Wave {
            seed,
            batches,
            diversity,
            mood,
            language,
            no_feedback,
        } => {
            let settings = WaveSettings {
                diversity,
                mood_energy: mood,
                language,
            };
            cmd_wave(&ctx, &seed, batches, settings, !no_feedback).await
        }
    }
}
