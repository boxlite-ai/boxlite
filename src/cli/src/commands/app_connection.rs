//! Pass the selected API key or OIDC access token to the bundled App engine.
//! The native credential store owns refresh tokens and their rotation.

use std::{ffi::OsString, process::Command};

use anyhow::{Result, bail};
use boxlite::BoxliteRuntime;
use serde_json::{Value, json};
use url::Url;

use crate::{
    cli::GlobalFlags,
    commands::auth::oidc,
    credentials::{AuthMethod, EMBEDDED_CONTEXT},
};

const CONNECTION: &str = "BOXLITE_APP_PLATFORM_CONNECTION";

/// App-local commands and organization-key login/logout do not need a platform session.
/// Global App selectors can appear between levels of the Commander tree.
pub(crate) fn uses_platform(argv: &[OsString]) -> bool {
    let mut words = Vec::new();
    let mut args = argv.iter().filter_map(|arg| arg.to_str());
    while let Some(arg) = args.next() {
        match arg {
            "--env" | "--app" => {
                args.next();
            }
            "--json" | "--yes" | "-y" => {}
            arg if arg.starts_with("--env=") || arg.starts_with("--app=") => {}
            _ => words.push(arg),
        }
    }
    match words.as_slice() {
        []
        | [
            "help" | "-h" | "--help" | "-V" | "--version" | "docs" | "login" | "logout",
            ..,
        ] => false,
        // A value-taking option may consume the literal string `--help`.
        [path @ .., "--help" | "-h"] if path.iter().all(|s| !s.starts_with('-')) => false,
        ["check", rest @ ..]
        | ["vars", "set" | "unset" | "import", rest @ ..]
        | ["secrets", "ref", rest @ ..] => rest.contains(&"--online"),
        ["db", "migration", "new", ..] => false,
        _ => true,
    }
}

pub async fn configure(
    command: &mut Command,
    global: &GlobalFlags,
    argv: &[OsString],
) -> Result<()> {
    command.env_remove(CONNECTION);
    if uses_platform(argv) {
        let value = match connection(global).await {
            Ok(Some(value)) => value,
            Ok(None) => return Ok(()),
            Err(error) => json!({"error": format!("{error:#}")}),
        };
        command.env(CONNECTION, serde_json::to_string(&value)?);
    }
    Ok(())
}

async fn connection(global: &GlobalFlags) -> Result<Option<Value>> {
    let selected = global.selected_context.as_ref();
    let profile = selected.and_then(|c| c.profile.clone());
    if selected.is_some_and(|c| c.name == EMBEDDED_CONTEXT) && profile.is_none() {
        bail!("the embedded context has no Cloud Apps endpoint");
    }
    let key = std::env::var("BOXLITE_API_KEY")
        .ok()
        .filter(|s| !s.is_empty());
    let Some(mut options) = global.resolve_rest_options(profile.clone(), key.clone()) else {
        if global.path_prefix.is_some() {
            bail!("select a platform URL or log in to a platform context to use --path-prefix");
        }
        // Unconfigured default context uses existing App project links and logins.
        return Ok(None);
    };
    let oidc = key.is_none()
        && profile
            .as_ref()
            .is_some_and(|p| p.auth_method == AuthMethod::Oidc);
    if key.is_none()
        && let Some(stored) = &profile
        && Url::parse(&stored.url)?.origin() != Url::parse(&options.url)?.origin()
    {
        bail!("the selected server differs from the stored credential's server");
    }
    if oidc
        && let Some(mut stored) = profile
        && oidc::refresh::refresh_needed(&stored)
    {
        oidc::refresh::refresh(&mut stored, &oidc::discovery::http_client()?).await?;
        global
            .credential_store()
            .save_named(&global.resolved_context(), &stored)?;
        options.credential = crate::credentials::into_rest_options(stored).credential;
    }
    let token = match &options.credential {
        Some(credential) => Some(credential.get_token().await?.token),
        None => None,
    };
    let base = options.url.trim_end_matches('/').to_owned();
    let mut organization = options.path_prefix.clone().filter(|s| !s.is_empty());
    if organization.is_none() && global.path_prefix.is_none() && token.is_some() {
        organization = BoxliteRuntime::rest(options)?
            .auth()?
            .whoami()
            .await?
            .path_prefix;
    }
    Ok(Some(
        json!({ "base": base, "organization": organization, "token": token, "oidc": oidc }),
    ))
}
