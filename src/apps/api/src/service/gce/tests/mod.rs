use super::*;
use cp_contracts::dispatch::RegisterRunnerRequest;
use cp_gce::runner_id;
use serde_json::{Value, json};
use uuid::Uuid;

#[path = "../../../../../crates/clients/gce/tests/support/mod.rs"]
mod fixture;
use fixture::*;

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
            matches!(cloud.inspect(&pool(),&r).await,Err(e) if credentials_error(e).status == 403),
            "{path}"
        );
        assert_eq!(server.next().await.1.uri().path(), "/keys");
    }
    r.identity_proof = sign(&key, &claims);
    let i = r.identity_proof.len() - 8;
    r.identity_proof[i] ^= 1;
    assert!(cloud.inspect(&pool(), &r).await.is_err());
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
