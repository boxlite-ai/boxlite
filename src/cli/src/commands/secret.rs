//! Organization secrets use the runtime's hosted store. Box creation only sends names.

use std::collections::BTreeMap;
use std::io::{self, IsTerminal, Read, Write};

use anyhow::{Context, Result, bail, ensure};
use boxlite::{BoxOptions, BoxliteRuntime, CreateBoxOptions, Secret};
use clap::{Args, Subcommand};
use url::Url;

use crate::cli::GlobalFlags;

#[derive(Subcommand, Debug)]
pub enum SecretCommand {
    /// Save a secret from piped stdin or a named environment variable and print its UUID.
    Create(CreateArgs),
    /// List UUIDs and names without values.
    #[command(visible_alias = "list")]
    Ls {
        /// Include hosts, header templates and the guest placeholder in a JSON array.
        #[arg(long, value_parser = ["json"])]
        format: Option<String>,
    },
    /// Remove an unused secret by UUID. Stopped Boxes retain their bindings.
    #[command(visible_alias = "delete")]
    Rm { id: String },
}

#[derive(Args, Debug)]
pub struct CreateArgs {
    /// Secret name in this organization. Names like api-key and API_KEY share one key.
    name: String,
    /// Read the value from this environment variable instead of stdin.
    #[arg(long, value_name = "VAR")]
    from_env: Option<String>,
    /// Trusted HTTPS hostname, e.g. api.example.org or *.example.org. Repeat for more hosts.
    #[arg(long = "host", required = true, value_name = "HOST")]
    hosts: Vec<String>,
    /// Header template with one literal {value}. The guest must send this header.
    /// Repeat for multiple headers.
    #[arg(long = "header", required = true, value_name = "NAME=TEMPLATE")]
    headers: Vec<String>,
    /// Dummy credential visible to the guest.
    #[arg(long)]
    placeholder: Option<String>,
}

fn hosted_runtime(global: &GlobalFlags) -> Result<BoxliteRuntime> {
    let profile = global
        .selected_context
        .as_ref()
        .and_then(|ctx| ctx.profile.as_ref());
    let key = std::env::var("BOXLITE_API_KEY")
        .ok()
        .filter(|s| !s.is_empty());
    let stored_credential = key.is_none();
    let options = global.resolve_rest_options(profile.cloned(), key).context(
        "secret_store_not_supported: select a hosted context to use organization secrets",
    )?;
    if stored_credential
        && let Some(profile) = profile
        && Url::parse(&profile.url)?.origin() != Url::parse(&options.url)?.origin()
    {
        bail!("the selected endpoint differs from the credential's server");
    }
    Ok(BoxliteRuntime::rest(options)?)
}

// Check after parsing so a rejected NAME=VALUE never appears in a Clap diagnostic.
fn check_name(name: &str) -> Result<()> {
    ensure!(
        !name.contains('='),
        "supply only a secret name. Use boxlite secret create with piped stdin or --from-env VAR"
    );
    ensure!(
        (1..=64).contains(&name.chars().count()),
        "expected a secret name of 1–64 characters"
    );
    Ok(())
}

fn read_value(from_env: Option<&str>) -> Result<String> {
    if let Some(var) = from_env {
        ensure!(!var.contains('='), "--from-env expects a variable name");
        return std::env::var(var).map_err(|_| {
            anyhow::anyhow!("secret environment variable is missing or invalid UTF-8")
        });
    }
    let stdin = io::stdin();
    ensure!(
        !stdin.is_terminal(),
        "pipe a secret on stdin or use --from-env VAR"
    );
    let mut input = String::new();
    // Allow one CRLF and one overflow byte so the SDK rejects oversized input.
    stdin.take(65_536 + 2 + 1).read_to_string(&mut input)?;
    if input.ends_with('\n') {
        input.pop();
        if input.ends_with('\r') {
            input.pop();
        }
    }
    Ok(input)
}

impl CreateArgs {
    fn into_secret(self) -> Result<Secret> {
        check_name(&self.name)?;
        let mut headers = BTreeMap::new();
        for pair in self.headers {
            let (key, template) = pair
                .split_once('=')
                .context("--header expects NAME=TEMPLATE")?;
            ensure!(
                headers
                    .insert(key.to_owned(), template.to_owned())
                    .is_none(),
                "duplicate --header name"
            );
        }
        Ok(Secret {
            placeholder: self
                .placeholder
                .unwrap_or_else(|| format!("<BOXLITE_SECRET:{}>", self.name)),
            name: self.name,
            hosts: self.hosts,
            headers: Some(headers),
            value: read_value(self.from_env.as_deref())?,
        })
    }
}

fn write_uuid(id: &str) -> io::Result<()> {
    let mut out = io::stdout().lock();
    writeln!(out, "{id}")?;
    out.flush()
}

pub async fn execute(command: SecretCommand, global: &GlobalFlags) -> Result<()> {
    let secrets = hosted_runtime(global)?.secrets()?;
    match command {
        SecretCommand::Create(args) => {
            let saved = secrets.create(&args.into_secret()?).await?;
            write_uuid(&saved.id).context("secret created but could not write its UUID")?;
        }
        SecretCommand::Ls { format } => {
            let metadata = secrets.list().await?;
            let mut out = io::stdout().lock();
            if format.is_some() {
                serde_json::to_writer(&mut out, &metadata)?;
                writeln!(out)?;
            } else {
                for secret in metadata {
                    writeln!(out, "{}\t{}", secret.id, secret.name.escape_debug())?;
                }
            }
        }
        SecretCommand::Rm { id } => {
            secrets.remove(&id).await?;
            write_uuid(&id).context("secret removed but could not write its UUID")?;
        }
    }
    Ok(())
}

#[derive(Args, Debug)]
pub struct Bindings {
    /// Bind a hosted organization secret by name. Repeat before the image to bind more.
    /// With networking enabled, matching hosts can receive HTTPS traffic on port 443
    /// outside --allow-net. With a nonempty allowlist, private, loopback and CGNAT
    /// addresses still need an IP or CIDR rule.
    #[arg(long = "secret", value_name = "NAME")]
    names: Vec<String>,
}

impl Bindings {
    pub fn runtime(&self, global: &GlobalFlags) -> Result<BoxliteRuntime> {
        if self.names.is_empty() {
            return global.create_runtime();
        }
        for name in &self.names {
            check_name(name)?;
        }
        let runtime = hosted_runtime(global)?;
        // Check the target locally. Binding a name does not require list permission.
        runtime.secrets()?;
        Ok(runtime)
    }

    pub fn bind(&self, options: BoxOptions) -> CreateBoxOptions {
        let mut options: CreateBoxOptions = options.into();
        for name in &self.names {
            options.secrets.push_reference(name);
        }
        options
    }
}
