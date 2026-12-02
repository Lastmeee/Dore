# Dore на Android

Dore поддерживает Android через мобильный таргет **Dioxus Mobile** (`apps/dore-mobile`) и адаптированные платформенные крейты `dore-platform` и `dore-audio`.

## Предпросмотр мобильного интерфейса на ПК (Windows / Linux)

На десктопе `apps/dore-mobile` можно запустить как окно размером `412x915`:

```powershell
cargo run -p dore-mobile
```

## Сборка для Android (`aarch64-linux-android`)

1. Установите Android SDK и **Android NDK r27+** (`ANDROID_HOME` и `ANDROID_NDK_HOME`).
2. Добавьте Rust-таргет:
   ```bash
   rustup target add aarch64-linux-android
   ```
3. Соберите APK/AAB через Dioxus CLI:
   ```bash
   dx build --platform android --release -p dore-mobile
   ```
   Если в NDK-окружении отсутствует системная сборка C-библиотеки `libopus`, для `dore-audio` доступен режим `--no-default-features` (чистый Rust Symphonia для FLAC/MP3/AAC/Vorbis).

## Архитектурные заметки
- `crates/dore-platform`: десктопные зависимости (`single-instance`, `souvlaki`, `keyring`) изолированы `#[cfg]` для Windows/macOS/Linux; на Android используется `DORE_ANDROID_DATA_DIR` / `AppPaths::from_root` и локальное хранилище токена в приватном каталоге приложения.
- `packaging/android/AndroidManifest.xml`: шаблон манифеста с разрешениями `INTERNET`, `FOREGROUND_SERVICE_MEDIA_PLAYBACK`, `WAKE_LOCK`, `POST_NOTIFICATIONS` и `android:launchMode="singleTask"`.
- Дальнейшее развитие: подключение JNI-моста для Android `MediaSession` и Foreground Service при воспроизведении в фоне.
