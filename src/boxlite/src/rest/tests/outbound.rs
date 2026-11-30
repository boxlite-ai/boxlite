use super::*;
use crate::litebox::NetworkHandle;
use crate::rest::{litebox::RestBox, options::BoxliteRestOptions, types::BoxResponse};
use std::sync::Arc;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

fn network_at(url: String) -> NetworkHandle {
    let client = ApiClient::new(&BoxliteRestOptions::new(url)).unwrap();
    let info: BoxResponse = serde_json::from_value(serde_json::json!({
        "box_id":"policy-box", "name":null, "status":"running",
        "created_at":"2026-07-14T00:00:00Z", "updated_at":"2026-07-14T00:00:00Z",
        "pid":null, "image":"alpine:latest", "cpus":1, "memory_mib":512
    }))
    .unwrap();
    NetworkHandle::new(Arc::new(RestBox::new(client, info.to_box_info().unwrap())))
}

async fn peer(
    status: u16,
    headers: &str,
    body: &str,
) -> (NetworkHandle, tokio::task::JoinHandle<(String, String)>) {
    let (url, server) = recording_peer(status, headers, body).await;
    (network_at(url), server)
}

async fn recording_peer(
    status: u16,
    headers: &str,
    body: &str,
) -> (String, tokio::task::JoinHandle<(String, String)>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let response = http_reply(status, headers, body);
    let server = tokio::spawn(async move { capture_request(&listener, &response).await });
    (url, server)
}

fn http_reply(status: u16, headers: &str, body: &str) -> String {
    format!(
        "HTTP/1.1 {status} Test\r\nContent-Length: {}\r\nConnection: close\r\n{headers}\r\n{body}",
        body.len()
    )
}

async fn capture_request(listener: &tokio::net::TcpListener, reply: &str) -> (String, String) {
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut head = Vec::new();
        while !head.ends_with(b"\r\n\r\n") {
            assert!(head.len() < 16 << 10);
            head.push(stream.read_u8().await.unwrap());
        }
        let head = String::from_utf8(head).unwrap();
        let length = head
            .lines()
            .find_map(|line| {
                let (name, value) = line.split_once(':')?;
                name.eq_ignore_ascii_case("content-length")
                    .then(|| value.trim().parse::<usize>().unwrap())
            })
            .unwrap_or(0);
        assert!(length < 64 << 10);
        let mut body = vec![0; length];
        stream.read_exact(&mut body).await.unwrap();
        stream.write_all(reply.as_bytes()).await.unwrap();
        (head, String::from_utf8(body).unwrap())
    })
    .await
    .unwrap()
}

fn replacement() -> OutboundReplacement {
    OutboundReplacement::new(
        OutboundRevision::parse("rev-a").unwrap(),
        OutboundSnapshot {
            policy: OutboundNetworkConfig::default(),
            revision: OutboundRevision::parse("rev-b").unwrap(),
        },
    )
    .unwrap()
}

#[tokio::test]
async fn cloud_outbound_replacement_preserves_deny_presence_on_the_wire() {
    for deny_net in [
        None,
        Some(vec![]),
        Some(vec!["example.com:443".to_string()]),
    ] {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let handle = network_at(format!("http://{}", listener.local_addr().unwrap()));
        let current = r#"{"policy_type":"legacy","revision":"previous","admission":"legacy","policy":{"mode":"enabled","allow_net":[],"deny_net":[]}}"#;
        let applied = serde_json::json!({
            "policy_type": "complete",
            "revision": "committed",
            "admission": "extended_ipv4",
            "policy": {"mode": "enabled", "allow_net": [], "deny_net": deny_net.as_deref().unwrap_or_default()}
        });
        let server = tokio::spawn(async move {
            let headers = "Content-Type: application/json\r\n";
            let (head, body) = capture_request(&listener, &http_reply(200, headers, current)).await;
            assert_eq!(
                head.lines().next(),
                Some("GET /v1/boxes/policy-box/network/outbound HTTP/1.1")
            );
            assert!(body.is_empty());
            capture_request(&listener, &http_reply(200, headers, &applied.to_string())).await
        });
        handle
            .update_outbound_policy(crate::net::CompleteOutboundPolicy {
                mode: crate::runtime::options::NetworkMode::Enabled,
                allow_net: Vec::new(),
                deny_net: deny_net.clone(),
            })
            .await
            .unwrap();
        let (head, body) = server.await.unwrap();
        assert_eq!(
            head.lines().next(),
            Some("PUT /v1/boxes/policy-box/network/outbound HTTP/1.1")
        );
        let normalized = head.to_ascii_lowercase();
        assert!(normalized.contains("content-type: application/json\r\n"));
        assert!(!normalized.contains("if-match:"));
        assert!(!normalized.contains("x-boxlite-outbound-revision:"));
        let mut expected =
            serde_json::json!({"policy_version": 2, "mode": "enabled", "allow_net": []});
        if let Some(deny_net) = deny_net {
            expected["deny_net"] = serde_json::json!(deny_net);
        }
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&body).unwrap(),
            expected
        );
    }
}

#[tokio::test]
async fn cloud_outbound_replacement_refuses_a_flat_legacy_server() {
    let (handle, server) = peer(
        200,
        "ETag: \"legacy\"\r\n",
        r#"{"mode":"enabled","allow_net":[]}"#,
    )
    .await;
    let result = handle
        .update_outbound_policy(crate::net::CompleteOutboundPolicy::default())
        .await;
    assert!(matches!(result, Err(BoxliteError::Unsupported(_))));
    let (head, _) = server.await.unwrap();
    assert_eq!(
        head.lines().next(),
        Some("GET /v1/boxes/policy-box/network/outbound HTTP/1.1")
    );
}

#[tokio::test]
async fn outbound_rest_public_put_preserves_optional_precondition_on_the_wire() {
    let policy = OutboundNetworkConfig::default();
    let (handle, unconditional) = peer(200, "Content-Type: application/json\r\n", "{}").await;
    handle.update_outbound(policy.clone()).await.unwrap();
    let (url, conditional) = recording_peer(200, "", "").await;
    let client = ApiClient::new(&BoxliteRestOptions::new(url)).unwrap();
    let response = client
        .authorized_request(Method::PUT, "/boxes/policy-box/network/outbound")
        .await
        .unwrap()
        .header(reqwest::header::IF_MATCH, "\"rev-a\"")
        .json(&policy)
        .send()
        .await
        .unwrap();
    assert!(response.status().is_success());

    let (unconditional_head, unconditional_body) = unconditional.await.unwrap();
    let (conditional_head, conditional_body) = conditional.await.unwrap();
    for head in [&unconditional_head, &conditional_head] {
        assert!(head.starts_with("PUT /v1/boxes/policy-box/network/outbound HTTP/1.1\r\n"));
    }
    assert!(
        !unconditional_head
            .to_ascii_lowercase()
            .contains("\r\nif-match:")
    );
    assert!(
        conditional_head
            .to_ascii_lowercase()
            .contains("\r\nif-match: \"rev-a\"\r\n")
    );
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&conditional_body).unwrap(),
        serde_json::from_str::<serde_json::Value>(&unconditional_body).unwrap(),
    );
}

#[tokio::test]
async fn outbound_rest_reads_typed_cloud_legacy_snapshot_without_etag() {
    let body = r#"{"policy_type":"legacy","revision":"rev-a","admission":"legacy","policy":{"mode":"enabled","allow_net":[],"deny_net":[]}}"#;
    let (network, server) = peer(200, "Content-Type: application/json\r\n", body).await;

    let snapshot = network.outbound_snapshot().await.unwrap();
    assert_eq!(snapshot.revision, OutboundRevision::parse("rev-a").unwrap());
    assert_eq!(snapshot.policy, OutboundNetworkConfig::default());
    let (request, _) = server.await.unwrap();
    assert!(request.starts_with("GET /v1/boxes/policy-box/network/outbound "));
}

#[tokio::test]
async fn outbound_rest_reads_typed_cloud_legacy_status() {
    let snapshot = serde_json::json!({
        "revision": "rev-a",
        "admission": "legacy",
        "policy": {"mode": "enabled", "allow_net": [], "deny_net": []},
    });
    let mut persisted = snapshot.clone();
    persisted["policy_type"] = "legacy".into();
    let body = serde_json::json!({
        "persisted": persisted,
        "runtime_persisted": snapshot.clone(),
        "observed": {"snapshot": snapshot, "application_state": "confirmed"},
        "application_state": "confirmed",
    });
    let (network, server) =
        peer(200, "Content-Type: application/json\r\n", &body.to_string()).await;

    let status = network.outbound_status().await.unwrap();
    assert_eq!(
        status.application_state,
        OutboundApplicationState::Confirmed
    );
    assert_eq!(
        status.persisted.revision,
        OutboundRevision::parse("rev-a").unwrap()
    );
    assert_eq!(status.observed.unwrap().snapshot, status.persisted);
    let (request, _) = server.await.unwrap();
    assert!(request.starts_with("GET /v1/boxes/policy-box/network/outbound/status "));
}

#[tokio::test]
async fn outbound_rest_legacy_snapshot_refuses_typed_complete_policy_with_legacy_admission() {
    let body = r#"{"policy_type":"complete","revision":"rev-a","admission":"legacy","policy":{"mode":"enabled","allow_net":[],"deny_net":[]}}"#;
    let (network, server) = peer(200, "Content-Type: application/json\r\n", body).await;

    assert!(matches!(
        network.outbound_snapshot().await,
        Err(BoxliteError::Unsupported(_))
    ));
    server.await.unwrap();
}

#[tokio::test]
async fn outbound_rest_unconditional_legacy_put_omits_if_match() {
    let (network, server) = peer(200, "", "{}").await;
    let policy = OutboundNetworkConfig::default();

    network.update_outbound(policy.clone()).await.unwrap();

    let (request, body) = server.await.unwrap();
    let request = request.to_ascii_lowercase();
    assert!(request.starts_with("put /v1/boxes/policy-box/network/outbound "));
    assert!(!request.contains("\r\nif-match:"));
    assert_eq!(
        serde_json::from_str::<OutboundNetworkConfig>(&body).unwrap(),
        policy
    );
}

#[tokio::test]
async fn outbound_rest_projects_only_typed_legacy_cloud_snapshots() {
    for policy_type in ["legacy", "complete"] {
        let snapshot = serde_json::json!({
            "revision": "rev-a",
            "admission": "legacy",
            "policy": {"mode":"enabled","allow_net":[],"deny_net":[]}
        });
        let mut committed = snapshot.clone();
        committed["policy_type"] = policy_type.into();
        let (handle, request) = peer(200, "", &committed.to_string()).await;
        let reply = handle.outbound_snapshot().await;
        if policy_type == "legacy" {
            assert_eq!(reply.unwrap().revision.as_str(), "rev-a");
        } else {
            assert!(matches!(reply, Err(BoxliteError::Unsupported(_))));
        }
        assert!(
            request
                .await
                .unwrap()
                .0
                .starts_with("GET /v1/boxes/policy-box/network/outbound ")
        );

        let status = serde_json::json!({
            "persisted": committed,
            "runtime_persisted": snapshot,
            "observed": {"snapshot": snapshot, "application_state": "confirmed"},
            "application_state": "confirmed"
        });
        let (handle, request) = peer(200, "", &status.to_string()).await;
        let reply = handle.outbound_status().await;
        if policy_type == "legacy" {
            let status = reply.unwrap();
            assert_eq!(status.persisted.revision.as_str(), "rev-a");
            assert_eq!(status.observed.unwrap().snapshot, status.persisted);
        } else {
            assert!(matches!(reply, Err(BoxliteError::Unsupported(_))));
        }
        assert!(
            request
                .await
                .unwrap()
                .0
                .starts_with("GET /v1/boxes/policy-box/network/outbound/status ")
        );
    }
}

#[tokio::test]
async fn outbound_rest_refuses_empty_extended_identity_on_legacy_routes() {
    let snapshot =
        serde_json::json!({"policy":{"mode":"enabled","allow_net":[]},"revision":"rev-a"});
    let mut observed = snapshot.clone();
    observed["admission"] = "extended_ipv4".into();
    observed["application_state"] = "confirmed".into();
    let body = serde_json::json!({"persisted":snapshot,"observed":observed,"application_state":"confirmed"}).to_string();
    let (network, request) = peer(200, "", &body).await;
    let status = network.outbound_status().await;
    assert!(
        matches!(status, Err(BoxliteError::Unsupported(_))),
        "legacy status represented an extended identity: {status:?}"
    );
    assert!(
        request
            .await
            .unwrap()
            .0
            .starts_with("GET /v1/boxes/policy-box/network/outbound/status ")
    );

    let (network, request) = peer(
        200,
        "ETag: \"rev-a\"\r\n",
        r#"{"mode":"enabled","allow_net":[],"admission":"extended_ipv4"}"#,
    )
    .await;
    assert!(matches!(
        network.outbound_snapshot().await,
        Err(BoxliteError::Unsupported(_))
    ));
    assert!(
        request
            .await
            .unwrap()
            .0
            .starts_with("GET /v1/boxes/policy-box/network/outbound ")
    );
}

#[tokio::test]
async fn outbound_rest_total_timeout_includes_a_stalled_acknowledgement_body() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let handle = network_at(format!("http://{}", listener.local_addr().unwrap()));
    let server = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut request = [0; 4096];
        assert!(stream.read(&mut request).await.unwrap() > 0);
        stream
            .write_all(b"HTTP/1.1 200 OK\r\nETag: \"rev-b\"\r\nContent-Length: 100\r\n\r\n")
            .await
            .unwrap();
        std::future::pending::<()>().await;
        drop(stream);
    });
    let result = tokio::time::timeout(
        std::time::Duration::from_secs(13),
        handle.replace_outbound_snapshot(replacement()),
    )
    .await;
    server.abort();
    let _ = server.await;
    let error = result
        .expect("outbound exchange exceeded its total bound")
        .unwrap_err();
    assert!(matches!(error, BoxliteError::Network(_)));
    assert!(
        error.to_string().to_ascii_lowercase().contains("timed out"),
        "{error}"
    );
}

#[tokio::test]
async fn outbound_rest_replacement_sends_metadata_outside_unchanged_policy_body() {
    let candidate = replacement();
    let body = serde_json::to_string(&candidate.candidate().policy).unwrap();
    let (handle, server) = peer(200, "ETag: \"rev-b\"\r\n", &body).await;
    assert_eq!(
        handle.replace_outbound_snapshot(candidate).await.unwrap(),
        OutboundReplaceOutcome::Applied
    );
    let (head, body) = server.await.unwrap();
    let head = head.to_ascii_lowercase();
    assert!(head.starts_with("put /v1/boxes/policy-box/network/outbound/snapshot http/1.1\r\n"));
    assert!(head.contains("\r\nif-match: \"rev-a\"\r\n"));
    assert!(head.contains("\r\nx-boxlite-outbound-revision: rev-b\r\n"));
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&body).unwrap(),
        serde_json::json!({"mode":"enabled","allow_net":[]})
    );
}

#[tokio::test]
async fn outbound_rest_rejects_unconfirmed_acknowledgements_and_old_peers() {
    for (status, headers, body) in [
        (200, "", r#"{"mode":"enabled"}"#),
        (200, "ETag: W/\"rev-b\"\r\n", r#"{"mode":"enabled"}"#),
        (200, "ETag: \"wrong\"\r\n", r#"{"mode":"enabled"}"#),
        (
            200,
            "ETag: \"rev-b\"\r\nETag: \"rev-b\"\r\n",
            r#"{"mode":"enabled"}"#,
        ),
        (200, "ETag: \"rev-b\"\r\n", r#"{"mode":"disabled"}"#),
        (200, "ETag: \"rev-b\"\r\n", "invalid-json"),
        (201, "ETag: \"rev-b\"\r\n", r#"{"mode":"enabled"}"#),
    ] {
        let (handle, server) = peer(status, headers, body).await;
        assert!(
            handle
                .replace_outbound_snapshot(replacement())
                .await
                .is_err(),
            "accepted {status} / {headers} / {body}"
        );
        assert!(
            server
                .await
                .unwrap()
                .0
                .starts_with("PUT /v1/boxes/policy-box/network/outbound/snapshot ")
        );
    }
    for status in [404, 405, 501] {
        let (handle, server) = peer(status, "", "old server").await;
        assert!(matches!(
            handle.replace_outbound_snapshot(replacement()).await,
            Err(BoxliteError::Unsupported(_))
        ));
        server.await.unwrap();
    }
    let (handle, server) = peer(412, "", "stale").await;
    assert_eq!(
        handle
            .replace_outbound_snapshot(replacement())
            .await
            .unwrap(),
        OutboundReplaceOutcome::PreconditionFailed
    );
    server.await.unwrap();
}

#[tokio::test]
async fn outbound_rest_distinguishes_unavailable_reads_from_a_missing_box() {
    for (body, missing_box) in [
        (
            r#"{"statusCode":404,"message":"Cannot GET outbound policy","error":"Not Found"}"#,
            false,
        ),
        (
            r#"{"statusCode":404,"message":"Box not found","error":"Not Found","code":"not_found"}"#,
            true,
        ),
    ] {
        let (handle, server) = peer(404, "Content-Type: application/json\r\n", body).await;
        let snapshot_error = handle.outbound_snapshot().await.unwrap_err();
        assert_eq!(
            matches!(snapshot_error, BoxliteError::NotFound(_)),
            missing_box
        );
        assert_eq!(
            matches!(snapshot_error, BoxliteError::Unsupported(_)),
            !missing_box
        );
        assert!(
            server
                .await
                .unwrap()
                .0
                .starts_with("GET /v1/boxes/policy-box/network/outbound ")
        );

        let (handle, server) = peer(404, "Content-Type: application/json\r\n", body).await;
        let status_error = handle.outbound_status().await.unwrap_err();
        assert_eq!(
            matches!(status_error, BoxliteError::NotFound(_)),
            missing_box
        );
        assert_eq!(
            matches!(status_error, BoxliteError::Unsupported(_)),
            !missing_box
        );
        assert!(
            server
                .await
                .unwrap()
                .0
                .starts_with("GET /v1/boxes/policy-box/network/outbound/status ")
        );
    }
}

#[tokio::test]
async fn outbound_rest_snapshot_reads_policy_and_strong_etag() {
    let (handle, server) = peer(
        200,
        "ETag: \"rev-a\"\r\n",
        r#"{"mode":"enabled","allow_net":["example.com"]}"#,
    )
    .await;
    let snapshot = handle.outbound_snapshot().await.unwrap();
    assert_eq!(snapshot.revision.as_str(), "rev-a");
    assert_eq!(snapshot.policy.allow_net, ["example.com"]);
    assert!(
        server
            .await
            .unwrap()
            .0
            .starts_with("GET /v1/boxes/policy-box/network/outbound ")
    );
    let (handle, server) = peer(
        200,
        "ETag: \"rev-a\"\r\n",
        r#"{"mode":"disabled","allow_net":["example.com"]}"#,
    )
    .await;
    assert!(handle.outbound_snapshot().await.is_err());
    server.await.unwrap();
}

#[tokio::test]
async fn outbound_rest_snapshot_preserves_installed_hostname_spelling() {
    let (handle, server) = peer(
        200,
        "ETag: \"rev-a\"\r\n",
        r#"{"mode":"enabled","allow_net":["example.com."]}"#,
    )
    .await;
    let snapshot = handle.outbound_snapshot().await.unwrap();
    assert_eq!(snapshot.revision.as_str(), "rev-a");
    assert_eq!(snapshot.policy.allow_net, ["example.com."]);
    assert!(snapshot.policy.validate().is_err());
    server.await.unwrap();
}

#[tokio::test]
async fn outbound_rest_status_preserves_installed_hostname_spelling() {
    let policy = serde_json::json!({"mode":"enabled","allow_net":["example.com."]});
    let body = serde_json::json!({
        "persisted":{"policy":policy,"revision":"rev-a"},
        "observed":{"policy":policy,"revision":"rev-a","application_state":"confirmed"},
        "application_state":"confirmed"
    })
    .to_string();
    let (handle, server) = peer(200, "", &body).await;
    let status = handle.outbound_status().await.unwrap();
    assert_eq!(
        status.application_state,
        OutboundApplicationState::Confirmed
    );
    assert_eq!(status.persisted.policy.allow_net, ["example.com."]);
    assert_eq!(status.observed.unwrap().snapshot, status.persisted);
    server.await.unwrap();
}

#[tokio::test]
async fn outbound_rest_status_preserves_uncertainty_and_validates_confirmation() {
    let policy = serde_json::json!({"mode":"enabled","allow_net":[]});
    for (phase, pending, observed_revision, observed_phase, succeeds) in [
        ("confirmed", None, "rev-a", "confirmed", true),
        ("uncertain", Some("rev-b"), "rev-a", "confirmed", true),
        ("pending", Some("rev-b"), "rev-b", "pending", true),
        ("confirmed", Some("rev-b"), "rev-a", "confirmed", false),
        ("confirmed", None, "rev-b", "confirmed", false),
        ("confirmed", None, "rev-a", "pending", false),
    ] {
        let body = serde_json::json!({
            "persisted":{"policy":policy,"revision":"rev-a"},
            "runtime_persisted":{"policy":policy,"revision":"rev-a"},
            "observed":{"policy":policy,"revision":observed_revision,"application_state":observed_phase},
            "capabilities":["revision-v1"],
            "application_state":phase,"pending_revision":pending
        }).to_string();
        let (handle, server) = peer(200, "", &body).await;
        let status = handle.outbound_status().await;
        assert_eq!(status.is_ok(), succeeds, "{body}: {status:?}");
        if let Ok(status) = status {
            assert_eq!(
                serde_json::to_value(status).unwrap()["application_state"],
                phase
            );
        }
        assert!(
            server
                .await
                .unwrap()
                .0
                .starts_with("GET /v1/boxes/policy-box/network/outbound/status ")
        );
    }
    let (handle, server) = peer(200, "", r#"{"mode":"enabled"}"#).await;
    assert!(
        handle.outbound_status().await.is_err(),
        "old policy body is not versioned status"
    );
    server.await.unwrap();
}
