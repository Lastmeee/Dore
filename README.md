<div align="center">
  <img src="apps/dore-desktop/assets/icon.png" alt="Dore" width="112" height="112" />
  <h1>Dore</h1>
  <p><strong>Нативный десктопный музыкальный плеер-агрегатор для Яндекс Музыки и SoundCloud на Rust</strong></p>

  <p>
    <a href="https://github.com/Lastmeee/dore/releases/latest">
      <img src="https://img.shields.io/github/v/release/Lastmeee/dore?style=flat-square&color=ffcf4d&label=Release" alt="Release" />
    </a>
    <img src="https://img.shields.io/badge/Platform-Windows%20x64-0078d4?style=flat-square&logo=windows" alt="Windows x64" />
    <img src="https://img.shields.io/badge/Built%20with-Rust%20%2B%20Dioxus-f74c00?style=flat-square&logo=rust" alt="Rust + Dioxus" />
    <a href="#лицензия">
      <img src="https://img.shields.io/badge/License-MIT%20%2F%20Apache--2.0-22c55e?style=flat-square" alt="License" />
    </a>
  </p>
</div>

---

> [!IMPORTANT]
> **Для прослушивания и поиска треков с SoundCloud требуется VPN** (если SoundCloud ограничен в вашем регионе, например в РФ).
> Вы можете использовать системный VPN или указать собственный **HTTP / SOCKS5 прокси** прямо в настройках Dore. Яндекс Музыка работает без VPN.

---

## Возможности

- **Яндекс Музыка** — вход по OAuth (встроенное окно входа или ручной токен), «Моя волна» с фидбеком (лайки / дизлайки / пропуски), синхронизация лайков и облачных плейлистов, воспроизведение **FLAC Lossless** (включая расшифровку `encraw` AES-128-CTR на лету).
- **SoundCloud** — поиск и воспроизведение треков (HLS / Opus / MP3), автоматическое обновление `client_id` с сохранением в локальную БД и умная очистка метаданных (выделение исполнителя и названия из заголовка).
- **Единый поиск и гибридные плейлисты** — параллельный поиск по обоим сервисам с ранжированием и дедупликацией дубликатов; объединяйте треки из Яндекс Музыки и SoundCloud в общие плейлисты.
- **Собственный аудио-движок на Rust** — декодирование через `symphonia` + статический `libopus`, ресемплинг `rubato`, нормализация громкости / лимитер, lock-free буфер `rtrb` + `cpal` (WASAPI), gapless-переходы, 32-полосный анализатор спектра (60 Гц FFT) и устойчивость к обрывам сети и смене наушников.
- **Надёжность и интеграция с Windows** — хранение токена в системном Credential Manager (`keyring`), локальный кеш и FTS5-поиск в SQLite с автоматическими онлайн-бэкапами, системная медиа-шторка Windows (SMTC), безопасный режим и автоматические crash-отчёты с редактированием секретов.

---

## Установка (Windows x64)

Скачайте установщик на странице [**Releases**](https://github.com/Lastmeee/dore/releases/latest):

| Файл | Описание |
| --- | --- |
| **`DoreDesktop_0.1.0_x64-setup.exe`** | **Рекомендуемый** установщик (NSIS). Ставится в профиль пользователя, автоматически доустанавливает WebView2 при необходимости. |
| **`DoreDesktop_0.1.0_x64.msi`** | Установщик MSI (WiX) для системной установки. |

> [!NOTE]
> Исполняемый файл собран со статическим CRT (`+crt-static`), статическим `libopus` и встроенным `SQLite` — **установка Visual C++ Redistributable не требуется**.

### Первый запуск
1. Запустите **Dore**.
2. В разделе входа авторизуйтесь в **Яндекс Музыке** (OAuth или токен) — SoundCloud работает сразу без авторизации (при включённом VPN или настроенном прокси).
3. При необходимости настройте качество звука (`FLAC Lossless` / `High` / `Normal`), прокси и упрощённый режим графики в **Настройках**.

---

## Сборка из исходников

### Требования
- **Rust** (`1.100.1+`, toolchain описан в [rust-toolchain.toml](rust-toolchain.toml))
- **Windows SDK / MSVC Build Tools** (для сборки на Windows) или системные пакеты Linux (см. [docs/linux.md](docs/linux.md)); для Android см. [docs/android.md](docs/android.md)
- **Dioxus CLI** (`dx`) — для dev-режима и сборки установщиков:
  ```powershell
  cargo install dioxus-cli
  ```

### Команды
```powershell
# Запуск в режиме разработки (hot-reload)
dx serve --desktop -p dore-desktop

# Или обычный запуск через cargo
cargo run -p dore-desktop

# Прогон всех тестов и линтера
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings

# Сборка релизных установщиков Windows (NSIS + MSI)
dx bundle --desktop --release -p dore-desktop --package-types nsis --package-types msi
```

Для запуска приложения с изолированным профилем (отдельная БД, настройки, кеш и логи) задайте переменную окружения `DORE_DATA_ROOT`:
```powershell
$env:DORE_DATA_ROOT = "$env:TEMP\dore-profile"
.\target\dx\dore-desktop\release\windows\app\dore-desktop.exe
```

---

## Структура репозитория

```text
apps/
  dore-desktop/          # Десктопное приложение (Dioxus Desktop + WebView2)
  dore-cli/              # Консольный клиент для диагностики и отладки
crates/
  dore-domain/           # Доменные модели (треки, плейлисты, источники, ошибки)
  dore-net/              # HTTP-клиент (rustls), ретраи, circuit breaker, прокси
  dore-provider-yandex/  # Клиент Яндекс Музыки (каталог, Моя волна, encraw)
  dore-provider-sc/      # Клиент SoundCloud (поиск, HLS, авто-скрапер client_id)
  dore-search/           # Единый параллельный поиск и дедупликация
  dore-audio/            # Аудио-движок (ChunkStore, HLS/Range, DSP, FFT, cpal)
  dore-storage/          # SQLite (WAL, FTS5, миграции, outbox, онлайн-бэкапы)
  dore-platform/         # Keyring, пути, логи с ротацией, SMTC, crash-отчёты
  dore-core/             # Супервизор, очередь, StreamResolver, синхронизация
```

---

## Дисклеймер

**Dore** — независимый неофициальный клиент с открытым исходным кодом. Проект не связан с Яндекс Музыкой (ООО «Яндекс Музыка») и SoundCloud и не поддерживается ими. Все права на аудиоконтент и торговые марки принадлежат их правообладателям.

---

## Лицензия

Проект распространяется под двойной лицензией — вы можете выбрать любую из двух:

- [MIT License](LICENSE-MIT)
- [Apache License, Version 2.0](LICENSE-APACHE)
