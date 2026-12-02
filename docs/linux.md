# Dore на Linux

Dore поддерживает десктопный Linux (X11 и Wayland) с интеграцией MPRIS2 (`souvlaki`), хранением токенов в SecretService (`libsecret`), звуком через ALSA / PulseAudio / PipeWire, системным треем (`libayatana-appindicator3`) и Discord Rich Presence (включая Flatpak Discord, Flatpak Vesktop и Snap Discord).

## Системные зависимости

### Ubuntu / Debian (24.04+)
```bash
sudo apt-get update
sudo apt-get install -y \
  libwebkit2gtk-4.1-dev \
  libgtk-3-dev \
  libayatana-appindicator3-dev \
  libxdo-dev \
  libasound2-dev \
  libdbus-1-dev \
  libssl-dev \
  pkg-config \
  cmake \
  libopus-dev
```

### Arch Linux / CachyOS
```bash
sudo pacman -S --needed base-devel webkit2gtk-4.1 gtk3 libayatana-appindicator xdotool alsa-lib dbus openssl cmake opus pkgconf
```

### Fedora
```bash
sudo dnf install webkit2gtk4.1-devel gtk3-devel libayatana-appindicator-gtk3-devel libxdo-devel alsa-lib-devel dbus-devel openssl-devel cmake opus-devel pkgconf-pkg-config
```

## Сборка и запуск

```bash
# Запуск из исходников
cargo run -p dore-desktop

# Сборка релизного бандла (.deb / AppImage) через Dioxus CLI
dx build --desktop --release -p dore-desktop
dx bundle --desktop --release -p dore-desktop --package-types deb
```

## Примечания по Wayland и WebKitGTK
- Если на Wayland с проприетарными драйверами NVIDIA наблюдается чёрное окно или артефакты рендера, запустите Dore с флагом:
  ```bash
  WEBKIT_DISABLE_DMABUF_RENDERER=1 dore-desktop
  ```
- В **Настройках → Интерфейс** можно включить **Упрощённый режим графики** (`simplified_visuals`), который отключает тяжёлые `backdrop-filter` / blur эффекты на WebKitGTK.
- Системный трей на Linux использует нативное меню (`libayatana-appindicator3`) с пунктами управления воспроизведением и открытием окна.
