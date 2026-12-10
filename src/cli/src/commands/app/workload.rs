//! Request the published App as an organization or a short-lived test user.
use super::{Api, Context, detailed_failure, failure, send};
use anyhow::{Context as _, Result, ensure};
use clap::{Args, ValueEnum};
use reqwest::{
    Client, Method,
    header::{self, HeaderMap, HeaderName, HeaderValue},
};
use secrecy::ExposeSecret;
use serde_json::{Value, json};
use std::{
    fs,
    io::{self, IsTerminal},
    path::Path,
    time::{Duration, Instant},
};
use url::Url;

mod cache;
#[cfg(test)]
mod tests;

#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum Role {
    Owner,
    User,
}
impl Role {
    fn as_str(self) -> &'static str {
        match self {
            Self::Owner => "owner",
            Self::User => "user",
        }
    }
}
#[derive(Debug, Default, Args)]
pub struct Open {
    /// Print the single-use URL instead of launching a browser.
    #[arg(long)]
    print_url: bool,
    /// Sign in as this test user.
    #[arg(long = "as")]
    email: Option<String>,
    /// Select the test user's App role.
    #[arg(long, value_enum, requires = "email")]
    role: Option<Role>,
    /// Land on this App path.
    #[arg(long)]
    path: Option<String>,
}
impl Open {
    pub(super) fn requested(&self) -> bool {
        self.print_url || self.email.is_some() || self.path.is_some()
    }
}
#[derive(Debug, Args)]
pub struct Request {
    /// Path inside the selected App, such as /healthz.
    path: String,
    /// HTTP method (defaults to GET, or POST when data is supplied).
    #[arg(short = 'X', long = "request")]
    method: Option<String>,
    /// Request body, or @file to read it from disk.
    #[arg(short = 'd', long)]
    data: Option<String>,
    /// Additional HTTP header, repeat once per header.
    #[arg(short = 'H', long, value_name = "NAME: VALUE")]
    header: Vec<String>,
    /// Sign in as this test user for the request.
    #[arg(long = "as")]
    email: Option<String>,
    /// Select the test user's App role.
    #[arg(long, value_enum, requires = "email")]
    role: Option<Role>,
    /// Exit with an error for HTTP 400 or higher.
    #[arg(long)]
    fail: bool,
    /// Require one of these comma-separated response status codes.
    #[arg(long,value_delimiter=',',value_parser=clap::value_parser!(u16).range(100..=599))]
    expect: Vec<u16>,
    /// Print just the response body. JSON output parses a JSON body.
    #[arg(long)]
    body: bool,
    /// Include Set-Cookie values in the output.
    #[arg(long)]
    raw_headers: bool,
}

fn target(base: &str, path: &str) -> Result<Url> {
    let mut base = Url::parse(base).context("invalid environment URL")?;
    ensure!(
        matches!(base.scheme(), "https" | "http") && base.has_host(),
        "invalid environment URL"
    );
    if !base.path().ends_with('/') {
        base.path_segments_mut()
            .map_err(|_| anyhow::anyhow!("invalid App URL"))?
            .push("");
    }
    let url = match Url::parse(path) {
        Ok(url) => url,
        Err(url::ParseError::RelativeUrlWithoutBase) => base.join(path.trim_start_matches('/'))?,
        Err(e) => return Err(e.into()),
    };
    ensure!(
        url.origin() == base.origin()
            && url.path().starts_with(base.path())
            && url.username().is_empty()
            && url.password().is_none(),
        "request a path inside the selected App at {}",
        base
    );
    Ok(url)
}
async fn ticket(ctx: &Context<'_>, api: &Api, body: &Value) -> Result<Value> {
    let request = api.create_open_ticket(ctx.app()?, &ctx.env)?.json(body);
    Ok(send(request).await?.json().await?)
}
pub(super) async fn open(ctx: &Context<'_>, options: Open) -> Result<()> {
    let mut body = json!({});
    if let Some(path) = &options.path {
        body["next"] = json!(path);
    }
    if let Some(email) = &options.email {
        body["as"] = json!(email);
    }
    if let Some(role) = options.role {
        body["role"] = json!(role.as_str());
    }
    let link = ticket(ctx, ctx.api().await?, &body).await?;
    let raw = link["url"]
        .as_str()
        .context("the platform returned no one-time URL")?;
    let url = Url::parse(raw)?;
    ensure!(
        matches!(url.scheme(), "https" | "http") && url.has_host(),
        "the platform returned an invalid App URL"
    );
    let launch = !options.print_url && !ctx.json && io::stdout().is_terminal();
    if launch {
        webbrowser::open(url.as_str()).context("open App URL in the system browser")?;
    }
    if ctx.json {
        let identity = options
            .email
            .map(|email| json!({"email":email,"role":options.role.unwrap_or(Role::User).as_str()}));
        ctx.print(&json!({"url":raw,"expires_at":link["expires_at"],"opened":launch,"as":identity}))
    } else {
        println!(
            "{}",
            if launch {
                format!("opened {raw}")
            } else {
                raw.to_owned()
            }
        );
        Ok(())
    }
}
fn headers(values: &[String]) -> Result<HeaderMap> {
    let mut headers = HeaderMap::new();
    headers.insert(header::ACCEPT, HeaderValue::from_static("*/*"));
    for field in values {
        let (name, value) = field
            .split_once(':')
            .context("specify headers as Name: value")?;
        let name = HeaderName::try_from(name.trim())?;
        ensure!(
            name != header::AUTHORIZATION && name != header::HOST,
            "the CLI manages the App authority and authorization"
        );
        headers.insert(name, HeaderValue::try_from(value.trim())?);
    }
    Ok(headers)
}
fn add_cookie(headers: &mut HeaderMap, cookie: &str) -> Result<()> {
    let cookies = if let Some(current) = headers.get(header::COOKIE) {
        format!("{}; {cookie}", current.to_str()?)
    } else {
        cookie.to_string()
    };
    headers.insert(header::COOKIE, HeaderValue::try_from(cookies)?);
    Ok(())
}
fn cookie_output(value: &str, raw: bool) -> String {
    if raw {
        return value.to_owned();
    }
    let mut fields = value.split(';');
    let name = fields
        .next()
        .unwrap_or("")
        .split('=')
        .next()
        .unwrap_or("")
        .trim();
    let mut redacted = format!("{name}=<redacted>");
    for attr in fields {
        redacted.push_str("; ");
        redacted.push_str(attr.trim());
    }
    redacted
}
async fn access_cookie(
    ctx: &Context<'_>,
    api: &Api,
    http: &Client,
    target: &Url,
) -> Result<String> {
    let ticket = ticket(ctx, api, &json!({})).await?;
    let link = Url::parse(ticket["url"].as_str().context("missing App ticket URL")?)?;
    ensure!(
        link.origin() == target.origin(),
        "the one-time link belongs to a different App origin"
    );
    let reply = http.get(link).send().await.map_err(|e| {
        failure(
            "unavailable",
            e.without_url().to_string(),
            "retry obtaining an App session",
        )
    })?;
    if reply.status() == 302
        && let Some(cookie) = reply
            .headers()
            .get_all(header::SET_COOKIE)
            .iter()
            .filter_map(|s| s.to_str().ok()?.split(';').next())
            .find(|s| s.starts_with("__Host-bxl_access=") || s.starts_with("bxl_access="))
    {
        return Ok(cookie.to_string());
    }
    let status = reply.status();
    if status == reqwest::StatusCode::FORBIDDEN
        && let Ok(body) = reply.json::<Value>().await
        && let Some(error) = super::client::balance_refusal(status, &body)
    {
        return Err(error);
    }
    Err(failure(
        "unauthenticated",
        "the App did not accept its one-time link",
        "sign in again with boxlite auth login",
    ))
}
async fn workload_response(
    builder: reqwest::RequestBuilder,
    safe: bool,
) -> Result<reqwest::Response> {
    let retry = if safe { builder.try_clone() } else { None };
    match builder.send().await {
        Ok(resp) => Ok(resp),
        Err(e) if !e.is_timeout() && retry.is_some() => Ok(retry.unwrap().send().await?),
        Err(e) => Err(e.into()),
    }
}
fn clip(text: &str, length: usize) -> &str {
    if text.len() <= length {
        return text;
    }
    let mut end = length;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

pub(super) async fn request(ctx: &Context<'_>, options: Request) -> Result<()> {
    let api = ctx.api().await?;
    let scope = cache::Scope::new(api, ctx.app()?, &ctx.env);
    let mut cache = cache::Cache::read();
    let cached = cache.url(&scope).map(str::to_string);
    let url_cached = cached.is_some();
    let address = match cached {
        Some(url) => url,
        None => {
            let environment = send(api.get_environment(ctx.app()?, &ctx.env)?)
                .await?
                .json::<Value>()
                .await?;
            let url = environment["url"]
                .as_str()
                .filter(|s| !s.is_empty())
                .ok_or_else(|| {
                    failure(
                        "not_found",
                        format!("{} has no URL yet", ctx.env),
                        "publish the App with boxlite app deploy",
                    )
                })?
                .to_string();
            cache.set_url(&scope, Some(&url));
            url
        }
    };
    let url = target(&address, &options.path)?;
    let mut headers = headers(&options.header)?;
    let data = match options.data {
        Some(value) if value.starts_with('@') => {
            let file = Path::new(&value[1..]);
            Some(fs::read_to_string(file).map_err(|_| {
                failure(
                    "not_found",
                    format!("cannot read {}", file.display()),
                    "check the path after @",
                )
            })?)
        }
        other => other,
    };
    if let Some(body) = &data
        && !headers.contains_key(header::CONTENT_TYPE)
    {
        let mime = if serde_json::from_str::<Value>(body).is_ok() {
            "application/json"
        } else {
            "text/plain; charset=utf-8"
        };
        headers.insert(header::CONTENT_TYPE, HeaderValue::from_static(mime));
    }
    let method = Method::from_bytes(
        options
            .method
            .map(|m| m.to_ascii_uppercase())
            .as_deref()
            .unwrap_or(if data.is_some() { "POST" } else { "GET" })
            .as_bytes(),
    )?;
    ensure!(
        data.is_none() || !matches!(method, Method::GET | Method::HEAD),
        "GET and HEAD requests cannot carry a body"
    );
    let started = Instant::now();
    let mut session_cached = false;
    let mut identity = Value::Null;
    if let Some(email) = options.email {
        let role = options.role.unwrap_or(Role::User).as_str();
        let cached = cache.session(&scope, &email, role);
        session_cached = cached.is_some();
        let session = if let Some(cached) = cached {
            cached.clone()
        } else {
            let mut body = json!({"email":email});
            if options.role.is_some() {
                body["role"] = json!(role);
            }
            let response = send(api.create_test_session(ctx.app()?, &ctx.env)?.json(&body))
                .await?
                .json::<Value>()
                .await?;
            let session = cache::Session {
                email: response["user"]["email"]
                    .as_str()
                    .unwrap_or(&email)
                    .to_owned(),
                cookie: response["cookie"]
                    .as_str()
                    .context("platform omitted the test session cookie")?
                    .to_owned(),
                expires_at: response["expires_at"].as_str().map(str::to_string),
            };
            cache.remember(&scope, &email, role, &session);
            session
        };
        add_cookie(&mut headers, &session.cookie)?;
        identity = json!({"email":session.email,"role":role});
        if let Some(expiry) = session.expires_at {
            identity["expires_at"] = json!(expiry);
        }
    }
    let session_ms = if identity.is_null() {
        0
    } else {
        started.elapsed().as_millis()
    };
    let http = Client::builder()
        .user_agent("boxlite/hosted-app-request")
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(30))
        .build()?;
    if api.oidc {
        let cookie = access_cookie(ctx, api, &http, &url).await?;
        add_cookie(&mut headers, &cookie)?;
    }
    let mut builder = http.request(method.clone(), url.clone()).headers(headers);
    if !api.oidc {
        builder = builder.bearer_auth(api.token.expose_secret());
    }
    if let Some(body) = data {
        builder = builder.body(body);
    }
    let start = Instant::now();
    let response = workload_response(builder, matches!(method, Method::HEAD | Method::GET))
        .await
        .map_err(|e| {
            if url_cached {
                cache.set_url(&scope, None);
            }
            failure(
                "unavailable",
                format!("{method} {} failed: {e}", url.path()),
                "check boxlite app status and boxlite app logs",
            )
        })?;
    let elapsed = start.elapsed().as_millis();
    let status = response.status();
    let balance_header = status == reqwest::StatusCode::FORBIDDEN
        && response
            .headers()
            .get("x-boxlite-error-code")
            .is_some_and(|code| code == "insufficient_balance");
    let mut response_headers = json!({});
    for (key, value) in response.headers() {
        if key != header::SET_COOKIE {
            response_headers[key.as_str()] = json!(value.to_str().unwrap_or_default());
        }
    }
    let cookies: Vec<_> = response
        .headers()
        .get_all(header::SET_COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .map(|s| cookie_output(s, options.raw_headers))
        .collect();
    if !cookies.is_empty() {
        response_headers["set-cookie"] = json!(cookies);
    }
    let redirect = if status.is_redirection() {
        response_headers["location"].clone()
    } else {
        Value::Null
    };
    let text = response.text().await?;
    let body_json = response_headers["content-type"]
        .as_str()
        .filter(|t| t.contains("json"))
        .and_then(|_| serde_json::from_str::<Value>(&text).ok());
    if let Some(error) = body_json
        .as_ref()
        .and_then(|body| super::client::balance_refusal(status, body))
    {
        return Err(error);
    }
    // The header names the refusal when the body carries no readable reason.
    if balance_header {
        return Err(failure(
            "insufficient_balance",
            boxlite::INSUFFICIENT_BALANCE_MESSAGE,
            boxlite::INSUFFICIENT_BALANCE_NEXT,
        ));
    }
    let code = status.as_u16();
    let mismatch = !options.expect.is_empty() && !options.expect.contains(&code);
    if mismatch
        || (options.fail && status.is_client_error())
        || (options.fail && status.is_server_error())
    {
        let message = if mismatch {
            format!(
                "{method} {} answered {code}, expected {:?}",
                url.path(),
                options.expect
            )
        } else {
            format!("{method} {} answered {code}", url.path())
        };
        return Err(detailed_failure(
            json!({"code":if mismatch{"http_unexpected"}else{"http_error"},"message":message,"status":code,"url":url.as_str(),"redirect":redirect,
            "body":clip(&text,2000),"next":"rerun without --fail or --expect to view the response"}),
        ));
    }
    if options.body {
        if ctx.json {
            return ctx.print(&body_json.unwrap_or(Value::String(text)));
        }
        println!("{text}");
        return Ok(());
    }
    if ctx.json {
        let mut result = json!({"url":url.as_str(),"method":method.as_str(),"status":code,"ok":code<400,"redirect":redirect,"ms":elapsed,
            "timing":{"test_session_ms":session_ms,"request_ms":elapsed,"cached":{"url":url_cached,"test_session":session_cached}},
            "headers":response_headers,"truncated":text.len()>1024*1024,"as":identity});
        if !options.expect.is_empty() {
            result["expected"] = json!(options.expect);
            result["as_expected"] = json!(true);
        }
        if let Some(parsed) = body_json {
            result["body_json"] = parsed;
        } else {
            result["body"] = json!(clip(&text, 1024 * 1024));
        }
        ctx.print(&result)
    } else {
        println!("HTTP {status}  {method} {}  {elapsed} ms", url.as_str());
        if let Some(headers) = response_headers.as_object() {
            for (k, v) in headers {
                if let Some(items) = v.as_array() {
                    for item in items {
                        println!("{k}: {}", item.as_str().unwrap_or(""));
                    }
                } else {
                    println!("{k}: {}", v.as_str().unwrap_or(""));
                }
            }
        }
        println!("\n{}", clip(&text, 65536));
        Ok(())
    }
}
