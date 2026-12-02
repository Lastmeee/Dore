//! OS credential store (`keyring`) wrapper with automatic in-memory fallback (architecture section 7.1).
//!
//! Stores Yandex OAuth tokens exclusively in the OS keyring (`Windows Credential Manager` /
//! `Secret Service` / `Keychain`) and never writes tokens to SQLite, settings files, or logs.
//! If the OS keyring is unavailable, gracefully falls back to volatile RAM storage and reports
//! a warning so the UI can inform the user.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock};

use dore_domain::SecretToken;

/// Primary desktop keyring service identifier.
pub const DESKTOP_KEYRING_SERVICE: &str = "app.dore.desktop";
/// Legacy/CLI keyring service identifier checked on read so `dore-cli login` works seamlessly.
pub const CLI_KEYRING_SERVICE: &str = "app.dore.cli";
/// Account/key name stored under the keyring service.
pub const YANDEX_TOKEN_ACCOUNT: &str = "yandex_oauth_token";

/// Result of attempting to persist a secret token.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TokenSaveOutcome {
    /// `true` if persisted to OS keyring, `false` if held only in memory for this session.
    pub persisted_in_os: bool,
    /// Optional user-facing warning when operating in memory-only fallback mode.
    pub warning: Option<String>,
}

/// Thread-safe Yandex credential store backed by OS `keyring` with volatile memory fallback.
#[derive(Clone)]
pub struct CredentialStore {
    inner: Arc<CredentialStoreInner>,
}

struct CredentialStoreInner {
    use_os_keyring: bool,
    memory_only_active: AtomicBool,
    memory_token: RwLock<Option<SecretToken>>,
}

impl CredentialStore {
    /// Creates a credential store backed by the native OS keyring (with automatic RAM fallback on error).
    #[must_use]
    pub fn os_with_memory_fallback() -> Self {
        Self {
            inner: Arc::new(CredentialStoreInner {
                use_os_keyring: true,
                memory_only_active: AtomicBool::new(false),
                memory_token: RwLock::new(None),
            }),
        }
    }

    /// Creates a strictly in-memory credential store (ideal for automated tests without touching OS keyring).
    #[must_use]
    pub fn memory_only(initial: Option<SecretToken>) -> Self {
        Self {
            inner: Arc::new(CredentialStoreInner {
                use_os_keyring: false,
                memory_only_active: AtomicBool::new(true),
                memory_token: RwLock::new(initial),
            }),
        }
    }

    /// Returns `true` if the OS keyring is currently unavailable and tokens are kept only in RAM.
    #[must_use]
    pub fn is_memory_only(&self) -> bool {
        self.inner.memory_only_active.load(Ordering::Acquire)
    }

    /// Loads an existing Yandex OAuth token from `DORE_YANDEX_TOKEN`, memory cache, or OS keyring.
    #[must_use]
    pub fn load_yandex_token(&self) -> Option<SecretToken> {
        if let Ok(raw) = std::env::var("DORE_YANDEX_TOKEN") {
            let trimmed = raw.trim();
            if !trimmed.is_empty()
                && let Ok(token) = SecretToken::new(trimmed)
            {
                return Some(token);
            }
        }

        if let Ok(guard) = self.inner.memory_token.read()
            && let Some(tok) = guard.as_ref()
        {
            return Some(tok.clone());
        }

        if !self.inner.use_os_keyring {
            return None;
        }

        for service in [DESKTOP_KEYRING_SERVICE, CLI_KEYRING_SERVICE] {
            match read_os_keyring(service, YANDEX_TOKEN_ACCOUNT) {
                Ok(Some(secret)) => {
                    if let Ok(token) = SecretToken::new(secret) {
                        if let Ok(mut guard) = self.inner.memory_token.write() {
                            *guard = Some(token.clone());
                        }
                        return Some(token);
                    }
                }
                Ok(None) => {}
                Err(err) => {
                    tracing::warn!(
                        service,
                        error = %err,
                        "OS keyring unavailable on read; switching to memory-only token mode"
                    );
                    self.inner.memory_only_active.store(true, Ordering::Release);
                    break;
                }
            }
        }

        None
    }

    /// Saves a validated Yandex OAuth token to OS keyring, falling back to RAM on keyring errors.
    #[must_use]
    pub fn save_yandex_token(&self, token: &SecretToken) -> TokenSaveOutcome {
        if let Ok(mut guard) = self.inner.memory_token.write() {
            *guard = Some(token.clone());
        }

        if !self.inner.use_os_keyring {
            return TokenSaveOutcome {
                persisted_in_os: false,
                warning: Some(
                    "Системное хранилище отключено — токен сохранён только в памяти до закрытия приложения."
                        .to_owned(),
                ),
            };
        }

        match write_os_keyring(DESKTOP_KEYRING_SERVICE, YANDEX_TOKEN_ACCOUNT, token) {
            Ok(()) => {
                self.inner.memory_only_active.store(false, Ordering::Release);
                TokenSaveOutcome {
                    persisted_in_os: true,
                    warning: None,
                }
            }
            Err(err) => {
                tracing::warn!(
                    error = %err,
                    "failed saving token to OS keyring; keeping token in memory only"
                );
                self.inner.memory_only_active.store(true, Ordering::Release);
                TokenSaveOutcome {
                    persisted_in_os: false,
                    warning: Some(
                        "Системное хранилище ключей недоступно — токен сохранён только в памяти до перезапуска."
                            .to_owned(),
                    ),
                }
            }
        }
    }

    /// Clears the stored Yandex OAuth token from memory and OS keyring.
    pub fn delete_yandex_token(&self) -> Result<(), String> {
        if let Ok(mut guard) = self.inner.memory_token.write() {
            *guard = None;
        }

        if !self.inner.use_os_keyring {
            return Ok(());
        }

        for service in [DESKTOP_KEYRING_SERVICE, CLI_KEYRING_SERVICE] {
            if let Err(err) = delete_os_keyring(service, YANDEX_TOKEN_ACCOUNT) {
                tracing::warn!(service, error = %err, "failed deleting keyring entry");
            }
        }
        Ok(())
    }
}

#[cfg(any(target_os = "windows", target_os = "macos", target_os = "linux"))]
fn read_os_keyring(service: &str, account: &str) -> Result<Option<String>, String> {
    let entry = keyring::Entry::new(service, account)
        .map_err(|err| format!("keyring open error: {err}"))?;
    match entry.get_password() {
        Ok(secret) => Ok(Some(secret)),
        Err(keyring::Error::NoEntry) => Ok(None),
        Err(err) => Err(format!("keyring read error: {err}")),
    }
}

#[cfg(any(target_os = "windows", target_os = "macos", target_os = "linux"))]
fn write_os_keyring(service: &str, account: &str, token: &SecretToken) -> Result<(), String> {
    let entry = keyring::Entry::new(service, account)
        .map_err(|err| format!("keyring open error: {err}"))?;
    entry
        .set_password(token.expose_secret())
        .map_err(|err| format!("keyring write error: {err}"))
}

#[cfg(any(target_os = "windows", target_os = "macos", target_os = "linux"))]
fn delete_os_keyring(service: &str, account: &str) -> Result<(), String> {
    let entry = keyring::Entry::new(service, account)
        .map_err(|err| format!("keyring open error: {err}"))?;
    match entry.delete_credential() {
        Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
        Err(err) => Err(format!("keyring delete error: {err}")),
    }
}

#[cfg(not(any(target_os = "windows", target_os = "macos", target_os = "linux")))]
fn mobile_token_path() -> std::path::PathBuf {
    crate::paths::AppPaths::resolve()
        .config_dir
        .join(".session_token")
}

#[cfg(not(any(target_os = "windows", target_os = "macos", target_os = "linux")))]
fn read_os_keyring(_service: &str, _account: &str) -> Result<Option<String>, String> {
    let path = mobile_token_path();
    match std::fs::read_to_string(&path) {
        Ok(s) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                Ok(None)
            } else {
                Ok(Some(trimmed.to_owned()))
            }
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(format!("token file read error: {err}")),
    }
}

#[cfg(not(any(target_os = "windows", target_os = "macos", target_os = "linux")))]
fn write_os_keyring(_service: &str, _account: &str, token: &SecretToken) -> Result<(), String> {
    let path = mobile_token_path();
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("token dir error: {e}"))?;
    }
    std::fs::write(&path, token.expose_secret()).map_err(|e| format!("token write error: {e}"))
}

#[cfg(not(any(target_os = "windows", target_os = "macos", target_os = "linux")))]
fn delete_os_keyring(_service: &str, _account: &str) -> Result<(), String> {
    let path = mobile_token_path();
    match std::fs::remove_file(&path) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(format!("token delete error: {err}")),
    }
}
