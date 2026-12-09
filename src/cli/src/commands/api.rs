//! Issue an authenticated management request within the selected organization.
use super::app::{Api, send};
use crate::cli::GlobalFlags;
use anyhow::{Context as _, Result, ensure};
use clap::Args;
use reqwest::Method;
use std::{
    io::{Read, Write},
    path::PathBuf,
};

#[derive(Debug, Args)]
pub struct ApiArgs {
    /// HTTP method, such as GET or POST.
    method: Method,
    /// Organization-relative path, for example /apps/shop/envs/main/db/snapshots.
    path: String,
    /// Read the request body from a file or from stdin (-).
    #[arg(long, short = 'i')]
    input: Option<PathBuf>,
    /// Additional request header, for example 'Idempotency-Key: deploy-42'.
    #[arg(short = 'H', long, value_name = "NAME: VALUE")]
    header: Vec<String>,
    /// Media type for --input.
    #[arg(long, default_value = "application/json")]
    content_type: String,
    /// Requested response media type.
    #[arg(long, default_value = "application/json")]
    accept: String,
}

pub async fn execute(args: ApiArgs, global: &GlobalFlags) -> Result<()> {
    let (path, query) = args
        .path
        .split_once('?')
        .map_or((args.path.as_str(), None), |(p, q)| (p, Some(q)));
    ensure!(
        path.starts_with('/') && !path.starts_with("//") && !args.path.contains('#'),
        "supply an organization-relative path starting with /"
    );
    let decoded = path[1..]
        .split('/')
        .map(|part| percent_encoding::percent_decode_str(part).decode_utf8())
        .collect::<Result<Vec<_>, _>>()?;
    let parts: Vec<_> = decoded.iter().map(|s| s.as_ref()).collect();
    ensure!(
        parts.iter().all(|p| !p.contains(['/', '\\'])),
        "invalid path segment"
    );
    let api = Api::connect(global, None).await?;
    let mut req = api
        .request(args.method, &parts)?
        .header("accept", args.accept);
    for entry in args.header {
        let (name, value) = entry
            .split_once(':')
            .context("supply a header as 'Name: value'")?;
        let name = reqwest::header::HeaderName::from_bytes(name.trim().as_bytes())?;
        ensure!(
            name != reqwest::header::AUTHORIZATION && name != reqwest::header::HOST,
            "host and authorization are selected by the platform context"
        );
        req = req.header(name, value.trim());
    }
    if let Some(q) = query {
        let values = url::form_urlencoded::parse(q.as_bytes()).collect::<Vec<_>>();
        req = req.query(&values);
    }
    if let Some(path) = args.input {
        req = req.header("content-type", args.content_type);
        if path.as_os_str() == "-" {
            let mut data = Vec::new();
            std::io::stdin().read_to_end(&mut data)?;
            req = req.body(data);
        } else {
            let file = tokio::fs::File::open(&path)
                .await
                .with_context(|| format!("reading {}", path.display()))?;
            req = req
                .header("content-length", file.metadata().await?.len())
                .body(reqwest::Body::from(file));
        }
    }
    let mut result = send(req).await?;
    let mut out = std::io::stdout().lock();
    while let Some(chunk) = result.chunk().await? {
        out.write_all(&chunk)?;
        out.flush()?;
    }
    Ok(())
}
