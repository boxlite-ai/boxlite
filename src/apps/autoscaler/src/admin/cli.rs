//! Small, non-interactive client shared by operations and release jobs.
use super::{Command, Result, Role};
use reqwest::Url;
use serde_json::{Value, json};
use std::{collections::BTreeMap, env, time::Duration};
use uuid::Uuid;

fn ttl(value: &str) -> Result<u64> {
    let (number, factor) = match value.as_bytes().last() {
        Some(b'h') => (&value[..value.len() - 1], 3_600_000),
        Some(b'm') => (&value[..value.len() - 1], 60_000),
        Some(b's') => (&value[..value.len() - 1], 1000),
        _ => return Err("expected TTL in seconds, minutes or hours".into()),
    };
    number
        .parse::<u64>()?
        .checked_mul(factor)
        .filter(|t| *t > 0)
        .ok_or_else(|| "invalid ttl".into())
}

fn endpoint(origin: &str, env: &str, region: &str) -> Result<Url> {
    let mut url = Url::parse(origin)?;
    let host = url.host_str().ok_or("missing scaler host")?;
    let internal = host.ends_with(".svc")
        || host.ends_with(".svc.cluster.local")
        || host.ends_with(".internal")
        || host
            .parse::<std::net::Ipv4Addr>()
            .is_ok_and(|ip| ip.is_loopback() || ip.is_private());
    if !internal
        || !matches!(url.scheme(), "http" | "https")
        || url.query().is_some()
        || url.fragment().is_some()
        || url.password().is_some()
        || !url.username().is_empty()
        || url.path() != "/"
        || [env, region].iter().any(|s| {
            s.is_empty()
                || !s
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        })
    {
        return Err("expected an internal endpoint and an explicit pool scope".into());
    }
    url.set_path(&format!("/internal/v1/pools/{env}-{region}-next/"));
    Ok(url)
}

pub async fn run() -> Result<()> {
    let mut args = env::args().skip(1);
    let action = args
        .next()
        .ok_or("cp-scaler ACTION --env ENV --region REGION [--request-id UUID]")?;
    if action != "delivery"
        && ![Role::Read, Role::Ops, Role::Release]
            .iter()
            .any(|role| role.allows(&action))
        || action == "operations"
    {
        return Err("invalid scaler action".into());
    }
    let mut flags = BTreeMap::new();
    while let Some(key) = args.next() {
        let name = key
            .strip_prefix("--")
            .ok_or("expected named flag")?
            .replace('-', "_");
        let value = args.next().ok_or("expected flag value")?;
        if flags.insert(name, value).is_some() {
            return Err("duplicate argument".into());
        }
    }
    let scope = flags.remove("env").ok_or("--env required")?;
    let region = flags
        .remove("region")
        .or_else(|| env::var("CP_REGION").ok())
        .ok_or("--region required")?;
    let base = endpoint(&env::var("CP_SCALER_URL")?, &scope, &region)?;
    let token = env::var("CP_SCALER_TOKEN")?;
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(30))
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never())
        .build()?;
    let id = flags
        .remove("request_id")
        .map(|s| Uuid::parse_str(&s))
        .transpose()?;
    let reply = if action == "delivery" {
        if !flags.is_empty() {
            return Err("unknown delivery option".into());
        }
        let id = id.ok_or("candidate or release drain UUID required")?;
        client
            .get(base.join(&format!("delivery/{id}"))?)
            .bearer_auth(token)
            .send()
            .await?
    } else if action == "status" {
        if !flags.is_empty() {
            return Err("unknown status option".into());
        }
        let path = id
            .map(|i| format!("operations/{i}"))
            .unwrap_or_else(|| "status".into());
        client
            .get(base.join(&path)?)
            .bearer_auth(token)
            .send()
            .await?
    } else {
        let id = id.unwrap_or_else(Uuid::new_v4);
        let mut fields = json!({"request_id":id.to_string()});
        for (name, value) in flags {
            let key = if name == "ttl" { "ttl_ms" } else { &name };
            fields[key] = match name.as_str() {
                "ttl" => json!(ttl(&value)?),
                "count" | "expected_revision" | "ttl_ms" => json!(value.parse::<u64>()?),
                "no_dispatch" => json!(value.parse::<bool>()?),
                _ => Value::String(value),
            };
        }
        let cmd: Command = serde_json::from_value(fields)?;
        eprintln!("request_id={id}");
        let result = client
            .post(base.join(&action)?)
            .bearer_auth(&token)
            .json(&cmd)
            .send()
            .await;
        match result {
            Ok(response) if !response.status().is_server_error() => response,
            _ => {
                client
                    .get(base.join(&format!("operations/{id}"))?)
                    .bearer_auth(token)
                    .send()
                    .await?
            }
        }
    };
    let value: Value = reply.error_for_status()?.json().await?;
    if value.is_null() {
        return Err("unconfirmed operation".into());
    }
    println!("{value}");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn rejects_invalid_scope_and_duration() {
        assert_eq!(ttl("2h").unwrap(), 7_200_000);
        assert!(ttl("0s").is_err() && ttl("18446744073709551615h").is_err());
        assert!(endpoint("http://example.com", "dev", "us-east5").is_err());
        assert!(endpoint("https://example.internal", "../dev", "us-east5").is_err());
        assert_eq!(
            endpoint("http://127.0.0.1:8081", "dev", "us-east5")
                .unwrap()
                .path(),
            "/internal/v1/pools/dev-us-east5-next/"
        );
    }
}
