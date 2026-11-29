# Архитектура музыкального плеера Dore (Rust + Dioxus)

**Dore** — десктопный музыкальный плеер-агрегатор на **Rust** (ядро + UI на **Dioxus Desktop**). Объединяет **Яндекс Музыку** (включая «Мою волну», лайки, плейлисты аккаунта и lossless) и **SoundCloud** в едином поиске, сквозной медиатеке и бесшовной очереди воспроизведения. Стартовая платформа — **Windows**, с архитектурной готовностью к сборке под **Linux**.

> [!IMPORTANT]
> Главный нефункциональный приоритет — **приложение не падает и не теряет данные пользователя**. Любой сбой сети, API, аудиоустройства или декодера должен деградировать до понятного сообщения в UI, а не до закрытия окна. Все решения ниже подчинены этому правилу (см. раздел 2).

### Зафиксированные решения владельца

| Вопрос | Решение |
| :--- | :--- |
| Декодирование Opus (SoundCloud) | Основной путь — HLS в AAC/MP3 (чистый Rust). Opus — только запасной, через статически вшитый `libopus` |
| Вход в Яндекс Музыку | Окно входа Яндекса внутри приложения (WebView) + запасной ручной ввод токена в настройках. Токен — в системном хранилище |
| Качество по умолчанию | Подписка Плюс есть: по умолчанию **lossless (FLAC)**, при недоступности — AAC/MP3 320, переключатель в настройках |
| Аккаунт SoundCloud | Вход не используется. Лайки и плейлисты треков SC хранятся **только локально** в Dore |

> [!NOTE]
> Результаты проверок блока A (Этап 0) зафиксированы в разделах 3, 6–10 и 17: подтверждены версии стека (`Dioxus 0.7.10` / `dx 0.7.11`, `symphonia 0.6.1`, `symphonia-adapter-libopus 0.3.0` / `opusic-sys 0.7.9`, `cpal 0.18.2`), `flac-mp4`, статическая сборка `libopus` на Windows, формат `encraw` (`AES-128-CTR`), поле `r128`, конфликт ревизии `wrong-revision` и `#EXT-X-MAP` в SoundCloud.

---

## 1. Ключевые архитектурные принципы

1. **Единый процесс, без внутреннего API-сервера:** ядро, аудио и логика UI работают в одном нативном процессе и общаются через каналы `tokio` и реактивные сигналы Dioxus — без HTTP/JSON между слоями. Единственная граница — отрисовка: Dioxus передаёт изменения DOM во встроенный WebView. Поэтому высокочастотные данные (спектр, позиция) отправляются в UI компактно и с ограничением частоты (раздел 12).
2. **Rust-first:** весь код проекта на Rust. Допускаются только три проверенные C-библиотеки со статической сборкой (без установки чего-либо пользователем): **SQLite** (bundled), **libopus** (запасной декодер), криптопровайдер **`ring`** для `rustls`.
3. **Гибридная медиатека (Cloud Sync + Local-First):** «Мне нравится» и плейлисты Яндекса синхронизируются с аккаунтом по ревизиям; локальные **мульти-плейлисты Dore** смешивают треки ЯМ и SoundCloud. Локальные данные пользователя — первичны и защищены резервными копиями.
4. **«Моя волна» первого класса:** полный цикл Rotor API — сессия, подгрузка батчей, обратная связь. Обратная связь отправляется асинхронно и никогда не блокирует воспроизведение.
5. **Lazy Stream Resolution:** плеер хранит универсальный `TrackUri` (`dore://yandex/...`, `dore://soundcloud/...`); реальная ссылка резолвится перед стартом, за 15 секунд до конца предыдущего трека и **повторно при истечении** (в том числе посреди трека после долгой паузы).
6. **Изоляция провайдеров:** каждый провайдер — независимый модуль с собственным предохранителем (circuit breaker). Поломка API SoundCloud не влияет на Яндекс, локальную медиатеку и проигрывание уже загруженного трека, и наоборот.
7. **Кроссплатформенный фундамент:** звук, медиа-шторка ОС, пути, хранилище токенов и TLS спрятаны за абстракциями (`dore-platform`) без WinAPI в ядре.

---

## 2. Надёжность и отказоустойчивость

### 2.1. Правила кода
* **Никаких паник в рабочем коде:** в библиотечных крейтах включены workspace-линты Clippy `unwrap_used`, `expect_used`, `panic`, `indexing_slicing` = `deny` (разрешены только в тестах). Ошибки типизированы через `thiserror`, в приложении — `anyhow` с контекстом.
* **`#![forbid(unsafe_code)]`** во всех крейтах, кроме точечных мест в `dore-platform` / `dore-audio`, где `unsafe` обоснован и прокомментирован.
* **Толерантный разбор API:** все DTO неофициальных API парсятся через `serde` с `#[serde(default)]`, необязательные поля — `Option<T>`, неизвестные поля игнорируются. Изменение формата ответа даёт `ProviderError::ApiChanged` для одного запроса, а не падение.
* **Таймауты везде:** каждый сетевой запрос имеет таймаут подключения (5 с) и общий таймаут (15 с; для чанков аудио — 30 с). Бесконечных ожиданий нет.
* **`panic = "unwind"`** в release-профиле — нужен для перехвата паник супервизором (пункт 2.2).

### 2.2. Супервизор сервисов
* Каждый фоновый сервис (`LibrarySyncEngine`, `RotorWaveController`, `SearchAggregator`, загрузчик потоков, отправщик outbox) — задача `tokio` под **супервизором**. Если задача завершилась с паникой (`JoinError::is_panic`), супервизор пишет отчёт в лог и перезапускает её с экспоненциальной задержкой (1 → 2 → 4 … до 60 с).
* Состояние сервисов публикуется в сигнал `ServiceHealth`; UI показывает ненавязчивый баннер («SoundCloud временно недоступен»), остальное приложение продолжает работать.
* **Аудио-движок** живёт в отдельных потоках ОС. При его сбое супервизор пересоздаёт движок и продолжает трек с последней известной позиции.

### 2.3. Сеть и провайдеры
* Общий HTTP-слой `dore-net`: повторы только для идемпотентных запросов и только для повторяемых ошибок (таймаут, обрыв, `5xx`, `429`), с экспоненциальной задержкой и случайным разбросом; учитывается заголовок `Retry-After`.
* **Circuit breaker на провайдера:** после 5 подряд неудач провайдер переходит в состояние «деградирован» на 30 с (дальше — пробный запрос). Поиск в это время показывает результаты только работающего источника.
* **Ограничение частоты** запросов на провайдера (token bucket), чтобы не получать блокировки.
* `401` → состояние «требуется вход» для этого провайдера (без падения и без бесконечных повторов). `403`/`410` на ссылку потока → повторный резолв ссылки.

### 2.4. Воспроизведение
* Ошибка декодирования одного пакета → пакет пропускается. Повторяющиеся ошибки или невозможность загрузить трек → трек помечается недоступным, автоматический переход к следующему, уведомление в UI. **3 сбоя подряд** → пауза и понятное сообщение, а не бесконечный пропуск всей очереди.
* Недостаток данных (underrun) в аудио-потоке → тишина, а не мусор или зависание; UI показывает буферизацию.
* Отключение наушников / смена устройства вывода → движок переоткрывает устройство по умолчанию и продолжает с той же позиции.
* Сторожевой таймер аудио: если позиция не двигается при статусе «играет» дольше 10 с — перезапуск конвейера трека.

### 2.5. Данные
* SQLite в режиме WAL, `foreign_keys=ON`, все изменения — в транзакциях.
* **Миграции схемы** версионированы; перед каждой миграцией создаётся копия БД.
* При старте — `PRAGMA quick_check`. Повреждённая БД переименовывается в карантин, создаётся новая: облачные данные пересинхронизируются, гибридные плейлисты восстанавливаются из последней резервной копии.
* **Автоматические резервные копии** БД раз в сутки (хранятся 7 штук) через SQLite Backup API.
* Файл настроек пишется атомарно (временный файл + переименование) — обрыв питания не оставит его битым. Невалидный файл настроек → значения по умолчанию + предупреждение, без падения.

### 2.6. Процесс приложения
* **Один экземпляр:** повторный запуск активирует уже открытое окно.
* **Обработчик паник** пишет crash-отчёт в папку логов; при следующем запуске предлагается открыть его.
* **Безопасный режим:** если приложение падало 2 раза подряд при старте, следующий запуск идёт без автосинхронизации и без восстановления очереди, с предложением сбросить кеш.

---

## 3. Технологический стек

| Слой | Технология / Крейты | Обоснование выбора |
| :--- | :--- | :--- |
| **UI-фреймворк** | **Dioxus Desktop `0.7.10`** (`dx 0.7.11`), зафиксировано в `Cargo.lock` | Декларативный UI на Rust (`rsx!`), ассеты через `asset!()`, рендер через WebView2 (Windows) / WebKitGTK (Linux). Ожидаемое потребление памяти с учётом процессов WebView — **~120–200 МБ** |
| **Визуал и анимации** | CSS3 / TailwindCSS v4, `<canvas>` для спектра, `color-thief` | Матовое стекло, подсветка под цвет обложки, сфера «Моей волны», 32-полосный спектр |
| **Асинхронный рантайм** | `tokio` | Сеть, синхронизация, подкачка чанков, супервизор |
| **HTTP и криптография** | `reqwest` (`rustls`, крипто-провайдер `ring`, HTTP/2), `hmac`, `sha2`, `md-5`, `aes`, `ctr`, `base64` | TLS без OpenSSL; `ring` собирается на Windows без CMake/NASM. Подпись `/get-file-info` и расшифровка потоков |
| **Аудио-декодирование** | `symphonia 0.6.1` (`mp3`, `aac`, `flac`, `isomp4`, `ogg`, `vorbis`, `pcm`) + `symphonia-adapter-libopus 0.3.0` (`opusic-sys 0.7.9`, статически) | Symphonia: MP3, **AAC-LC**, FLAC (включая `flac-mp4`), Vorbis. **HE-AAC не запрашивается**; Ogg Opus декодируется через статически вшитый `libopus` (`Tier::Fallback`) |
| **Аудио-вывод и DSP** | `cpal 0.18.2`, `rubato`, `rtrb 0.4.1`, `rustfft` | Вывод WASAPI / PipeWire-ALSA; ресемплинг к частоте устройства; lock-free очередь в реальном времени; спектр |
| **Потоковые протоколы** | `m3u8-rs` + собственное хранилище чанков | HTTP Range (с прозрачной расшифровкой) и HLS (включая `#EXT-X-MAP`) |
| **Хранилище** | `rusqlite` (`bundled`: SQLite + FTS5), `rusqlite_migration`, `directories` | Встроенный SQLite одной версии на всех ОС, без проверок запросов при компиляции (не нужна БД при сборке), простые миграции |
| **Системная интеграция** | `souvlaki`, `keyring`, `single-instance` (или именованный mutex) | SMTC / MPRIS2, Windows Credential Manager / Secret Service, один экземпляр |
| **Наблюдаемость** | `tracing`, `tracing-subscriber`, `tracing-appender` | Логи с ротацией и маскированием токенов |
| **Ошибки** | `thiserror` (крейты), `anyhow` (приложение) | Типизированные ошибки без паник |

---

## 4. Высокоуровневая схема системы

```mermaid
flowchart TD
    subgraph UI["UI Layer: Dioxus Desktop"]
        Home["HomeView: Моя волна + быстрые плейлисты"]
        Views["SearchView, LibraryView, PlaylistView, SettingsView, LoginView"]
        PlayerUI["Плеер-бар, Очередь, Спектр canvas, Ambient Glow"]
        AppSignals["Сигналы состояния: AppState, WaveState, ServiceHealth"]
        FastSignals["Изолированные сигналы 60 Гц: PlaybackProgress, SpectrumBins"]
    end

    subgraph Bridge["Связь внутри процесса"]
        Commands["Команды UI: use_coroutine"]
        StateEvents["События состояния ядра: watch / broadcast"]
        Telemetry["Телеметрия аудио 60 Гц: watch"]
    end

    subgraph Core["dore-core"]
        Supervisor["Supervisor: перезапуск сервисов + ServiceHealth"]
        QueueMgr["QueueManager: обычная очередь / Моя волна"]
        WaveCtrl["RotorWaveController: сессия, батчи, feedback"]
        SyncEng["LibrarySyncEngine: лайки, плейлисты, outbox"]
        SearchEng["SearchAggregator: ЯМ + SC, дедупликация"]
        Resolver["StreamResolver: выбор качества и перерезолв"]
    end

    subgraph Providers["Провайдеры: circuit breaker + rate limit"]
        Net["dore-net: таймауты, повторы, лимиты"]
        YM["YandexMusicProvider: auth, поиск, get-file-info, Rotor, медиатека"]
        SC["SoundCloudProvider: client_id, поиск, HLS / progressive"]
    end

    subgraph AudioSubsystem["dore-audio"]
        Fetcher["StreamFetcher: Range + AES-CTR, HLS + EXT-X-MAP"]
        Chunks["ChunkStore: карта диапазонов, RAM LRU + диск"]
        Decoder["Поток декодера: symphonia / libopus + rubato + громкость"]
        Ring["rtrb: lock-free очередь сэмплов"]
        Output["Поток cpal: WASAPI / PipeWire"]
        Analyzer["Анализатор: tap-буфер + rustfft"]
    end

    subgraph Persistence["dore-storage и dore-platform"]
        SQLite[("SQLite: медиатека, outbox, кеш состояния провайдеров")]
        Keychain["OS Keyring: токен Яндекса"]
        OSMedia["PlatformMedia: SMTC / MPRIS2"]
        Logs["Логи и crash-отчёты"]
    end

    Home --> Commands
    Views --> Commands
    PlayerUI --> Commands
    StateEvents --> AppSignals
    Telemetry --> FastSignals
    AppSignals --> Home
    AppSignals --> Views
    AppSignals --> PlayerUI
    FastSignals --> Home
    FastSignals --> PlayerUI

    Commands --> QueueMgr
    Commands --> WaveCtrl
    Commands --> SyncEng
    Commands --> SearchEng

    Supervisor --> QueueMgr
    Supervisor --> WaveCtrl
    Supervisor --> SyncEng
    Supervisor --> SearchEng
    Supervisor --> StateEvents

    WaveCtrl --> YM
    WaveCtrl --> QueueMgr
    SyncEng --> YM
    SyncEng --> SQLite
    SearchEng --> YM
    SearchEng --> SC
    QueueMgr --> Resolver
    QueueMgr --> OSMedia
    QueueMgr --> StateEvents
    Resolver --> YM
    Resolver --> SC
    Resolver --> Fetcher

    YM --> Net
    SC --> Net
    YM --> Keychain

    Fetcher --> Chunks
    Chunks --> Decoder
    Decoder --> Ring
    Ring --> Output
    Output --> Analyzer
    Analyzer -.->|"Позиция по факту вывода и 32 полосы спектра"| Telemetry
    Fetcher -.->|"Ссылка истекла: 403 / 410"| Resolver
```

---

## 5. Структура репозитория (Cargo Workspace)

```text
dore/
├── Cargo.toml                  # Workspace: общие зависимости, [workspace.lints], release-профиль (panic = "unwind")
├── rust-toolchain.toml         # Зафиксированная версия Rust
├── Dioxus.toml                 # Конфигурация dx: ассеты, Tailwind, сборка установщика
├── crates/
│   ├── dore-domain/            # Модели, ошибки ProviderError, дескрипторы потоков, трейты провайдеров (без I/O)
│   ├── dore-net/               # Общий HTTP-клиент: таймауты, повторы, circuit breaker, rate limit, маскирование токенов
│   ├── dore-provider-yandex/   # Auth, поиск, get-file-info (HMAC), Rotor-сессии, лайки и плейлисты
│   ├── dore-provider-sc/       # Добыча и кеширование client_id, поиск, выбор транскодинга (HLS / progressive)
│   ├── dore-search/            # Параллельный поиск, нормализация строк, скоринг, склейка дублей
│   ├── dore-audio/             # ChunkStore, расшифровка, HLS, декодер, ресемплинг, громкость, вывод cpal, анализатор
│   ├── dore-storage/           # SQLite (rusqlite): схема, миграции, бэкапы, проверка целостности, outbox
│   ├── dore-platform/          # SMTC / MPRIS2, keyring, пути, один экземпляр, crash-отчёты
│   └── dore-core/              # Supervisor, QueueManager, RotorWaveController, LibrarySyncEngine, StreamResolver
├── apps/
│   ├── dore-desktop/           # Приложение на Dioxus
│   │   ├── assets/             # CSS (asset!("/assets/...")), анимации сферы, шрифты, иконки
│   │   └── src/
│   │       ├── main.rs         # Окно, инициализация сервисов, обработчик паник, безопасный режим
│   │       ├── state.rs        # AppState, WaveState, ServiceHealth + изолированные сигналы 60 Гц
│   │       ├── views/          # HomeView, SearchView, LibraryView, PlaylistView, SettingsView, LoginView
│   │       └── components/     # MyWaveHeroButton, TrackRow, PlayerBar, QueueDrawer, SpectrumCanvas, AmbientBackground, TitleBar, HealthBanner
│   └── dore-cli/               # Эксперименты Этапа 0 и ручная проверка API и аудиопотоков
└── fixtures/                   # Обезличенные записанные ответы API для тестов разбора
```

> [!NOTE]
> **Рабочая среда и `target/`:** проект открыт как активный Workspace (`...\OneDrive\Desktop\Dore`). Клиент OneDrive отключён/удалён (осталось только имя пути), поэтому артефакты сборки хранятся стандартно в `dore/target` — выносить `target-dir` не требуется.

**Направление зависимостей:** `dore-domain` ни от кого не зависит → провайдеры, `dore-search`, `dore-audio`, `dore-storage` зависят только от `dore-domain` (и `dore-net`) → `dore-core` работает через трейты → конкретные провайдеры подключаются только в `apps/`. Это позволяет тестировать ядро на подменных провайдерах.

---

## 6. Доменная модель и контракты (`dore-domain`)

```rust
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use std::time::Duration;

/// Единая ошибка провайдеров: ядро решает, повторять ли запрос, по типу ошибки
#[derive(Debug, thiserror::Error)]
pub enum ProviderError {
    #[error("сеть недоступна: {0}")]          Network(String),
    #[error("таймаут")]                        Timeout,
    #[error("требуется вход")]                 Unauthorized,
    #[error("ссылка истекла или запрещена")]   StreamExpired,
    #[error("не найдено")]                     NotFound,
    #[error("слишком много запросов")]         RateLimited { retry_after: Option<Duration> },
    #[error("трек недоступен: {0:?}")]         Unavailable(UnavailableReason),
    #[error("конфликт ревизии")]               RevisionConflict { server_revision: Option<u64> },
    #[error("формат API изменился: {0}")]      ApiChanged(String),
    #[error("провайдер временно отключён")]    CircuitOpen,
}

#[derive(Debug, Clone)]
pub enum UnavailableReason { Region, SubscriptionRequired, DrmProtected, PreviewOnly, Removed }

/// Готовый к проигрыванию поток
#[derive(Debug, Clone)]
pub struct ResolvedStream {
    pub source: StreamSource,
    pub codec: AudioCodec,                 // Flac | AacLc | Mp3 | Opus | Vorbis
    pub bitrate_kbps: Option<u32>,
    pub expires_at: Option<DateTime<Utc>>, // для упреждающего перерезолва
    pub loudness: Option<Loudness>,        // громкость из метаданных (Яндекс: r128), если есть
}

#[derive(Debug, Clone)]
pub enum StreamSource {
    /// Прямой поток с HTTP Range (ЯМ; SoundCloud progressive)
    Progressive {
        url: String,
        encryption: Option<StreamEncryption>,
        container: ContainerHint,          // Mp3 | Adts | Flac | Mp4 | Ogg
        content_length: Option<u64>,
    },
    /// Сегментированный HLS (SoundCloud), поддержка #EXT-X-MAP
    Hls { manifest_url: String, container: ContainerHint },
}

#[derive(Debug, Clone)]
pub enum StreamEncryption {
    /// Яндекс `transport = "encraw"`: AES-128-CTR, 16-байтный hex-ключ, IV = `[0u8; 16]` (12 нулей + 4-байтный BE-счётчик блоков)
    Aes128Ctr { key: [u8; 16], iv: [u8; 16] },
}

/// Базовый трейт источника музыки
#[async_trait]
pub trait MusicProvider: Send + Sync {
    fn kind(&self) -> ProviderKind;
    async fn search_tracks(&self, query: &str, limit: usize) -> Result<Vec<UnifiedTrack>, ProviderError>;
    async fn resolve_stream(&self, native_id: &str, quality: QualityPreference) -> Result<ResolvedStream, ProviderError>;
}

/// Авторизация (реализует только Яндекс)
#[async_trait]
pub trait AuthProvider: Send + Sync {
    async fn validate_token(&self) -> Result<AccountInfo, ProviderError>; // uid, login, has_plus
    async fn set_token(&self, token: SecretToken) -> Result<AccountInfo, ProviderError>;
    async fn logout(&self) -> Result<(), ProviderError>;
}

/// Облачная медиатека (Яндекс)
#[async_trait]
pub trait UserLibraryProvider: Send + Sync {
    async fn fetch_liked_tracks(&self, since_revision: Option<u64>) -> Result<LikedSyncSnapshot, ProviderError>;
    async fn set_tracks_liked(&self, native_ids: &[String], liked: bool) -> Result<u64, ProviderError>;
    async fn fetch_user_playlists(&self) -> Result<Vec<RemotePlaylistSummary>, ProviderError>;
    async fn fetch_playlist(&self, playlist_kind: &str) -> Result<RemotePlaylistFull, ProviderError>;
    /// Изменение облачного плейлиста; возвращает НОВУЮ ревизию из ответа сервера
    async fn change_playlist(&self, playlist_kind: &str, base_revision: u64, diff: PlaylistDiff) -> Result<u64, ProviderError>;
}

/// «Моя волна». Абстракция сессии скрывает протокол Rotor (сессионный основной + станционный fallback)
#[async_trait]
pub trait RadioWaveProvider: Send + Sync {
    async fn start_wave(&self, seeds: &[WaveSeed], settings: &WaveSettings) -> Result<WaveSession, ProviderError>;
    async fn next_batch(&self, session: &WaveSession, recent_queue: &[String]) -> Result<WaveBatch, ProviderError>;
    async fn send_feedback(&self, session: &WaveSession, event: WaveFeedbackEvent) -> Result<(), ProviderError>;
}

#[derive(Debug, Clone)]
pub struct WaveFeedbackEvent {
    pub timestamp: DateTime<Utc>,
    pub from: String,                      // постоянный идентификатор клиента Dore
    pub kind: WaveFeedbackKind,
}

#[derive(Debug, Clone)]
pub enum WaveFeedbackKind {
    RadioStarted,
    TrackStarted  { track_id: String, batch_id: String },
    TrackFinished { track_id: String, batch_id: String, total_played: Duration },
    Skip          { track_id: String, batch_id: String, total_played: Duration },
    Like          { track_id: String, batch_id: String },
    Dislike       { track_id: String, batch_id: String },
}
```

---

## 7. Авторизация

### 7.1. Яндекс Музыка
1. **Основной путь — окно входа:** `LoginView` открывает отдельное окно WebView со страницей OAuth Яндекса (`https://oauth.yandex.ru/authorize?response_type=token&client_id=23cabbbdc6cd418abb4b39c32c41195d`). Приложение перехватывает переход на redirect-URI (`music.yandex.ru` / фрагмент `#access_token=...`) и забирает `access_token` из фрагмента адреса. Пароль пользователя Dore никогда не видит.
2. **Запасной путь:** поле «Вставить токен вручную» в настройках (на случай, если страница входа изменится).
3. **Хранение:** токен — только в системном хранилище (`keyring`); в БД, настройки и логи не попадает (тип `SecretToken` с маскированием в `Debug`/`Display`). Если системное хранилище недоступно (Linux без Secret Service), токен держится только в памяти и пользователь получает предупреждение.
4. **Проверка при старте:** `validate_token()` получает `uid`, логин и наличие Плюса. Без Плюса lossless автоматически отключается.
5. **Истечение токена:** `401` → провайдер Яндекса переходит в состояние «требуется вход», показывается баннер с кнопкой «Войти». SoundCloud и локальная медиатека продолжают работать, неотправленные изменения ждут в outbox.

### 7.2. SoundCloud
* Вход не используется. `client_id` добывается из публичных скриптов сайта, **кешируется в БД** и обновляется только при `401`/`403` (не чаще раза в 10 минут). Если добыть не удалось — circuit breaker и баннер, остальное работает.
* Лайки и плейлисты треков SC — локальные данные Dore (входят в резервные копии БД).

---

## 8. «Моя волна» и синхронизация медиатеки

### 8.1. «Моя волна» (`RotorWaveController`)
На главном экране — живая анимированная кнопка **«Моя волна»** (градиентная сфера, реагирующая на басы, когда волна активна).

> [!IMPORTANT]
> **Протокол Rotor:** свежие клиенты Яндекса используют сессионный протокол (`POST /rotor/session/new` → `/rotor/session/{id}/tracks` → `/rotor/session/{id}/feedback`), старые — станционный (`/rotor/station/user:onyourwave/tracks` и `/feedback`). Адаптер `YandexMusicProvider` реализует **сессионный протокол как основной** и автоматически откатывается на станционный при `404`/`405`; трейт `RadioWaveProvider` от выбора не зависит. Каждое событие содержит `timestamp`, `from`, `batch_id` и фактическое время прослушивания (`totalPlayedSeconds`).

```mermaid
sequenceDiagram
    participant UI as HomeView
    participant Wave as RotorWaveController
    participant Queue as QueueManager
    participant FB as FeedbackSender
    participant YM as YandexMusicProvider

    UI->>Wave: Запустить Мою волну
    Wave->>YM: start_wave(seeds, settings)
    YM-->>Wave: WaveSession + первый батч
    Wave->>FB: RadioStarted
    Wave->>Queue: set_mode(MyWave) + треки батча
    Queue->>FB: TrackStarted

    alt Пользователь пропустил трек
        UI->>Queue: next_track()
        Queue->>FB: Skip (played = 14 s)
        Queue->>FB: TrackStarted (следующий)
    else Трек доиграл
        Queue->>FB: TrackFinished (played = 198 s)
    end

    FB-->>YM: Асинхронная отправка с повторами, не блокирует плеер

    Note over Queue,Wave: В очереди осталось не больше 2 треков
    Queue->>Wave: request_more()
    Wave->>YM: next_batch(session, recent_queue)
    YM-->>Queue: Следующие треки в хвост очереди
```

**Надёжность волны:**
* `FeedbackSender` — отдельная очередь в памяти: события отправляются по порядку, с повторами; при длительной ошибке старые события отбрасываются (после 5 минут), воспроизведение не страдает.
* Если `next_batch` не удался — 3 повтора с задержкой; пока в очереди есть треки, пользователь ничего не замечает. Если очередь кончилась — пауза и сообщение «Не удалось загрузить продолжение волны», кнопка «Повторить».
* Сессия устарела (ошибка от сервера) → прозрачный перезапуск `start_wave` с теми же настройками.
* Настройки волны (характер `diversity`: `favorite`/`discover`/`popular`/`default`, настроение `mood_energy`: `active`/`calm`/`sad`/`happy`/`all`, язык `language`: `russian`/`not-russian`/`without-words`/`any`) передаются в `WaveSettings` и кодируются в `seeds` (`settingDiversity:*`, `settingMoodEnergy:*`, `settingLanguage:*`).

### 8.2. Лайки и плейлисты (`LibrarySyncEngine`)

1. **Единый раздел «Мне нравится» ❤️:**
   * При старте и раз в 10 минут: `/users/{uid}/likes/tracks` с ревизией; метаданные новых треков догружаются пачками через `POST /tracks`.
   * Там же — локальные лайки треков SoundCloud.
   * **Optimistic UI + outbox:** нажатие ❤️ мгновенно меняет UI и в одной транзакции пишет состояние в `LIKED_TRACKS` и задачу в `SYNC_OUTBOX` (для треков ЯМ).
2. **Облачные плейлисты Яндекса:** импорт из `/users/{uid}/playlists/list`; состав перекачивается только при росте `revision`. Изменения — через `/playlists/{kind}/change-relative` с базовой ревизией; **новая ревизия берётся из ответа сервера**.
3. **Гибридные плейлисты Dore:** хранятся локально, смешивают ЯМ и SC; можно в один клик скопировать облачный плейлист ЯМ в гибридный.

**Правила синхронизации и разрешения конфликтов:**
* **Сервер — источник истины** для облачных данных, но **неотправленные локальные операции накладываются поверх** свежего снапшота сервера (намерение пользователя не теряется). После подтверждения операции состояние снова берётся с сервера. Так лайк, снятый на телефоне, не «воскресает», если в Dore по этому треку не было неотправленных действий.
* **Схлопывание:** противоположные операции над одним треком в outbox взаимно уничтожаются (лайк + снятие лайка до отправки = ничего не отправляется). Лайки отправляются пачками.
* **Порядок:** FIFO по ключу цели (`coalesce_key` — трек или плейлист); операции над разными целями не блокируют друг друга.
* **Конфликт ревизии плейлиста** (HTTP `400`/`409`/`412` или JSON-конверт с `error.name = "wrong-revision"` → `ProviderError::RevisionConflict`): перезагрузить плейлист, пересчитать изменение **по идентификаторам треков, а не по позициям**, повторить один раз. Если снова конфликт — операция уходит в статус `failed` с уведомлением «Не удалось синхронизировать плейлист», остальная очередь продолжает работу.
* Повторы — с экспоненциальной задержкой (`next_attempt_at`); после 10 неудач — статус `failed` и уведомление вместо бесконечных попыток.

---

## 9. Движок единого поиска (`dore-search`)

1. **Параллельный запрос:** дебаунс `180 мс`, оба провайдера опрашиваются одновременно с независимым таймаутом `2.5 с`. Предыдущий поиск отменяется при новом вводе. Провайдер, не ответивший вовремя или находящийся в состоянии «деградирован», просто не даёт результатов (с пометкой в UI), а не ломает поиск.
2. **Очистка метаданных SoundCloud:** распознаются конструкции `"Artist - Track Name (prod. by X)"`, `[Free DL]`, `(Official Audio)` и т.п.
3. **Скоринг и дедупликация:**
   * Переключатели **`[Все]` `[Яндекс Музыка]` `[SoundCloud]`**.
   * Ранжирование: текстовая близость (Jaro-Winkler) по нормализованным названию и артисту, полнота трека (полная версия выше 30-секундного превью), популярность.
   * Дубликат признаётся только при совпадении нормализованных артиста и названия **и** длительности в пределах ±3 с; при наличии ISRC с обеих сторон — по ISRC. Ремиксы, sped-up и бутлеги остаются отдельными карточками.
   * Треки SC, доступные только с DRM или только как превью, помечаются и ранжируются ниже.

---

## 10. Потоковый аудио-движок (`dore-audio`)

### 10.1. Потоки выполнения
| Поток | Что делает | Правила |
| :--- | :--- | :--- |
| Задачи `tokio` (загрузчик) | Скачивание чанков/сегментов, перерезолв ссылок | Приоритет — диапазон вокруг позиции воспроизведения |
| Поток декодера (ОС) | Чтение из `ChunkStore`, расшифровка, демультиплексирование, декодирование, ресемплинг, громкость | Блокирующее ожидание данных через condvar с таймаутом, а не бесконечно |
| Поток `cpal` (реальное время) | Забирает готовые сэмплы из `rtrb` | **Без аллокаций, блокировок и логирования**; при нехватке данных — тишина |
| Анализатор | Спектр и позиция по фактически выведенным сэмплам | Работает только когда окно видно |

### 10.2. Хранилище чанков (`ChunkStore`)
* Поток делится на чанки по 256 КБ; хранится **карта загруженных диапазонов**, а не кольцевой буфер — перемотка назад и вперёд не требует перекачки уже загруженного.
* Горячие чанки — в памяти (LRU, лимит ~64 МБ), остальные — дисковый кеш (LRU, лимит по умолчанию 2 ГБ, настраивается).
* **Зашифрованные потоки хранятся на диске в исходном (зашифрованном) виде**, расшифровка — при чтении в поток декодера.
* Перемотка: отменяются загрузки вне нового окна, запрашивается нужный диапазон, декодер ждёт данные с индикатором буферизации.
* **Ссылка истекла** (`403`/`410`, или наступил `expires_at`) → `StreamResolver` получает новую ссылку, загрузка продолжается с того же смещения. Это покрывает и долгую паузу посреди трека.

### 10.3. Яндекс Музыка: качество и расшифровка
* **Цепочка качества** (по умолчанию «Lossless»): `flac` → `aac` (LC) / `mp3` 320 → ниже. Запрашиваются только кодеки, которые умеет декодер; **HE-AAC не запрашивается**.
* Lossless — через `/get-file-info` с подписью `HMAC-SHA256`; если Плюса нет или lossless недоступен для трека — откат на следующую ступень без ошибки для пользователя.
* Если поток отдан с `transport = "encraw"` — расшифровка `AES-128-CTR` на лету (16-байтный hex-ключ `key`, начальный IV `[0u8; 16]`: 12 нулевых байт + 4-байтный big-endian счётчик блоков). При чтении с произвольного смещения счётчик смещается на `offset / 16` блоков, а внутри блока пропускается `offset % 16` байт, поэтому перемотка работает без загрузки начала файла. Математика смещения покрыта `proptest`-тестами.
* Предпочтение — чистый `flac`, с разрешённым `flac-mp4` (`codecs = "flac,flac-mp4,aac,mp3"`): на этапе A7 подтверждено, что `symphonia 0.6.1` (`isomp4` + `flac`) корректно декодирует и перематывает `flac-mp4` (учтена особенность `isomp4 0.6.1`: при перемотке **после** достижения EOF требуется пересоздать `FormatReader` на закешированном потоке).

### 10.4. SoundCloud: выбор транскодинга
* **Порядок выбора:** HLS AAC → HLS MP3 → progressive MP3 → HLS Opus (через `libopus`). Транскодинги с DRM-шифрованием **не используются**: трек помечается недоступным.
* HLS разбирается `m3u8-rs`. Если есть `#EXT-X-MAP` (init-сегмент), он один раз кешируется и подставляется перед целевым сегментом при любой перемотке по карте `#EXTINF`.
* Ссылка на манифест/сегменты истекла → перерезолв трека и продолжение с текущего сегмента.

### 10.5. Бесшовность, громкость, спектр
* **Gapless / crossfade:** за 15 с до конца трека готовится следующий (резолв + первые чанки + прогрев декодера). Если подготовка не удалась — повтор с качеством ниже, затем пропуск трека. Разные частоты дискретизации приводятся к частоте устройства через `rubato`.
* **Нормализация громкости:** для Яндекса — по метаданным громкости `r128` из объекта трека (`r128.i` — integrated LUFS, `r128.tp` — true peak dBTP); для SoundCloud метаданных нет — используется сохранённое значение из БД (вычисляется во время первого полного прослушивания), а до этого — умеренное усиление по умолчанию. **В конце цепочки всегда стоит мягкий лимитер**, исключающий клиппинг.
* **Спектр:** 32 полосы, 60 Гц, считаются по сэмплам, которые реально ушли в устройство (с учётом задержки вывода), — анимация не опережает звук. При свёрнутом или скрытом окне расчёт и отправка в UI останавливаются.

---

## 11. Медиа-шторка ОС и системные функции (`dore-platform`)
* SMTC (Windows) / MPRIS2 (Linux) через `souvlaki`. Ошибка инициализации шторки **не мешает запуску**: функция просто отключается с записью в лог.
* Пути — только через `directories`; логи — в локальной папке данных (`%LOCALAPPDATA%\dore\logs`), ротация, хранение 7 дней.
* Опциональный HTTP(S)-прокси в настройках (на случай сетевых ограничений).

---

## 12. UI на Dioxus (`dore-desktop`)

1. **Главный экран (`HomeView`):** секция **«Моя волна»** со сферой, кнопкой Play/Pause и текущей рекомендацией; ниже — «Мне нравится», плейлисты ЯМ и гибридные плейлисты Dore, «Недавно прослушано».
2. **Состояния, а не падения:** каждый экран имеет явные состояния «загрузка / пусто / ошибка с кнопкой Повторить / требуется вход». Ошибка одного блока (например, плейлисты ЯМ) не ломает остальной экран — компоненты обёрнуты в `ErrorBoundary`. Над контентом — `HealthBanner` с состоянием провайдеров.
3. **Стекло и подсветка:** безрамочное окно с кастомным `TitleBar`, `backdrop-filter: blur(28px)` для боковой панели и плеер-бара, палитра обложки через `color-thief` с плавной сменой за `1.2s`. Стили, шрифты, иконки — через `asset!("/assets/...")`.
4. **Производительность 60–144 FPS:**
   * Сигналы `PlaybackProgress` и `SpectrumBins` отделены от `AppState`; на них подписаны только ползунок времени, спектр и сфера — списки и экраны не перерисовываются.
   * **Спектр рисуется в одном `<canvas>`**: за кадр в WebView передаётся один компактный массив из 32 значений, а не 32 изменения DOM. Сфера реагирует на басы через одну CSS-переменную.
   * Позиция ползунка обновляется не чаще 10–15 раз в секунду (визуально плавно за счёт CSS-перехода).
   * Анимации — только `transform` и `opacity`, кривая `cubic-bezier(0.22, 1, 0.36, 1)`. Длинные списки (медиатека в тысячи треков) — с виртуализацией.

---

## 13. Схема локальной БД (`dore-storage`)

```mermaid
erDiagram
    TRACKS_CATALOG ||--o{ PLAYLIST_ITEMS : "входит в"
    PLAYLISTS ||--o{ PLAYLIST_ITEMS : "содержит"
    TRACKS_CATALOG ||--o{ LIKED_TRACKS : "в избранном"
    TRACKS_CATALOG ||--o{ PLAY_HISTORY : "история"

    TRACKS_CATALOG {
        string track_uri PK "dore://yandex/123"
        string provider "yandex | soundcloud"
        string native_id
        string title
        string artists_json
        string artwork_url
        int duration_ms
        string isrc "nullable"
        string availability "ok | preview | drm | region | removed"
        real loudness_lufs "nullable, для нормализации"
        int updated_at
    }

    PLAYLISTS {
        string id PK "UUID или yandex:kind"
        string origin "dore_hybrid | yandex_cloud"
        string remote_kind "nullable"
        int remote_revision "последняя подтверждённая сервером"
        string title
        string cover_url
        int updated_at
    }

    PLAYLIST_ITEMS {
        int id PK
        string playlist_id FK
        string track_uri FK
        real position_order "дробный порядок для вставок без перенумерации"
        int added_at
    }

    LIKED_TRACKS {
        string track_uri PK
        string provider "yandex | soundcloud"
        int liked_at
    }

    SYNC_OUTBOX {
        int id PK "порядок FIFO"
        string action_type "like_add | like_remove | playlist_add | playlist_remove"
        string coalesce_key "track_uri или playlist_id"
        string target_playlist_id "nullable"
        int base_revision "nullable"
        string payload_json
        string status "pending | in_flight | failed"
        int retry_count
        int next_attempt_at
        string last_error "nullable"
        int created_at
    }

    PLAY_HISTORY {
        int id PK
        string track_uri FK
        int played_at
        int listened_ms
    }

    PROVIDER_STATE {
        string key PK "sc_client_id | likes_revision | wave_client_from"
        string value
        int updated_at
    }

    SCHEMA_META {
        int version PK
        int applied_at
    }
```

* Поиск по локальной медиатеке — виртуальная таблица FTS5 по `title` и `artists`.
* Все записи в БД идут через один выделенный поток-владелец соединения (запись) + пул на чтение — без гонок блокировок.
* Записи `in_flight`, оставшиеся после аварийного завершения, при старте возвращаются в `pending`.

---

## 14. Готовность к переносу с Windows на Linux

| Подсистема | Windows (сейчас) | Linux (будущее) | Изоляция в коде |
| :--- | :--- | :--- | :--- |
| **Окно и WebView** | Edge WebView2 | WebKitGTK (`libwebkit2gtk-4.1`) | API `dioxus-desktop`; CSS без Blink-специфичных свойств; проверка `backdrop-filter` на WebKitGTK (возможен упрощённый фон) |
| **Вывод звука** | WASAPI (Shared) | PipeWire / PulseAudio / ALSA | `cpal` |
| **Медиа-шторка** | SMTC (нужен `HWND` окна) | MPRIS2 через D-Bus | `dore-platform` с `#[cfg(target_os)]` поверх `souvlaki` |
| **Токены** | Windows Credential Manager | Secret Service (GNOME Keyring / KWallet) | `keyring` (`windows-native`, `sync-secret-service`); при недоступности — только память |
| **Пути** | `%APPDATA%\dore\`, `%LOCALAPPDATA%\dore\` | `~/.local/share/dore/`, `~/.cache/dore/` | `directories` + `PathBuf` |
| **TLS и криптография** | `rustls` + `ring` + RustCrypto | то же | Без OpenSSL — без конфликтов `libssl` |
| **C-зависимости** | SQLite, libopus, ring — статически | то же | Сборка не требует системных библиотек, кроме WebKitGTK на Linux |

---

## 15. Тестирование, логи и поставка

* **Unit-тесты разбора API** на обезличенных записанных ответах (`fixtures/`) — изменение API ловится тестом, а не пользователем.
* **Property-тесты** (`proptest`): математика смещения AES-CTR, карта диапазонов `ChunkStore`, схлопывание outbox, дробный порядок плейлистов.
* **Подменные провайдеры** (реализации трейтов) для тестов `dore-core`: таймауты, `401`, конфликты ревизий, обрывы потоков.
* **Интеграционные тесты аудио** на локальных файлах всех целевых форматов + перемотка.
* **Ручные проверки на живом API** — командами `dore-cli` (не входят в автоматический прогон).
* **Логи:** `tracing` с уровнями, ротация файлов, токены и подписи маскируются; кнопка «Открыть папку логов» в настройках.
* **Поставка (Windows):** установщик через `dx bundle` (MSI/NSIS) с загрузчиком WebView2 Evergreen. Linux — AppImage / deb на Этапе 5.

---

## 16. Риски

| Риск | Последствие | Смягчение |
| :--- | :--- | :--- |
| Неофициальные API Яндекса и SoundCloud меняются без предупреждения | Отдельные функции перестают работать | Толерантный разбор, circuit breaker, тесты на fixtures, быстрые исправления только в крейте провайдера |
| Ключ подписи `get-file-info` и `client_id` взяты из официальных клиентов и могут смениться | Пропадает lossless / SoundCloud | Lossless откатывается на 320; `client_id` переизвлекается автоматически; параметры провайдера вынесены в отдельный модуль конфигурации |
| Условия использования сервисов | Возможные ограничения аккаунта | Личное некоммерческое использование, ограничение частоты запросов, кеш хранится зашифрованным, DRM не обходится |
| Региональные ограничения Яндекс Музыки | Недоступность контента | Явная причина `UnavailableReason::Region` в UI, опциональный прокси |
| `backdrop-filter` и анимации на WebKitGTK | Просадки FPS на Linux | Упрощённый режим визуала, переключатель в настройках |

---

## 17. Этап 0 и план разработки

### 17.1. Итоги Этапа 0 (блок A — проверено)

| Проверка | Зафиксированный результат |
| :--- | :--- |
| Вход в Яндекс и ручной токен | Реализовано в `dore-cli login`/`whoami` + системный `keyring`; `validate_token` возвращает `uid`, `login`, `has_plus`; WebView-окно OAuth (`client_id=23cabbbdc6cd418abb4b39c32c41195d`) — в блоке B3 |
| Протокол «Моей волны» | Реализован сессионный протокол (`/rotor/session/new`, `/tracks`, `/feedback`) с автооткатом на станционный (`/rotor/station/{id}/...`), проверено в `dore-cli wave --batches 3` |
| `/get-file-info` + `encraw` | Подпись HMAC-SHA256 (Base64 без `=`), `AES-128-CTR` с IV `[0u8; 16]` (BE счётчик блоков), произвольное смещение покрыто `proptest` + проверена потоковая перемотка по HTTP Range |
| `flac-mp4` в `symphonia` | **Да** (`symphonia 0.6.1`, `isomp4` + `flac` декодирует и перематывает; при перемотке после EOF нужно переоткрывать `FormatReader`) |
| Громкость `r128` в ответах Яндекса | Подтверждено поле `track.r128 { i, tp }` → `Loudness { integrated_lufs, true_peak_db }` |
| Ответ при конфликте ревизии плейлиста | `error.name = "wrong-revision"` (HTTP `400`/`409`/`412` или JSON-конверт) → `ProviderError::RevisionConflict` |
| SoundCloud: `client_id`, транскодинги | Добыча `client_id` из JS-бандлов с ротацией при `401`/`403` (раз в 10 мин); fMP4 HLS AAC (`#EXT-X-MAP` + `.m4s`) разобран через `m3u8-rs 6`; DRM (`ctr-encrypted-hls` / `#EXT-X-KEY`) и `SNIP`-превью классифицируются |
| Адаптер `libopus` | Выбран `symphonia-adapter-libopus 0.3.0` (`opusic-sys 0.7.9`, `bundled`), статически собирается на Windows MSVC через CMake без `bindgen`/DLL; проверено декодирование и перемотка Ogg Opus (`48 kHz`) |
| Версия Dioxus | Зафиксированы `dioxus 0.7.10` в `Cargo.lock` и `dx 0.7.11`; `asset!()` и workspace `Dioxus.toml` проверены |

Все предположения Этапа 0 проверены, разделы 3 и 6–10 обновлены.

### 17.2. Roadmap

Порядок работ: **API → фронт → бэк**. Подробный пошаговый план с чек-листами — в [dore_plan.md](dore_plan.md).

| Блок | Цель | Ключевые артефакты и проверка |
| :--- | :--- | :--- |
| **A. API** | Модели, сетевой слой, провайдеры, поиск, эксперименты Этапа 0, проверка звука | `dore-domain`, `dore-net`, `dore-provider-yandex`, `dore-provider-sc`, `dore-search`, `dore-cli`; таблица 17.1 выполнена |
| **B. Фронт** | Полный интерфейс на имитации ядра (`MockCore`) по зафиксированному контракту | Вход, главный экран со сферой, поиск `[Все / ЯМ / SC]`, медиатека, плеер-бар со спектром, состояния ошибок |
| **C. Бэк** | Аудио-движок, БД, системная интеграция, ядро; замена `MockCore` на настоящее ядро | `dore-audio`, `dore-storage`, `dore-platform`, `dore-core`; тесты на подменных провайдерах |
| **D. Интеграция и MVP** | Сценарии отказов, производительность, установщик Windows | Приложение устанавливается и работает без падений |
| **E. Полировка и Linux** | Офлайн-кеш, тексты песен, Linux-сборка | MPRIS2 / WebKitGTK, AppImage / deb |
