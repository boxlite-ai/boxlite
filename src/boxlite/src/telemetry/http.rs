use reqwest::Client;
use std::time::Duration;
pub const ENDPOINT: &str = "https://telemetry.boxlite.ai/v1/sdk-usage";

pub(super) fn client_builder() -> reqwest::ClientBuilder {
    Client::builder()
        .timeout(Duration::from_secs(3))
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never())
}
