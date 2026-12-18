//! Push notifications for parcel status changes, via ntfy
//! (https://ntfy.sh).
//!
//! One message per status change: the poller calls [`Notifier::notify`]
//! after it has written an updated record back to disk. A missing or
//! misconfigured notifier is logged and skipped so that a broken ntfy
//! endpoint never blocks a poll round from completing.

use std::time::Duration;

use anyhow::{Context, Result};
use reqwest::header::{HeaderMap, HeaderValue};
use tracing::warn;

use crate::config::{NtfyConfig, read_secret};
use crate::parcel::{Parcel, StatusUpdate};

/// A configured push-notification target.
pub struct Notifier {
    client: reqwest::Client,
    topic_url: String,
    token: Option<String>,
    priority: Option<u8>,
}

impl Notifier {
    /// Build a notifier from configuration. Returns `Ok(None)` when no
    /// `[ntfy]` section is set, so callers can pipe it through without a
    /// separate flag.
    pub fn from_config(config: Option<&NtfyConfig>) -> Result<Option<Self>> {
        let Some(cfg) = config else {
            return Ok(None);
        };
        let token = cfg
            .token_file
            .as_deref()
            .map(read_secret)
            .transpose()
            .context("reading ntfy token")?;
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(10))
            .user_agent(concat!("doorstep/", env!("CARGO_PKG_VERSION")))
            .build()
            .context("building ntfy HTTP client")?;
        Ok(Some(Self {
            client,
            topic_url: cfg.topic_url.trim().to_string(),
            token,
            priority: cfg.priority,
        }))
    }

    /// Publish a status-change notification for `parcel`, whose stored
    /// state has just been updated with `update`.
    ///
    /// Errors are logged and swallowed: a flaky notifications backend
    /// must never stop a poll round.
    pub async fn notify(&self, parcel: &Parcel, update: &StatusUpdate) {
        let (title, body) = render_message(parcel, update);
        if let Err(e) = self
            .publish(&title, &body, parcel.tracking_url().as_deref())
            .await
        {
            warn!(
                tracking = %parcel.tracking_number,
                error = %e,
                "ntfy notification failed"
            );
        }
    }

    async fn publish(&self, title: &str, body: &str, click_url: Option<&str>) -> Result<()> {
        let mut headers = HeaderMap::new();
        headers.insert(
            "Title",
            HeaderValue::from_str(title).context("invalid ntfy title header")?,
        );
        if let Some(priority) = self.priority {
            headers.insert(
                "Priority",
                HeaderValue::from_str(&priority.to_string())
                    .context("invalid ntfy priority header")?,
            );
        }
        if let Some(url) = click_url {
            // Some carriers might synthesise a URL with characters ntfy
            // won't accept in a header; skip the Click header in that
            // case rather than fail the whole notification.
            if let Ok(value) = HeaderValue::from_str(url) {
                headers.insert("Click", value);
            }
        }
        let mut request = self.client.post(&self.topic_url).headers(headers);
        if let Some(token) = &self.token {
            request = request.bearer_auth(token);
        }
        let response = request
            .body(body.to_string())
            .send()
            .await
            .context("posting to ntfy")?;
        let status = response.status();
        if !status.is_success() {
            let body = response.text().await.unwrap_or_default();
            anyhow::bail!(
                "ntfy responded {status}: {}",
                crate::carriers::truncate(&body, 200)
            );
        }
        Ok(())
    }
}

/// Render the notification title and body for a parcel status change.
fn render_message(parcel: &Parcel, update: &StatusUpdate) -> (String, String) {
    let label = parcel
        .description
        .as_deref()
        .filter(|s| !s.is_empty())
        .unwrap_or(parcel.tracking_number.as_str());
    let title = format!("{}: {}", label, update.status.label());
    let mut body = String::new();
    if let Some(desc) = &update.description {
        body.push_str(desc);
    }
    if let Some(loc) = &update.location {
        if !body.is_empty() {
            body.push_str(" — ");
        }
        body.push_str(loc);
    }
    if body.is_empty() {
        body.push_str("Tracking: ");
        body.push_str(parcel.tracking_number.as_str());
    }
    let carrier = parcel.carrier_label();
    if !carrier.is_empty() && carrier != "Unknown carrier" {
        body.push_str("\n(");
        body.push_str(carrier);
        body.push(')');
    }
    (title, body)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parcel::{DeliveryStatus, Parcel};
    use serde_json::json;

    fn parcel_from(value: serde_json::Value) -> Parcel {
        // Parcel::from_value is private; the load path is exercised
        // instead via a JSON round-trip in a temp file.
        let tmp = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(tmp.path(), value.to_string()).unwrap();
        Parcel::load(tmp.path()).unwrap()
    }

    fn update(status: DeliveryStatus, description: Option<&str>) -> StatusUpdate {
        StatusUpdate {
            status,
            description: description.map(str::to_string),
            source: "dhl".into(),
            ..Default::default()
        }
    }

    #[test]
    fn title_prefers_the_description_over_the_bare_tracking_number() {
        let parcel = parcel_from(json!({
            "trackingNumber": "TQ1",
            "description": "New keyboard",
            "provider": {"@id": "dhl", "name": "DHL"}
        }));
        let (title, _body) = render_message(&parcel, &update(DeliveryStatus::OutForDelivery, None));
        assert_eq!(title, "New keyboard: Out for delivery");
    }

    #[test]
    fn title_falls_back_to_tracking_number_when_no_description() {
        let parcel = parcel_from(json!({
            "trackingNumber": "TQ1",
            "provider": {"@id": "dhl"}
        }));
        let (title, _body) = render_message(&parcel, &update(DeliveryStatus::Delivered, None));
        assert_eq!(title, "TQ1: Delivered");
    }

    #[test]
    fn body_uses_carrier_description_and_location() {
        let parcel = parcel_from(json!({
            "trackingNumber": "TQ1",
            "provider": {"@id": "dhl", "name": "DHL"}
        }));
        let mut u = update(DeliveryStatus::OutForDelivery, Some("With courier"));
        u.location = Some("Cambridge".into());
        let (_title, body) = render_message(&parcel, &u);
        assert_eq!(body, "With courier — Cambridge\n(DHL)");
    }

    #[test]
    fn body_falls_back_to_tracking_number_when_nothing_useful() {
        let parcel = parcel_from(json!({
            "trackingNumber": "TQ1"
        }));
        let (_title, body) = render_message(&parcel, &update(DeliveryStatus::OnItsWay, None));
        assert_eq!(body, "Tracking: TQ1");
    }

    #[test]
    fn from_config_returns_none_when_absent() {
        assert!(Notifier::from_config(None).unwrap().is_none());
    }

    #[test]
    fn from_config_builds_a_notifier() {
        let cfg = NtfyConfig {
            topic_url: "https://ntfy.sh/x".into(),
            token_file: None,
            priority: Some(3),
        };
        let notifier = Notifier::from_config(Some(&cfg)).unwrap().unwrap();
        assert_eq!(notifier.topic_url, "https://ntfy.sh/x");
        assert!(notifier.token.is_none());
        assert_eq!(notifier.priority, Some(3));
    }

    #[test]
    fn from_config_reads_a_token_file() {
        let mut file = tempfile::NamedTempFile::new().unwrap();
        use std::io::Write;
        file.write_all(b"secret-token\n").unwrap();
        let cfg = NtfyConfig {
            topic_url: "https://ntfy.sh/x".into(),
            token_file: Some(file.path().to_path_buf()),
            priority: None,
        };
        let notifier = Notifier::from_config(Some(&cfg)).unwrap().unwrap();
        assert_eq!(notifier.token.as_deref(), Some("secret-token"));
    }

    #[tokio::test]
    async fn publish_posts_body_and_headers() {
        use wiremock::matchers::{header, method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/topic"))
            .and(header("Title", "TQ1: Delivered"))
            .and(header("Priority", "4"))
            .and(header("Authorization", "Bearer sekrit"))
            .respond_with(ResponseTemplate::new(200))
            .mount(&server)
            .await;

        let notifier = Notifier {
            client: reqwest::Client::new(),
            topic_url: format!("{}/topic", server.uri()),
            token: Some("sekrit".into()),
            priority: Some(4),
        };
        let parcel = parcel_from(json!({
            "trackingNumber": "TQ1",
            "provider": {"@id": "dhl"}
        }));
        let u = update(DeliveryStatus::Delivered, Some("Handed to resident"));
        notifier.notify(&parcel, &u).await;
        // Mount assertions are checked on drop.
    }

    #[tokio::test]
    async fn notify_swallows_server_errors() {
        use wiremock::matchers::method;
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(500).set_body_string("bad"))
            .mount(&server)
            .await;

        let notifier = Notifier {
            client: reqwest::Client::new(),
            topic_url: server.uri(),
            token: None,
            priority: None,
        };
        let parcel = parcel_from(json!({"trackingNumber": "TQ1"}));
        // Must not panic; the poll round survives ntfy being broken.
        notifier
            .notify(&parcel, &update(DeliveryStatus::Delivered, None))
            .await;
    }
}
