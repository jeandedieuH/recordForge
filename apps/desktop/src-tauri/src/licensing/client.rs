//! License server client.
//!
//! Talks to the private `recordforge-cloud` service (`POST /v1/license/*`).
//! The base URL is compiled in like the Google Drive secret: release builds
//! read `RECORD_FORGE_LICENSE_SERVER_URL` at compile time via `option_env!`,
//! and dev builds may override it from the process environment. Requests are
//! short-timeout and log-redacted — the license key is never logged.

use serde::Deserialize;

use crate::errors::{AppError, ErrorCategory, Result};

const REQUEST_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(15);

/// Compile-time server URL; dev builds may override via env at runtime.
const COMPILED_SERVER_URL: Option<&str> = option_env!("RECORD_FORGE_LICENSE_SERVER_URL");
const SERVER_URL_ENV: &str = "RECORD_FORGE_LICENSE_SERVER_URL";

#[derive(Debug)]
pub struct LicenseClient {
    base_url: Option<String>,
    http: reqwest::Client,
}

#[derive(Debug)]
pub enum RefreshOutcome {
    /// Still entitled; may carry a rotated replacement token.
    Active { token: Option<String> },
    /// Server says the license is revoked/refunded — drop to Free.
    Revoked,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ActivateResponse {
    token: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RefreshResponse {
    status: String,
    #[serde(default)]
    token: Option<String>,
}

impl Default for LicenseClient {
    fn default() -> Self {
        Self::new()
    }
}

impl LicenseClient {
    pub fn new() -> Self {
        let base_url = COMPILED_SERVER_URL
            .map(str::to_string)
            .or_else(|| std::env::var(SERVER_URL_ENV).ok())
            .map(|url| url.trim().trim_end_matches('/').to_string())
            .filter(|url| !url.is_empty());
        let http = reqwest::Client::builder()
            .timeout(REQUEST_TIMEOUT)
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());
        Self { base_url, http }
    }

    pub fn is_configured(&self) -> bool {
        self.base_url.is_some()
    }

    /// Exchange a license key + device binding for a signed offline token.
    pub async fn activate(
        &self,
        key: &str,
        device_hash: &str,
        device_label: &str,
        app_version: &str,
        os: &str,
    ) -> Result<String> {
        let url = self.endpoint("/v1/license/activate")?;
        let response = self
            .http
            .post(url)
            .json(&serde_json::json!({
                "key": key,
                "deviceHash": device_hash,
                "deviceLabel": device_label,
                "appVersion": app_version,
                "os": os,
            }))
            .send()
            .await
            .map_err(|error| Self::network_error("activate", &error))?;
        let response = Self::ensure_success(response, "license_key_invalid").await?;
        let body: ActivateResponse = response
            .json()
            .await
            .map_err(|_| Self::server_error("license server returned an unreadable response"))?;
        if body.token.is_empty() {
            return Err(Self::server_error("license server returned no token"));
        }
        Ok(body.token)
    }

    /// Release this device slot. Callers treat the result as best-effort.
    pub async fn deactivate(&self, key: &str, device_hash: &str) -> Result<()> {
        let url = self.endpoint("/v1/license/deactivate")?;
        let response = self
            .http
            .post(url)
            .json(&serde_json::json!({
                "key": key,
                "deviceHash": device_hash,
            }))
            .send()
            .await
            .map_err(|error| Self::network_error("deactivate", &error))?;
        Self::ensure_success(response, "license_deactivate_failed").await?;
        Ok(())
    }

    /// Server-side entitlement check. `Active` may rotate the token; `Revoked`
    /// is the only outcome that removes Pro locally.
    pub async fn refresh(
        &self,
        key: &str,
        current_token: &str,
        device_hash: &str,
    ) -> Result<RefreshOutcome> {
        let url = self.endpoint("/v1/license/refresh")?;
        let response = self
            .http
            .post(url)
            .json(&serde_json::json!({
                "key": key,
                "token": current_token,
                "deviceHash": device_hash,
            }))
            .send()
            .await
            .map_err(|error| Self::network_error("refresh", &error))?;
        if response.status() == reqwest::StatusCode::NOT_FOUND
            || response.status() == reqwest::StatusCode::GONE
        {
            return Ok(RefreshOutcome::Revoked);
        }
        let response = Self::ensure_success(response, "license_refresh_failed").await?;
        let body: RefreshResponse = response
            .json()
            .await
            .map_err(|_| Self::server_error("license server returned an unreadable response"))?;
        match body.status.as_str() {
            "active" => Ok(RefreshOutcome::Active { token: body.token }),
            "revoked" | "refunded" | "disabled" => Ok(RefreshOutcome::Revoked),
            _ => Err(Self::server_error(
                "license server returned an unknown status",
            )),
        }
    }

    fn endpoint(&self, path: &str) -> Result<String> {
        let base = self
            .base_url
            .as_ref()
            .ok_or_else(|| Self::server_error("license server is not configured for this build"))?;
        Ok(format!("{base}{path}"))
    }

    async fn ensure_success(response: reqwest::Response, code: &str) -> Result<reqwest::Response> {
        if response.status().is_success() {
            return Ok(response);
        }
        let status = response.status();
        let message = match status {
            reqwest::StatusCode::UNAUTHORIZED
            | reqwest::StatusCode::FORBIDDEN
            | reqwest::StatusCode::NOT_FOUND => "license key is invalid or unknown".to_string(),
            reqwest::StatusCode::CONFLICT => {
                "license key has no free device slots; deactivate another device".to_string()
            }
            reqwest::StatusCode::TOO_MANY_REQUESTS => {
                "too many activation attempts; try again later".to_string()
            }
            _ => format!("license server error ({status})"),
        };
        Err(AppError::new(ErrorCategory::Licensing, code, message))
    }

    fn network_error(operation: &str, error: &reqwest::Error) -> AppError {
        AppError::new(
            ErrorCategory::Licensing,
            "licensing_unreachable",
            format!("could not reach the license server during {operation}: {error}"),
        )
    }

    fn server_error(message: &str) -> AppError {
        AppError::new(ErrorCategory::Licensing, "licensing_unavailable", message)
    }
}
