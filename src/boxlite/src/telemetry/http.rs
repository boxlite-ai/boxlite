use std::time::Duration;

use reqwest::{Client, StatusCode, header};
use serde::Deserialize;

use super::queue::Outcome;

pub const ENDPOINT: &str = "https://opensource.telemetry.boxlite.ai/v1/events";

#[derive(Deserialize)]
struct Receipt {
    accepted: u64,
    duplicate: u64,
    filtered: u64,
}

fn receipt(body: &[u8], count: usize) -> Outcome {
    if let Ok(Receipt {
        accepted,
        duplicate,
        filtered,
    }) = serde_json::from_slice(body)
        && accepted
            .checked_add(duplicate)
            .and_then(|n| n.checked_add(filtered))
            == Some(count as u64)
    {
        Outcome::Accepted
    } else {
        Outcome::Retry(None)
    }
}

pub(super) fn client_builder() -> reqwest::ClientBuilder {
    Client::builder()
        .https_only(true)
        .timeout(Duration::from_secs(3))
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never())
}

pub(super) async fn post(client: Client, body: Vec<u8>, count: usize) -> Outcome {
    let Ok(mut response) = client
        .post(ENDPOINT)
        .header(header::CONTENT_TYPE, "application/json")
        .body(body)
        .send()
        .await
    else {
        return Outcome::Retry(None);
    };
    match response.status() {
        StatusCode::ACCEPTED => {
            // The v1 receipt has three counters. Bound even a chunked error page.
            let mut body = Vec::new();
            loop {
                match response.chunk().await {
                    Ok(Some(chunk)) if body.len() + chunk.len() <= 1024 => {
                        body.extend_from_slice(&chunk)
                    }
                    Ok(None) => return receipt(&body, count),
                    _ => return Outcome::Retry(None),
                }
            }
        }
        StatusCode::PAYLOAD_TOO_LARGE => Outcome::Split,
        StatusCode::TOO_MANY_REQUESTS | StatusCode::SERVICE_UNAVAILABLE => {
            let seconds = response
                .headers()
                .get(header::RETRY_AFTER)
                .and_then(|v| v.to_str().ok())
                .and_then(|s| s.parse().ok());
            Outcome::Retry(seconds)
        }
        status if status.is_redirection() || status.is_client_error() => {
            tracing::debug!(status = status.as_u16(), count, "Telemetry batch rejected");
            Outcome::Discard
        }
        _ => Outcome::Retry(None),
    }
}
