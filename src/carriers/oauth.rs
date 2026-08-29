//! Shared OAuth2 client-credentials handling.
//!
//! UPS, FedEx and USPS all issue short-lived bearer tokens from a
//! `client_credentials` grant. Fetching one per tracking lookup would
//! triple our request count and hit their token-endpoint rate limits,
//! so tokens are cached until shortly before they expire.

use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use reqwest::Client;
use serde::Deserialize;
use tokio::sync::Mutex;

/// Refresh this long before the token actually expires, so a request
/// issued just before the boundary doesn't arrive just after it.
const EXPIRY_MARGIN: Duration = Duration::from_secs(60);

/// A cached client-credentials token.
pub struct TokenCache {
    token_url: String,
    client_id: String,
    client_secret: String,
    cached: Mutex<Option<CachedToken>>,
}

struct CachedToken {
    value: String,
    expires_at: Instant,
}

impl TokenCache {
    pub fn new(token_url: String, client_id: String, client_secret: String) -> Self {
        Self {
            token_url,
            client_id,
            client_secret,
            cached: Mutex::new(None),
        }
    }

    /// Return a valid bearer token, fetching a fresh one if the cached
    /// one is missing or close to expiry.
    pub async fn token(&self, client: &Client) -> Result<String> {
        let mut cached = self.cached.lock().await;
        if let Some(token) = cached.as_ref()
            && Instant::now() < token.expires_at
        {
            return Ok(token.value.clone());
        }

        let fresh = self.fetch(client).await?;
        let expires_at = Instant::now() + fresh.lifetime();
        *cached = Some(CachedToken {
            value: fresh.access_token.clone(),
            expires_at,
        });
        Ok(fresh.access_token)
    }

    async fn fetch(&self, client: &Client) -> Result<TokenResponse> {
        let response = client
            .post(&self.token_url)
            .basic_auth(&self.client_id, Some(&self.client_secret))
            .form(&[("grant_type", "client_credentials")])
            .send()
            .await
            .with_context(|| format!("POST {}", self.token_url))?;

        let status = response.status();
        let body = response
            .text()
            .await
            .with_context(|| format!("reading token response from {}", self.token_url))?;
        if !status.is_success() {
            bail!(
                "token request to {} failed with {status}: {}",
                self.token_url,
                super::truncate(&body, 200)
            );
        }

        serde_json::from_str(&body).with_context(|| {
            format!(
                "parsing token response from {}: {}",
                self.token_url,
                super::truncate(&body, 200)
            )
        })
    }
}

#[derive(Deserialize)]
struct TokenResponse {
    access_token: String,
    /// Lifetime in seconds. Some issuers return it as a string.
    #[serde(default)]
    expires_in: Option<serde_json::Value>,
}

impl TokenResponse {
    /// How long the token is good for, minus a safety margin. Falls
    /// back to a conservative five minutes when the issuer omits
    /// `expires_in`.
    fn lifetime(&self) -> Duration {
        let seconds = self
            .expires_in
            .as_ref()
            .and_then(|v| v.as_u64().or_else(|| v.as_str()?.parse().ok()))
            .unwrap_or(300);
        Duration::from_secs(seconds).saturating_sub(EXPIRY_MARGIN)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lifetime_of(json: &str) -> Duration {
        serde_json::from_str::<TokenResponse>(json)
            .unwrap()
            .lifetime()
    }

    #[test]
    fn lifetime_subtracts_margin() {
        assert_eq!(
            lifetime_of(r#"{"access_token":"t","expires_in":3600}"#),
            Duration::from_secs(3540)
        );
    }

    #[test]
    fn lifetime_accepts_string_expiry() {
        assert_eq!(
            lifetime_of(r#"{"access_token":"t","expires_in":"3600"}"#),
            Duration::from_secs(3540)
        );
    }

    #[test]
    fn lifetime_defaults_without_expiry() {
        assert_eq!(
            lifetime_of(r#"{"access_token":"t"}"#),
            Duration::from_secs(240)
        );
    }

    #[test]
    fn lifetime_saturates_for_short_tokens() {
        assert_eq!(
            lifetime_of(r#"{"access_token":"t","expires_in":30}"#),
            Duration::ZERO
        );
    }
}
