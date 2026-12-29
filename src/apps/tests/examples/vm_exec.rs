//! Explicit hardware test: the isolated control plane owns a real local VM.
//! Run through with_endpoints.py after building the native host runtime.
#[allow(dead_code)]
#[path = "../tests/support/mod.rs"]
mod support;

use boxlite_rest::{
    BoxCommand, BoxID, BoxOptions, BoxliteOptions, BoxliteRestOptions, BoxliteRuntime,
    experimental::RuntimeBuilder, runtime::LocalInventory,
};
use cp_contracts::dispatch::Resources;
use cp_runner::next::{Evidence, Instance, InstanceRuntime, RuntimeError};
use futures::{FutureExt, future::BoxFuture};
use serde_json::{Value, json};
use std::{sync::Arc, time::Duration};
use support::{Rig, Test, Timeouts};
use uuid::Uuid;

// Use the platform's installed shim on hosts without Linux cgroups. The
// production Instance implementation on LiteBox performs launch and exec.
struct Local {
    engine: BoxliteRuntime,
    inventory: LocalInventory,
}
type Reply<'a, T> = BoxFuture<'a, Result<T, RuntimeError>>;
impl InstanceRuntime for Local {
    fn create(
        &self,
        id: String,
        name: String,
        options: BoxOptions,
    ) -> Reply<'_, (Box<dyn Instance>, bool)> {
        Box::pin(async move {
            let id = BoxID::parse(&id).ok_or(RuntimeError::InvalidInput)?;
            let (bx, new) = self.inventory.get_or_create(id, name, options).await?;
            Ok((Box::new(bx) as Box<dyn Instance>, new))
        })
    }
    fn get(&self, id: String, by_name: bool) -> Reply<'_, Box<dyn Instance>> {
        Box::pin(async move {
            let found = if by_name {
                self.engine.get(&id).await?
            } else {
                self.inventory
                    .instance(&BoxID::parse(&id).ok_or(RuntimeError::InvalidInput)?)
                    .await?
            };
            Ok(Box::new(found.ok_or(RuntimeError::Missing)?) as Box<dyn Instance>)
        })
    }
    fn remove(&self, id: String) -> Reply<'_, ()> {
        Box::pin(async move { Ok(self.engine.remove(&id, true).await?) })
    }
    fn remove_orphan(&self, _: String) -> Reply<'_, ()> {
        Box::pin(async { Err(RuntimeError::Unknown) })
    }
    fn evidence(&self, id: String) -> Reply<'_, Evidence> {
        Box::pin(async move {
            let found = self.engine.get(&id).await?;
            let gone = found.is_none();
            let stopped = match found {
                Some(bx) => bx.info().await?.status == boxlite_rest::BoxStatus::Stopped,
                None => true,
            };
            Ok(Evidence {
                empty: stopped,
                directory_gone: gone,
            })
        })
    }
    fn sweep(&self, _: Vec<String>) -> Reply<'_, usize> {
        // Each invocation starts with a fresh temporary home.
        Box::pin(async { Ok(0) })
    }
}

#[tokio::main]
async fn main() -> Test {
    let ip = std::env::args()
        .nth(1)
        .ok_or("pass a local private IPv4 address for the mTLS Runner listener")?
        .parse()?;
    let dir = tempfile::tempdir()?;
    let (engine, sweep) = RuntimeBuilder::new(BoxliteOptions {
        home_dir: dir.path().into(),
        ..Default::default()
    })
    .build_with_deferred_sweep()?;
    let vm = Arc::new(Local {
        engine: engine.clone(),
        inventory: sweep.inventory(),
    });
    let rig = Rig::with_runtime_on(
        Resources {
            cpu_milli: 8000,
            mem_mib: 16384,
            disk_bytes: 64 << 30,
        },
        Timeouts {
            operation: Duration::from_secs(60),
            request: Duration::from_secs(12),
            registration: Duration::from_secs(8),
            drain: Duration::from_secs(2),
        },
        Uuid::new_v4().simple().to_string(),
        Uuid::new_v4().to_string(),
        |sink| Arc::new(sink),
        Some(ip),
        |_| async move { Ok(vm) },
    )
    .await?;
    let result = std::panic::AssertUnwindSafe(exercise(&rig))
        .catch_unwind()
        .await;
    for info in engine.list_info().await? {
        engine.remove(info.id.as_str(), true).await?;
    }
    engine.shutdown(Some(5)).await?;
    rig.shutdown().await?;
    result.unwrap_or_else(|panic| std::panic::resume_unwind(panic))
}

async fn exercise(rig: &Rig<Local>) -> Test {
    let root = format!("http://{}", rig.http.addr());
    let sdk = BoxliteRuntime::rest(BoxliteRestOptions::new(root).with_api_key("owner"))?;
    let response = rig
        .post("")
        .timeout(Duration::from_secs(65))
        .json(
            &json!({"image":"alpine:latest","name":"vm.test","working_dir":"/tmp",
            "network":{"mode":"disabled"}}),
        )
        .send()
        .await?;
    assert_eq!(response.status(), 201, "{}", response.text().await?);
    let bx = sdk.get("vm.test").await?.ok_or("Box missing")?;
    let (listeners, https, url) = https(rig).await?;
    let key = Uuid::new_v4().to_string();
    let run = || {
        https.post(&url).bearer_auth("owner").header("idempotency-key", &key)
        .json(&json!({"command":"sh","args":["-c","echo once >> /runs; printf %s \"$BOXLITE_EXECUTOR\"; echo err >&2; exit 7"],
            "env":{"BOXLITE_EXECUTOR":"guest"},"sync":true}))
    };
    let response = run().send().await?;
    assert!(!response.headers().contains_key("upgrade"));
    assert_eq!(response.status(), 200, "{}", response.text().await?);
    let first = response.bytes().await?;
    let body: Value = serde_json::from_slice(&first)?;
    assert_eq!(body["exit_code"], 7);
    assert_eq!(body["stderr"], "err\n");
    assert!(body["stdout"].as_str().unwrap().starts_with("container="));
    assert_eq!(
        run().send().await?.error_for_status()?.bytes().await?,
        first
    );
    // A non-root default makes an accidental fallback to "/" visible.
    for input in [
        json!({"sync":true,"command":"pwd","working_dir":"","user":""}),
        json!({"sync":true,"command":"pwd","working_dir":null,"args":null,
            "env":null,"tty":null,"stdin":null,"timeout_seconds":null,"max_output_bytes":null}),
    ] {
        let pwd = https
            .post(&url)
            .bearer_auth("owner")
            .json(&input)
            .send()
            .await?
            .error_for_status()?
            .json::<Value>()
            .await?;
        assert_eq!(pwd["exit_code"], 0);
        assert_eq!(pwd["stdout"], "/tmp\n");
    }
    drop(listeners);
    // /tmp is tmpfs; check the same marker on the writable disk after restart.
    let marker = bx
        .exec_sync(BoxCommand::new("cat").arg("/runs").user("root"))
        .await?;
    assert_eq!(marker.exit_code, 0, "{marker:?}");
    assert_eq!(marker.stdout, "once\n");
    for (extra, status, code) in [
        (json!({}), 501, "unsupported"),
        (json!({"sync":null}), 501, "unsupported"),
        (json!({"sync":false}), 501, "unsupported"),
        (
            json!({"sync":true,"user":"no-such-user"}),
            400,
            "invalid_argument",
        ),
    ] {
        let mut input = json!({"command":"touch","args":["/should-not-run"]});
        input
            .as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        let rejected = rig.post("/vm.test/exec").json(&input).send().await?;
        assert_eq!(rejected.status(), status);
        assert_eq!(rejected.json::<Value>().await?["code"], code);
    }
    let absent = bx
        .exec_sync(BoxCommand::new("test").args(["!", "-e", "/should-not-run"]))
        .await?;
    assert_eq!(absent.exit_code, 0);
    for selector in [
        None,
        Some(""),
        Some("guest"),
        body["stdout"].as_str(),
        Some("container=other"),
        Some("invalid"),
    ] {
        let mut cmd = BoxCommand::new("sh")
            .args([
                "-c",
                "test -f /runs && printf '%s:%s' \"$BOXLITE_EXECUTOR\" \"$MSG\"",
            ])
            .env("MSG", "ok");
        if let Some(value) = selector {
            cmd = cmd.env("BOXLITE_EXECUTOR", value);
        }
        let out = bx.exec_sync(cmd).await?;
        assert_eq!(out.exit_code, 0, "{out:?}");
        assert_eq!(
            out.stdout,
            format!("{}:ok", body["stdout"].as_str().unwrap())
        );
    }
    let slow = rig
        .post("/vm.test/exec")
        .json(&json!({"command":"sleep","args":["5"],"timeout_seconds":0.3,"sync":true}))
        .send()
        .await?;
    assert_eq!(slow.status(), 408);
    assert_eq!(slow.json::<Value>().await?["code"], "timeout");
    bx.stop().await?;
    assert_eq!(
        rig.post("/vm.test/exec")
            .json(&json!({"command":"pwd","sync":true}))
            .send()
            .await?
            .status(),
        409
    );
    bx.start().await?;
    let out = bx.exec_sync(BoxCommand::new("cat").arg("/runs")).await?;
    assert_eq!(out.exit_code, 0, "{out:?}");
    assert_eq!(out.stdout, "once\n");
    sdk.remove(bx.id().as_str(), true).await?;
    println!(
        "Real VM: HTTPS, private mTLS, single execution, SDK read, timeout, Stop and Start verified"
    );
    Ok(())
}

async fn https(rig: &Rig<Local>) -> Test<(cp_api::service::Listeners, reqwest::Client, String)> {
    use cp_api::service::{Ingress, Listeners};
    use rcgen::{BasicConstraints, CertificateParams, IsCa, KeyPair};
    use support::LOCAL;
    let dir = tempfile::tempdir()?;
    let mut ca = CertificateParams::default();
    ca.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    let signer = KeyPair::generate()?;
    let ca = ca.self_signed(&signer)?;
    let name = "api.local.internal";
    let key = KeyPair::generate()?;
    let cert = CertificateParams::new(vec![name.to_string()])?.signed_by(&key, &ca, &signer)?;
    std::fs::write(dir.path().join("tls.crt"), cert.pem())?;
    std::fs::write(dir.path().join("tls.key"), key.serialize_pem())?;
    let (acceptor, expires) = cp_rpc::tls::https(dir.path(), name)?;
    let listeners = Listeners::bind(
        &rig.api,
        Ingress {
            https: LOCAL,
            reports: LOCAL,
            probes: LOCAL,
            otlp: rig.plans.url.clone(),
            acceptor,
            expires,
            limits: Default::default(),
        },
    )
    .await?;
    let addr = listeners.https_addr();
    let client = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .add_root_certificate(reqwest::Certificate::from_der(ca.der())?)
        .resolve(name, addr)
        .timeout(Duration::from_secs(15))
        .build()?;
    Ok((
        listeners,
        client,
        format!("https://{name}:{}/v1/boxes/vm.test/exec", addr.port()),
    ))
}
