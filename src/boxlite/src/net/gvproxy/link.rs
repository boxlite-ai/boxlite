//! Host-owned settings cross only the shim boundary, never the container environment.

use super::GvproxyBackend;
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use boxlite_shared::{BoxliteError, BoxliteResult, GuestIpv6};
use hyper::Method;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};

pub(crate) const SHIM_LINK: &str = "BOXLITE_SHIM_NETWORK";
const SCOPE: &str = "BOXLITE_GCP_NETWORK";
const PATH: &str = "/network/guest-link";
const KERNEL: &str = "sha256:3c6cfc8015a1ba05cebabecd37967d665f2a0f81424b69f8d43d6e87feaceb92";

fn scope() -> BoxliteResult<Option<Value>> {
    let Some(raw) = std::env::var_os(SCOPE) else {
        return Ok(None);
    };
    let bytes = URL_SAFE_NO_PAD
        .decode(raw.as_encoded_bytes())
        .map_err(|_| BoxliteError::Network("invalid host scope".into()))?;
    let scope: Value = serde_json::from_slice(&bytes)?;
    if !scope.is_object() || scope["stage"].as_str().is_none_or(str::is_empty) {
        return Err(BoxliteError::Network(
            "missing managed network settings".into(),
        ));
    }
    Ok(Some(scope))
}

fn local_dual() -> bool {
    std::env::var("BOXLITE_GUEST_DUAL_STACK").as_deref() == Ok("1")
}

async fn kernel_matches(path: PathBuf, pin: &str) -> bool {
    tokio::task::spawn_blocking(move || crate::litebox::archive::sha256_file(&path))
        .await
        .is_ok_and(|result| result.is_ok_and(|digest| digest == pin))
}

pub(crate) async fn launch(config: &crate::vmm::InstanceSpec) -> BoxliteResult<Option<String>> {
    if config.network_backend_spec.is_none() {
        return Ok(None);
    }
    let mut fields = json!({});
    let dual = if let Some(mut scope) = scope()? {
        let native = scope["runner_ipv6"].as_str().is_some_and(|s| !s.is_empty())
            && match &config.kernel {
                Some(kernel) => kernel_matches(kernel.path.to_path_buf(), KERNEL).await,
                None => false,
            };
        scope["box"] = json!(config.box_id);
        scope["instance"] = json!(uuid::Uuid::new_v4().simple().to_string());
        fields["cloud_scope"] = scope;
        native
    } else {
        local_dual()
    };
    if dual {
        fields["ipv6_link"] = json!({
            "challenge": uuid::Uuid::new_v4().simple().to_string(),
            "plan": {"interface":"eth0","guest":"fd12:3456:789a:1::2","gateway":"fd12:3456:789a:1::1"}
        });
    }
    Ok((dual || !fields["cloud_scope"].is_null()).then(|| fields.to_string()))
}

#[derive(Serialize, Deserialize)]
struct Plan {
    interface: String,
    guest: String,
    gateway: String,
}

#[derive(Serialize, Deserialize)]
struct Launch {
    plan: Plan,
    challenge: String,
}

#[derive(Deserialize)]
struct Status {
    scope: Option<Value>,
    launch: Option<Launch>,
    confirmed: bool,
}

pub(crate) struct PendingLink {
    socket: PathBuf,
    launch: Launch,
}

impl PendingLink {
    #[cfg(test)]
    pub(crate) fn for_test(socket: PathBuf) -> Self {
        Self {
            socket,
            launch: Launch {
                challenge: "a".repeat(32),
                plan: Plan {
                    interface: "eth0".into(),
                    guest: "fd12::2".into(),
                    gateway: "fd12::1".into(),
                },
            },
        }
    }

    pub(crate) fn request(&self) -> GuestIpv6 {
        let plan = &self.launch.plan;
        GuestIpv6 {
            interface: plan.interface.clone(),
            guest: plan.guest.clone(),
            gateway: plan.gateway.clone(),
            challenge: self.launch.challenge.clone(),
        }
    }

    pub(crate) async fn confirm(self) -> BoxliteResult<()> {
        let body = serde_json::to_string(&self.launch)?;
        let (status, _) = GvproxyBackend::exchange(
            &self.socket,
            4096,
            Method::POST,
            PATH,
            Some(body),
            &mut false,
        )
        .await?;
        if status != 204 {
            return Err(BoxliteError::Network(
                "gvproxy rejected Guest IPv6 confirmation".into(),
            ));
        }
        Ok(())
    }
}

pub(crate) async fn inspect(
    data_socket: &Path,
    box_id: &str,
    adopting: bool,
) -> BoxliteResult<Option<PendingLink>> {
    let expected = scope()?;
    if expected.is_none() && !local_dual() {
        return Ok(None);
    }
    let socket = super::control_socket_path(data_socket);
    let (status, body) =
        GvproxyBackend::exchange(&socket, 4096, Method::GET, PATH, None, &mut false).await?;
    if status != 200 {
        return Err(BoxliteError::Network(
            "missing managed or dual-stack link".into(),
        ));
    }
    let mut link: Status = serde_json::from_str(&body)?;
    if let Some(actual) = &mut link.scope {
        let Some(object) = actual.as_object_mut() else {
            return Err(BoxliteError::Network("invalid gvproxy scope".into()));
        };
        if object.remove("box") != Some(json!(box_id))
            || object
                .remove("instance")
                .and_then(|v| v.as_str().map(str::len))
                != Some(32)
        {
            return Err(BoxliteError::Network("gvproxy identity mismatch".into()));
        }
    }
    if link.scope != expected || (expected.is_none() && link.launch.is_none()) {
        return Err(BoxliteError::Network(
            "gvproxy deployment scope mismatch".into(),
        ));
    }
    if link.launch.is_some() && link.confirmed != adopting {
        return Err(BoxliteError::Network(
            "stale or unconfirmed IPv6 link".into(),
        ));
    }
    Ok(link.launch.map(|launch| PendingLink { socket, launch }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn managed_kernel_pin_uses_archive_digest_format() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let digest = crate::litebox::archive::sha256_file(file.path()).unwrap();
        let path = file.path().to_path_buf();
        assert!(kernel_matches(path.clone(), &digest).await);
        assert!(!kernel_matches(path.clone(), KERNEL).await);
        drop(file);
        assert!(!kernel_matches(path, &digest).await);
        let (algorithm, hex) = digest.split_once(':').unwrap();
        let (pin_algorithm, pin_hex) = KERNEL.split_once(':').expect("missing digest prefix");
        assert_eq!(algorithm, pin_algorithm);
        assert_eq!(hex.len(), pin_hex.len());
        assert!(pin_hex.bytes().all(|byte| byte.is_ascii_hexdigit()));
    }
}
