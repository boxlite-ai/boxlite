//! Connect a subscription to the signed-in user's hosted account.

#[cfg(test)]
mod tests;

use crate::{cli::GlobalFlags, commands::app::Api};
use anyhow::{Context, Result, anyhow, ensure};
use clap::Args;
use reqwest::{Method, Response};
use serde_json::{Value, json};
use std::io::{self, IsTerminal, Read};
use std::time::Duration;
use uuid::Uuid;

#[derive(Args, Debug)]
pub struct ClaudeAuth {
    /// Name shown in Agent accounts.
    #[arg(long)]
    label: String,
    /// Share this plan with the selected organization. Requires ownership.
    #[arg(long)]
    org: bool,
    /// Replace this connection instead of adding one.
    #[arg(long)]
    id: Option<Uuid>,
    /// Let existing Boxes and their members spend the replacement subscription's quota. Requires --id.
    #[arg(long, requires = "id")]
    keep_chats: bool,
    /// Show the Claude sign-in link without opening a browser.
    #[arg(long)]
    no_browser: bool,
}

impl ClaudeAuth {
    pub(super) async fn connect(self, global: &GlobalFlags) -> Result<()> {
        let label = self.label.trim();
        ensure!(
            (1..=80).contains(&label.encode_utf16().count())
                && !label.chars().any(char::is_control),
            "choose a Claude account name of 1–80 characters"
        );
        let api = Api::connect(global, None).await?;
        ensure!(
            api.oidc,
            "use boxlite auth login with a browser to connect Claude"
        );
        ensure!(
            api.base.scheme() == "https"
                || matches!(
                    api.base.host_str(),
                    Some("localhost" | "127.0.0.1" | "[::1]")
                ),
            "Claude sign-in requires an HTTPS API endpoint"
        );
        let scope = if self.org { "organization" } else { "personal" };
        let mut body = json!({ "scope": scope, "label": label });
        if let Some(id) = self.id {
            body["id"] = id.to_string().into();
        }
        if self.keep_chats {
            body["keep_chats"] = true.into();
        }

        // The open response holds the sign-in process until the code is claimed.
        let mut stream;
        if io::stdin().is_terminal() {
            stream = post(&api, "connect", &body, Duration::from_secs(300)).await?;
            let (attempt, url) = read_attempt(&mut stream).await?;
            if self.no_browser || webbrowser::open(&url).is_err() {
                eprintln!("Open {url}");
            }
            let code = rpassword::prompt_password("Paste the code from Claude: ")?;
            ensure!(
                !code.is_empty()
                    && code.len() <= 4096
                    && code.bytes().all(|b| b.is_ascii_graphic()),
                "enter a valid Claude sign-in code"
            );
            body["attempt_id"] = attempt.to_string().into();
            body["code"] = code.into();
        } else {
            body["token"] = read_token(io::stdin().lock())?.into();
        }

        let response = post(&api, "complete", &body, Duration::from_secs(60)).await?;
        let account = response.json::<Value>().await.map_err(|_| invalid())?;
        super::print(&json!({ "id": read_id(&account)?.to_string() }))
    }
}

fn read_token(reader: impl Read) -> Result<String> {
    let mut input = String::new();
    // Permit the API limit, a final CRLF and one byte for overflow detection.
    reader.take(4099).read_to_string(&mut input)?;
    let token = input.trim_end_matches(['\r', '\n']);
    ensure!(
        matches!(&input[token.len()..], "" | "\n" | "\r\n")
            && token.len() <= 4096
            && regex::Regex::new(r"^sk-ant-oat[0-9]+-[a-zA-Z0-9_-]+$")?.is_match(token),
        "pipe only the setup token from claude setup-token on stdin"
    );
    input.truncate(token.len());
    Ok(input)
}

// Do not propagate server error bodies: a gateway might echo the submitted credential.
async fn post(api: &Api, operation: &str, body: &Value, timeout: Duration) -> Result<Response> {
    let response = api
        .request(Method::POST, &["agent-accounts", "claude-plan", operation])?
        .json(body)
        .timeout(timeout)
        .send()
        .await
        .map_err(|_| anyhow!("could not reach BoxLite for Claude sign-in"))?;
    ensure!(
        response.status().is_success(),
        "Claude sign-in failed (HTTP {})",
        response.status().as_u16()
    );
    Ok(response)
}

fn invalid() -> anyhow::Error {
    anyhow!("invalid Claude sign-in response")
}

fn read_id(value: &Value) -> Result<Uuid> {
    Uuid::parse_str(value["id"].as_str().ok_or_else(invalid)?).map_err(|_| invalid())
}

async fn read_attempt(stream: &mut Response) -> Result<(Uuid, String)> {
    let mut line = Vec::new();
    loop {
        let bytes = stream
            .chunk()
            .await
            .map_err(|_| invalid())?
            .context("Claude sign-in ended before a link was ready")?;
        ensure!(
            line.len() + bytes.len() <= 4096,
            "Claude sign-in response too large"
        );
        line.extend_from_slice(&bytes);
        if let Some(end) = line.iter().position(|b| *b == b'\n') {
            let value: Value = serde_json::from_slice(&line[..end]).map_err(|_| invalid())?;
            let url = value["url"].as_str().ok_or_else(invalid)?;
            let challenge = url
                .strip_prefix("https://claude.ai/oauth/authorize?")
                .ok_or_else(invalid)?;
            // Hosted APIs can request a setup token (44) or a renewable sign-in (45).
            ensure!(
                matches!(challenge.len(), 44 | 45)
                    && challenge
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_')),
                "invalid Claude sign-in link"
            );
            return Ok((read_id(&value)?, url.to_owned()));
        }
    }
}
