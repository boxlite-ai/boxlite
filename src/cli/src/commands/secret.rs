//! Organization credentials use the root REST API. Box requests carry names only.
use std::{
    collections::{BTreeMap, HashSet},
    io::{self, IsTerminal, Read},
    time::Duration,
};

use anyhow::{Context, Result, anyhow, bail, ensure};
use boxlite::{BoxOptions, BoxliteRuntime, CreateBoxOptions, LiteBox};
use clap::{Args, Subcommand};
use reqwest::{Client, RequestBuilder, Response, StatusCode, Url, header::HeaderName};
use serde::Deserialize;
use uuid::Uuid;

use crate::cli::GlobalFlags;

const UNSUPPORTED: &str =
    "secret_store_not_supported: select a hosted REST server with organization secrets";
const MAX_VALUE: usize = 65_536;

#[derive(Args, Debug)]
pub struct References {
    /// Bind a hosted organization secret by name (repeatable). Never supply a value here.
    #[arg(long = "secret", value_name = "NAME")]
    names: Vec<String>,
}

fn validate_name(name: &str) -> Result<()> {
    ensure!(
        (1..=64).contains(&name.chars().count())
            && !name.contains('=')
            && !name.chars().any(char::is_control),
        "supply a secret name of 1–64 characters, never NAME=VALUE"
    );
    Ok(())
}

impl References {
    pub fn validate(&self, global: &GlobalFlags) -> Result<()> {
        for name in &self.names {
            validate_name(name)?;
        }
        ensure!(self.names.is_empty() || global.targets_rest()?, UNSUPPORTED);
        Ok(())
    }

    pub async fn create(
        &self,
        rt: &BoxliteRuntime,
        options: BoxOptions,
        name: Option<String>,
    ) -> Result<LiteBox> {
        let mut request: CreateBoxOptions = options.into();
        for reference in &self.names {
            request.secrets.push_reference(reference);
        }
        rt.create(request, name).await.map_err(|error| {
            if !self.names.is_empty() {
                // Inline-only servers reject the named entry during deserialization.
                let message = error.to_string();
                if message.contains("unknown field `secret`")
                    || message.contains("unknown field `secrets`")
                    || message.contains("secret_store_not_supported")
                    || message.contains("secret name and value must be non-empty")
                {
                    return anyhow!(UNSUPPORTED);
                }
            }
            error.into()
        })
    }
}

#[derive(Args, Debug)]
pub struct SecretArgs {
    #[command(subcommand)]
    command: SecretCommand,
}

#[derive(Subcommand, Debug)]
enum SecretCommand {
    /// Store a credential from piped stdin or a named environment variable.
    Create(Create),
    /// List secret IDs and names across all pages.
    #[command(visible_alias = "list")]
    Ls,
    /// Delete an unused secret by its immutable ID.
    #[command(visible_alias = "delete")]
    Rm { id: String },
    /// Unavailable on the immutable store.
    Update { name: String },
    /// Unavailable on the immutable store.
    Disable { name: String },
}

#[derive(Args, Debug)]
struct Create {
    name: String,
    /// Read the value from this variable instead of piped stdin.
    #[arg(long, value_name = "VAR")]
    from_env: Option<String>,
    /// Trusted destination for HTTPS injection (repeatable).
    #[arg(long = "host", required = true, value_name = "HOST")]
    hosts: Vec<String>,
    /// Existing request header to replace, e.g. 'Authorization=Bearer {value}'.
    #[arg(long = "header", required = true, value_name = "NAME=TEMPLATE")]
    headers: Vec<String>,
    /// Dummy value visible to the guest.
    #[arg(long)]
    placeholder: Option<String>,
}

fn read_value(variable: Option<&str>) -> Result<String> {
    let value = if let Some(key) = variable {
        ensure!(
            !key.is_empty() && !key.contains('='),
            "--from-env expects a variable name"
        );
        std::env::var(key)
            .map_err(|_| anyhow!("secret environment variable is missing or not UTF-8"))?
    } else {
        let stdin = io::stdin();
        ensure!(
            !stdin.is_terminal(),
            "pipe the secret on stdin or use --from-env VAR"
        );
        let mut input = String::new();
        // Allow one CRLF after a maximum-size value and one byte to detect overflow.
        stdin
            .take((MAX_VALUE + 3) as u64)
            .read_to_string(&mut input)
            .map_err(|_| anyhow!("cannot read UTF-8 secret from stdin"))?;
        if input.ends_with('\n') {
            input.pop();
            if input.ends_with('\r') {
                input.pop();
            }
        }
        input
    };
    ensure!(
        (1..=MAX_VALUE).contains(&value.len())
            && !value.bytes().any(|b| b.is_ascii_control() && b != b'\t'),
        "secret must contain 1–65536 UTF-8 bytes without header control characters"
    );
    Ok(value)
}

impl Create {
    fn request(&self, request: RequestBuilder) -> Result<RequestBuilder> {
        validate_name(&self.name)?;
        let mut headers = BTreeMap::new();
        let mut seen = HashSet::new();
        for entry in &self.headers {
            let (key, template) = entry
                .split_once('=')
                .context("use --header NAME=TEMPLATE")?;
            let header = HeaderName::from_bytes(key.as_bytes()).context("invalid header name")?;
            ensure!(seen.insert(header), "duplicate secret header");
            let (before, after) = template
                .split_once("{value}")
                .context("header template requires {value}")?;
            ensure!(
                !before.contains(['{', '}']) && !after.contains(['{', '}']),
                "use exactly one {{value}} marker"
            );
            headers.insert(key, template);
        }
        let mut body =
            serde_json::json!({"name": self.name, "hosts": self.hosts, "headers": headers});
        if let Some(placeholder) = &self.placeholder {
            body["placeholder"] = placeholder.clone().into();
        }
        body["value"] = read_value(self.from_env.as_deref())?.into();
        Ok(request.json(&body))
    }
}

struct Store {
    http: Client,
    url: Url,
    token: String,
}

impl Store {
    async fn connect(global: &GlobalFlags) -> Result<Self> {
        let mut options = global.rest_options()?.context(UNSUPPORTED)?;
        let mut url = Url::parse(&options.url)?;
        let local = matches!(url.host_str(), Some("localhost" | "127.0.0.1" | "[::1]"));
        ensure!(
            (url.scheme() == "https" || (local && url.scheme() == "http"))
                && url.username().is_empty()
                && url.password().is_none()
                && url.query().is_none()
                && url.fragment().is_none(),
            "secret management requires HTTPS or loopback HTTP without URL credentials, query or fragment"
        );
        if let Some(mut profile) = global
            .selected_context
            .as_ref()
            .and_then(|s| s.profile.clone())
            && std::env::var("BOXLITE_API_KEY")
                .unwrap_or_default()
                .is_empty()
        {
            ensure!(
                Url::parse(&profile.url)?.origin() == url.origin(),
                "the selected endpoint differs from the credential's server"
            );
            use super::auth::oidc;
            if oidc::refresh::refresh_needed(&profile) {
                oidc::refresh::refresh(&mut profile, &oidc::discovery::http_client()?)
                    .await
                    .map_err(|_| anyhow!("credential refresh failed; run boxlite auth login"))?;
                global
                    .credential_store()
                    .save_named(&global.resolved_context(), &profile)?;
                options.credential = crate::credentials::into_rest_options(profile).credential;
            }
        }
        url.path_segments_mut()
            .map_err(|_| anyhow!("invalid REST URL"))?
            .pop_if_empty()
            .extend(["v1", "secrets"]);
        let http = Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never())
            .timeout(Duration::from_secs(30))
            .build()?;
        let Some(credential) = options.credential else {
            // A default `boxlite serve` has neither authentication nor a store.
            // Probe without sending a value, even when the requested action is a write.
            if local
                && http
                    .get(url.clone())
                    .send()
                    .await
                    .is_ok_and(|r| r.status() == StatusCode::NOT_FOUND)
            {
                bail!(UNSUPPORTED);
            }
            bail!("secret management requires authentication; run boxlite auth login");
        };
        let token = credential
            .get_token()
            .await
            .map_err(|_| anyhow!("failed to load secret store credential"))?
            .token;
        Ok(Self { http, url, token })
    }

    async fn send(&self, request: RequestBuilder, expected: StatusCode) -> Result<Response> {
        let response = request
            .bearer_auth(&self.token)
            .send()
            .await
            .map_err(|_| anyhow!("secret store request failed"))?;
        // Error bodies may reflect the submitted value. Report only known status meanings.
        match response.status() {
            status if status == expected => Ok(response),
            StatusCode::NOT_FOUND if expected == StatusCode::NO_CONTENT => {
                if response.content_length() == Some(0) {
                    bail!(UNSUPPORTED);
                }
                bail!("secret ID not found (HTTP 404)")
            }
            StatusCode::NOT_FOUND
            | StatusCode::METHOD_NOT_ALLOWED
            | StatusCode::NOT_IMPLEMENTED => bail!(UNSUPPORTED),
            StatusCode::CONFLICT if expected == StatusCode::NO_CONTENT => bail!(
                "a Box still references this secret (HTTP 409); stopped Boxes retain references"
            ),
            StatusCode::CONFLICT => bail!("secret name already exists (HTTP 409)"),
            StatusCode::FORBIDDEN => bail!("secret permission denied (HTTP 403)"),
            StatusCode::UNAUTHORIZED => bail!("secret authentication failed (HTTP 401)"),
            StatusCode::SERVICE_UNAVAILABLE => bail!("secret store unavailable (HTTP 503)"),
            status => bail!("secret store returned HTTP {}", status.as_u16()),
        }
    }

    async fn list(&self) -> Result<()> {
        let mut token = None;
        let mut seen = HashSet::new();
        loop {
            let mut request = self.http.get(self.url.clone());
            if let Some(cursor) = &token {
                request = request.query(&[("pageToken", cursor)]);
            }
            let page: Page = self
                .send(request, StatusCode::OK)
                .await?
                .json()
                .await
                .map_err(|_| anyhow!("invalid secret list response"))?;
            for item in page.secrets {
                // Stored names can contain '=' and controls. Keep one row per ID.
                println!(
                    "{}\t{}",
                    Uuid::parse_str(&item.id)?,
                    item.name.escape_debug()
                );
            }
            token = page.next_page_token.filter(|s| !s.is_empty());
            let Some(cursor) = &token else { return Ok(()) };
            ensure!(seen.insert(cursor.clone()), "repeated secret page token");
        }
    }
}

#[derive(Deserialize)]
struct Identity {
    id: String,
    name: String,
}

#[derive(Deserialize)]
struct Page {
    secrets: Vec<Identity>,
    next_page_token: Option<String>,
}

pub async fn execute(args: SecretArgs, global: &GlobalFlags) -> Result<()> {
    match args.command {
        SecretCommand::Update { .. } | SecretCommand::Disable { .. } => {
            bail!("organization secrets are immutable; update and disable are unsupported")
        }
        SecretCommand::Ls => Store::connect(global).await?.list().await?,
        SecretCommand::Create(args) => {
            let store = Store::connect(global).await?;
            let request = args.request(store.http.post(store.url.clone()))?;
            let identity: Identity = store
                .send(request, StatusCode::CREATED)
                .await?
                .json()
                .await
                .map_err(|_| anyhow!("invalid secret create response"))?;
            ensure!(
                identity.name == args.name,
                "unexpected secret name in response"
            );
            println!("{}", Uuid::parse_str(&identity.id)?);
        }
        SecretCommand::Rm { id } => {
            let id = Uuid::parse_str(&id)
                .map_err(|_| anyhow!("use a secret UUID from boxlite secret ls"))?;
            let store = Store::connect(global).await?;
            let request = store.http.delete(format!("{}/{id}", store.url));
            store.send(request, StatusCode::NO_CONTENT).await?;
            println!("{id}");
        }
    }
    Ok(())
}
