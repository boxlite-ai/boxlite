//! Exercise the real process signal in a private test process. Other
//! lifecycle tests in this binary must never receive it.
use super::*;
use cp_api::{
    Boxes, Limits,
    service::{Ingress, Listeners},
};
use cp_contracts::{
    dispatch::{
        ControlPlaneRequest, control_plane_request::Msg as Q, control_plane_response::Msg as R,
    },
    redis::Key,
    scheduling::operation_id,
};
use std::{env, fs, process::Command};
use support::{LOCAL, recorder};

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires isolated PostgreSQL and Envoy"]
async fn sigterm_drains_concurrent_creates_before_closing_reports() -> Test {
    shutdown(
        "ingress::sigterm_drains_concurrent_creates_before_closing_reports",
        false,
    )
    .await
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires isolated PostgreSQL and Envoy"]
async fn a_peer_recovers_the_same_creates_after_the_http_drain_budget_expires() -> Test {
    shutdown(
        "ingress::a_peer_recovers_the_same_creates_after_the_http_drain_budget_expires",
        true,
    )
    .await
}

#[cfg(unix)]
async fn shutdown(case: &str, interrupt: bool) -> Test {
    const CHILD: &str = "CP_TEST_DRAIN_PROCESS";
    if env::var(CHILD).as_deref() != Ok(case) || !env::args().any(|arg| arg == "--exact") {
        let output = Command::new(env::current_exe()?)
            .env(CHILD, case)
            .args(["--ignored", "--exact", case, "--nocapture"])
            .output()?;
        assert!(
            output.status.success() && String::from_utf8_lossy(&output.stdout).contains("1 passed"),
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        return Ok(());
    }
    let rig = Rig::start(
        Resources {
            cpu_milli: 8000,
            mem_mib: 16384,
            disk_bytes: 100 << 30,
        },
        Duration::from_secs(12),
    )
    .await?;
    let pod = Uuid::new_v4();
    let api = Boxes::new(
        rig.cfg.clone(),
        pod,
        rig.db.clone(),
        rig.cache.clone(),
        rig.inventory.clone(),
        rig.commerce.clone(),
    )?;
    let name = format!("api.{}.internal", rig.cfg.environment);
    let d = tempfile::tempdir()?;
    let cert = rcgen::generate_simple_self_signed(vec![name.clone()])?;
    fs::write(d.path().join("tls.crt"), cert.cert.pem())?;
    fs::write(d.path().join("tls.key"), cert.key_pair.serialize_pem())?;
    let (acceptor, expires) = cp_rpc::tls::https(d.path(), &name)?;
    let otlp = recorder::Server::start(|_| recorder::reply(200, "")).await;
    let mut limits = Limits::default();
    if interrupt {
        limits.drain = Duration::from_secs(2);
    }
    let listeners = Listeners::bind(
        &api,
        Ingress {
            https: LOCAL,
            reports: LOCAL,
            probes: LOCAL,
            otlp: otlp.url.clone(),
            acceptor,
            expires,
            limits,
        },
    )
    .await?;
    let url = format!("https://{name}:{}/v1/boxes", listeners.https_addr().port());
    let probe = format!("http://{}", listeners.probe_addr());
    let client = reqwest::Client::builder()
        .no_proxy()
        .add_root_certificate(reqwest::Certificate::from_der(cert.cert.der())?)
        .resolve(&name, listeners.https_addr())
        .timeout(Duration::from_secs(15))
        .build()?;
    let reports = cp_rpc::DispatchClient::<ControlPlaneRequest>::new(
        listeners.reports_addr(),
        rig.cfg.rpc.clone(),
    )?;
    let (done, gate) = tokio::sync::oneshot::channel();
    let (finishing, drained) = tokio::sync::oneshot::channel();
    let process = tokio::spawn(listeners.run(async move {
        api.shutdown().await;
        finishing.send(()).unwrap();
        gate.await.unwrap();
        Ok(())
    }));
    let status = |path: &'static str| client.get(format!("{probe}{path}")).send();
    tokio::time::timeout(Duration::from_secs(5), async {
        while status("/ready").await?.status() != 200 {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        Test::Ok(())
    })
    .await??;
    assert_eq!(status("/v1/boxes").await?.status(), 404);
    assert_eq!(status("/live").await?.status(), 200);
    assert_eq!(status("/config-version").await?.text().await?, "1");
    // Only the directory version changes. The scheduler still uses policy 4.
    let mut pool = cp_contracts::samples::pool();
    pool.regions[0].region_id = rig.cfg.region.clone();
    pool.regions[0].zones = vec!["local-a".into()];
    pool.regions[0].policy_version = 4;
    pool.config_version = 2;
    redis::cmd("HSET")
        .arg(Key::Regions.name(&rig.cfg.environment)?)
        .arg(pool.fields()?)
        .query_async::<()>(&mut rig.redis.clone())
        .await?;
    tokio::time::timeout(Duration::from_secs(14), async {
        while status("/config-version").await?.text().await? != "2" {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        Test::Ok(())
    })
    .await??;
    let slice = "12";
    commerce::plan(&rig, slice, 2).await?;
    let keys = commerce::keys(&rig, slice).take(2).collect::<Vec<_>>();
    let send = |key: &str| {
        client
            .post(&url)
            .bearer_auth("owner")
            .header("Idempotency-Key", key)
            .json(&json!({"image":"alpine"}))
    };
    rig.runtime.blocked.send_replace(true);
    let first = tokio::spawn(response(send(&keys[0]), 201));
    let second = tokio::spawn(response(send(&keys[1]), 201));
    rig.wait_until(|| rig.runtime.starts.load(Ordering::Relaxed) == 2)
        .await?;
    let mut ids = Vec::new();
    for key in &keys {
        let id = operation_id(&rig.inventory.org, "owner", Some(key))?;
        let row = rig.fields(Key::Operation(slice, &id)).await?;
        assert_eq!(row["pod"], pod.to_string());
        let operation: Value = serde_json::from_str(&row["data"])?;
        ids.push(operation["box_id"].clone());
    }
    assert_eq!(
        rig.fields(Key::Quota(slice, &rig.inventory.org)).await?["held"],
        "2"
    );
    assert!(
        Command::new("kill")
            .args(["-TERM", &std::process::id().to_string()])
            .status()?
            .success()
    );
    tokio::time::timeout(Duration::from_secs(2), async {
        while status("/ready").await?.status() != 503 {
            tokio::task::yield_now().await;
        }
        Test::Ok(())
    })
    .await??;
    assert_eq!(status("/live").await?.status(), 200);
    assert_eq!(status("/config-version").await?.status(), 503);
    if let Ok(reply) = client.get(&url).send().await {
        assert_eq!(reply.status(), 503);
    }
    assert!(!first.is_finished() && !second.is_finished());
    let report = || {
        reports.call(ControlPlaneRequest {
            msg: Some(Q::RegisterRunner(rig.registration())),
        })
    };
    assert!(matches!(report().await?.msg, Some(R::RegisterRunner(_))));
    if !interrupt {
        rig.runtime.blocked.send_replace(false);
    }
    tokio::time::timeout(Duration::from_secs(8), drained).await??;
    assert!(report().await.is_err());
    assert_eq!(status("/live").await?.status(), 200);
    done.send(()).unwrap();
    let result = process.await?;
    assert!(status("/live").await.is_err());
    if interrupt {
        assert_eq!(result.unwrap_err().kind(), std::io::ErrorKind::TimedOut);
        assert!(first.await?.is_err() && second.await?.is_err());
        let quota = rig.fields(Key::Quota(slice, &rig.inventory.org)).await?;
        assert_eq!((&*quota["used"], &*quota["held"]), ("0", "2"));
        rig.runtime.blocked.send_replace(false);
        // Only the other Pod can reconcile the Runner journal now.
        tokio::time::timeout(Duration::from_secs(20), async {
            loop {
                let quota = rig.fields(Key::Quota(slice, &rig.inventory.org)).await?;
                if quota["used"] == "2" && rig.runner.progress().pending_results == 0 {
                    return Test::Ok(());
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        })
        .await??;
    } else {
        result?;
        assert_eq!(first.await??["box_id"], ids[0]);
        assert_eq!(second.await??["box_id"], ids[1]);
    }
    for (key, id) in keys.iter().zip(ids) {
        let replay = response(
            rig.post("")
                .header("Idempotency-Key", key)
                .json(&json!({"image":"alpine"})),
            201,
        )
        .await?;
        assert_eq!(replay["box_id"], id);
    }
    let quota = rig.fields(Key::Quota(slice, &rig.inventory.org)).await?;
    assert_eq!((&*quota["used"], &*quota["held"]), ("2", "0"));
    assert_eq!(rig.runtime.starts.load(Ordering::Relaxed), 2);
    rig.shutdown().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires isolated PostgreSQL and Envoy"]
async fn runner_only_accepts_the_api_certificate_for_its_environment() -> Test {
    use cp_contracts::dispatch::{
        ListInstancesRequest, RunnerRequest, runner_request::Msg, runner_response::Msg as Reply,
    };
    use cp_rpc::{DispatchClient, tls::MutualTls};
    use rcgen::{BasicConstraints, CertificateParams, IsCa, KeyPair};
    let rig = Rig::start(
        Resources {
            cpu_milli: 2000,
            mem_mib: 4096,
            disk_bytes: 20 << 30,
        },
        Duration::from_secs(5),
    )
    .await?;
    let mut ca = CertificateParams::default();
    ca.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    let signer = KeyPair::generate()?;
    let issuer = ca.self_signed(&signer)?;
    let issue = |name: &str| -> Test<MutualTls> {
        let dir = tempfile::tempdir()?;
        let key = KeyPair::generate()?;
        let cert =
            CertificateParams::new(vec![name.to_owned()])?.signed_by(&key, &issuer, &signer)?;
        fs::write(dir.path().join("rpc-ca.crt"), issuer.pem())?;
        fs::write(dir.path().join("rpc.crt"), cert.pem())?;
        fs::write(dir.path().join("rpc.key"), key.serialize_pem())?;
        Ok(MutualTls::load(dir.path(), name)?)
    };
    let env = &rig.cfg.environment;
    let name = format!("{}.runner.{env}.internal", rig.inventory.runner.runner_id);
    let listener = rig.runner.listen_tls(LOCAL, issue(&name)?).await?;
    let connect = |peer: &str| -> Test<DispatchClient<RunnerRequest>> {
        Ok(DispatchClient::authenticated(
            listener.addr(),
            rig.cfg.rpc.clone(),
            issue(peer)?,
            name.clone(),
        )?)
    };
    let list = RunnerRequest {
        msg: Some(Msg::ListInstances(ListInstancesRequest {
            runner_process_id: rig.runner.process_id().into(),
            cursor: String::new(),
            limit: 1,
        })),
    };
    for peer in [&*name, "api.other.internal"] {
        assert!(connect(peer)?.call(list.clone()).await.is_err());
    }
    let client = connect(&format!("api.{env}.internal"))?;
    for _ in 0..2 {
        let Some(Reply::ListInstances(reply)) = client.call(list.clone()).await?.msg else {
            panic!("expected Runner inventory");
        };
        assert_eq!(reply.runner_process_id, rig.runner.process_id());
        assert!(reply.entries.is_empty());
    }
    listener.shutdown().await?;
    rig.shutdown().await
}
