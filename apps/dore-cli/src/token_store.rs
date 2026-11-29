//! System credential store integration (`keyring`) + `DORE_YANDEX_TOKEN` override for `dore-cli`.

use anyhow::{Context, Result};
use dore_domain::SecretToken;

const KEYRING_SERVICE: &str = "app.dore.cli";
const KEYRING_USER: &str = "yandex_oauth_token";

/// Resolves a Yandex Music OAuth token from (in priority order):
/// 1. Explicit CLI `--token` or `DORE_YANDEX_TOKEN` environment variable
/// 2. System credential store (`keyring`)
pub fn load_yandex_token(override_raw: Option<&str>) -> Result<Option<SecretToken>> {
    if let Some(raw) = override_raw.map(str::trim).filter(|s| !s.is_empty()) {
        let token = SecretToken::new(raw).context("некорректный формат переданного токена")?;
        return Ok(Some(token));
    }

    match read_from_keyring() {
        Ok(Some(raw)) => {
            let token = SecretToken::new(raw)
                .context("в системном хранилище сохранён повреждённый токен")?;
            Ok(Some(token))
        }
        Ok(None) => Ok(None),
        Err(err) => {
            tracing::warn!(error = %err, "системное хранилище ключей недоступно при чтении");
            Ok(None)
        }
    }
}

/// Saves a validated Yandex OAuth token into the OS credential store (`keyring`).
pub fn save_yandex_token(token: &SecretToken) -> Result<()> {
    write_to_keyring(token.expose_secret())
}

/// Deletes any stored Yandex OAuth token from the OS credential store.
pub fn delete_yandex_token() -> Result<bool> {
    remove_from_keyring()
}

#[cfg(any(target_os = "windows", target_os = "linux"))]
fn read_from_keyring() -> Result<Option<String>> {
    let entry = keyring::Entry::new(KEYRING_SERVICE, KEYRING_USER)
        .context("не удалось открыть запись в системном хранилище")?;
    match entry.get_password() {
        Ok(pw) => Ok(Some(pw)),
        Err(keyring::Error::NoEntry) => Ok(None),
        Err(err) => Err(anyhow::anyhow!("ошибка чтения keyring: {err}")),
    }
}

#[cfg(any(target_os = "windows", target_os = "linux"))]
fn write_to_keyring(secret: &str) -> Result<()> {
    let entry = keyring::Entry::new(KEYRING_SERVICE, KEYRING_USER)
        .context("не удалось открыть запись в системном хранилище")?;
    entry
        .set_password(secret)
        .context("не удалось сохранить токен в системном хранилище")?;
    Ok(())
}

#[cfg(any(target_os = "windows", target_os = "linux"))]
fn remove_from_keyring() -> Result<bool> {
    let entry = keyring::Entry::new(KEYRING_SERVICE, KEYRING_USER)
        .context("не удалось открыть запись в системном хранилище")?;
    match entry.delete_credential() {
        Ok(()) => Ok(true),
        Err(keyring::Error::NoEntry) => Ok(false),
        Err(err) => Err(anyhow::anyhow!("ошибка удаления токена из keyring: {err}")),
    }
}

#[cfg(not(any(target_os = "windows", target_os = "linux")))]
fn read_from_keyring() -> Result<Option<String>> {
    Ok(None)
}

#[cfg(not(any(target_os = "windows", target_os = "linux")))]
fn write_to_keyring(_secret: &str) -> Result<()> {
    anyhow::bail!(
        "системное хранилище ключей не поддерживается на данной ОС; используйте DORE_YANDEX_TOKEN"
    )
}

#[cfg(not(any(target_os = "windows", target_os = "linux")))]
fn remove_from_keyring() -> Result<bool> {
    Ok(false)
}
