use super::*;
use serde_json::{Value, json};

#[path = "../tests/support/mod.rs"]
mod fixture;
use fixture::*;

fn live(value: Value) -> ResultOf<Instance> {
    let vm = Identity {
        instance_id: VM_ID.into(),
        instance_name: NAME.into(),
        zone: ZONE.into(),
        project_id: PROJECT.into(),
    };
    Instance::check(&pool(), vm, value)
}

fn inspect(r: &RegisterRunnerRequest, value: Value) -> ResultOf<Instance> {
    live(value)?.bind_registration(&pool(), r)
}

#[test]
fn live_vm_proof_requires_one_internal_interface_and_a_retained_data_disk() {
    let r = registration();
    assert!(inspect(&r, instance()).is_ok());
    let max_gib = u64::MAX >> 30;
    let mut vm = instance();
    vm["disks"][1]["diskSizeGb"] = json!(max_gib.to_string());
    assert_eq!(inspect(&r, vm).unwrap().disk_bytes, max_gib << 30);
    // Wrapping these byte counts would yield zero and one GiB respectively.
    for size in [max_gib + 1, max_gib + 2] {
        let mut vm = instance();
        vm["disks"][1]["diskSizeGb"] = json!(size.to_string());
        assert_eq!(inspect(&r, vm).unwrap_err(), Error::Denied);
    }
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
    let mut unbound = r;
    unbound.disk_identity.clear();
    assert!(inspect(&unbound, instance()).is_err());
}

#[test]
fn pre_bind_evidence_still_requires_an_unambiguous_private_native_vm() {
    assert!(live(instance()).is_ok());
    for (path, bad) in [
        ("/networkInterfaces/0/networkIP", json!("203.0.113.15")),
        ("/networkInterfaces/0/ipv6AccessConfigs", json!([{}])),
        ("/labels/boxlite-host", json!("123")),
        ("/labels/boxlite-role", json!("api")),
        ("/metadata/items/0/value", json!("stage")),
        ("/metadata/items/2/value", json!("broken")),
        ("/disks/0/source", instance()["disks"][1]["source"].clone()),
        ("/disks/1/diskSizeGb", json!("0")),
        ("/disks/1/boot", json!(true)),
    ] {
        let mut vm = instance();
        let (base, field) = path.rsplit_once('/').unwrap();
        vm.pointer_mut(base).unwrap()[field] = bad;
        assert_eq!(live(vm).unwrap_err(), Error::Denied, "{path}");
    }
    for field in [
        "/metadata/items",
        "/networkInterfaces",
        "/serviceAccounts",
        "/disks",
    ] {
        let mut vm = instance();
        let list = vm.pointer_mut(field).unwrap().as_array_mut().unwrap();
        list.push(list[0].clone());
        assert_eq!(live(vm).unwrap_err(), Error::Denied, "{field}");
    }
}

#[tokio::test]
async fn issuer_requires_a_dedicated_csr_bound_audience_and_the_live_vm() {
    let (mut server, cloud, key, mut claims) = google(VM_ID).await;
    let audience = format!(
        "https://autoscaler.ultra.internal:8443/internal/runner/certificate/issue/{}/{}",
        uuid::Uuid::new_v4(),
        "b".repeat(64)
    );
    let verify = |claims: &Value| String::from_utf8(sign(&key, claims)).unwrap();
    let jwt = verify(&claims);
    assert_eq!(
        cloud
            .verify_issuance(&pool(), &jwt, &audience)
            .await
            .unwrap_err(),
        Error::Denied
    );
    assert_eq!(server.next().await.1.uri().path(), "/keys");
    assert_eq!(
        cloud
            .verify_issuance(&pool(), &jwt, "https://api.ultra.internal/runner")
            .await
            .unwrap_err(),
        Error::Denied
    );
    claims["aud"] = json!(audience);
    let bound = verify(&claims);
    assert_eq!(
        cloud
            .verify_issuance(&pool(), &bound, &format!("{audience}0"))
            .await
            .unwrap_err(),
        Error::Denied
    );
    let vm = cloud
        .verify_issuance(&pool(), &bound, &audience)
        .await
        .unwrap();
    assert_eq!(vm.runner_id, runner_id("ultra", PROJECT, ZONE, VM_ID));
    assert_eq!(vm.private_ip.to_string(), LOCAL);
    assert_eq!(vm.boot_disk, "system");
    assert_eq!(vm.disk, "volume");
    assert_eq!(vm.disk_bytes, 100 << 30);
    assert_eq!(vm.plan, PLAN);
    assert_eq!(vm.runtime, "a".repeat(64));
    assert_eq!(vm.image_digest, format!("sha256:{}", "b".repeat(64)));
    let mut request = registration();
    request.identity_proof = bound.into_bytes();
    assert_eq!(
        cloud.inspect(&pool(), &request).await.unwrap_err(),
        Error::Denied
    );
    claims["google"]["compute_engine"]["instance_id"] = json!("12345");
    assert_eq!(
        cloud
            .verify_issuance(&pool(), &verify(&claims), &audience)
            .await
            .unwrap_err(),
        Error::Denied
    );
}

#[test]
fn live_package_requires_all_boot_pins_and_keeps_upgrade_identity_separate() {
    let mut value = instance();
    let items = value["metadata"]["items"].as_array_mut().unwrap();
    items.extend([
        json!({"key":"boxlite-native-package-uri","value":"gs://ultra-releases/releases/v1/runner-next.tar.gz"}),
        json!({"key":"boxlite-native-package-sha256","value":"d".repeat(64)}),
        json!({"key":"boxlite-native-binary-digest","value":format!("sha256:{}", "e".repeat(64))}),
    ]);
    let r = registration();
    let observed = inspect(&r, value.clone()).unwrap().program.unwrap();
    // API decides whether the new process is an accepted upgrade.
    assert_ne!(observed.binary_digest, r.binary_digest);
    assert_eq!(observed.image, r.image_digest);
    assert_eq!(observed.sha256, "d".repeat(64));
    for index in 0..6 {
        let mut bad = value.clone();
        bad["metadata"]["items"]
            .as_array_mut()
            .unwrap()
            .remove(index);
        assert_eq!(live(bad).unwrap_err(), Error::Denied);
        let mut duplicate = value.clone();
        let items = duplicate["metadata"]["items"].as_array_mut().unwrap();
        items.push(items[index].clone());
        assert_eq!(live(duplicate).unwrap_err(), Error::Denied);
    }
    for bad in [
        "gs://ultra-mock-test/releases/v1/runner-next.tar.gz",
        "gs://ultra-releases/releases/mock-v1/runner-next.tar.gz",
        "gs://ultra-releases/releases/%2f/runner-next.tar.gz",
        "gs://ultra-releases/releases/a/runner-next.tar.gz?sig=token",
        "gs://ultra-releases/releases/../runner-next.tar.gz",
    ] {
        value["metadata"]["items"][3]["value"] = json!(bad);
        assert_eq!(live(value.clone()).unwrap_err(), Error::Denied);
    }
}
