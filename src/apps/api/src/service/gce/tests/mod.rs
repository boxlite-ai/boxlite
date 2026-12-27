use super::*;
use crate::recorder;
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use cp_contracts::dispatch::Resources;
use jsonwebtoken::{EncodingKey, Header, encode};
use rsa::{RsaPrivateKey, pkcs1::EncodeRsaPrivateKey, rand_core::OsRng, traits::PublicKeyParts};
use serde_json::{Value, json};
use uuid::Uuid;

const PROJECT: &str = "example-ultra";
const REGION: &str = "us-east5";
const ZONE: &str = "us-east5-a";
const NAME: &str = "ultra-next-job-0001";
const VM_ID: &str = "7235311964832591331";
const LOCAL: &str = "10.20.1.15";
const MACHINE: &str = "c4-standard-4";
const PLAN: &str = "job";

fn pool() -> Pool {
    Pool {
        env: "ultra".into(),
        region: REGION.into(),
        project: PROJECT.into(),
        runner_port: 50051,
    }
}
fn registration() -> RegisterRunnerRequest {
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
fn instance() -> Value {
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

fn sign(key: &EncodingKey, claims: &Value) -> Vec<u8> {
    let mut header = Header::new(Algorithm::RS256);
    header.kid = Some("fixture".into());
    encode(&header, claims, key).unwrap().into_bytes()
}

async fn google(id: &str) -> (recorder::Server, Cloud, EncodingKey, Value) {
    let private = RsaPrivateKey::new(&mut OsRng, 2048).unwrap();
    let keys = json!({"keys":[{"kid":"fixture","alg":"RS256","use":"sig","kty":"RSA",
        "n":URL_SAFE_NO_PAD.encode(private.n().to_bytes_be()),"e":URL_SAFE_NO_PAD.encode(private.e().to_bytes_be())}]});
    let key = EncodingKey::from_rsa_der(private.to_pkcs1_der().unwrap().as_bytes());

    let now = crate::now() / 1000;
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
    let mut cloud = Cloud::new(Duration::from_secs(3)).unwrap();
    cloud.jwks = format!("{}/keys", server.url);
    cloud.metadata = format!("{}/token", server.url);
    cloud.compute = server.url.clone();
    (server, cloud, key, claims)
}

#[tokio::test]
async fn signed_proof_must_match_the_live_vm_and_authenticated_runner() {
    let (mut server, cloud, key, claims) = google(VM_ID).await;
    let now = crate::now() / 1000;
    let mut r = registration();
    r.identity_proof = sign(&key, &claims);
    assert_eq!(cloud.inspect(&pool(), &r).await.unwrap().disk, "volume");
    for expected in [
        "/keys",
        "/token",
        "/projects/example-ultra/zones/us-east5-a/instances/ultra-next-job-0001",
    ] {
        assert_eq!(server.next().await.1.uri().path(), expected);
    }
    // A valid token for another VM must fail before looking up credentials.
    for (path, bad) in [
        ("/google/compute_engine/instance_id", json!("125")),
        (
            "/google/compute_engine/project_id",
            json!("another-project"),
        ),
        ("/google/compute_engine/zone", json!("us-west1-a")),
        ("/aud", json!("https://api.stage.internal/runner")),
        ("/iss", json!("untrusted")),
        (
            "/email",
            json!("other@example-ultra.iam.gserviceaccount.com"),
        ),
        ("/email_verified", json!(false)),
        ("/exp", json!(now - 1)),
        ("/iat", json!(now + 60)),
    ] {
        let mut wrong = claims.clone();
        *wrong.pointer_mut(path).unwrap() = bad;
        r.identity_proof = sign(&key, &wrong);
        assert!(
            matches!(cloud.inspect(&pool(),&r).await,Err(e) if e.status == 403),
            "{path}"
        );
        assert_eq!(server.next().await.1.uri().path(), "/keys");
    }
    r.identity_proof = sign(&key, &claims);
    let i = r.identity_proof.len() - 8;
    r.identity_proof[i] ^= 1;
    assert!(cloud.inspect(&pool(), &r).await.is_err());
}

fn inspect(r: &RegisterRunnerRequest, value: Value) -> ResultOf<Instance> {
    let vm = Identity {
        instance_id: VM_ID.into(),
        instance_name: NAME.into(),
        zone: ZONE.into(),
        project_id: PROJECT.into(),
    };
    Instance::check(&pool(), vm, r, value)
}

#[test]
fn live_vm_proof_requires_one_internal_interface_and_a_retained_data_disk() {
    let r = registration();
    assert!(inspect(&r, instance()).is_ok());
    for (path, bad) in [
        ("/status", json!("TERMINATED")),
        ("/id", json!("13")),
        ("/name", json!("different")),
        ("/networkInterfaces/0/networkIP", json!("10.10.0.5")),
        ("/serviceAccounts/0/email", json!("other")),
        ("/networkInterfaces/0/subnetwork", json!("other")),
        ("/labels/boxlite-pool", json!("other")),
        ("/labels/boxlite-channel", json!("mock")),
        ("/labels/boxlite-plan", json!("old")),
        ("/disks/1/deviceName", json!("other")),
        ("/disks/1/autoDelete", json!(true)),
        ("/disks/1/source", json!("other")),
        ("/metadata/items/1/value", json!("other")),
    ] {
        let mut vm = instance();
        *vm.pointer_mut(path).unwrap() = bad;
        assert!(inspect(&r, vm).is_err(), "{path}");
    }
    let mut public = instance();
    public["networkInterfaces"][0]["accessConfigs"] = json!([{}]);
    assert!(inspect(&r, public).is_err());
    let mut wrong = r.clone();
    wrong.rpc_addr = format!("{LOCAL}:8443");
    assert!(inspect(&wrong, instance()).is_err());
}

fn batch(r: &RegisterRunnerRequest) -> Value {
    json!({"project":PROJECT,"region":REGION,"pool_id":pool().id(),"plan_id":PLAN,"request_id":"request",
        "config_version":7,"count":1,"native":{"runtime":"a".repeat(64),"image":r.image_digest},
        "binary_digest":r.binary_digest,
        "candidate":{"zone":ZONE,"machine":MACHINE,"capabilities":["image"],
            "physical":{"cpu_milli":4000,"memory_mib":16384,"disk_bytes":100u64<<30}}})
}

mod registration;
mod reports;
