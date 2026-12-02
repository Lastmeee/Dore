//! Yandex OAuth Device Flow client (`POST /device/code` + `POST /token`).
//!
//! Avoids browser redirects to `https://music.yandex.ru/#access_token=...` which Android App Links
//! intercept and open inside the installed Yandex Music app.

use dore_domain::{ProviderError, ProviderKind, SecretToken};
use dore_net::{NetClient, NetRequest};
use serde::Deserialize;

/// Official Yandex OAuth base origin.
pub const YANDEX_OAUTH_BASE_URL: &str = "https://oauth.yandex.ru";
/// Public OAuth client ID for Yandex Music.
pub const YANDEX_OAUTH_CLIENT_ID: &str = "23cabbbdc6cd418abb4b39c32c41195d";
/// Public OAuth client secret paired with `YANDEX_OAUTH_CLIENT_ID` for device-code token polling.
pub const YANDEX_OAUTH_CLIENT_SECRET: &str = "53bc75238f0c4d08a118e51fe9203300";

/// Active Device Flow authorization session returned by `POST /device/code`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct DeviceCodeSession {
    /// Opaque code polled against `POST /token`.
    pub device_code: String,
    /// Short human-readable code displayed to the user (e.g. `"yob4mymh"`).
    pub user_code: String,
    /// Verification URL (e.g. `"https://ya.ru/device"`).
    pub verification_url: String,
    /// Lifetime of `device_code` in seconds.
    #[serde(default = "default_expires_in")]
    pub expires_in: u64,
    /// Recommended polling interval in seconds.
    #[serde(default = "default_interval")]
    pub interval: u64,
}

const fn default_expires_in() -> u64 {
    300
}

const fn default_interval() -> u64 {
    5
}

/// Result of a single `POST /token` poll during Device Flow.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeviceTokenPoll {
    /// User has not yet confirmed the code on `ya.ru/device`.
    Pending,
    /// Server requested increasing the polling interval.
    SlowDown,
    /// User authorized the app and an OAuth token was issued.
    Authorized {
        /// Validated Yandex OAuth token.
        access_token: SecretToken,
        /// Token lifetime in seconds, if reported.
        expires_in: Option<u64>,
    },
    /// Device code expired or is invalid.
    Expired,
    /// User explicitly denied authorization.
    Denied,
}

#[derive(Debug, Deserialize)]
struct TokenSuccessDto {
    access_token: String,
    #[serde(default)]
    expires_in: Option<u64>,
}

#[derive(Debug, Deserialize)]
struct TokenErrorDto {
    #[serde(default)]
    error: String,
}

/// Client for Yandex OAuth 2.0 Device Authorization Grant.
#[derive(Debug, Clone)]
pub struct YandexDeviceAuthClient {
    net: NetClient,
    base_url: String,
}

impl YandexDeviceAuthClient {
    /// Creates a client targeting `https://oauth.yandex.ru`.
    #[must_use]
    pub fn new(net: NetClient) -> Self {
        Self::with_base_url(net, YANDEX_OAUTH_BASE_URL)
    }

    /// Creates a client targeting a custom OAuth base URL (useful for tests).
    #[must_use]
    pub fn with_base_url(net: NetClient, base_url: impl Into<String>) -> Self {
        Self {
            net,
            base_url: base_url.into().trim_end_matches('/').to_owned(),
        }
    }

    /// Requests a new device code & user verification code from `POST /device/code`.
    pub async fn request_device_code(
        &self,
        device_id: &str,
        device_name: &str,
    ) -> Result<DeviceCodeSession, ProviderError> {
        let url = format!("{}/device/code", self.base_url);
        let req = NetRequest::post(ProviderKind::Yandex, url)
            .bypass_circuit_breaker()
            .form([
                ("client_id", YANDEX_OAUTH_CLIENT_ID),
                ("device_id", device_id),
                ("device_name", device_name),
            ]);

        let resp = self.net.send_bytes(req).await?;
        let mut session: DeviceCodeSession = serde_json::from_slice(&resp.body)
            .map_err(|e| ProviderError::ApiChanged(format!("device/code JSON: {e}")))?;
        if session.interval == 0 {
            session.interval = 5;
        } else {
            session.interval = session.interval.max(2);
        }
        Ok(session)
    }

    /// Polls `POST /token` once for a pending `device_code`.
    pub async fn poll_token(&self, device_code: &str) -> Result<DeviceTokenPoll, ProviderError> {
        let url = format!("{}/token", self.base_url);
        let req = NetRequest::post(ProviderKind::Yandex, url)
            .bypass_circuit_breaker()
            .form([
                ("grant_type", "device_code"),
                ("code", device_code),
                ("client_id", YANDEX_OAUTH_CLIENT_ID),
                ("client_secret", YANDEX_OAUTH_CLIENT_SECRET),
            ]);

        match self.net.send_bytes(req).await {
            Ok(resp) => {
                let dto: TokenSuccessDto = serde_json::from_slice(&resp.body)
                    .map_err(|e| ProviderError::ApiChanged(format!("device token JSON: {e}")))?;
                let access_token = SecretToken::new(dto.access_token)
                    .map_err(|e| ProviderError::ApiChanged(format!("invalid access_token: {e}")))?;
                Ok(DeviceTokenPoll::Authorized {
                    access_token,
                    expires_in: dto.expires_in,
                })
            }
            Err(ProviderError::ServerError {
                status: 400,
                message,
            }) => match parse_device_poll_error(&message) {
                Some(poll) => Ok(poll),
                None => Err(ProviderError::ServerError {
                    status: 400,
                    message,
                }),
            },
            Err(err) => Err(err),
        }
    }
}

/// Maps a 400 OAuth error payload/snippet to a [`DeviceTokenPoll`] state when recognized.
#[must_use]
pub fn parse_device_poll_error(raw: &str) -> Option<DeviceTokenPoll> {
    if let Ok(dto) = serde_json::from_str::<TokenErrorDto>(raw) {
        match dto.error.trim() {
            "authorization_pending" => return Some(DeviceTokenPoll::Pending),
            "slow_down" => return Some(DeviceTokenPoll::SlowDown),
            "expired_token" | "bad_verification_code" => return Some(DeviceTokenPoll::Expired),
            "access_denied" => return Some(DeviceTokenPoll::Denied),
            _ => {}
        }
    }

    let lower = raw.to_ascii_lowercase();
    if lower.contains("authorization_pending") {
        Some(DeviceTokenPoll::Pending)
    } else if lower.contains("slow_down") {
        Some(DeviceTokenPoll::SlowDown)
    } else if lower.contains("expired_token") || lower.contains("bad_verification_code") {
        Some(DeviceTokenPoll::Expired)
    } else if lower.contains("access_denied") {
        Some(DeviceTokenPoll::Denied)
    } else {
        None
    }
}

/// Formats an 8-character user code as `XXXX-XXXX` in uppercase for clear display.
#[must_use]
pub fn format_user_code_display(raw: &str) -> String {
    let clean: String = raw.trim().to_ascii_uppercase();
    if clean.len() == 8
        && clean.is_ascii()
        && let (Some(left), Some(right)) = (clean.get(..4), clean.get(4..))
    {
        return format!("{left}-{right}");
    }
    clean
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn parses_all_device_poll_error_states() {
        assert_eq!(
            parse_device_poll_error(
                r#"{"error": "authorization_pending", "error_description": "User has not yet authorized"}"#
            ),
            Some(DeviceTokenPoll::Pending)
        );
        assert_eq!(
            parse_device_poll_error(r#"{"error":"slow_down"}"#),
            Some(DeviceTokenPoll::SlowDown)
        );
        assert_eq!(
            parse_device_poll_error(r#"{"error":"expired_token"}"#),
            Some(DeviceTokenPoll::Expired)
        );
        assert_eq!(
            parse_device_poll_error(r#"{"error":"bad_verification_code"}"#),
            Some(DeviceTokenPoll::Expired)
        );
        assert_eq!(
            parse_device_poll_error(r#"{"error":"access_denied"}"#),
            Some(DeviceTokenPoll::Denied)
        );
        assert_eq!(
            parse_device_poll_error(r#"{"error":"invalid_client"}"#),
            None
        );
    }

    #[test]
    fn formats_user_code_for_display() {
        assert_eq!(format_user_code_display("yob4mymh"), "YOB4-MYMH");
        assert_eq!(format_user_code_display("  ab12cd34 "), "AB12-CD34");
        assert_eq!(format_user_code_display("abc123"), "ABC123");
    }

    #[test]
    fn deserializes_device_code_and_token_dtos() {
        let session_json = br#"{"device_code":"dc_1","expires_in":300,"interval":5,"user_code":"yob4mymh","verification_url":"https://ya.ru/device"}"#;
        let session: DeviceCodeSession = serde_json::from_slice(session_json).unwrap();
        assert_eq!(session.device_code, "dc_1");
        assert_eq!(session.user_code, "yob4mymh");
        assert_eq!(session.verification_url, "https://ya.ru/device");
        assert_eq!(session.expires_in, 300);
        assert_eq!(session.interval, 5);

        let token_json = br#"{"access_token":"y0_AgAAAA_test","expires_in":31536000}"#;
        let dto: TokenSuccessDto = serde_json::from_slice(token_json).unwrap();
        assert_eq!(dto.access_token, "y0_AgAAAA_test");
        assert_eq!(dto.expires_in, Some(31536000));
    }
}
