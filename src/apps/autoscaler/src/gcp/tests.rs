use super::*;
use serde_json::json;
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};

mod native;
mod sparse;
mod ultra;

#[tokio::test]
async fn workstation_retries_only_transient_gets() {
    use cp_common::error::{Error, Kind};
    for (method, kind, count) in [
        (Method::GET, Kind::RetryableRead, 2),
        (Method::GET, Kind::Permanent, 1),
        (Method::POST, Kind::RetryableRead, 1),
        (Method::DELETE, Kind::RetryableRead, 1),
    ] {
        let mut c = cloud().with_read_retries();
        let calls = Arc::new(AtomicUsize::new(0));
        let n = calls.clone();
        c.transport.mock = Some(Arc::new(move |_, _, _, _| {
            if n.fetch_add(1, Ordering::SeqCst) == 0 {
                return Err(Error::new(kind, "transient transport").into());
            }
            Ok(b"{}".to_vec())
        }));
        let result = c.compute(method, "/test", &[], None).await;
        assert_eq!(result.is_ok(), count == 2);
        assert_eq!(calls.load(Ordering::SeqCst), count);
    }
}

const TAG: &str = "v1.0.0";
const SHA: &str = include_str!("../../tests/fixtures/release-candidate.sha256");
const MANIFEST: &[u8] = include_bytes!("../../tests/fixtures/release-candidate.json");
const REQUEST: &str = "c9c6ce11-7318-4da6-a098-bc5513484b54";
const NOW: u64 = 1_800_000_000_000;

fn cloud() -> Cloud {
    let config: Config =
        serde_json::from_str(include_str!("../../tests/fixtures/gcp.json")).unwrap();
    let mut cloud = Cloud::local(config, "http://127.0.0.1:1").unwrap();
    cloud.transport.mock = Some(Arc::new(|method, path, query, _| {
        assert_eq!(method, Method::GET);
        if path.ends_with("release-candidate.json") {
            return Ok(MANIFEST.to_vec());
        }
        if path.ends_with("instanceTemplates/next-dev-v1") {
            return Ok(include_bytes!("../../tests/fixtures/template.json").to_vec());
        }
        let value = if path.contains("/images/") {
            json!({"diskSizeGb":"20","status":"READY","id":if path.ends_with("runner-v1"){"1234"}else{"1235"}})
        } else if path.ends_with("/example-next") {
            json!({"quotas":[{"metric":"CPUS_ALL_REGIONS","limit":6400,"usage":0}]})
        } else if path.ends_with("/regions/us-east5") {
            json!({"name":"us-east5","quotas":[{"metric":"INSTANCES","limit":100,"usage":2},{"metric":"N2_CPUS","limit":704,"usage":64},{"metric":"HDB_TOTAL_GB","limit":100000,"usage":1000}]})
        } else if path.ends_with("/networks/next-dev") {
            json!({"name":"next-dev","id":"1234"})
        } else if path.ends_with("/subnetworks/next-dev") {
            assert_eq!(query, [("views", "WITH_UTILIZATION")]);
            json!({"name":"next-dev","network":"networks/next-dev","utilizationDetails":{"ipv4Utilizations":[{"rangeName":"secondary","totalFreeIp":"8000"},{"totalFreeIp":"19"}]}})
        } else if path.ends_with("quotaInfos") {
            let quotas=["cpus_per_vm_family","hdb_total_iops","hdb_total_throughput"].map(|metric|json!({
                "metric":format!("compute.googleapis.com/{metric}"),"dimensionsInfos":[{"applicableLocations":["us-east5","us-east5-a","us-east5-b"],"details":{"value":if metric.starts_with("cpus"){"640"}else{"300000"}}}]
            }));
            json!({"quotaInfos":quotas})
        } else if path.ends_with("timeSeries") {
            assert!(
                !query[0].1.contains("N2"),
                "N2 has a non-dimensional regional quota"
            );
            let value = if query[0].1.contains("/limit") {
                "100"
            } else {
                "0"
            };
            json!({"timeSeries":[{"points":[{"interval":{"endTime":"2027-01-15T08:00:00Z"},"value":{"int64Value":value}}]}]})
        } else if path.ends_with("diskTypes/hyperdisk-balanced") {
            json!({"name":"hyperdisk-balanced"})
        } else if path.contains("machineTypes") {
            let zone = path.split('/').nth_back(2).unwrap();
            let machine = path.split('/').next_back().unwrap();
            json!({"name":machine,"zone":zone,"guestCpus":if machine.ends_with("64"){64}else{32},"memoryMb":131072})
        } else {
            panic!("unexpected endpoint {path}")
        };
        Ok(serde_json::to_vec(&value)?)
    }));
    cloud
}

fn dimensional_cloud(missing: Option<&'static str>) -> Cloud {
    let mut c = cloud();
    let original = c.transport.mock.take().unwrap();
    c.transport.mock = Some(Arc::new(move |method, path, query, body| {
        let mut response: Value = serde_json::from_slice(&original(method, path, query, body)?)?;
        if let Some(quotas) = response["quotas"].as_array_mut() {
            quotas.retain(|q| {
                !matches!(
                    q["metric"].as_str(),
                    Some("CPUS_ALL_REGIONS" | "HDB_TOTAL_GB")
                )
            });
        }
        if path.ends_with("quotaInfos") {
            let infos = response["quotaInfos"].as_array_mut().unwrap();
            infos.retain(|q| q["metric"] == "compute.googleapis.com/cpus_per_vm_family");
            for (metric, locations, value) in [
                ("cpus_all_regions", vec!["global"], "3000"),
                (
                    "hyperdisk_balanced_total_storage",
                    vec!["us-east5"],
                    "40960",
                ),
                (
                    "hyperdisk_balanced_storage_pools_advanced_iops",
                    vec!["us-east5-a", "us-east5-b"],
                    "1",
                ),
                (
                    "hyperdisk_balanced_total_provisioned_iops",
                    vec!["us-east5-a", "us-east5-b"],
                    "6000000",
                ),
                (
                    "hyperdisk_balanced_total_provisioned_throughput",
                    vec!["us-east5-a", "us-east5-b"],
                    "2000000",
                ),
            ] {
                let display = if metric.contains("storage_pools") {
                    "Hyperdisk Balanced Storage Pools Advanced IOPS"
                } else {
                    metric
                };
                infos.push(json!({
                    "metric": format!("compute.googleapis.com/{metric}"),
                    "metricDisplayName": display,
                    "dimensionsInfos": [{"applicableLocations":locations,"details":{"value":value}}]
                }));
            }
        }
        if path.ends_with("timeSeries") {
            let filter = query[0].1;
            if missing.is_some_and(|m| filter.contains(m)) {
                return Ok(serde_json::to_vec(&json!({}))?);
            }
            if filter.contains("cpus_all_regions") {
                assert!(filter.contains("resource.labels.location = \"global\""));
                response["timeSeries"][0]["points"][0]["value"]["int64Value"] = json!("100");
            }
            if filter.contains("hyperdisk_balanced_total_storage") {
                assert!(filter.contains("resource.labels.location = \"us-east5\""));
                response["timeSeries"][0]["points"][0]["value"]["int64Value"] = json!("4096");
            }
        }
        Ok(serde_json::to_vec(&response)?)
    }));
    c
}

#[tokio::test]
async fn cloud_quotas_require_usage_and_never_charge_storage_pool_limits() {
    let b = dimensional_cloud(None).capacity(NOW).await.unwrap();
    assert_eq!(b.remaining["cpu"], 2900);
    assert_eq!(b.remaining["gib"], 36864);
    assert_eq!(b.remaining["iops/us-east5-a"], 6000000);
    assert_eq!(b.remaining["throughput/us-east5-b"], 2000000);
    for metric in [
        "cpus_all_regions",
        "hyperdisk_balanced_total_storage",
        "hyperdisk_balanced_total_provisioned_iops",
    ] {
        assert!(dimensional_cloud(Some(metric)).capacity(NOW).await.is_err());
    }
}

#[tokio::test]
async fn stale_regional_storage_sample_blocks_the_entire_decision() {
    let mut c = dimensional_cloud(None);
    let orig = c.transport.mock.take().unwrap();
    c.transport.mock = Some(Arc::new(move |method, path, q, body| {
        let raw = orig(method, path, q, body)?;
        if path.ends_with("timeSeries") && q[0].1.contains("hyperdisk_balanced_total_storage") {
            let mut data: Value = serde_json::from_slice(&raw)?;
            data["timeSeries"][0]["points"][0]["interval"]["endTime"] =
                json!("2027-01-15T07:54:59Z");
            return Ok(serde_json::to_vec(&data)?);
        }
        Ok(raw)
    }));
    assert!(
        c.capacity(NOW)
            .await
            .unwrap_err()
            .to_string()
            .contains("stale")
    );
}

#[tokio::test]
async fn invalid_compute_usage_never_falls_back_to_another_allowance() {
    let mut c = dimensional_cloud(None);
    let orig = c.transport.mock.take().unwrap();
    c.transport.mock = Some(Arc::new(move |method, path, q, b| {
        if path.ends_with("/example-next") {
            return Ok(serde_json::to_vec(
                &json!({"quotas":[{"metric":"CPUS_ALL_REGIONS","limit":100,"usage":-1}]}),
            )?);
        }
        orig(method, path, q, b)
    }));
    assert!(c.capacity(NOW).await.is_err());
}

async fn batch(c: &Cloud) -> Batch {
    let release = c.prepare(TAG, SHA.trim()).await.unwrap();
    let candidate = c.capacity(NOW).await.unwrap().candidates.remove(1);
    release.batch("p1", REQUEST, &candidate, 20).unwrap()
}

#[tokio::test]
async fn shared_ip_limits_two_families_and_budget_is_atomic() {
    let mut c = cloud();
    c.config.machines[2].machine = "n2-standard-64".into();
    let mut b = c.capacity(NOW).await.unwrap();
    let first = b.candidates[0].clone();
    let second = b.candidates[2].clone();
    assert_eq!(b.limit(&first), 10);
    assert_eq!(b.limit(&second), 10);
    b.reserve(&first, 10).unwrap();
    assert_eq!(b.bottleneck(&second), Some(("ip", 5)));
    let before = b.clone();
    assert!(b.reserve(&second, 6).is_err());
    assert_eq!(b, before);
    b.reserve(&second, 5).unwrap();
    assert_eq!(b.remaining["ip"], 0);
    assert_eq!(b.remaining["gib"], 99000 - 740 * 15);
    assert!(!b.refresh_due(NOW + 60000, false, false));
    assert!(b.refresh_due(NOW + 60000, true, false));
    assert!(b.refresh_due(NOW + 300000, false, false));
    assert!(b.refresh_due(NOW, true, true));
    assert!(c.capacity(NOW + 300001).await.is_err());
}

#[tokio::test]
async fn pin_raw_manifest_preserve_template_reject_stale_scope() {
    let mut c = cloud();
    let b = batch(&c).await;
    let p = &b.body["instanceProperties"];
    assert_eq!(p["machineType"], "n4-standard-32");
    assert_eq!(
        p["disks"][0]["initializeParams"]["sourceImage"],
        b.system_image.path
    );
    assert_eq!(
        p["disks"][1]["initializeParams"]["sourceImage"],
        b.data_image.path
    );
    assert_eq!(p["disks"][1]["autoDelete"], false);
    assert_eq!(p["disks"][1]["interface"], "NVME");
    assert_eq!(
        p["metadata"]["items"][1]["value"],
        "systemctl start runner-next"
    );
    assert_eq!(p["metadata"]["items"].as_array().unwrap().len(), 5);
    assert_eq!(p["labels"].as_object().unwrap().len(), 4);
    for field in [
        "networkInterfaces",
        "serviceAccounts",
        "advancedMachineFeatures",
    ] {
        assert!(p.get(field).is_none())
    }
    assert_eq!(b.body["locationPolicy"]["targetShape"], "ANY");
    assert_eq!(
        b.body["locationPolicy"]["zones"],
        json!([{"zone":"zones/us-east5-a"}])
    );
    for zones in [Value::Null, json!([{"zone":"zones/us-east5-b"}])] {
        let mut invalid = b.clone();
        invalid.body["locationPolicy"]["zones"] = zones;
        let error = c.submit(&invalid).await.unwrap_err();
        assert!(error.to_string().contains("not pinned"));
    }
    assert_eq!(
        b.body["locationPolicy"]["locations"]["zones/us-east5-a"]["preference"],
        "ALLOW"
    );
    assert_eq!(b.body["minCount"], "1");
    assert!(c.prepare("", SHA.trim()).await.is_err());
    assert!(c.prepare(TAG, &"0".repeat(64)).await.is_err());
    c.config.template_version = "v2".into();
    assert!(c.prepare(TAG, SHA.trim()).await.is_err());
    for endpoint in [
        "https://api.stage.internal:8443",
        "https://api.dev.internal",
        "http://api.dev.internal:8443",
        "https://127.0.0.1:443",
        "https://abc@api.dev.internal:8443",
        "https://api.dev.internal:443/?key=1",
    ] {
        c.config.endpoints.api = endpoint.into();
        assert!(c.config.validate().is_err());
    }
    let mut bad: Value = serde_json::from_slice(MANIFEST).unwrap();
    bad["runner_next"]["pool"] = json!("legacy");
    let raw = serde_json::to_vec(&bad).unwrap();
    use sha2::{Digest, Sha256};
    let sha = format!("{:x}", Sha256::digest(&raw));
    let mut c = cloud();
    c.transport.mock = Some(Arc::new(move |_, _, _, _| Ok(raw.clone())));
    assert!(c.prepare(TAG, &sha).await.is_err());
}

fn vm(n: u32) -> Value {
    json!({
        "name":format!("next-p1-{n:04}"),"id":n.to_string(),"status":"RUNNING","zone":"zones/us-east5-a",
        "selfLink":format!("projects/example-next/zones/us-east5-a/instances/next-p1-{n:04}"),
        "machineType":"n4-standard-32","labelFingerprint":"old",
        "labels":{"boxlite-plan":"p1","boxlite-pool":"next","boxlite-stage":"dev","boxlite-role":"runner","extra":"keep"},
        "disks":[{"deviceName":"boot","source":"projects/example-next/zones/us-east5-a/disks/boot","autoDelete":true},
                 {"deviceName":"data","source":"projects/example-next/zones/us-east5-a/disks/data","autoDelete":false}]
    })
}

fn page(items: Value) -> Value {
    json!({"items":{"zones/us-east5-a":items}})
}

#[tokio::test]
async fn lost_post_then_reconcile_partial_delivery_and_unknowns() {
    let mut c = cloud();
    let b = batch(&c).await;
    let posted = Arc::new(AtomicUsize::new(0));
    let calls = posted.clone();
    c.transport.mock = Some(Arc::new(move |method, path, query, body| {
        let data = if method == Method::POST {
            assert!(path.ends_with("regions/us-east5/instances/bulkInsert"));
            assert_eq!(query, [("requestId", REQUEST)]);
            assert_eq!(body.unwrap()["count"], "20");
            calls.fetch_add(1, Ordering::SeqCst);
            return Err("receipt lost".into());
        } else if path.ends_with("aggregated/instances") {
            page(json!({"instances":(1..=12).map(vm).collect::<Vec<_>>()}))
        } else if query[0].1.contains(REQUEST) {
            page(
                json!({"operations":[{"operationType":"bulkInsert","region":"regions/us-east5","name":"op-1","clientOperationId":REQUEST,"operationGroupId":"111"}]}),
            )
        } else {
            assert!(query[0].1.contains("111"));
            page(
                json!({"operations":(13..=20).map(|id|json!({"operationType":"insert","status":"DONE","operationGroupId":"111","targetLink":format!("projects/example-next/zones/us-east5-a/instances/next-p1-{id:04}"),"error":{"errors":[{"code":"ZONE_RESOURCE_POOL_EXHAUSTED"}]}})).collect::<Vec<_>>()}),
            )
        };
        Ok(serde_json::to_vec(&data)?)
    }));
    assert!(c.submit(&b).await.is_err());
    let hosts = c.inventory().await.unwrap();
    for _ in 0..2 {
        let result = c.reconcile(&b, None, &hosts).await.unwrap();
        assert_eq!(
            (result.delivered.len(), result.failed, result.unknown),
            (12, 8, 0)
        );
        assert_eq!(result.failures, vec![Failure::Stock; 8]);
    }
    assert_eq!(posted.load(Ordering::SeqCst), 1);
    c.transport.mock = Some(Arc::new(|_, _, _, _| {
        Ok(serde_json::to_vec(&json!({"items":{}}))?)
    }));
    let result = c.reconcile(&b, None, &hosts).await.unwrap();
    assert_eq!((result.failed, result.unknown), (0, 8));
}

#[tokio::test]
async fn reject_pagination_gaps_and_replacements() {
    let mut c = cloud();
    c.transport.mock = Some(Arc::new(|_, _, _, _| {
        Ok(serde_json::to_vec(
            &json!({"items":{},"nextPageToken":"stuck"}),
        )?)
    }));
    assert!(c.inventory().await.is_err());
    c.transport.mock = Some(Arc::new(|_, _, _, _| {
        Ok(serde_json::to_vec(&page(json!({"instances":[vm(1)]})))?)
    }));
    let host = c.inventory().await.unwrap().remove(0);
    c.transport.mock = Some(Arc::new(|method, _, _, _| {
        assert_eq!(method, Method::GET);
        let mut replaced = vm(1);
        replaced["id"] = json!("2");
        Ok(serde_json::to_vec(&replaced)?)
    }));
    assert!(c.label(&host).await.is_err());
    assert!(c.delete(&host, REQUEST).await.is_err());
}

#[tokio::test]
async fn label_readback_after_lost_reply_and_fingerprint_conflict() {
    let mut c = cloud();
    c.transport.mock = Some(Arc::new(|_, _, _, _| {
        Ok(serde_json::to_vec(&page(json!({"instances":[vm(1)]})))?)
    }));
    let host = c.inventory().await.unwrap().remove(0);
    let writes = Arc::new(AtomicUsize::new(0));
    let n = writes.clone();
    c.transport.mock = Some(Arc::new(move |method, _, _, body| {
        let mut current = vm(1);
        if method == Method::POST {
            let data = body.unwrap();
            assert_eq!(data["labels"]["extra"], "keep");
            assert_eq!(data["labels"]["boxlite-host"], "1");
            if n.fetch_add(1, Ordering::SeqCst) == 0 {
                assert_eq!(data["labelFingerprint"], "old");
                return Err("412".into());
            }
            assert_eq!(data["labelFingerprint"], "fresh");
            return Err("connection reset".into());
        }
        if n.load(Ordering::SeqCst) > 0 {
            current["labelFingerprint"] = json!("fresh")
        }
        if n.load(Ordering::SeqCst) > 1 {
            current["labels"]["boxlite-host"] = json!("1")
        }
        Ok(serde_json::to_vec(&current)?)
    }));
    assert!(c.label(&host).await.is_err());
    c.label(&host).await.unwrap();
    c.label(&host).await.unwrap();
    assert_eq!(writes.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn resize_only_attached_data_disk_after_authorization() {
    let mut c = cloud();
    c.transport.mock = Some(Arc::new(|_, _, _, _| {
        Ok(serde_json::to_vec(&page(json!({"instances":[vm(1)]})))?)
    }));
    let host = c.inventory().await.unwrap().remove(0);
    let writes = Arc::new(AtomicUsize::new(0));
    let n = writes.clone();
    c.transport.mock = Some(Arc::new(move |method, path, query, body| {
        let value = if method == Method::POST {
            assert!(path.ends_with("/disks/data/resize"));
            assert_eq!(query, [("requestId", REQUEST)]);
            assert_eq!(body.unwrap()["sizeGb"], "1024");
            n.fetch_add(1, Ordering::SeqCst);
            json!({"targetId":"123","clientOperationId":REQUEST})
        } else if path.ends_with("/disks/data") {
            json!({"id":"123","name":"data","status":"READY","sizeGb":"640","type":"hyperdisk-balanced","users":[vm(1)["selfLink"].clone()]})
        } else {
            vm(1)
        };
        Ok(serde_json::to_vec(&value)?)
    }));
    assert_eq!(c.size_gib(&host).await.unwrap(), 640);
    assert!(
        c.resize_guarded(&host, 600, REQUEST, || Ok(()))
            .await
            .is_err()
    );
    assert!(
        c.resize_guarded(&host, 1024, REQUEST, || Err("lost lease".into()))
            .await
            .is_err()
    );
    c.resize_guarded(&host, 1024, REQUEST, || Ok(()))
        .await
        .unwrap();
    assert_eq!(writes.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn deletion_waits_for_the_original_instance_and_its_operation() {
    let mut c = cloud();
    let mut item = vm(1);
    item["labels"]["boxlite-host"] = json!("1");
    let value = page(json!({"instances":[item.clone()]}));
    c.transport.mock = Some(Arc::new(move |_, _, _, _| Ok(serde_json::to_vec(&value)?)));
    let host = c.inventory().await.unwrap().remove(0);
    let writes = Arc::new(AtomicUsize::new(0));
    let n = writes.clone();
    let original = item.clone();
    c.transport.mock = Some(Arc::new(move |method, path, query, _| {
        if method == Method::DELETE {
            assert!(path.ends_with("/instances/next-p1-0001"));
            assert_eq!(query, [("requestId", REQUEST)]);
            n.fetch_add(1, Ordering::SeqCst);
            return Err("lost receipt".into());
        }
        Ok(serde_json::to_vec(&original)?)
    }));
    assert!(c.delete(&host, REQUEST).await.is_err());
    let operation = json!({
        "kind":"compute#operation","name":"operation-1","operationType":"delete","status":"DONE",
        "targetId":"1","clientOperationId":REQUEST,"targetLink":item["selfLink"],
        "zone":"https://www.googleapis.com/compute/v1/projects/example-next/zones/us-east5-a"
    });
    let mut accepted = Vec::new();
    for case in [
        "namesake",
        "original",
        "missing",
        "wrong_id",
        "wrong_request",
        "wrong_action",
        "wrong_zone",
        "other_project",
        "running",
        "failed",
        "duplicate",
        "partial",
        "later_page",
        "renamed",
        "duplicate_page",
        "http_error",
        "other_op_id",
    ] {
        let mut op = operation.clone();
        match case {
            "http_error" => op["httpErrorStatusCode"] = json!(500),
            "other_op_id" => op["name"] = json!("operation-2"),
            "wrong_id" => op["targetId"] = json!("2"),
            "wrong_request" => op["clientOperationId"] = json!(uuid::Uuid::new_v4().to_string()),
            "wrong_action" => op["operationType"] = json!("insert"),
            "wrong_zone" => op["zone"] = json!("projects/example-next/zones/us-east5-b"),
            "other_project" => {
                op["targetLink"] = json!("projects/other/zones/us-east5-a/instances/next-p1-0001")
            }
            "running" => op["status"] = json!("RUNNING"),
            "failed" => op["error"] = json!({"errors":[{"code":"FAILED"}]}),
            _ => {}
        }
        c.transport.mock = Some(Arc::new(move |method, path, query, _| {
            assert_eq!(method, Method::GET);
            let second = query.contains(&("pageToken", "again"));
            let value = if path.ends_with("/operations") {
                let mut page = json!({"kind":"compute#operations","items":[op]});
                match case {
                    "missing" => page["items"] = json!([]),
                    "duplicate" if !second => page["nextPageToken"] = json!("again"),
                    "partial" => page["unreachables"] = json!(["us-east5-a"]),
                    _ => {}
                }
                page
            } else if path.ends_with("/instances") {
                let mut page = json!({"kind":"compute#instanceList"});
                match case {
                    "renamed" => page["items"] = json!([{"id":"1","name":"changed"}]),
                    "duplicate_page" => page["nextPageToken"] = json!("again"),
                    "namesake" => page["items"] = json!([{"id":"2","name":"next-p1-0001"}]),
                    "later_page" if !second => page["nextPageToken"] = json!("again"),
                    "original" | "later_page" => {
                        page["items"] = json!([{"id":"1","name":"next-p1-0001"}])
                    }
                    _ => {}
                }
                page
            } else {
                assert!(path.ends_with("/disks"));
                if query[0].1.contains("data") {
                    json!({"kind":"compute#diskList","items":[{"name":"data"}]})
                } else {
                    json!({"kind":"compute#diskList"})
                }
            };
            Ok(serde_json::to_vec(&value)?)
        }));
        for _ in 0..2 {
            if matches!(
                c.deleted(&host, REQUEST, Some("operation-1")).await,
                Ok(Some(_))
            ) {
                accepted.push(case);
            }
        }
    }
    let expected = operation.clone();
    c.transport.mock = Some(Arc::new(move |method, path, query, _| {
        assert_eq!(method, Method::GET);
        let value = if path.ends_with("/operations") {
            assert_eq!(
                query[0],
                (
                    "filter",
                    format!("clientOperationId = \"{REQUEST}\"").as_str()
                )
            );
            if query.len() == 1 {
                json!({"kind":"compute#operations","nextPageToken":"last"})
            } else {
                assert_eq!(query[1], ("pageToken", "last"));
                json!({"kind":"compute#operations","items":[expected]})
            }
        } else {
            assert!(path.ends_with("/instances"));
            assert!(query.is_empty());
            json!({"kind":"compute#instanceList","items":[{"id":"2","name":"unrelated"}]})
        };
        Ok(serde_json::to_vec(&value)?)
    }));
    for saved in [None, Some("operation-1")] {
        assert_eq!(
            c.deleted(&host, REQUEST, saved).await.unwrap().as_deref(),
            Some("operation-1")
        );
    }
    assert_eq!(writes.load(Ordering::SeqCst), 1);
    assert!(
        accepted.is_empty(),
        "unproven deletions accepted: {accepted:?}"
    );
}

#[tokio::test]
async fn lag_reserves_new_inventory_until_the_snapshot_catches_up() {
    let mut c = cloud();
    let budget = c.capacity(NOW).await.unwrap();
    let candidate = &budget.candidates[1];
    c.transport.mock = Some(Arc::new(|_, _, _, _| {
        let mut created = vm(1);
        created["creationTimestamp"] = json!("2027-01-15T07:59:59Z");
        Ok(serde_json::to_vec(&page(json!({"instances":[created]})))?)
    }));
    let mut host = c.inventory().await.unwrap().remove(0);
    let mut b = budget.clone();
    b.deduct_lag(&host, candidate);
    assert_eq!(b.remaining["cost"], budget.remaining["cost"]);
    assert_eq!(b.remaining["ip"], budget.remaining["ip"]);
    assert_eq!(b.remaining["cpu/n4"], budget.remaining["cpu/n4"] - 32);
    assert_eq!(b.remaining["vpc"], budget.remaining["vpc"] - 1);
    host.creation_ms = Some(NOW - 300_001);
    let mut fresh = budget.clone();
    fresh.deduct_lag(&host, candidate);
    assert_eq!(fresh, budget);
}

#[tokio::test]
async fn missing_samples_never_imply_free_capacity() {
    let mut c = cloud();
    let api = c.transport.mock.take().unwrap();
    for metric in [
        "instances_per_vpc_network",
        "cpus_per_vm_family",
        "hdb_total_iops",
    ] {
        let original = api.clone();
        c.transport.mock = Some(Arc::new(move |method, path, query, body| {
            if path.ends_with("timeSeries") && query[0].1.contains(metric) {
                return Ok(serde_json::to_vec(&json!({"timeSeries":[]}))?);
            }
            original(method, path, query, body)
        }));
        assert!(
            c.capacity(NOW).await.is_err(),
            "cold-start metric: {metric}"
        );
    }
    assert_eq!(capacity::cpu_family("m4n-standard-64").unwrap(), "m4");
}

#[tokio::test]
async fn template_identity_secrets_and_external_addresses_block_launch() {
    let mut c = cloud();
    let api = c.transport.mock.take().unwrap();
    for key in ["serviceAccounts", "metadata", "networkInterfaces"] {
        let original = api.clone();
        c.transport.mock = Some(Arc::new(move |method, path, query, body| {
            let original = original(method, path, query, body)?;
            if !path.contains("instanceTemplates") {
                return Ok(original);
            }
            let mut template: Value = serde_json::from_slice(&original)?;
            let p = &mut template["properties"];
            match key {
                "serviceAccounts" => {
                    p[key][0]["email"] =
                        json!("cp-prod-runner@example-next.iam.gserviceaccount.com")
                }
                "metadata" => p[key]["items"][0]["key"] = json!("api-token"),
                _ => p[key][0]["ipv6AccessConfigs"] = json!([{}]),
            }
            Ok(serde_json::to_vec(&template)?)
        }));
        assert!(c.prepare(TAG, SHA.trim()).await.is_err(), "{key}");
    }
}

#[tokio::test]
async fn enrollment_evidence_requires_a_matching_completed_insert() {
    let c = cloud();
    let b = batch(&c).await;
    let v = vm(1);
    let inventory = [Vm::parse(&c.config, &v).unwrap()];
    let receipt = || {
        Some(Receipt {
            operation_id: "op-1".into(),
            operation_group_id: "111".into(),
        })
    };
    let mut op = json!({"operationType":"insert","status":"RUNNING","operationGroupId":"111",
        "targetLink":v["selfLink"],"targetId":"1"});
    let report = |op: &Value| b.report(&inventory, receipt(), std::slice::from_ref(op));
    assert!(!report(&op).unwrap().confirmed_insert(&inventory[0]));
    assert!(report(&op).unwrap().confirmed.is_empty());
    op["status"] = json!("DONE");
    assert!(
        b.report(&inventory, None, &[op.clone()])
            .unwrap()
            .confirmed
            .is_empty()
    );
    assert_eq!(report(&op).unwrap().confirmed[&inventory[0].name], "1");
    assert!(report(&op).unwrap().confirmed_insert(&inventory[0]));
    op["targetLink"] = json!("projects/example-other/zones/us-east5-a/instances/next-p1-0001");
    assert!(report(&op).is_err());
    op["targetLink"] = v["selfLink"].clone();
    op["targetId"] = json!("2");
    assert!(report(&op).is_err());
}

#[tokio::test]
async fn quota_rejection_and_unknowns_remain_distinct() {
    let mut c = cloud();
    let b = batch(&c).await;
    let inventory = (1..=12)
        .map(|n| Vm::parse(&c.config, &vm(n)).unwrap())
        .collect::<Vec<_>>();
    let receipt = Receipt {
        operation_id: "op-1".into(),
        operation_group_id: "111".into(),
    };
    let ops: Vec<_> = ["QUOTA_EXCEEDED","PERMISSION_DENIED","IP_SPACE_EXHAUSTED","ZONE_RESOURCE_POOL_EXHAUSTED","STOCKOUT"]
        .iter().enumerate().map(|(idx,code)| json!({
            "operationType":"insert","status":"DONE","operationGroupId":"111",
            "targetLink":format!("projects/example-next/zones/us-east5-a/instances/next-p1-{:04}",idx+13),
            "error":{"errors":[{"code":code}]}
        })).collect();
    let report = b.report(&inventory, Some(receipt), &ops).unwrap();
    assert_eq!(
        (report.delivered.len(), report.failed, report.unknown),
        (12, 5, 3)
    );
    assert_eq!(
        report.failures,
        [
            Failure::Quota,
            Failure::Rejected,
            Failure::Quota,
            Failure::Stock,
            Failure::Stock
        ]
    );
    c.transport.mock = Some(Arc::new(|method, _, _, _| {
        if method == Method::GET {
            return Ok(serde_json::to_vec(&vm(1))?);
        }
        Err("403".into())
    }));
    let host = &report.delivered[0];
    assert_eq!(c.label(host).await.unwrap_err().to_string(), "403");
    assert!(!host.labeled());
}
