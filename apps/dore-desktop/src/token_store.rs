//! Thin convenience wrapper delegating credential storage to `dore-platform::CredentialStore`.

use dore_domain::SecretToken;
use dore_platform::CredentialStore;

/// Loads an existing Yandex OAuth token via `dore-platform::CredentialStore`.
#[must_use]
pub fn load_saved_yandex_token(store: &CredentialStore) -> Option<SecretToken> {
    store.load_yandex_token()
}

/// Persists a validated Yandex OAuth token into the OS credential store (falling back to memory).
pub fn save_yandex_token(store: &CredentialStore, token: &SecretToken) -> Result<(), String> {
    let outcome = store.save_yandex_token(token);
    if let Some(warn) = outcome.warning {
        tracing::warn!(warning = %warn, "credential store saved token in memory-only mode");
    }
    Ok(())
}

/// Deletes stored Yandex OAuth tokens from the OS credential store.
pub fn delete_yandex_token(store: &CredentialStore) -> Result<(), String> {
    store.delete_yandex_token()
}
