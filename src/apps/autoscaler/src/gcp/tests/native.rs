//! Exercise the actual GCE request builder and the Linux image's metadata consumer.
use super::*;
use cp_contracts::samples::{State, native_host};
use sha2::{Digest, Sha256};

fn native() -> Value {
    let mut value: Value = serde_json::from_slice(MANIFEST).unwrap();
    let r = &mut value["runner_next"];
    r["native_sha256"] = json!("a".repeat(64));
    r["build_sha256"] = json!("b".repeat(64));
    r["image_digest"] = json!(format!("sha256:{}", "c".repeat(64)));
    value
}

async fn prepare(value: Value, prebound: Option<&'static str>) -> Result<Release> {
    let mut c = cloud();
    let original = c.transport.mock.take().unwrap();
    let raw = serde_json::to_vec(&value)?;
    let sha = format!("{:x}", Sha256::digest(&raw));
    c.transport.mock = Some(Arc::new(move |method, path, query, body| {
        if path.ends_with("release-candidate.json") {
            return Ok(raw.clone());
        }
        let bytes = original(method, path, query, body)?;
        if !path.contains("instanceTemplates/") {
            return Ok(bytes);
        }
        let mut template: Value = serde_json::from_slice(&bytes)?;
        let p = &mut template["properties"];
        p["disks"][1].as_object_mut().unwrap().remove("autoDelete");
        if let Some(key) = prebound {
            p["metadata"]["items"]
                .as_array_mut()
                .unwrap()
                .push(json!({"key":key,"value":"prebound"}));
        }
        Ok(serde_json::to_vec(&template)?)
    }));
    c.prepare(TAG, &sha).await
}

#[tokio::test]
async fn reject_partial_pins_and_prebound_boot_configuration() {
    for key in ["image_digest", "native_sha256", "build_sha256"] {
        let mut value = native();
        value["runner_next"].as_object_mut().unwrap().remove(key);
        assert!(prepare(value.clone(), None).await.is_err());
        for invalid in [Value::Null, json!("A".repeat(64)), json!("not-a-digest")] {
            value["runner_next"][key] = invalid;
            assert!(prepare(value.clone(), None).await.is_err());
        }
    }
    for key in [
        "boxlite-native-sha256",
        "boxlite-native-package-uri",
        "BoxLite-native-package-sha256",
        "boxlite-native-binary-digest",
        "boxlite-mock-binary",
        "boxlite-image-digest",
        "BoxLite-Environment",
    ] {
        assert!(prepare(native(), Some(key)).await.is_err());
    }
}

#[tokio::test]
async fn native_batch_binds_initial_image_and_program_independently() {
    let c = cloud();
    let shape = c.capacity(NOW).await.unwrap().candidates.remove(1);
    let release = prepare(native(), None).await.unwrap();
    let b = release.batch("p1", REQUEST, &shape, 2).unwrap();
    assert!(
        serde_json::to_value(&b).unwrap()["native"]
            .get("program")
            .is_none()
    );
    let mut saved: Batch = serde_json::from_slice(&serde_json::to_vec(&b).unwrap()).unwrap();
    saved.check_native(&c.config).unwrap();
    let p = &saved.body["instanceProperties"];
    assert_eq!(p["disks"][1]["autoDelete"], false);
    let items = p["metadata"]["items"].as_array().unwrap();
    let attrs = items
        .iter()
        .map(|v| (v["key"].as_str().unwrap(), v["value"].as_str().unwrap()))
        .collect::<std::collections::BTreeMap<_, _>>();
    assert_eq!(attrs.len(), items.len());
    assert_eq!(attrs["boxlite-native-sha256"], "a".repeat(64));
    assert_eq!(
        attrs["boxlite-image-digest"],
        format!("sha256:{}", "c".repeat(64))
    );
    assert_eq!(attrs["boxlite-environment"], c.config.environment);
    assert!(!attrs.keys().any(|k| k.starts_with("boxlite-mock-")));
    assert!(
        !attrs
            .keys()
            .any(|k| k.starts_with("boxlite-native-") && *k != "boxlite-native-sha256")
    );
    let boot = std::process::Command::new("python3")
        .args(["-B", "../deploy/tests/native_launch.py"])
        .arg(serde_json::to_string(&attrs).unwrap())
        .output()
        .unwrap();
    assert!(
        boot.status.success(),
        "{}",
        String::from_utf8_lossy(&boot.stderr)
    );
    println!("{}", String::from_utf8_lossy(&boot.stdout));
    let (mut info, _, _) = native_host(NOW, State::Ready);
    info.image_digest = attrs["boxlite-image-digest"].to_owned();
    assert!(!b.matches_registration(&info));
    info.binary_digest = b.binary_digest.clone();
    assert!(b.matches_registration(&info));
    info.image_digest = format!("sha256:{}", "d".repeat(64));
    assert!(!b.matches_registration(&info));
    // A replacement metadata array after a crash must not reach bulkInsert.
    saved.body["instanceProperties"]["metadata"]["items"] = json!([]);
    assert!(
        c.submit(&saved)
            .await
            .unwrap_err()
            .to_string()
            .contains("metadata")
    );
}
