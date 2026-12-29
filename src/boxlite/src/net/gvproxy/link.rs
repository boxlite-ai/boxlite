//! Host-owned settings cross only the shim boundary, never the container environment.

use super::services::ControlOwner;
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use boxlite_shared::{BoxliteError, BoxliteResult, GuestIpv6};
use hyper::Method;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};

pub(crate) const SHIM_LINK: &str = "BOXLITE_SHIM_NETWORK";
const SCOPE: &str = "BOXLITE_GCP_NETWORK";
const PATH: &str = "/network/guest-link";
pub(crate) const NATIVE_REJECTED: &str = "native link unavailable before apply";
const KERNEL: &str = "sha256:3c6cfc8015a1ba05cebabecd37967d665f2a0f81424b69f8d43d6e87feaceb92";

fn scope() -> BoxliteResult<Option<Value>> {
    let Some(raw) = std::env::var_os(SCOPE) else {
        return Ok(None);
    };
    let bytes = URL_SAFE_NO_PAD
        .decode(raw.as_encoded_bytes())
        .map_err(|_| BoxliteError::Network("invalid host scope".into()))?;
    let mut scope: Value = serde_json::from_slice(&bytes)?;
    normalize_scope(&mut scope)?;
    Ok(Some(scope))
}

// The Runner network determines the source. Older deployments also list service subnets.
fn normalize_scope(scope: &mut Value) -> BoxliteResult<()> {
    let Some(fields) = scope.as_object_mut() else {
        return Err(BoxliteError::Network(
            "invalid managed network settings".into(),
        ));
    };
    for key in [
        "cloud_run",
        "managed_proxy",
        "gke_pods",
        "gke_services",
        "private_services",
    ] {
        fields.remove(key);
    }
    if fields.len() != 3 + usize::from(fields.contains_key("runner_ipv6"))
        || scope["version"] != 1
        || scope["stage"].as_str().is_none_or(str::is_empty)
        || scope["runner"].as_str().is_none_or(str::is_empty)
        || scope
            .get("runner_ipv6")
            .is_some_and(|v| v.as_str().is_none_or(str::is_empty))
    {
        return Err(BoxliteError::Network(
            "missing managed network settings".into(),
        ));
    }
    Ok(())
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
        let native = scope.get("runner_ipv6").is_some()
            && match &config.kernel {
                Some(kernel) => kernel_matches(kernel.path.to_path_buf(), KERNEL).await,
                None => false,
            };
        scope["box"] = json!(config.box_id);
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
    owner: ControlOwner,
    launch: Launch,
}

impl PendingLink {
    #[cfg(test)]
    pub(crate) fn for_test(socket: PathBuf) -> Self {
        Self {
            socket,
            owner: ControlOwner::default(),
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
        let (status, _) = self
            .owner
            .exchange(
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

#[derive(Clone, Copy, PartialEq)]
enum LinkUse {
    Launch,
    Recovered,
    Disable,
}

pub(crate) async fn verify_recovered(
    data_socket: &Path,
    box_id: &str,
    disabling: bool,
) -> BoxliteResult<()> {
    let expected = scope()?;
    if expected.is_none() && (disabling || !local_dual()) {
        return Ok(());
    }
    read_link(
        data_socket,
        box_id,
        expected,
        if disabling {
            LinkUse::Disable
        } else {
            LinkUse::Recovered
        },
    )
    .await?;
    Ok(())
}

pub(crate) async fn inspect(
    data_socket: &Path,
    box_id: &str,
) -> BoxliteResult<Option<PendingLink>> {
    let expected = scope()?;
    if expected.is_none() && !local_dual() {
        return Ok(None);
    }
    read_link(data_socket, box_id, expected, LinkUse::Launch).await
}

async fn read_link(
    data_socket: &Path,
    box_id: &str,
    expected: Option<Value>,
    purpose: LinkUse,
) -> BoxliteResult<Option<PendingLink>> {
    let socket = super::control_socket_path(data_socket);
    let owner = ControlOwner::default();
    let (status, body) = owner
        .exchange(&socket, 4096, Method::GET, PATH, None, &mut false)
        .await?;
    if status != 200 {
        return Err(BoxliteError::Network(
            "missing managed or dual-stack link".into(),
        ));
    }
    let launch = validate_link(&body, box_id, expected, purpose)?;
    Ok(launch.map(|launch| PendingLink {
        socket,
        owner,
        launch,
    }))
}

fn validate_link(
    body: &str,
    box_id: &str,
    expected: Option<Value>,
    purpose: LinkUse,
) -> BoxliteResult<Option<Launch>> {
    let mut link: Status = serde_json::from_str(body)?;
    let mut expected = expected;
    if let Some(actual) = &mut link.scope {
        let Some(object) = actual.as_object_mut() else {
            return Err(BoxliteError::Network("invalid gvproxy scope".into()));
        };
        if object.remove("box") != Some(json!(box_id)) {
            return Err(BoxliteError::Network("gvproxy identity mismatch".into()));
        }
        object.remove("instance");
        normalize_scope(actual)?;
        // A host upgrade cannot add a native interface to a running IPv4 Guest.
        if purpose != LinkUse::Launch
            && link.launch.is_none()
            && !link.confirmed
            && actual.get("runner_ipv6").is_none()
            && let Some(Value::Object(host)) = &mut expected
        {
            host.remove("runner_ipv6");
        }
    }
    if link.scope != expected
        || (purpose == LinkUse::Launch && expected.is_none() && link.launch.is_none())
    {
        return Err(BoxliteError::Network(
            "gvproxy deployment scope mismatch".into(),
        ));
    }
    // A local restore can resume IPv4 before Guest confirmation. The bridge
    // checks both policies under its write lock before admitting native rules.
    if purpose == LinkUse::Disable || (purpose == LinkUse::Recovered && expected.is_none()) {
        return Ok(None);
    }
    if link.launch.is_some() && link.confirmed != (purpose == LinkUse::Recovered) {
        return Err(BoxliteError::Network(
            "stale or unconfirmed IPv6 link".into(),
        ));
    }
    Ok(link.launch)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn shared_ipv6_confirmation_rejects_replacement_before_post() {
        use crate::net::gvproxy::services::shared_test::{FIRST, NEXT, manager};
        use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};

        let home = tempfile::tempdir_in("/tmp").unwrap();
        let (data, manager) = manager(&home, &[FIRST, FIRST, NEXT]);
        let ctl = super::super::control_socket_path(&data);
        let listener = tokio::net::UnixListener::bind(&ctl).unwrap();
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut reader = BufReader::new(&mut stream);
            let mut headers = String::new();
            while !headers.ends_with("\r\n\r\n") {
                assert_ne!(reader.read_line(&mut headers).await.unwrap(), 0);
            }
            assert!(
                headers
                    .to_ascii_lowercase()
                    .contains(&format!("x-boxlite-handle: {FIRST}"))
            );
            let launch = PendingLink::for_test(ctl).launch;
            let body = json!({"launch":launch, "confirmed":false}).to_string();
            let reply = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            );
            stream.write_all(reply.as_bytes()).await.unwrap();
            let (mut replacement, _) = listener.accept().await.unwrap();
            assert_eq!(replacement.read(&mut [0u8; 1]).await.unwrap(), 0);
        });
        let pending = read_link(&data, "box1", None, LinkUse::Launch)
            .await
            .unwrap()
            .unwrap();
        let err = pending.confirm().await.unwrap_err();
        assert!(err.to_string().contains("network changed"), "{err}");
        manager.await.unwrap();
        server.await.unwrap();
    }

    #[test]
    fn recovered_ipv4_shim_survives_host_ipv6_opt_in() {
        let live = json!({
            "scope": {"version": 1, "stage": "dev", "box": "box1", "runner": "10.0.0.0/24", "instance": "1".repeat(32), "cloud_run":"10.1.0.0/16"},
            "confirmed": false
        }).to_string();
        let mut host = json!({"version": 1, "stage": "dev", "runner": "10.0.0.0/24", "runner_ipv6": "2001:db8::/64"});
        for purpose in [LinkUse::Recovered, LinkUse::Disable] {
            assert!(validate_link(&live, "box1", Some(host.clone()), purpose).is_ok());
        }
        assert!(validate_link(&live, "box1", Some(host.clone()), LinkUse::Launch).is_err());
        host["runner"] = json!("10.0.1.0/24");
        for purpose in [LinkUse::Recovered, LinkUse::Disable] {
            assert!(validate_link(&live, "box1", Some(host.clone()), purpose).is_err());
        }
    }

    #[test]
    fn dual_stack_recovery_checks_owner_before_native_use() {
        use LinkUse::*;
        let ipv4 = r#"{"confirmed":false}"#;
        assert!(
            validate_link(ipv4, "box1", None, Recovered)
                .unwrap()
                .is_none()
        );
        assert!(validate_link(ipv4, "box1", None, Launch).is_err());

        let mut status = json!({
            "scope":{"stage":"test","box":"box1","version":1,"runner":"10.0.0.0/24","runner_ipv6":"2600:1900::/64"},
            "launch":{"plan":{"interface":"eth0","guest":"fd12::2","gateway":"fd12::1"},"challenge":"a".repeat(32)},
            "confirmed":false
        });
        let valid = |body: &Value, id: &str, purpose| {
            validate_link(
                &body.to_string(),
                id,
                Some(json!({"stage":"test","version":1,"runner":"10.0.0.0/24","runner_ipv6":"2600:1900::/64"})),
                purpose,
            )
            .is_ok()
        };
        assert!(!valid(&status, "box2", Disable));
        assert!(valid(&status, "box1", Disable));
        assert!(!valid(&status, "box1", Recovered));
        status["confirmed"] = json!(true);
        assert!(valid(&status, "box1", Recovered));
        status["scope"]["runner_ipv6"] = json!("2600:1901::/64");
        assert!(!valid(&status, "box1", Disable));
    }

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
