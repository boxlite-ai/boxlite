use crate::{Commerce, invalid};
use cp_common::{error::Error, telemetry::Stage};
use reqwest::Method;
use serde_json::Value;

impl Commerce {
    /// Read the existing internal referral endpoint. A 404 is the only remote miss.
    pub async fn referral_organization(&self, raw: &str) -> Result<Option<uuid::Uuid>, Error> {
        let code = raw.trim().to_ascii_uppercase();
        if code.len() != 10
            || !code
                .bytes()
                .all(|b| b"ABCDEFGHJKLMNPQRSTUVWXYZ23456789".contains(&b))
        {
            return Ok(None);
        }
        let response = self
            .internal
            .send(
                Method::GET,
                &["internal", "organization"],
                &[("referral-code", &code)],
                None,
                Stage::Http,
            )
            .await;
        match response {
            Ok(reply) => {
                let data: Value = reply.json().await?;
                let id = data["organizationId"].as_str().ok_or_else(invalid)?;
                Ok(Some(uuid::Uuid::parse_str(id).map_err(|_| invalid())?))
            }
            Err(e)
                if std::error::Error::source(&e)
                    .and_then(|s| s.downcast_ref::<reqwest::Error>())
                    .and_then(|r| r.status())
                    == Some(reqwest::StatusCode::NOT_FOUND) =>
            {
                Ok(None)
            }
            Err(e) => Err(e),
        }
    }
}
