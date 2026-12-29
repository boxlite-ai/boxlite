use super::*;

const ZONE: &str = "us-east5-a";
const NETWORK: &str = "projects/example-ultra/global/networks/ultra";

#[test]
fn only_the_private_service_peer_is_compatible_with_local_accounting() {
    let peer = json!({"name":"servicenetworking-googleapis-com","state":"ACTIVE",
      "network":"https://www.googleapis.com/compute/v1/projects/x0123456789abcdefp-tp/global/networks/servicenetworking",
      "stackType":"IPV4_ONLY","exchangeSubnetRoutes":true,
      "importCustomRoutes":false,"exportCustomRoutes":false,
      "importSubnetRoutesWithPublicIp":false,"exportSubnetRoutesWithPublicIp":false});
    let valid =
        |peers: Value| super::super::capacity::isolated_peerings(&json!({"peerings":peers}));
    assert!(valid(json!([peer])));
    let mut other = peer.clone();
    let url = peer["network"].as_str().unwrap();
    other["network"] = json!(url.replace("/x0", "/t0"));
    assert!(valid(json!([other])));
    for prefix in ["/y0", "/t", "/t00", "/tg"] {
        other["network"] = json!(url.replace("/x0", prefix));
        assert!(!valid(json!([other])));
    }
    assert!(!valid(json!([peer, peer])));
    assert!(!valid(Value::Null));
    for (key, value) in [
        ("state", json!("INACTIVE")),
        ("network", json!(NETWORK)),
        ("name", json!("other")),
        ("importCustomRoutes", json!(true)),
        ("exportCustomRoutes", Value::Null),
        ("importSubnetRoutesWithPublicIp", json!(true)),
        ("exportSubnetRoutesWithPublicIp", json!(true)),
    ] {
        let mut bad = peer.clone();
        bad[key] = value;
        assert!(!valid(json!([bad])));
    }
}

fn quota_info(id: &str) -> Value {
    let (metric, location, value) = match id {
        "CPUS-ALL-REGIONS-per-project" => ("cpus_all_regions", "global", "3000"),
        "CPUS-PER-VM-FAMILY-per-project-region" => ("cpus_per_vm_family", "us-east5", "1500"),
        "INSTANCES-per-VPC-Network" => ("instances_per_vpc_network", "global", "15000"),
        "HDB-TOTAL-GB-per-project-region" => {
            ("hyperdisk_balanced_total_storage", "us-east5", "40960")
        }
        "HDB-TOTAL-IOPS-per-project-zone" => {
            ("hyperdisk_balanced_total_provisioned_iops", ZONE, "6000000")
        }
        "HDB-TOTAL-THROUGHPUT-per-project-zone" => (
            "hyperdisk_balanced_total_provisioned_throughput",
            ZONE,
            "2000000",
        ),
        _ => panic!("unexpected quota {id}"),
    };
    let mut info = json!({
        "quotaId":id,"metric":format!("compute.googleapis.com/{metric}"),
        "dimensionsInfos":[{"applicableLocations":[location],"details":{"value":value}}]
    });
    if id == "INSTANCES-per-VPC-Network" {
        info["isFixed"] = json!(true);
        info["dimensions"] = json!(["network_id"]);
    }
    if id == "CPUS-PER-VM-FAMILY-per-project-region" {
        info["dimensionsInfos"][0]["dimensions"] = json!({"vm_family":"N4","region":"us-east5"});
    }
    info
}

fn rehearsal() -> Cloud {
    let mut cfg: Config = serde_json::from_str(
        &include_str!("../../../tests/fixtures/gcp.json")
            .replace("next-dev-v1", "ultra-runner-v1")
            .replace("next-dev", "ultra")
            .replace("dev", "ultra")
            .replace("example-next", "example-ultra")
            .replace("example-releases", "ultra-mock-releases"),
    )
    .unwrap();
    cfg.machines = vec![cfg.machines.remove(1)];
    let mut c = Cloud::local(cfg, "http://127.0.0.1:1").unwrap();
    let original = cloud().transport.mock.unwrap();
    c.transport.mock = Some(Arc::new(move |method, path, query, body| {
        assert_eq!(method, Method::GET);
        let row = if let Some((_, id)) = path.split_once("/quotaInfos/") {
            quota_info(id)
        } else if path.ends_with("/aggregated/instances") {
            json!({"items":{
              "zones/us-east5-a":{"instances":[
                {"zone":ZONE,"id":"1","machineType":"n4-standard-32","networkInterfaces":[{"network":NETWORK}]},
                {"zone":ZONE,"id":"2","machineType":"n4-standard-32","networkInterfaces":[{"network":"projects/example-ultra/global/networks/other"}]}
              ]},
              "zones/us-west1-a":{"instances":[
                {"zone":"us-west1-a","id":"3","machineType":"n4-standard-64","networkInterfaces":[{"network":NETWORK}]}
              ]}
            }})
        } else if path.ends_with("/aggregated/disks") {
            json!({"items":{"zones/us-east5-a":{"disks":[
              {"zone":ZONE,"type":"hyperdisk-balanced","id":"6","sizeGb":"1024","provisionedIops":"6000","provisionedThroughput":"320"},
              {"zone":ZONE,"type":"pd-balanced","id":"7","sizeGb":"500"}
            ]}}})
        } else if path.ends_with("/aggregated/reservations") {
            json!({"items":{"zones/us-east5-a":{"reservations":[
                {"id":"4","zone":ZONE,"specificReservation":{"instanceProperties":{"machineType":"n4-standard-32"},"count":"2"}}
            ]}}})
        } else if path.ends_with("/aggregated/operations") {
            assert_eq!(query[0], ("filter", "status != DONE"));
            json!({"items":{"global":{"warning":{"code":"NO_RESULTS_ON_PAGE"}}}})
        } else if path.ends_with("/example-ultra") {
            json!({"quotas":[{"metric":"NETWORKS","usage":2,"limit":50}]})
        } else if path.ends_with("/regions/us-east5") {
            json!({"name":"us-east5","quotas":[{"metric":"INSTANCES","limit":240,"usage":1}]})
        } else if path.ends_with("/networks/ultra") {
            json!({"name":"ultra","id":"1234"})
        } else if path.ends_with("/subnetworks/ultra") {
            json!({"name":"ultra","network":NETWORK,"utilizationDetails":{"ipv4Utilizations":[{"totalFreeIp":"65532"}]}})
        } else if path.ends_with("/timeSeries") {
            if query[0].1.contains("instances_per_vpc_network") {
                return Ok(b"{}".to_vec());
            }
            let usage = if query[0].1.contains("balanced_total_storage") {
                "5736"
            } else {
                "48"
            };
            json!({"timeSeries":[{"points":[{"interval":{"endTime":"2027-01-14T19:00:00Z"},"value":{"int64Value":usage}}]}]})
        } else {
            return original(method, path, query, body);
        };
        Ok(serde_json::to_vec(&row)?)
    }));
    c
}

fn native_scan(change: fn(&str, &mut Value)) -> Cloud {
    let mut c = rehearsal();
    c.config.bucket = "ultra-releases".into();
    c.config.validate().unwrap();
    assert!(!c.config.is_mock_pool());
    let original = c.transport.mock.take().unwrap();
    c.transport.mock = Some(Arc::new(move |method, path, query, body| {
        assert_eq!(method, Method::GET);
        let link = format!("https://www.googleapis.com/compute/v1/{NETWORK}");
        let mut response = match path {
            "v1/projects/example-ultra" => json!({
                "projectId":"example-ultra","lifecycleState":"ACTIVE","projectNumber":"12345"
            }),
            "v1/services/servicenetworking.googleapis.com/connections" => {
                assert_eq!(query, [("network", NETWORK)]);
                json!({"connections":[{
                    "network":"projects/12345/global/networks/ultra",
                    "service":"services/servicenetworking.googleapis.com",
                    "peering":"servicenetworking-googleapis-com",
                    "reservedPeeringRanges":["ultra-services"]
                }]})
            }
            "compute/v1/projects/example-ultra/global/addresses/ultra-services" => json!({
                "id":"456","name":"ultra-services","purpose":"VPC_PEERING","addressType":"INTERNAL",
                "status":"IN_USE","network":link
            }),
            _ => serde_json::from_slice(&original(method, path, query, body)?)?,
        };
        if path == "compute/v1/projects/example-ultra" {
            response["name"] = json!("example-ultra");
            response["xpnProjectStatus"] = json!("UNSPECIFIED_XPN_PROJECT_STATUS");
        } else if path.ends_with("/networks/ultra") {
            response["selfLink"] = json!(link);
            response["peerings"] = json!([{
                "name":"servicenetworking-googleapis-com",
                "network":"https://www.googleapis.com/compute/v1/projects/new-producer-id/global/networks/servicenetworking",
                "state":"ACTIVE","stackType":"IPV4_ONLY","exchangeSubnetRoutes":true,
                "importCustomRoutes":false,"exportCustomRoutes":false,
                "importSubnetRoutesWithPublicIp":false,"exportSubnetRoutesWithPublicIp":false
            }]);
        } else if path.ends_with("/subnetworks/ultra") {
            response["network"] = json!(link);
        }
        change(path, &mut response);
        Ok(serde_json::to_vec(&response)?)
    }));
    c
}

#[tokio::test]
async fn native_capacity_uses_the_verified_service_and_charges_the_full_shared_inventory() {
    let b = native_scan(|_, _| {}).capacity(NOW).await.unwrap();
    assert_eq!(b, rehearsal().capacity(NOW).await.unwrap());
    let c = native_scan(|path, v| {
        if path.ends_with("/aggregated/operations") {
            let zone =
                "https://www.googleapis.com/compute/v1/projects/example-ultra/zones/us-east5-a";
            *v = json!({"items":{"zones/us-east5-a":{"operations":[{
                "status":"RUNNING","operationType":"DetachNetworkEndpoints",
                "zone":zone,"targetLink":format!("{zone}/networkEndpointGroups/test")
            }]}}});
        }
    });
    assert_eq!(c.capacity(NOW).await.unwrap(), b);
}

#[tokio::test]
async fn native_capacity_rejects_invalid_consumer_peering_routes_range_and_inventory() {
    for (suffix, pointer, bad) in [
        (
            "compute/v1/projects/example-ultra",
            "/xpnProjectStatus",
            json!("HOST"),
        ),
        (
            "compute/v1/projects/example-ultra",
            "/xpnProjectStatus",
            Value::Null,
        ),
        ("v1/projects/example-ultra", "/projectId", json!("other")),
        (
            "v1/projects/example-ultra",
            "/projectNumber",
            json!("45678"),
        ),
        (
            "connections",
            "/connections/0/network",
            json!("projects/12345/global/networks/other"),
        ),
        ("connections", "/connections/0/peering", json!("other")),
        (
            "connections",
            "/connections/0/service",
            json!("services/other"),
        ),
        (
            "connections",
            "/connections/0/reservedPeeringRanges",
            json!(["ultra-services", "more"]),
        ),
        ("connections", "/connections", json!([])),
        ("addresses/ultra-services", "/id", json!("0")),
        (
            "addresses/ultra-services",
            "/network",
            json!("projects/other/global/networks/ultra"),
        ),
        (
            "addresses/ultra-services",
            "/purpose",
            json!("PRIVATE_SERVICE_CONNECT"),
        ),
        ("addresses/ultra-services", "/status", json!("RESERVING")),
        (
            "subnetworks/ultra",
            "/network",
            json!("projects/other/global/networks/ultra"),
        ),
        ("networks/ultra", "/peerings/0/network", json!(NETWORK)),
        (
            "networks/ultra",
            "/peerings/0/exportCustomRoutes",
            json!(true),
        ),
        (
            "networks/ultra",
            "/peerings/0/importCustomRoutes",
            Value::Null,
        ),
        ("networks/ultra", "/peerings/0/state", json!("INACTIVE")),
        ("aggregated/reservations", "/items", Value::Null),
        (
            "aggregated/operations",
            "/items",
            json!({"global":{"operations":[{"status":"PENDING","operationType":"bulkInsert"}]}}),
        ),
        ("timeSeries", "", json!({})),
    ] {
        let mut c = native_scan(|_, _| {});
        let original = c.transport.mock.take().unwrap();
        c.transport.mock = Some(Arc::new(move |method, path, query, body| {
            let mut v: Value = serde_json::from_slice(&original(method, path, query, body)?)?;
            if path.ends_with(suffix)
                && let Some(field) = v.pointer_mut(pointer)
            {
                *field = bad.clone();
            }
            Ok(serde_json::to_vec(&v)?)
        }));
        assert!(c.capacity(NOW).await.is_err(), "{suffix} {pointer}");
    }
}

#[tokio::test]
async fn native_capacity_rejects_replaced_network_or_expired_sample() {
    let mut c = native_scan(|_, _| {});
    let original = c.transport.mock.take().unwrap();
    let reads = AtomicUsize::new(0);
    c.transport.mock = Some(Arc::new(move |method, path, query, body| {
        let mut v: Value = serde_json::from_slice(&original(method, path, query, body)?)?;
        if path.ends_with("/networks/ultra") && reads.fetch_add(1, Ordering::SeqCst) > 0 {
            v["id"] = json!("5432");
        }
        Ok(serde_json::to_vec(&v)?)
    }));
    assert!(
        c.capacity(NOW)
            .await
            .unwrap_err()
            .to_string()
            .contains("network changed")
    );
    assert!(
        native_scan(|_, _| {})
            .capacity(NOW + 86_400_000)
            .await
            .is_err()
    );
}

#[tokio::test]
async fn sparse_allocations_use_the_larger_of_reported_and_live_project_usage() {
    let b = rehearsal().capacity(NOW).await.unwrap();
    assert_eq!(b.remaining["cpu"], 3000 - 192);
    assert_eq!(b.remaining["cpu/n4"], 1500 - 128);
    assert_eq!(b.remaining["vm"], 240 - 2 - 2);
    assert_eq!(b.remaining["ip"], 65532 - 4);
    assert_eq!(b.remaining["vpc"], 15000 - 2);
    assert_eq!(b.remaining["gib"], 40960 - 5736);
    assert_eq!(b.remaining["iops/us-east5-a"], 6000000 - 6000);
    assert_eq!(b.remaining["throughput/us-east5-a"], 2000000 - 320);
}

#[tokio::test]
async fn sparse_reconciliation_fails_closed_on_unknown_project_state() {
    for (path_suffix, replacement) in [
        (
            "aggregated/instances",
            json!({"items":{"zones/us-east5-a":{"warning":{"code":"UNREACHABLE"}}}}),
        ),
        (
            "aggregated/reservations",
            json!({"items":{"zones/us-east5-a":{"reservations":[{"id":"1","zone":ZONE,"aggregateReservation":{}}]}}}),
        ),
        (
            "aggregated/disks",
            json!({"items":{"zones/us-east5-a":{"disks":[{"id":"1","zone":ZONE,"type":"hyperdisk-balanced","sizeGb":"765"}]}}}),
        ),
        (
            "aggregated/operations",
            json!({"items":{"global":{"operations":[{"status":"PENDING","operationType":"bulkInsert"}]}}}),
        ),
        ("timeSeries", json!({})),
        ("timeSeries", json!({"unit":"1"})),
        (
            "timeSeries",
            json!({"timeSeries":[{"points":[{"interval":{"endTime":"2027-01-14T06:00:00Z"},"value":{"int64Value":"1"}}]}]}),
        ),
        (
            "INSTANCES-per-VPC-Network",
            json!({"quotaId":"INSTANCES-per-VPC-Network","metric":"compute.googleapis.com/instances_per_vpc_network","dimensions":["network_id"],"dimensionsInfos":[]}),
        ),
        (
            "networks/ultra",
            json!({"name":"ultra","id":"1234","peerings":[{}]}),
        ),
    ] {
        let mut c = rehearsal();
        let original = c.transport.mock.take().unwrap();
        c.transport.mock = Some(Arc::new(move |method, path, query, body| {
            if path.ends_with(path_suffix) {
                return Ok(serde_json::to_vec(&replacement)?);
            }
            original(method, path, query, body)
        }));
        assert!(
            c.capacity(NOW).await.is_err(),
            "{path_suffix} should have blocked"
        );
    }
}

#[tokio::test]
async fn only_unambiguous_endpoint_detaches_can_coexist_with_quota_sampling() {
    let zone = "https://www.googleapis.com/compute/v1/projects/example-ultra/zones/us-east5-a";
    let detach = json!({"status":"RUNNING","operationType":"DetachNetworkEndpoints",
        "zone":zone,"targetLink":format!("{zone}/networkEndpointGroups/test")});
    for (ops, allowed) in [
        (json!([detach]), true),
        (
            json!([detach, {"operationType":"bulkInsert","status":"RUNNING"}]),
            false,
        ),
        (
            json!([{"operationType":"DetachNetworkEndpoints","status":"RUNNING"}]),
            false,
        ),
    ] {
        let mut c = rehearsal();
        let original = c.transport.mock.take().unwrap();
        c.transport.mock = Some(Arc::new(move |method, path, query, body| {
            if path.ends_with("aggregated/operations") {
                return Ok(serde_json::to_vec(&json!({
                    "items":{"zones/us-east5-a":{"operations":ops}}
                }))?);
            }
            original(method, path, query, body)
        }));
        assert_eq!(c.capacity(NOW).await.is_ok(), allowed);
    }
}

#[tokio::test]
async fn new_operation_during_quota_collection_blocks_the_decision() {
    let mut c = rehearsal();
    let original = c.transport.mock.take().unwrap();
    let reads = AtomicUsize::new(0);
    c.transport.mock = Some(Arc::new(move |method, path, query, body| {
        if path.ends_with("aggregated/operations") && reads.fetch_add(1, Ordering::SeqCst) == 1 {
            return Ok(serde_json::to_vec(&json!({
                "items":{"zones/us-east5-a":{"operations":[{"status":"RUNNING","operationType":"insert"}]}}
            }))?);
        }
        original(method, path, query, body)
    }));
    let error = c.capacity(NOW).await.unwrap_err();
    assert!(error.to_string().contains("unresolved compute operations"));
}

#[tokio::test]
async fn network_specific_quota_overrides_the_default_and_other_networks() {
    let mut c = rehearsal();
    let original = c.transport.mock.take().unwrap();
    c.transport.mock = Some(Arc::new(move |method, path, query, body| {
        if path.ends_with("INSTANCES-per-VPC-Network") {
            let mut info = quota_info("INSTANCES-per-VPC-Network");
            for (id, limit) in [("5678", "50"), ("1234", "7")] {
                info["dimensionsInfos"].as_array_mut().unwrap().push(json!({
                    "dimensions":{"network_id":id}, "details":{"value":limit},
                    "applicableLocations":["global"]
                }));
            }
            return Ok(serde_json::to_vec(&info)?);
        }
        original(method, path, query, body)
    }));
    assert_eq!(c.capacity(NOW).await.unwrap().remaining["vpc"], 7 - 2);
}

#[tokio::test]
async fn unit_only_network_response_uses_fixed_limit_and_live_nics() {
    let mut c = rehearsal();
    let original = c.transport.mock.take().unwrap();
    c.transport.mock = Some(Arc::new(move |method, path, query, body| {
        if path.ends_with("timeSeries") && query[0].1.contains("instances_per_vpc_network") {
            return Ok(serde_json::to_vec(&json!({"unit":"1"}))?);
        }
        original(method, path, query, body)
    }));
    assert_eq!(c.capacity(NOW).await.unwrap().remaining["vpc"], 14998);
}
