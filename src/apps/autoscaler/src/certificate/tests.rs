use super::*;
use cp_contracts::dispatch::{ControlPlaneRequest, Dispatch, RunnerRequest};
use cp_rpc::tls::MutualTls;
use rcgen::{CertificateParams, DistinguishedName, DnType, KeyPair};
use serde_json::json;
use std::{fs, os::unix::fs::PermissionsExt, path::PathBuf, process::Command};

#[tokio::test]
async fn only_an_absent_issuer_setting_disables_enrollment() -> Result<()> {
    if std::env::var_os("CP_TEST_ISSUER_CHILD").is_some() {
        let mut cfg: Config = serde_json::from_str(include_str!("../../tests/fixtures/gcp.json"))?;
        cfg.environment = "ultra".into();
        let result = timeout(Duration::from_millis(50), serve(&cfg, "")).await;
        if std::env::var_os("CP_RUNNER_ISSUER").is_none() {
            assert!(result.is_err());
        } else {
            assert_eq!(result?.unwrap_err().to_string(), "invalid issuer mode");
        }
        return Ok(());
    }

    // Isolate the process environment from concurrent startup tests.
    for value in [None, Some(""), Some("0"), Some("true"), Some("01")] {
        let mut child = Command::new(std::env::current_exe()?);
        child.env_clear().env("CP_TEST_ISSUER_CHILD", "1").args([
            "--exact",
            "certificate::tests::only_an_absent_issuer_setting_disables_enrollment",
        ]);
        if let Some(value) = value {
            child.env("CP_RUNNER_ISSUER", value);
        }
        let output = child.output()?;
        assert!(
            output.status.success() && String::from_utf8_lossy(&output.stdout).contains("1 passed")
        );
    }
    Ok(())
}

fn pool() -> Pool {
    Pool {
        env: "ultra".into(),
        project: "example-ultra".into(),
        region: "us-east5".into(),
        runner_port: 0,
    }
}

fn machine(id: &str) -> Instance {
    Instance {
        runner_id: cp_gce::runner_id("ultra", "example-ultra", "us-east5-a", id),
        zone: "us-east5-a".into(),
        name: format!("ultra-next-test-{id}"),
        id: id.into(),
        plan: "test".into(),
        private_ip: "10.0.0.2".parse().unwrap(),
        boot_disk: "system".into(),
        disk: "data".into(),
        disk_bytes: 1 << 30,
        machine: "small".into(),
        runtime: "a".repeat(64),
        program: None,
        image_digest: format!("sha256:{}", "b".repeat(64)),
    }
}

struct Local;
impl Evidence for Local {
    async fn verify(&self, _: &Pool, jwt: &str, audience: &str) -> cp_gce::ResultOf<Instance> {
        if jwt != "fixture.jwt.proof"
            || !audience.starts_with(&format!("https://{DOMAIN}:8443{PATH}/"))
        {
            return Err(cp_gce::Error::Denied);
        }
        Ok(machine("2501"))
    }
}

fn csr(names: &[&str]) -> String {
    let key = KeyPair::generate().unwrap();
    let mut params =
        CertificateParams::new(names.iter().map(|s| s.to_string()).collect::<Vec<_>>()).unwrap();
    params.distinguished_name = DistinguishedName::new();
    params.distinguished_name.push(DnType::CommonName, names[0]);
    params.serialize_request(&key).unwrap().pem().unwrap()
}

#[test]
fn require_a_signed_request_with_one_runner_san() {
    use x509_cert::{
        der::{DecodePem, EncodePem, pem::LineEnding},
        request::CertReq,
    };
    let name = "runner.runner.ultra.internal";
    let valid = csr(&[name]);
    assert!(RequestKey::parse(&valid).is_ok());
    for names in [
        vec![name, "api.ultra.internal"],
        vec!["*.runner.ultra.internal"],
        vec!["runner.runner.stage.internal"],
    ] {
        assert!(RequestKey::parse(&csr(&names)).is_err());
    }
    let mut forged = CertReq::from_pem(&valid).unwrap();
    forged.signature = CertReq::from_pem(csr(&[name])).unwrap().signature;
    assert!(RequestKey::parse(&forged.to_pem(LineEnding::LF).unwrap()).is_err());
}

fn initialize(path: &Path) -> Result<PathBuf> {
    let password = path.join("passphrase");
    fs::write(&password, Uuid::new_v4().to_string())?;
    fs::set_permissions(&password, fs::Permissions::from_mode(0o600))?;
    let bundle = path.join("bundle");
    let status = Command::new("python3")
        .current_dir("../deploy")
        // Model an offline custodian in a disposable directory, even on CI.
        .env_remove("GITHUB_ACTIONS")
        .env("PYTHONPATH", "..:.")
        .env("CP_CERT_PASSPHRASE_FILE", password)
        .args([
            "-B",
            "-m",
            "cpctrl",
            "--env",
            "ultra",
            "--output",
            "json",
            "cert",
            "init",
            "--directory",
        ])
        .arg(&bundle)
        .arg("--offline")
        .arg(path.join("offline"))
        .stdout(std::process::Stdio::null())
        .status()?;
    assert!(status.success());
    Ok(bundle)
}

async fn setup(db: &Database) -> Result<()> {
    for migration in [
        include_str!("../../../migrations/0001_control_plane.sql"),
        include_str!("../../../migrations/0002_scaler.sql"),
        include_str!("../../../migrations/0005_runner_certificate.sql"),
        include_str!("../../../migrations/0005_runner_certificate.sql"),
    ] {
        sqlx::raw_sql(migration).execute(db.pool()).await?;
    }
    sqlx::query("SELECT cp_init_next_pool('ultra','us-east5')")
        .execute(db.pool())
        .await?;
    let vm = machine("2501");
    let spec = json!({"project":pool().project,"region":pool().region,"pool_id":pool().id(),
        "plan_id":"test","request_id":"create","config_version":1,"template_id":"template",
        "candidate":{"zone":vm.zone,"machine":vm.machine,"physical":{"cpu_milli":1000,"memory_mib":100,"disk_bytes":1024},
        "cost":1,"charges":{},"capabilities":[]},"count":2,"tag":"test","manifest_sha256":"c".repeat(64),
        "binary_digest":vm.image_digest,"native":{"runtime":vm.runtime,"image":vm.image_digest},
        "system_image":{"id":"1","path":"boot"},"data_image":{"id":"2","path":"data"},"body":{}});
    let mut targets = json!({});
    for vm in [vm, machine("2502")] {
        targets[&vm.id] = json!([vm.name, vm.zone, vm.boot_disk, vm.disk]);
    }
    sqlx::query("INSERT INTO scaling_plan(plan_id,request_id,region_id,target_count,status,revision,env,
        pool_id,action,config_version,request_spec,summary) VALUES
        ('test','create','us-east5',2,'submitting',1,'ultra',$1,'create',1,$2::text::jsonb,$3::text::jsonb)")
        .bind(pool().id()).bind(spec.to_string()).bind(json!({"issuer_targets":targets}).to_string())
        .execute(db.pool()).await?;
    Ok(())
}

async fn round_trip<D: Dispatch + Default>(
    client: (&str, MutualTls),
    server: (&str, MutualTls),
) -> Result<()>
where
    D::Reply: Default,
{
    let expected = client.0.to_owned();
    let listener = cp_rpc::Server::dispatch_on(
        "127.0.0.1:0".parse()?,
        Default::default(),
        Some(server.1),
        move |peer| {
            if peer != Some(expected.as_str()) {
                return Err(std::io::ErrorKind::PermissionDenied.into());
            }
            Ok(|_: D| async { Ok(D::Reply::default()) })
        },
    )
    .await?;
    let rpc = cp_rpc::DispatchClient::authenticated(
        listener.addr(),
        Default::default(),
        client.1,
        server.0.to_owned(),
    )?;
    rpc.call(D::default()).await?;
    drop(rpc);
    listener.shutdown().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "make cp-local-check creates an isolated PostgreSQL instance"]
async fn bootstrap() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let dir = tmp.path().canonicalize()?;
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o700))?;
    let bundle = initialize(&dir)?;
    let host = dir.join("host");
    let url = std::env::var("CP_DATABASE_URL")?;
    let mut local = url::Url::parse(&url)?;
    assert!(
        local.host_str() == Some("127.0.0.1") && local.path() == "/cp" && local.query().is_none()
    );
    let admin = Database::connect(&url, &Default::default()).await?;
    let schema = format!("issuer_{}", Uuid::new_v4().simple());
    // Schema identifiers cannot be bound. The suffix is a local UUID in hex.
    sqlx::query(sqlx::AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
        .execute(admin.pool())
        .await?;
    local
        .query_pairs_mut()
        .append_pair("options", &format!("-csearch_path={schema}"));
    let db = Database::connect(local.as_str(), &Default::default()).await?;
    let second = Database::connect(local.as_str(), &Default::default()).await?;
    setup(&db).await?;
    let vm = machine("2501");
    let endpoint = |db| {
        Endpoint::load(
            pool(),
            Local,
            db,
            &bundle.join("ultra-runner-issuer"),
            &bundle.join("ultra-autoscaler-tls"),
        )
    };
    let name = format!("{}.runner.ultra.internal", vm.runner_id);
    let api = "api.ultra.internal";
    let api_tls = MutualTls::load(&bundle.join("ultra-api-tls"), api)?;
    let mut original = None;
    for replica in [db.clone(), second.clone()] {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let port = listener.local_addr()?.port();
        let server = tokio::spawn(endpoint(replica)?.listen(listener));
        let boot = || {
            Command::new("python3")
                .args(["-B", "../deploy/tests/issuer_client.py"])
                .arg(&bundle)
                .arg(&host)
                .arg(port.to_string())
                .arg(&vm.runner_id)
                .status()
        };
        assert!(boot()?.success());
        let tls = MutualTls::load(&host, &name)?;
        round_trip::<ControlPlaneRequest>((&name, tls.clone()), (api, api_tls.clone())).await?;
        round_trip::<RunnerRequest>((api, api_tls.clone()), (&name, tls)).await?;
        assert!(MutualTls::load(&host, "api.ultra.internal").is_err());
        let chain = fs::read(host.join("rpc.crt"))?;
        server.abort();
        assert!(boot()?.success(), "restart must not contact issuer");
        if let Some(previous) = original.take() {
            assert!(chain == previous, "lost response changed certificate");
        } else {
            original = Some(chain);
            // Preserve the request and key but lose the initial response.
            fs::remove_file(host.join("rpc.crt"))?;
        }
    }
    let ca = endpoint(db.clone())?.ca;
    let scope = pool();
    let other = machine("2502");
    let key = RequestKey::parse(&csr(&[&format!(
        "{}.runner.ultra.internal",
        other.runner_id
    )]))?;
    let id = Uuid::new_v4().to_string();
    let issue = |database| store::enroll(database, &scope, &other, &id, &key, &ca);
    let mut mismatched = machine("2502");
    mismatched.disk.push_str("-other");
    assert!(matches!(
        store::enroll(&db, &scope, &mismatched, &id, &key, &ca).await,
        Err(Status::FORBIDDEN)
    ));
    let unconfirmed = machine("2503");
    let pending_key = RequestKey::parse(&csr(&[&format!(
        "{}.runner.ultra.internal",
        unconfirmed.runner_id
    )]))?;
    assert!(matches!(
        store::enroll(&db, &scope, &unconfirmed, &id, &pending_key, &ca).await,
        Err(Status::SERVICE_UNAVAILABLE)
    ));
    let (a, b) = tokio::join!(issue(&db), issue(&second));
    assert!(a.is_ok() && a == b);
    let replacement = RequestKey::parse(&csr(&[&key.name]))?;
    assert!(matches!(
        store::enroll(&db, &scope, &other, &id, &replacement, &ca).await,
        Err(Status::CONFLICT)
    ));
    assert!(matches!(
        store::enroll(&db, &scope, &vm, &id, &key, &ca).await,
        Err(Status::FORBIDDEN)
    ));
    assert!(matches!(
        store::enroll(&db, &scope, &other, "different", &key, &ca).await,
        Err(Status::CONFLICT)
    ));
    let count: i64 =
        sqlx::query_scalar("SELECT count(DISTINCT serial_number) FROM runner_certificate")
            .fetch_one(db.pool())
            .await?;
    assert_eq!(count, 2);
    let mut different_ca = endpoint(second.clone())?.ca;
    different_ca.id = "foreign".into();
    assert!(matches!(
        store::enroll(&db, &scope, &other, &id, &key, &different_ca).await,
        Err(Status::FORBIDDEN)
    ));
    sqlx::query("UPDATE runner_certificate SET revoked_at=now()")
        .execute(db.pool())
        .await?;
    assert!(matches!(issue(&second).await, Err(Status::FORBIDDEN)));
    db.close().await?;
    second.close().await?;
    sqlx::query(sqlx::AssertSqlSafe(format!("DROP SCHEMA {schema} CASCADE")))
        .execute(admin.pool())
        .await?;
    admin.close().await?;
    Ok(())
}
