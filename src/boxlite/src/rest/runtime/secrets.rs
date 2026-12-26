use std::collections::HashSet;
use std::time::Duration;

use reqwest::{Method, RequestBuilder, StatusCode};
use serde::Deserialize;

use super::RestRuntime;
use crate::rest::client::read_bounded_body;
use crate::rest::error::map_plain_reply;
use crate::runtime::secrets::{SecretBackend, is_secret_id};
use crate::{BoxliteError, BoxliteResult, Secret, SecretIdentity, SecretMetadata};

#[derive(Deserialize)]
struct Page {
    secrets: Vec<SecretMetadata>,
    next_page_token: Option<String>,
}

const UNCONFIRMED_CREATE: &str =
    "could not confirm secret creation. Check the organization's secret list before retrying";

fn invalid_reply(expected: StatusCode) -> BoxliteError {
    let message = if expected == StatusCode::CREATED {
        UNCONFIRMED_CREATE
    } else {
        "invalid secret store response"
    };
    BoxliteError::Internal(message.into())
}

// Both an error and a malformed success can echo the submitted credential.
// Keep server text, response headers and request URLs out of diagnostics.
async fn send(builder: RequestBuilder, expected: StatusCode) -> BoxliteResult<Vec<u8>> {
    // A request that failed to build cannot have reached the store.
    let (client, request) = builder.build_split();
    let request =
        request.map_err(|_| BoxliteError::Config("failed to build secret store request".into()))?;
    let mut response = client.execute(request).await.map_err(|_| {
        let message = match expected {
            StatusCode::CREATED => UNCONFIRMED_CREATE,
            StatusCode::NO_CONTENT => "could not confirm secret removal. Retry with the same UUID",
            _ => "secret store request failed",
        };
        BoxliteError::Network(message.into())
    })?;
    let status = response.status();
    if status == expected {
        if status == StatusCode::NO_CONTENT {
            return Ok(Vec::new());
        }
        return read_bounded_body(&mut response, "secret")
            .await
            .map_err(|err| match err {
                BoxliteError::ResourceExhausted(_) => err,
                _ => invalid_reply(expected),
            });
    }
    Err(match (status, expected) {
        (StatusCode::CONFLICT, StatusCode::CREATED) => {
            BoxliteError::AlreadyExists(
                "secret name already exists after normalization (HTTP 409). Names such as api-key and API_KEY are equivalent".into(),
            )
        }
        (StatusCode::CONFLICT, StatusCode::NO_CONTENT) => BoxliteError::InvalidState(
            "a Box still references this secret (HTTP 409). Wait for destruction of all referencing Boxes, including stopped Boxes, then retry with the same UUID".into(),
        ),
        (StatusCode::NOT_FOUND, StatusCode::NO_CONTENT) => {
            BoxliteError::NotFound("secret ID not found (HTTP 404)".into())
        }
        (
            StatusCode::NOT_FOUND | StatusCode::METHOD_NOT_ALLOWED | StatusCode::NOT_IMPLEMENTED,
            _,
        ) => BoxliteError::Unsupported(
            "secret_store_not_supported: select a hosted secret store".into(),
        ),
        (StatusCode::SERVICE_UNAVAILABLE, _) => {
            BoxliteError::Portal("secret store unavailable (HTTP 503)".into())
        }
        _ => map_plain_reply(
            status,
            &format!("secret store returned HTTP {}", status.as_u16()),
        ),
    })
}

#[async_trait::async_trait]
impl SecretBackend for RestRuntime {
    fn check_secret_store(&self) -> BoxliteResult<()> {
        self.client.check_secret_store()
    }

    async fn create_secret(&self, secret: &Secret) -> BoxliteResult<SecretIdentity> {
        let request = self.client.secret_request(Method::POST, "/secrets").await?;
        let body = send(request.json(secret), StatusCode::CREATED).await?;
        let identity: SecretIdentity =
            serde_json::from_slice(&body).map_err(|_| invalid_reply(StatusCode::CREATED))?;
        if !is_secret_id(&identity.id) || identity.name != secret.name {
            return Err(invalid_reply(StatusCode::CREATED));
        }
        Ok(identity)
    }

    async fn list_secrets(&self) -> BoxliteResult<Vec<SecretMetadata>> {
        tokio::time::timeout(Duration::from_secs(300), self.collect_secrets())
            .await
            .map_err(|_| BoxliteError::Network("listing organization secrets timed out".into()))?
    }

    async fn remove_secret(&self, id: &str) -> BoxliteResult<()> {
        let request = self
            .client
            .secret_request(Method::DELETE, &format!("/secrets/{id}"))
            .await?;
        send(request, StatusCode::NO_CONTENT).await?;
        Ok(())
    }
}

impl RestRuntime {
    async fn collect_secrets(&self) -> BoxliteResult<Vec<SecretMetadata>> {
        // A faulty peer can rotate through fresh cursors forever. Bound both the
        // number of requests and the aggregate JSON retained as metadata.
        let mut remaining = 64 * 1024 * 1024usize;
        let mut seen = HashSet::new();
        let mut secrets = Vec::new();
        let mut token = None::<String>;
        for _ in 0..1_000 {
            let mut request = self.client.secret_request(Method::GET, "/secrets").await?;
            if let Some(cursor) = &token {
                request = request.query(&[("pageToken", cursor)]);
            }
            let body = send(request, StatusCode::OK).await?;
            remaining = remaining.checked_sub(body.len()).ok_or_else(|| {
                BoxliteError::ResourceExhausted("secret list exceeds 64 MiB".into())
            })?;
            let page: Page =
                serde_json::from_slice(&body).map_err(|_| invalid_reply(StatusCode::OK))?;
            if page.secrets.iter().any(|item| !is_secret_id(&item.id)) {
                return Err(invalid_reply(StatusCode::OK));
            }
            secrets.extend(page.secrets);
            let Some(next) = page.next_page_token.filter(|s| !s.is_empty()) else {
                return Ok(secrets);
            };
            if next.chars().count() > 2048 || !seen.insert(next.clone()) {
                return Err(BoxliteError::Internal(
                    "invalid or repeated secret page token".into(),
                ));
            }
            token = Some(next);
        }
        Err(BoxliteError::ResourceExhausted(
            "secret list exceeds 1000 pages".into(),
        ))
    }
}
