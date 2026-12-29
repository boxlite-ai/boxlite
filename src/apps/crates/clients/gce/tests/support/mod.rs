use crate::recorder;
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use cp_contracts::dispatch::RegisterRunnerRequest;
use cp_contracts::dispatch::Resources;
use cp_gce::{Cloud, Pool, runner_id};
use jsonwebtoken::{Algorithm, EncodingKey, Header, encode};
use rsa::{RsaPrivateKey, pkcs1::EncodeRsaPrivateKey, rand_core::OsRng, traits::PublicKeyParts};
use serde_json::{Value, json};
use uuid::Uuid;

pub const PROJECT: &str = "example-ultra";
pub const REGION: &str = "us-east5";
pub const ZONE: &str = "us-east5-a";
pub const NAME: &str = "ultra-next-job-0001";
pub const VM_ID: &str = "7235311964832591331";
pub const LOCAL: &str = "10.20.1.15";
pub const MACHINE: &str = "c4-standard-4";
pub const PLAN: &str = "job";

pub fn pool() -> Pool {
    Pool {
        env: "ultra".into(),
        region: REGION.into(),
        project: PROJECT.into(),
        runner_port: 50051,
    }
}
pub fn registration() -> RegisterRunnerRequest {
    RegisterRunnerRequest {
        runner_id: runner_id("ultra", PROJECT, ZONE, VM_ID),
        runner_process_id: Uuid::new_v4().to_string(),
        disk_identity: Uuid::new_v4().to_string(),
        rpc_addr: format!("{LOCAL}:50051"),
        capabilities: vec!["image".into()],
        physical: Some(Resources {
            cpu_milli: 4000,
            mem_mib: 15300,
            disk_bytes: 96 << 30,
        }),
        runtime_version: "1".into(),
        protocol_version: "dispatch-v1".into(),
        supported_wire_formats: vec!["prost-v1".into()],
        image_digest: format!("sha256:{}", "b".repeat(64)),
        binary_digest: format!("sha256:{}", "c".repeat(64)),
        boot_seq: 1,
        stream_epoch: 1,
        ..Default::default()
    }
}
pub fn instance() -> Value {
    let project = format!("https://www.googleapis.com/compute/v1/projects/{PROJECT}");
    let z = format!("{project}/zones/{ZONE}");
    json!({
        "status":"RUNNING","zone":z,"id":VM_ID,"name":NAME,"selfLink":format!("{z}/instances/{NAME}"),
        "machineType":format!("{z}/machineTypes/{MACHINE}"),
        "labels":{"boxlite-plan":PLAN,"boxlite-stage":"ultra","boxlite-channel":"release","boxlite-role":"runner","boxlite-pool":"next"},
        "networkInterfaces":[{"networkIP":LOCAL,"network":format!("{project}/global/networks/ultra"),
            "subnetwork":format!("{project}/regions/{REGION}/subnetworks/ultra")}],
        "serviceAccounts":[{"email":"ultra-runner@example-ultra.iam.gserviceaccount.com"}],
        "disks":[{"boot":true,"source":format!("{z}/disks/system")},
            {"deviceName":"data","autoDelete":false,"diskSizeGb":"100","source":format!("{z}/disks/volume")}],
        "metadata":{"items":[{"key":"boxlite-environment","value":"ultra"},
            {"key":"boxlite-image-digest","value":format!("sha256:{}","b".repeat(64))},
            {"key":"boxlite-native-sha256","value":"a".repeat(64)}]}
    })
}

pub fn sign(key: &EncodingKey, claims: &Value) -> Vec<u8> {
    let mut header = Header::new(Algorithm::RS256);
    header.kid = Some("fixture".into());
    encode(&header, claims, key).unwrap().into_bytes()
}

pub async fn google(id: &str) -> (recorder::Server, Cloud, EncodingKey, Value) {
    let (server, port, key, claims) = google_server(id).await;
    (server, Cloud::loopback(port).unwrap(), key, claims)
}

pub async fn google_server(id: &str) -> (recorder::Server, u16, EncodingKey, Value) {
    let private = RsaPrivateKey::new(&mut OsRng, 2048).unwrap();
    let keys = json!({"keys":[{"kid":"fixture","alg":"RS256","use":"sig","kty":"RSA",
        "n":URL_SAFE_NO_PAD.encode(private.n().to_bytes_be()),"e":URL_SAFE_NO_PAD.encode(private.e().to_bytes_be())}]});
    let key = EncodingKey::from_rsa_der(private.to_pkcs1_der().unwrap().as_bytes());

    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let claims = json!({
        "iss":"https://accounts.google.com","aud":"https://api.ultra.internal/runner",
        "iat":now-60,"exp":now+120,"email":"ultra-runner@example-ultra.iam.gserviceaccount.com",
        "email_verified":true,"google":{"compute_engine":{"project_id":PROJECT,"zone":ZONE,"instance_name":NAME,"instance_id":id}}
    });
    let mut live = instance();
    live["id"] = json!(id);
    let server = recorder::Server::start(move |req| match req.uri().path() {
        "/keys" => recorder::reply(200, keys.to_string()),
        "/token" => {
            assert_eq!(req.headers()["metadata-flavor"], "Google");
            let mut reply = recorder::reply(
                200,
                json!({"expires_in":3600,"token_type":"Bearer","access_token":"workload-test"})
                    .to_string(),
            );
            reply
                .headers_mut()
                .insert("Metadata-Flavor", "Google".parse().unwrap());
            reply
        }
        "/projects/example-ultra/zones/us-east5-a/instances/ultra-next-job-0001" => {
            assert_eq!(req.headers()["authorization"], "Bearer workload-test");
            recorder::reply(200, live.to_string())
        }
        _ => recorder::reply(404, ""),
    })
    .await;
    let address: std::net::SocketAddrV4 =
        server.url.strip_prefix("http://").unwrap().parse().unwrap();
    (server, address.port(), key, claims)
}
