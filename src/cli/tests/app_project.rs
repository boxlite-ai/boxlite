//! Exercise the public App project commands with a real CLI process and a local platform endpoint.

use axum::{
    Router,
    body::{Body, to_bytes},
    extract::Request,
    http::{Method, Response, StatusCode},
    response::IntoResponse,
};
use flate2::{Compression, write::GzEncoder};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    fs,
    path::Path,
    sync::{Arc, Mutex},
};
use tokio::net::TcpListener;

const PROJECT: &str = r#"[app]
name = "shop"
[runtime]
image = "base"
[[service]]
name = "web"
command = "./serve"
port = 3000
[database]
migrations = "schema"
[env.staging.runtime]
size = "large"
"#;
const SQL: &str = "select 1;";
const ASSET: &[u8] = b"source-code";
const DEPLOY_KEY: &str = "4ee86618-4850-444d-8f88-f1524a6c6fbd";

#[derive(Default)]
struct Platform {
    requests: Vec<(Method, String)>,
    manifest: Vec<Value>,
    upload: Vec<u8>,
    plan: Value,
    deployments: Vec<(Value, String)>,
    public: bool,
    received_cursor: bool,
    events: u32,
}
fn archived_project() -> Vec<u8> {
    let gzip = GzEncoder::new(Vec::new(), Compression::default());
    let mut archive = tar::Builder::new(gzip);
    let mut header = tar::Header::new_gnu();
    header.set_size(PROJECT.len() as u64);
    header.set_mode(0o644);
    header.set_cksum();
    archive
        .append_data(&mut header, "boxlite.toml", PROJECT.as_bytes())
        .unwrap();
    archive.into_inner().unwrap().finish().unwrap()
}
async fn platform() -> (String, Arc<Mutex<Platform>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}/api/v1/org", listener.local_addr().unwrap());
    let state = Arc::new(Mutex::new(Platform::default()));
    let data = state.clone();
    let app=Router::new().fallback(move |request:Request|{
        let state=data.clone();
        async move{
            let (request,body)=request.into_parts();let bytes=to_bytes(body,1024*1024).await.unwrap();
            let payload=serde_json::from_slice::<Value>(&bytes).unwrap_or(Value::Null);
            let route=request.uri.path().strip_prefix("/api/v1/org").unwrap();
            let mut data=state.lock().unwrap();data.requests.push((request.method.clone(),route.to_string()));
            let env="/apps/shop/envs/staging";let path=route.strip_prefix(env).unwrap_or(route);
            let reply=match (request.method,path){
                (Method::POST,"/apps")=>json!({"name":"shop"}),
                (Method::GET,"/apps/shop")=>json!({"name":"shop","envs":[{"name":"staging","spec_version":2}],"sign_in_providers":[]}),
                (Method::GET,"")=>json!({"live_deployment":{"release":7}}),
                (Method::GET,"/context")=>json!({"live":{"deployment":7},"database":{"status":"ready"},"next_actions":[]}),
                (Method::GET,"/probe")=>json!({"ok":true,"path":"/healthz","status":200}),
                (Method::GET,"/db/applied")=>json!([]),
                (Method::POST,"/plan")=>{
                    data.plan=payload;
                    let changes=if data.public{json!([{"kind":"~","path":"access","from":"private","to":"public"}])}else{json!([{"kind":"+","path":"database"}])};
                    json!({"latest_version":2,"stale":false,"changes":changes,"warnings":[],"errors":[]})
                }
                (Method::POST,"/apps/shop/uploads")=>{
                    data.manifest=payload["manifest"].as_array().unwrap().clone();
                    json!({"upload_id":"upload1","missing":[format!("{:x}",Sha256::digest(ASSET))]})
                }
                (Method::PUT,name) if name.starts_with("/apps/shop/uploads/upload1/files/")=>{
                    data.upload=bytes.to_vec();json!({"sha256":format!("{:x}",Sha256::digest(&bytes)),"bytes":bytes.len(),"deduped":false})
                }
                (Method::POST,"/apps/shop/uploads/upload1/complete")=>json!({"snapshot_id":"snap1","files":3,"bytes":42}),
                (Method::POST,"/deployments")=>{
                    let key=request.headers.get("idempotency-key").unwrap().to_str().unwrap().to_owned();
                    if uuid::Uuid::try_parse(&key).is_err() {
                        return StatusCode::BAD_REQUEST.into_response();
                    }
                    data.deployments.push((payload.clone(),key));data.events=0;
                    json!({"number":7,"status":"queued","kind":payload["kind"]})
                }
                (Method::GET,"/deployments/7/events")=>{
                    data.events+=1;
                    let content=if data.events==1 {"id: 42\nevent: step\ndata: {\"name\":\"upload\",\"status\":\"done\"}\n\n".to_owned()}
                    else {data.received_cursor=request.headers.get("last-event-id").is_some_and(|id|id=="42");
                        let (last,_)=data.deployments.last().unwrap();
                        format!("event: done\ndata: {}\n\n",json!({"status":"live","deployment":{"number":7,"kind":last["kind"],"status":"live","spec_version":3}}))};
                    return Response::builder().header("content-type","text/event-stream").body(Body::from(content)).unwrap()
                }
                (Method::GET,"/deployments/7")=>json!({"number":7,"kind":"deploy","status":if data.events==1{"building"}else{"live"},"spec_version":3,"build_warnings":[]}),
                (Method::GET,"/spec")=>json!({"app":"shop","version":4,"runtime":{"image":"base"},"services":[{"name":"web","command":"serve","port":8080}]}),
                (Method::GET,"/deployments")=>json!([{"number":7,"kind":"deploy","status":"live","snapshot_id":"snap1"}]),
                (Method::GET,"/deployments/7/source")=>return Response::builder().header("content-type","application/gzip").body(Body::from(archived_project())).unwrap(),
                _=>return StatusCode::NOT_FOUND.into_response(),
            };
            axum::Json(reply).into_response()
        }
    });
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (base, state)
}
async fn run(cwd: &Path, url: &str, args: &[&str], exit: i32) -> Value {
    let output = tokio::process::Command::new(assert_cmd::cargo::cargo_bin!("boxlite"))
        .current_dir(cwd)
        .env_clear()
        .env("BOXLITE_TELEMETRY", "off")
        .env("PATH", "")
        .env("HOME", cwd)
        .env("BOXLITE_API_URL", url)
        .env("BOXLITE_API_KEY", "fixture-org-key")
        .args(["app", "--json"])
        .args(args)
        .output()
        .await
        .unwrap();
    assert_eq!(
        output.status.code(),
        Some(exit),
        "{args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(if exit == 0 {
        &output.stdout
    } else {
        &output.stderr
    })
    .unwrap()
}

#[tokio::test]
async fn app_project_deploys_and_restores_source_without_node() {
    let (api, state) = platform().await;
    let dir = tempfile::tempdir().unwrap();
    let project = dir.path().join("local");
    fs::create_dir(&project).unwrap();
    let missing = run(&project, &api, &["deploy", "--check"], 7).await;
    assert_eq!(missing["error"]["code"], "invalid_manifest");
    assert!(state.lock().unwrap().requests.is_empty());
    let init = run(
        &project,
        &api,
        &["--env", "staging", "init", "shop", "--create"],
        0,
    )
    .await;
    assert_eq!(init["base_version"], 2);
    fs::write(project.join("boxlite.toml"), PROJECT).unwrap();
    fs::create_dir(project.join("schema")).unwrap();
    fs::write(project.join("schema/0001_init.sql"), SQL).unwrap();
    fs::write(project.join(".env"), "PRIVATE=fixture").unwrap();
    fs::write(project.join("main.bin"), ASSET).unwrap();
    let dry = run(&project, &api, &["deploy", "--dry-run"], 0).await;
    assert_eq!(dry["upload"]["new_bytes"], ASSET.len());
    {
        let state = state.lock().unwrap();
        assert!(state.upload.is_empty() && state.deployments.is_empty());
        assert!(!state.manifest.iter().any(|f| f["path"] == ".env"));
        assert_eq!(state.plan["manifest"]["runtime"]["size"], "large");
        assert_eq!(state.plan["base_version"], 2);
        assert_eq!(
            state.plan["migrations"][0],
            json!({"file":"0001_init.sql","sql":SQL,"sha256":format!("{:x}",Sha256::digest(SQL))})
        );
    }
    let queued = run(
        &project,
        &api,
        &["deploy", "--detach", "--idempotency-key", DEPLOY_KEY],
        0,
    )
    .await;
    assert_eq!(queued["status"], "queued");
    {
        let state = state.lock().unwrap();
        assert_eq!(state.upload, ASSET);
        let (req, key) = &state.deployments[0];
        assert_eq!(
            (req["snapshot_id"].as_str(), key.as_str()),
            (Some("snap1"), DEPLOY_KEY)
        );
    }
    let config = run(&project, &api, &["deploy", "--config-only", "--yes"], 0).await;
    assert_eq!(config["applied"], true);
    assert_eq!(config["serving"], true);
    {
        let data = state.lock().unwrap();
        assert!(data.received_cursor);
        let (req, _) = data.deployments.last().unwrap();
        assert_eq!(req["kind"], "apply");
        assert!(req.get("snapshot_id").is_none());
        assert_eq!(
            data.requests
                .iter()
                .filter(|(_, p)| p == "/apps/shop/uploads")
                .count(),
            2
        );
    }
    let link: Value =
        serde_json::from_slice(&fs::read(project.join(".boxlite/link.json")).unwrap()).unwrap();
    assert_eq!(link["base_version"], 3);
    run(&project, &api, &["deploy", "--detach"], 0).await;
    {
        let state = state.lock().unwrap();
        let apply_key = &state.deployments[1].1;
        let deploy_key = &state.deployments[2].1;
        assert_ne!(apply_key, deploy_key);
    }
    let pull = run(&project, &api, &["init", "--pull"], 0).await;
    assert_eq!(pull["version"], 4);
    assert_eq!(
        fs::read_to_string(project.join("boxlite.toml.bak")).unwrap(),
        PROJECT
    );
    let clone = run(
        dir.path(),
        &api,
        &["--env", "staging", "init", "shop", "--clone"],
        0,
    )
    .await;
    assert_eq!(clone["deployment"], 7);
    assert_eq!(
        fs::read_to_string(dir.path().join("shop/boxlite.toml")).unwrap(),
        PROJECT
    );
}

#[tokio::test]
async fn app_project_reports_local_failures_and_warns_without_marking_pending_migrations_as_errors()
{
    let (api, state) = platform().await;
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path();
    run(cwd, &api, &["--env", "staging", "init", "shop"], 0).await;
    fs::write(cwd.join("boxlite.toml"), "[unexpected]\nfield=4").unwrap();
    let bad = run(cwd, &api, &["status", "--diagnostics"], 0).await;
    assert_eq!(bad["ok"], false);
    assert!(
        bad["problems"]
            .as_array()
            .unwrap()
            .iter()
            .any(|p| p["id"] == "manifest"
                && p["severity"] == "error"
                && p["evidence"].as_array().is_some())
    );
    fs::write(
        cwd.join("boxlite.toml"),
        format!("access = \"public\"\n{PROJECT}"),
    )
    .unwrap();
    fs::create_dir(cwd.join("schema")).unwrap();
    fs::write(cwd.join("schema/0001_go.sql"), SQL).unwrap();
    let warnings = run(cwd, &api, &["status", "--diagnostics"], 0).await;
    assert_eq!(warnings["ok"], true);
    assert!(
        warnings["problems"]
            .as_array()
            .unwrap()
            .iter()
            .any(|p| p["id"] == "pending_migrations" && p["severity"] == "warn")
    );
    state.lock().unwrap().public = true;
    for args in [vec!["deploy", "--config-only"], vec!["deploy", "--detach"]] {
        let err = run(cwd, &api, &args, 10).await;
        assert_eq!(err["error"]["code"], "confirmation_required");
        assert!(err["error"]["message"].as_str().unwrap().contains("public"));
    }
    assert!(state.lock().unwrap().deployments.is_empty());
}
