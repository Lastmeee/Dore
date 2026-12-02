<div align="center">
  <img src="apps/dore-desktop/assets/icon.png" alt="Dore" width="112" height="112" />
  <h1>Dore</h1>
  <p><strong>Нативный музыкальный плеер-агрегатор для Яндекс Музыки и SoundCloud на Rust (Windows, Linux, Android)</strong></p>

  <p>
    <a href="https://github.com/Lastmeee/dore/releases/latest">
      <img src="https://img.shields.io/github/v/release/Lastmeee/dore?style=flat-square&color=ffcf4d&label=Release" alt="Release" />
    </a>
    <img src="https://img.shields.io/badge/Windows-x64-0078d4?style=flat-square&logo=windows" alt="Windows x64" />
    <img src="https://img.shields.io/badge/Linux-X11%20%2F%20Wayland-fcc624?style=flat-square&logo=linux&logoColor=black" alt="Linux" />
    <img src="https://img.shields.io/badge/Android-arm64-3ddc84?style=flat-square&logo=android&logoColor=black" alt="Android arm64" />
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

## Установка и запуск

### Windows (x64)

Скачайте установщик на странице [**Releases**](https://github.com/Lastmeee/dore/releases/latest):

| Файл | Описание |
| --- | --- |
| **`DoreDesktop_1.0.0_x64-setup.exe`** | **Рекомендуемый** установщик (NSIS). Ставится в профиль пользователя, автоматически доустанавливает WebView2 при необходимости. |
| **`DoreDesktop_1.0.0_x64.msi`** | Установщик MSI (WiX) для системной установки. |

> [!NOTE]
> Исполняемый файл собран со статическим CRT (`+crt-static`), статическим `libopus` и встроенным `SQLite` — **установка Visual C++ Redistributable не требуется**.

### Linux (X11 / Wayland)

1. Установите системные зависимости для вашего дистрибутива:

   - **Ubuntu / Debian (24.04+):**
     ```bash
     sudo apt-get update && sudo apt-get install -y \
       libwebkit2gtk-4.1-dev libgtk-3-dev libayatana-appindicator3-dev \
       libxdo-dev libasound2-dev libdbus-1-dev libssl-dev \
       pkg-config cmake libopus-dev
     ```
   - **Arch Linux / CachyOS (и другие Arch-based):**
     ```bash
     sudo pacman -S --needed base-devel webkit2gtk-4.1 gtk3 libayatana-appindicator xdotool alsa-lib dbus openssl cmake opus pkgconf
     ```
   - **Fedora:**
     ```bash
     sudo dnf install webkit2gtk4.1-devel gtk3-devel libayatana-appindicator-gtk3-devel libxdo-devel alsa-lib-devel dbus-devel openssl-devel cmake opus-devel pkgconf-pkg-config
     ```

2. Соберите и запустите приложение из исходников (или соберите `.deb`-пакет):

   ```bash
   # Запуск релизной сборки из исходников (подойдёт для CachyOS, Arch, Fedora и т.д.)
   cargo run --release -p dore-desktop

   # Или только сборка бинарника в target/release/dore-desktop
   cargo build --release -p dore-desktop

   # Режим разработки (hot-reload, требует dioxus-cli)
   dx serve --desktop -p dore-desktop

   # Сборка релизного .deb-пакета (для Ubuntu / Debian)
   dx bundle --desktop --release -p dore-desktop --package-types deb
   ```

На CachyOS и других Arch-дистрибутивах звук через PipeWire работает из коробки (`pipewire-alsa`), а хранение токена использует SecretService (`KWallet` на KDE Plasma или `gnome-keyring` на GNOME/Hyprland).

> [!TIP]
> Если на Wayland с проприетарными драйверами NVIDIA наблюдается чёрное окно или артефакты рендера, запускайте приложение с переменной `WEBKIT_DISABLE_DMABUF_RENDERER=1` (например, `WEBKIT_DISABLE_DMABUF_RENDERER=1 dore-desktop` или `WEBKIT_DISABLE_DMABUF_RENDERER=1 cargo run -p dore-desktop`). Подробнее о трее, MPRIS2 и Discord Rich Presence — в [docs/linux.md](docs/linux.md).

### Android (arm64)

#### Установка готового APK (без ПК)
1. Скачайте **`DoreMobile_1.0.0_arm64.apk`** на странице [**Releases**](https://github.com/Lastmeee/dore/releases/latest) прямо на телефон.
2. Откройте скачанный файл и разрешите установку из неизвестных источников для браузера или файлового менеджера.
3. Если появится предупреждение Google Play Защиты, нажмите **«Подробнее» → «Всё равно установить»** (приложение подписано тестовым ключом, так как не публикуется в Google Play).

#### Предпросмотр мобильного интерфейса на ПК (`412×915`)
```bash
cargo run -p dore-mobile
```

#### Сборка и запуск из исходников на Android (`aarch64-linux-android`)
Требуются JDK 17+, Android SDK, **Android NDK r27+** (`ANDROID_HOME`, `ANDROID_NDK_HOME`) и `dioxus-cli` (`dx`):
```bash
rustup target add aarch64-linux-android
cd apps/dore-mobile

# Собрать установочный APK
dx bundle --android --target aarch64-linux-android --package-types apk --release

# Или запустить напрямую на телефоне по USB (с включённой отладкой по USB)
dx serve --android --target aarch64-linux-android
```
Подробнее об архитектуре мобильной версии — в [docs/android.md](docs/android.md).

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
  dore-desktop/          # Десктопное приложение для Windows и Linux (Dioxus Desktop)
  dore-mobile/           # Мобильное приложение для Android (Dioxus Mobile)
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
