use super::*;
use sha2::{Digest, Sha256};

const MOCK: &str = "mock-v1.0.0";

fn ultra() -> Config {
    serde_json::from_str(
        &include_str!("../../../tests/fixtures/gcp.json")
            .replace("next-dev-v1", "ultra-runner-v1")
            .replace("next-dev", "ultra")
            .replace("dev", "ultra")
            .replace("example-next", "example-ultra")
            .replace("example-releases", "ultra-mock-releases"),
    )
    .unwrap()
}

fn manifest() -> Value {
    let mut value: Value = serde_json::from_slice(MANIFEST).unwrap();
    value["tag"] = json!(MOCK);
    value["mock_environment"] = json!("ultra");
    let a = &mut value["runner_next"];
    a["package_uri"] = json!(format!(
        "gs://ultra-mock-releases/releases/{MOCK}/runner-next.tar.gz"
    ));
    for field in ["system_image", "data_image"] {
        a[field]["path"] = json!(format!(
            "projects/example-ultra/global/images/ultra-mock-{}",
            field.split('_').next().unwrap()
        ));
    }
    value
}

fn isolated(value: Value) -> (Cloud, String) {
    let mut c = Cloud::local(ultra(), "http://127.0.0.1:1").unwrap();
    let sha = format!("{:x}", Sha256::digest(value.to_string().as_bytes()));
    c.transport.mock = Some(Arc::new(move |method, path, _, _| {
        assert_eq!(method, Method::GET);
        if path.ends_with("release-candidate.json") {
            return Ok(serde_json::to_vec(&value)?);
        }
        if path.ends_with("instanceTemplates/ultra-runner-v1") {
            return Ok(include_str!("../../../tests/fixtures/template.json")
                .replace("next-dev-v1", "ultra-runner-v1")
                .replace("next-dev", "ultra")
                .replace("cp-dev-runner", "ultra-runner")
                .replace("example-next", "example-ultra")
                .into_bytes());
        }
        Ok(serde_json::to_vec(
            &json!({"diskSizeGb":"20","status":"READY","id":if path.ends_with("-system") || path.contains("ultra-runner-next-pkg1-") {"1234"}else{"1235"}}),
        )?)
    }));
    (c, sha)
}

#[test]
fn no_existing_stage_can_select_ultra_resources() {
    assert_eq!(crate::namespace("ultra"), "ultra");
    for stage in ["dev", "stage", "prod"] {
        assert_eq!(crate::namespace(stage), format!("cp-{stage}"));
        let mut crossed = ultra();
        crossed.environment = stage.into();
        crossed.pool_id = format!("{stage}-us-east5-next");
        crossed.endpoints.api = format!("https://api.{stage}.internal:8443");
        crossed.endpoints.envoy = format!("redis://envoy.{stage}.internal:6379");
        crossed.endpoints.otlp = format!("http://otel.{stage}.internal:4318");
        assert!(crossed.validate().is_err());
    }
    for field in ["network", "subnet", "project", "template", "bucket"] {
        let mut bad = serde_json::to_value(ultra()).unwrap();
        bad[field] = json!("stage");
        assert!(
            serde_json::from_value::<Config>(bad)
                .unwrap()
                .validate()
                .is_err()
        );
    }
}

#[tokio::test]
async fn mock_template_retains_data_when_gce_omits_default_false() {
    for value in [
        None,
        Some(json!(true)),
        Some(Value::Null),
        Some(json!("false")),
    ] {
        let (mut c, sha) = isolated(manifest());
        let original = c.transport.mock.take().unwrap();
        let missing = value.is_none();
        c.transport.mock = Some(Arc::new(move |method, path, q, b| {
            let raw = original(method, path, q, b)?;
            if !path.ends_with("instanceTemplates/ultra-runner-v1") {
                return Ok(raw);
            }
            let mut template: Value = serde_json::from_slice(&raw)?;
            let data = template["properties"]["disks"][1].as_object_mut().unwrap();
            data.remove("boot");
            data.remove("autoDelete");
            if let Some(v) = &value {
                data.insert("autoDelete".into(), v.clone());
            }
            Ok(serde_json::to_vec(&template)?)
        }));
        let result = c.prepare(MOCK, &sha).await;
        if missing {
            let candidate = cloud().capacity(NOW).await.unwrap().candidates.remove(1);
            let batch = result.unwrap().batch("p1", REQUEST, &candidate, 1).unwrap();
            assert_eq!(
                batch.body["instanceProperties"]["disks"][1]["autoDelete"],
                false
            );
        } else {
            assert!(result.is_err());
        }
    }
}

#[tokio::test]
async fn mock_artifacts_and_batches_are_scoped() {
    let (c, sha) = isolated(manifest());
    let release = c.prepare(MOCK, &sha).await.unwrap();
    let candidate = cloud().capacity(NOW).await.unwrap().candidates.remove(1);
    let b = release.batch("p1", REQUEST, &candidate, 1).unwrap();
    let items = b.body["instanceProperties"]["metadata"]["items"]
        .as_array()
        .unwrap();
    for (key, expected) in [
        ("boxlite-mock-tag", MOCK),
        (
            "boxlite-mock-archive",
            manifest()["runner_next"]["package_sha256"]
                .as_str()
                .unwrap(),
        ),
        ("boxlite-mock-binary", b.binary_digest.as_str()),
    ] {
        assert_eq!(
            items.iter().find(|v| v["key"] == key).unwrap()["value"],
            expected
        );
    }
    for count in [2, 4, 5] {
        assert!(release.batch("p1", REQUEST, &candidate, count).is_err());
        let mut oversized = b.clone();
        oversized.count = count;
        oversized.body["count"] = json!(count.to_string());
        assert!(c.submit(&oversized).await.is_err());
    }
    assert_eq!(b.body["namePattern"], "ultra-next-p1-####");
    assert_eq!(
        b.body["instanceProperties"]["labels"]["boxlite-stage"],
        "ultra"
    );
    assert_eq!(
        b.body["instanceProperties"]["labels"]["boxlite-channel"],
        "mock"
    );
    let mut wrong = b.clone();
    wrong.body["instanceProperties"]["labels"]["boxlite-channel"] = json!("release");
    assert!(c.submit(&wrong).await.is_err());
    for field in ["namePattern", "sourceInstanceTemplate", "count"] {
        let mut changed = b.clone();
        changed.body[field] = json!("stage");
        assert!(c.submit(&changed).await.is_err());
    }
    let receipt = Receipt {
        operation_id: "op".into(),
        operation_group_id: "group".into(),
    };
    let op = json!({"operationGroupId":"group","status":"DONE","operationType":"insert","targetId":"1",
        "targetLink":"projects/example-ultra/zones/us-east5-a/instances/ultra-next-p1-0001"});
    assert_eq!(b.report(&[], Some(receipt), &[op]).unwrap().unknown, 1);
    for key in [
        "mock_environment",
        "system_image",
        "data_image",
        "package_uri",
    ] {
        let mut v = manifest();
        if key == "mock_environment" {
            v[key] = json!("dev");
        } else if key == "package_uri" {
            v["runner_next"][key] =
                json!("gs://ultra-mock-releases/releases/v1/runner-next.tar.gz");
        } else {
            v["runner_next"][key]["path"] =
                json!("projects/example-images/global/images/runner-v1");
        }
        let (c, sha) = isolated(v);
        assert!(c.prepare(MOCK, &sha).await.is_err());
    }
}

#[tokio::test]
async fn shared_project_rejects_foreign_vms_and_synthetic_deletion() {
    let (c, _) = isolated(manifest());
    let mut value: Value = serde_json::from_str(
        &vm(1)
            .to_string()
            .replace("next-p1", "ultra-next-p1")
            .replace("example-next", "example-ultra"),
    )
    .unwrap();
    value["labels"]["boxlite-stage"] = json!("ultra");
    value["labels"]["boxlite-host"] = json!("1");
    value["networkInterfaces"] = json!([{"network":"projects/example-ultra/global/networks/ultra","subnetwork":"projects/example-ultra/regions/us-east5/subnetworks/ultra"}]);
    value["serviceAccounts"] =
        json!([{"email":"ultra-runner@example-ultra.iam.gserviceaccount.com"}]);
    assert!(Vm::parse(&c.config, &value).is_err());
    value["labels"]["boxlite-channel"] = json!("mock");
    let mut regular = c.config.clone();
    regular.bucket = "ultra-artifacts".into();
    assert!(Vm::parse(&regular, &value).is_err());
    let target = Vm::parse(&c.config, &value).unwrap();
    assert!(c.delete(&target, REQUEST).await.is_err());
    assert!(
        c.resize_guarded(&target, 1024, REQUEST, || Ok(()))
            .await
            .is_err()
    );
    for key in [
        "/labels/boxlite-stage",
        "/serviceAccounts/0/email",
        "/networkInterfaces/0/network",
        "/networkInterfaces/0/subnetwork",
        "/name",
    ] {
        let mut changed = value.clone();
        *changed.pointer_mut(key).unwrap() = json!("stage");
        assert!(Vm::parse(&c.config, &changed).is_err());
    }
}

#[tokio::test]
async fn one_rehearsal_request_covers_each_approved_zone() {
    let (mut c, sha) = isolated(manifest());
    let mut budget = cloud().capacity(NOW).await.unwrap();
    let mut shape = budget.candidates.remove(1);
    let mut machine = c.config.machines[1].clone();
    c.config.machines = vec![machine.clone()];
    budget.candidates = vec![shape.clone()];
    for key in ["iops", "throughput"] {
        let old = format!("{key}/{}", shape.zone);
        let new = format!("{key}/us-east5-c");
        let amount = shape.charges.remove(&old).unwrap();
        shape.charges.insert(new.clone(), amount);
        budget.remaining.insert(new, amount);
    }
    machine.zone = "us-east5-c".into();
    shape.zone = machine.zone.clone();
    c.config.machines.push(machine);
    budget.candidates.push(shape);
    let release = c.prepare(MOCK, &sha).await.unwrap();
    let batch = release.rehearsal_batch("p1", REQUEST, &budget).unwrap();
    assert_eq!(batch.body["count"], "1");
    assert_eq!(
        batch.body["locationPolicy"]["zones"],
        json!([{"zone":"zones/us-east5-a"},{"zone":"zones/us-east5-c"}])
    );
    assert_eq!(batch.candidate.charges["cpu"], 32);
    assert_eq!(batch.candidate.charges["iops/us-east5-c"], 6600);
    let receipt = Receipt {
        operation_id: "op".into(),
        operation_group_id: "group".into(),
    };
    for (zone, allowed) in [
        ("us-east5-a", true),
        ("us-east5-c", true),
        ("us-east5-b", false),
    ] {
        let placement = batch.clone().placed(&c.config, zone);
        assert_eq!(placement.is_ok(), allowed);
        if allowed {
            let delivered = placement.unwrap();
            assert_eq!(
                delivered,
                *budget.candidates.iter().find(|v| v.zone == zone).unwrap()
            );
        }
        let op = json!({"operationGroupId":"group","status":"DONE","operationType":"insert","targetId":"1",
        "targetLink":format!("projects/example-ultra/zones/{zone}/instances/ultra-next-p1-0001")});
        assert_eq!(
            batch.report(&[], Some(receipt.clone()), &[op]).is_ok(),
            allowed
        );
    }
    let mut bad = batch.clone();
    bad.candidate.charges.remove("throughput/us-east5-c");
    assert!(bad.clone().placed(&c.config, "us-east5-c").is_err());
    assert!(
        c.submit(&bad)
            .await
            .unwrap_err()
            .to_string()
            .contains("unreserved")
    );
    let mut bad = batch.clone();
    bad.body["locationPolicy"]["zones"][1]["zone"] = json!("zones/us-east5-b");
    assert!(bad.clone().placed(&c.config, "us-east5-a").is_err());
    assert!(
        c.submit(&bad)
            .await
            .unwrap_err()
            .to_string()
            .contains("not pinned")
    );
    budget.reserve(&batch.candidate, 1).unwrap();
    assert_eq!(budget.remaining["iops/us-east5-c"], 0);
    assert!(release.rehearsal_batch("p2", REQUEST, &budget).is_err());
}

fn native_manifest() -> Value {
    let mut value = manifest();
    value.as_object_mut().unwrap().remove("mock_environment");
    value["tag"] = json!(TAG);
    let runner = &mut value["runner_next"];
    runner["package_uri"] = json!(format!(
        "gs://ultra-releases/releases/{TAG}/runner-next.tar.gz"
    ));
    for kind in ["system", "data"] {
        runner[format!("{kind}_image")]["path"] =
            json!(format!("projects/example-ultra/global/images/ultra-{kind}"));
    }
    runner["native_sha256"] = json!("a".repeat(64));
    runner["build_sha256"] = json!("b".repeat(64));
    runner["image_digest"] = json!(format!("sha256:{}", "c".repeat(64)));
    value
}

#[tokio::test]
async fn delegated_native_insert_requires_unique_qualified_capacity() {
    let (mut c, sha) = isolated(native_manifest());
    c.config.bucket = "ultra-releases".into();
    assert!(!c.config.native_delivery_shape());
    c.config.machines.retain(|m| m.machine == "n4-standard-32");
    c.config.validate().unwrap();
    let release = c.prepare(TAG, &sha).await.unwrap();
    let mut budget = cloud().capacity(NOW).await.unwrap();
    let zone = "us-east5-a";
    assert!(
        release
            .delegated_batch("p1", REQUEST, &budget, zone)
            .is_err()
    );
    budget.candidates.retain(|m| m.machine == "n4-standard-32");
    assert!(
        release
            .delegated_batch("p1", REQUEST, &budget, "us-east5-z")
            .is_err()
    );
    let batch = release
        .delegated_batch("p1", REQUEST, &budget, zone)
        .unwrap();
    batch.check_native(&c.config).unwrap();
    assert_eq!(batch.body["count"], "1");
    assert_eq!(batch.candidate.zone, zone);
    budget.remaining.values_mut().for_each(|n| *n = 0);
    assert!(
        release
            .delegated_batch("p1", REQUEST, &budget, zone)
            .is_err()
    );
}

#[tokio::test]
async fn delegated_controller_can_verify_but_never_mutate_cloud() {
    let (mut c, sha) = isolated(manifest());
    c.transport.mac_delivery = true;
    assert!(c.mac_delivery());
    c.prepare(MOCK, &sha).await.unwrap();
    for method in [Method::POST, Method::DELETE, Method::PATCH, Method::PUT] {
        let err = c
            .transport
            .bytes(Service::Compute, method, &["instances"], &[], None)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("read-only"));
    }
}

fn packaged() -> Value {
    let mut value = native_manifest();
    let r = &mut value["runner_next"];
    r["program_source"] = json!("package-v1");
    r["system_image"]["path"] =
        json!("projects/example-ultra/global/images/ultra-runner-next-pkg1-0123456789abcdefabcd");
    // The stable tag may reuse a previously published program unchanged.
    r["package_uri"] = json!("gs://ultra-releases/releases/origin-v1/runner-next.tar.gz");
    value
}

async fn package_batch(value: Value) -> Result<(Cloud, Batch)> {
    let (mut c, sha) = isolated(value);
    c.config.bucket = "ultra-releases".into();
    c.config.machines.retain(|m| m.machine == "n4-standard-32");
    c.config.validate()?;
    let release = c.prepare(TAG, &sha).await?;
    let mut budget = cloud().capacity(NOW).await?;
    budget.candidates.retain(|m| m.machine == "n4-standard-32");
    let b = release.delegated_batch("p1", REQUEST, &budget, "us-east5-a")?;
    Ok((c, b))
}

#[tokio::test]
async fn package_requires_full_native_pins_matching_image_and_release_bucket() {
    for (key, value) in [
        ("program_source", Value::Null),
        ("program_source", json!("package-v2")),
        ("program_source", json!({"package-v1":null})),
        (
            "system_image",
            native_manifest()["runner_next"]["system_image"].clone(),
        ),
        (
            "package_uri",
            json!("gs://ultra-other/releases/v1/runner-next.tar.gz"),
        ),
        (
            "package_uri",
            json!("gs://ultra-releases/releases/mock-v1/runner-next.tar.gz"),
        ),
        (
            "package_uri",
            json!("gs://ultra-releases/releases/../runner-next.tar.gz"),
        ),
        (
            "package_uri",
            json!("gs://ultra-releases/releases/a/runner-next.tar.gz?token=secret"),
        ),
        ("package_sha256", json!("A".repeat(64))),
        ("binary_digest", json!("a".repeat(64))),
    ] {
        let mut bad = packaged();
        bad["runner_next"][key] = value;
        assert!(package_batch(bad).await.is_err(), "{key}");
    }
    for key in [
        "program_source",
        "native_sha256",
        "build_sha256",
        "image_digest",
    ] {
        let mut bad = packaged();
        bad["runner_next"].as_object_mut().unwrap().remove(key);
        assert!(package_batch(bad).await.is_err(), "{key}");
    }
    let mut bad = manifest();
    bad["runner_next"]["program_source"] = json!("package-v1");
    let (mock, sha) = isolated(bad);
    assert!(mock.prepare(MOCK, &sha).await.is_err());
}

#[tokio::test]
async fn same_image_can_deliver_different_programs_with_exact_recovery_pins() {
    use cp_contracts::samples::{State, native_host};
    let (c, b) = package_batch(packaged()).await.unwrap();
    let raw = serde_json::to_value(&b).unwrap();
    let saved: Batch = serde_json::from_value(raw.clone()).unwrap();
    assert_eq!(saved, b);
    saved.check_native(&c.config).unwrap();
    let r = &packaged()["runner_next"];
    assert_eq!(
        raw["native"]["program"],
        json!({
            "source":"package-v1", "uri":r["package_uri"], "sha256":r["package_sha256"]
        })
    );
    let props = &b.body["instanceProperties"];
    let items = props["metadata"]["items"].as_array().unwrap();
    for (key, field) in [
        ("boxlite-native-package-uri", "package_uri"),
        ("boxlite-native-package-sha256", "package_sha256"),
        ("boxlite-native-binary-digest", "binary_digest"),
        ("boxlite-native-sha256", "native_sha256"),
        ("boxlite-image-digest", "image_digest"),
    ] {
        assert_eq!(
            items
                .iter()
                .filter(|v| v["key"] == key && v["value"] == r[field])
                .count(),
            1
        );
    }
    let mut next = packaged();
    next["runner_next"]["binary_digest"] = json!(format!("sha256:{}", "9".repeat(64)));
    next["runner_next"]["package_sha256"] = json!("8".repeat(64));
    next["runner_next"]["package_uri"] = native_manifest()["runner_next"]["package_uri"].clone();
    let (_, other) = package_batch(next).await.unwrap();
    assert_eq!(b.system_image, other.system_image);
    assert_eq!(b.data_image, other.data_image);
    assert_ne!(b.boot_program(), other.boot_program());
    let (mut info, _, _) = native_host(NOW, State::Ready);
    info.binary_digest = b.binary_digest.clone();
    info.image_digest = b.native.as_ref().unwrap().image.clone();
    assert!(b.matches_registration(&info));
    assert!(!other.matches_registration(&info));
}

#[tokio::test]
async fn live_program_must_match_before_issuance_and_recovery() {
    let (mut c, saved) = package_batch(packaged()).await.unwrap();
    let props = &saved.body["instanceProperties"];
    let raw = serde_json::to_value(&saved).unwrap();
    let (_, legacy) = package_batch(native_manifest()).await.unwrap();

    let mut vm: Value = serde_json::from_str(
        &vm(1)
            .to_string()
            .replace("next-p1", "ultra-next-p1")
            .replace("example-next", "example-ultra"),
    )
    .unwrap();
    vm["labels"] = props["labels"].clone();
    vm["metadata"] = props["metadata"].clone();
    vm["networkInterfaces"] = json!([{"network":"projects/example-ultra/global/networks/ultra","subnetwork":"projects/example-ultra/regions/us-east5/subnetworks/ultra"}]);
    vm["serviceAccounts"] = json!([{"email":"ultra-runner@example-ultra.iam.gserviceaccount.com"}]);
    let inventory = [Vm::parse(&c.config, &vm).unwrap()];
    assert_eq!(
        saved.report(&inventory, None, &[]).unwrap().delivered,
        inventory
    );
    assert!(legacy.report(&inventory, None, &[]).is_err());
    let mut evidence = cp_gce::Instance {
        runner_id: "test".into(),
        zone: inventory[0].zone.clone(),
        id: "1".into(),
        name: inventory[0].name.clone(),
        plan: saved.plan_id.clone(),
        private_ip: "10.0.0.2".parse().unwrap(),
        boot_disk: "boot".into(),
        disk: "data".into(),
        disk_bytes: 640 << 30,
        machine: saved.candidate.machine.clone(),
        image_digest: saved.native.as_ref().unwrap().image.clone(),
        runtime: saved.native.as_ref().unwrap().runtime.clone(),
        program: inventory[0].program.clone(),
    };
    assert!(saved.matches_issuance(&evidence, "ultra"));
    assert!(!legacy.matches_issuance(&evidence, "ultra"));
    evidence.program.as_mut().unwrap().sha256 = "7".repeat(64);
    assert!(!saved.matches_issuance(&evidence, "ultra"));
    evidence.program = None;
    assert!(!saved.matches_issuance(&evidence, "ultra"));
    assert!(legacy.matches_issuance(&evidence, "ultra"));
    vm["metadata"] = json!({"items":[]});
    assert!(
        saved
            .report(&[Vm::parse(&c.config, &vm).unwrap()], None, &[])
            .is_err()
    );

    c.transport.mock = Some(Arc::new(|_, _, _, _| {
        panic!("unverified request reached GCE")
    }));
    for (key, value) in [
        ("/native/program", Value::Null),
        ("/native/program/source", json!("package-v2")),
        ("/native/program/source", json!({"package-v1":null})),
        ("/native/program/sha256", json!("0".repeat(64))),
        (
            "/binary_digest",
            json!(format!("sha256:{}", "9".repeat(64))),
        ),
        ("/body/instanceProperties/metadata/items", json!([])),
        (
            "/body/instanceProperties/disks/0/initializeParams/sourceImage",
            json!("legacy"),
        ),
    ] {
        let mut changed = raw.clone();
        *changed.pointer_mut(key).unwrap() = value;
        if let Ok(bad) = serde_json::from_value::<Batch>(changed) {
            assert!(c.submit(&bad).await.is_err(), "{key}");
            assert!(c.reconcile(&bad, None, &inventory).await.is_err(), "{key}");
        }
    }
    for key in [
        "BoxLite-native-package-uri",
        "boxlite-native-binary-digest",
        "boxlite-mock-tag",
        "service-token",
    ] {
        let mut bad = saved.clone();
        bad.body["instanceProperties"]["metadata"]["items"]
            .as_array_mut()
            .unwrap()
            .push(json!({"key":key,"value":"extra"}));
        assert!(bad.check_native(&c.config).is_err(), "{key}");
    }
}
