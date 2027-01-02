use super::*;
use crate::ProxyMutationState;
use crate::litebox::NetworkHandle;
use crate::rest::{litebox::RestBox, options::BoxliteRestOptions, types::BoxResponse};
use std::sync::Arc;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const MANAGED_CAPABILITY: &str = r#"{"capabilities":{"outbound_proxy_registry_enabled":true}}"#;

fn authenticated(url: &str) -> BoxliteRestOptions {
    BoxliteRestOptions::new(url).with_api_key("test-only-key")
}

fn assert_json_write(head: &str, request: &str) {
    assert_eq!(head.lines().next().unwrap(), format!("{request} HTTP/1.1"));
    for (header, expected) in [
        ("authorization", "Bearer test-only-key"),
        ("content-type", "application/json"),
    ] {
        let mut values = head.lines().filter_map(|line| {
            let (name, value) = line.split_once(':')?;
            name.eq_ignore_ascii_case(header).then(|| value.trim())
        });
        assert!(
            values.next() == Some(expected),
            "missing or incorrect {header}"
        );
        assert!(values.next().is_none(), "duplicate {header}");
    }
}

async fn exchange(listener: &tokio::net::TcpListener, response: &str) -> (String, String) {
    let (stream, _) = listener.accept().await.unwrap();
    exchange_stream(stream, response).await
}

async fn exchange_stream(
    mut stream: impl tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
    response: &str,
) -> (String, String) {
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
    stream.write_all(response.as_bytes()).await.unwrap();
    (head, String::from_utf8(body).unwrap())
}

#[tokio::test]
async fn managed_proxy_registry_requires_tls_and_does_not_replay_credentials() {
    verify_registry_writes(None, "/v1/proxies").await;
    verify_registry_writes(Some("default"), "/v1/default/proxies").await;
}

async fn registry_peer(
    prefix: Option<&str>,
) -> (
    crate::OutboundProxyHandle,
    tokio::net::TcpListener,
    tokio_rustls::TlsAcceptor,
) {
    use rustls::pki_types::PrivatePkcs8KeyDer;
    let rcgen::CertifiedKey { cert, key_pair } =
        rcgen::generate_simple_self_signed(vec!["127.0.0.1".into()]).unwrap();
    let server_config = rustls::ServerConfig::builder()
        .with_no_client_auth()
        .with_single_cert(
            vec![cert.der().clone()],
            PrivatePkcs8KeyDer::from(key_pair.serialize_der()).into(),
        )
        .unwrap();
    let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(server_config));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("https://{}", listener.local_addr().unwrap());
    let mut options = authenticated(&url);
    if let Some(prefix) = prefix {
        options = options.with_path_prefix(prefix);
    }
    let mut client = ApiClient::new(&options).unwrap();
    client.trust_managed_test_peer(cert.der());
    (
        crate::OutboundProxyHandle(Arc::new(client)),
        listener,
        acceptor,
    )
}

#[tokio::test]
async fn managed_proxy_registry_reads_validate_every_record() {
    let (registry, listener, acceptor) = registry_peer(None).await;
    let record = serde_json::json!({
        "registration_id":"4071a5f8-fa8d-436e-a628-2f69c0ef491a",
        "name":"office", "url":"https://proxy.example", "credential_configured":true
    });
    let mut invalid = record.clone();
    invalid["registration_id"] = "invalid".into();
    let mut unsafe_endpoint = record.clone();
    unsafe_endpoint["url"] = "https://login@proxy.example".into();
    let positional = serde_json::json!([record["registration_id"], "office", record["url"], true]);
    let replies = [
        ("", serde_json::json!({"proxies":[]})),
        ("/office", record.clone()),
        ("", serde_json::json!({"proxies":[record]})),
        ("", serde_json::json!({"proxies":[record,invalid]})),
        ("/office", unsafe_endpoint),
        ("/office", serde_json::json!({"name":"office"})),
        ("/other", record.clone()),
        ("/office", positional.clone()),
        ("", serde_json::json!({"proxies":[positional]})),
    ];
    let worker = tokio::spawn(async move {
        for (suffix, reply) in replies {
            for (path, body) in [
                ("/v1/config".to_string(), MANAGED_CAPABILITY.to_string()),
                (format!("/v1/proxies{suffix}"), reply.to_string()),
            ] {
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let (head, payload) =
                    tokio::time::timeout(std::time::Duration::from_secs(5), async {
                        let (stream, _) = listener.accept().await.unwrap();
                        exchange_stream(acceptor.accept(stream).await.unwrap(), &response).await
                    })
                    .await
                    .unwrap();
                assert!(head.starts_with(&format!("GET {path} ")));
                assert!(payload.is_empty());
            }
        }
    });
    assert!(registry.list().await.unwrap().is_empty());
    let item = registry.get("office").await.unwrap();
    assert_eq!(serde_json::to_value(&item).unwrap(), record);
    assert_eq!(registry.list().await.unwrap(), [item]);
    assert!(registry.list().await.is_err());
    assert!(registry.get("office").await.is_err());
    assert!(registry.get("office").await.is_err());
    assert!(registry.get("other").await.is_err());
    assert!(registry.get("office").await.is_err());
    assert!(registry.list().await.is_err());
    worker.await.unwrap();
}

async fn verify_registry_writes(prefix: Option<&str>, collection: &'static str) {
    use crate::{OutboundProxyHandle, ProxyCredential, ProxyCredentialChange};
    const ID: &str = "4071a5f8-fa8d-436e-a628-2f69c0ef491a";

    let rejected = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let plain_client = ApiClient::new(&BoxliteRestOptions::new(format!(
        "http://{}",
        rejected.local_addr().unwrap()
    )))
    .unwrap();
    let registry = OutboundProxyHandle(Arc::new(plain_client));
    assert_eq!(format!("{registry:?}"), "OutboundProxyHandle { .. }");
    let password = uuid::Uuid::new_v4().to_string();
    let credential = ProxyCredential::new("username-marker", &password).unwrap();
    let placeholder = format!("{credential:?}");
    assert!(!placeholder.contains("username-marker") && !placeholder.contains(&password));
    assert!(
        registry
            .create("outbound", "https://proxy.example", Some(&credential))
            .await
            .is_err()
    );
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(100), rejected.accept())
            .await
            .is_err()
    );

    let (registry, listener, acceptor) = registry_peer(prefix).await;
    let redirect_to = rejected.local_addr().unwrap();
    let malformed_reply = format!("malformed {password}");
    let reflected = serde_json::json!({"credential":credential}).to_string();
    let worker = tokio::spawn(async move {
        let mut writes = Vec::new();
        for (verb, status, headers, body) in [
            (
                "POST",
                201,
                String::new(),
                r#"{"registration_id":"4071a5f8-fa8d-436e-a628-2f69c0ef491a","name":"outbound","url":"https://proxy.example","credential_configured":true}"#,
            ),
            ("PATCH", 200, String::new(), malformed_reply.as_str()),
            ("PATCH", 409, String::new(), "rejected username-marker"),
            (
                "PATCH",
                307,
                format!("Location: http://{redirect_to}/outside\r\n"),
                "",
            ),
            ("PATCH", 0, String::new(), ""),
            ("POST", 201, String::new(), reflected.as_str()),
            ("DELETE", 204, String::new(), ""),
        ] {
            for (prefix, status, headers, body) in [
                (
                    "GET /v1/config ".to_owned(),
                    200,
                    String::new(),
                    MANAGED_CAPABILITY,
                ),
                (
                    format!(
                        "{verb} {collection}{} ",
                        match verb {
                            "POST" => String::new(),
                            "DELETE" => format!("/outbound?registration_id={ID}"),
                            _ => "/outbound".to_owned(),
                        }
                    ),
                    status,
                    headers,
                    body,
                ),
            ] {
                let response = if status == 0 {
                    String::new()
                } else {
                    format!(
                        "HTTP/1.1 {status} Test\r\nContent-Length: {}\r\nConnection: close\r\n{headers}\r\n{body}",
                        body.len()
                    )
                };
                let (head, body) = tokio::time::timeout(std::time::Duration::from_secs(5), async {
                    let (stream, _) = listener.accept().await.unwrap();
                    let stream = acceptor.accept(stream).await.unwrap();
                    exchange_stream(stream, &response).await
                })
                .await
                .unwrap();
                assert!(head.starts_with(&prefix));
                if prefix.starts_with("DELETE ") {
                    assert!(body.is_empty());
                } else if !prefix.starts_with("GET ") {
                    assert_json_write(&head, prefix.trim_end());
                    writes.push(serde_json::from_str::<serde_json::Value>(&body).unwrap());
                }
            }
        }
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(100), listener.accept())
                .await
                .is_err()
        );
        writes
    });
    let results = [
        registry
            .create("outbound", "https://proxy.example", Some(&credential))
            .await
            .unwrap(),
        registry
            .update("outbound", ID, None, ProxyCredentialChange::Keep)
            .await
            .unwrap(),
        registry
            .update(
                "outbound",
                ID,
                Some("https://changed.example"),
                ProxyCredentialChange::Keep,
            )
            .await
            .unwrap(),
        registry
            .update("outbound", ID, None, ProxyCredentialChange::Clear)
            .await
            .unwrap(),
        registry
            .update(
                "outbound",
                ID,
                Some("https://changed.example"),
                ProxyCredentialChange::Set(credential),
            )
            .await
            .unwrap(),
    ];
    assert_eq!(
        results.each_ref().map(|result| result.state),
        [
            ProxyMutationState::Accepted,
            ProxyMutationState::Accepted,
            ProxyMutationState::Rejected,
            ProxyMutationState::Unknown,
            ProxyMutationState::Unknown
        ]
    );
    assert!(!format!("{results:?}").contains(&password));
    assert_eq!(
        serde_json::to_value(&results[0]).unwrap()["registration_id"],
        "4071a5f8-fa8d-436e-a628-2f69c0ef491a"
    );
    let malformed = registry
        .create("public", "https://proxy.example", None)
        .await
        .unwrap();
    assert_eq!(malformed.state, ProxyMutationState::Unknown);
    assert!(!format!("{malformed:?}").contains(&password));
    assert_eq!(
        registry.remove("outbound", ID).await.unwrap().state,
        ProxyMutationState::Accepted
    );
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(100), rejected.accept())
            .await
            .is_err()
    );
    let writes = worker.await.unwrap();
    assert_eq!(
        writes[5],
        serde_json::json!({"name":"public","url":"https://proxy.example"})
    );
    let login = serde_json::json!({"username":"username-marker", "password":password});
    assert!(
        writes[0]
            == serde_json::json!({
                "name":"outbound", "url":"https://proxy.example", "credential":login
            })
    );
    assert_eq!(writes[1], serde_json::json!({"registration_id":ID}));
    assert_eq!(
        writes[2],
        serde_json::json!({"url":"https://changed.example","registration_id":ID})
    );
    assert_eq!(
        writes[3],
        serde_json::json!({"credential":null,"registration_id":ID})
    );
    assert!(
        writes[4]
            == serde_json::json!({
                "credential":login, "registration_id":"4071a5f8-fa8d-436e-a628-2f69c0ef491a", "url":"https://changed.example"
            })
    );
}

async fn scripted_peer(
    replies: Vec<(u16, &'static str, &'static str)>,
) -> (String, tokio::task::JoinHandle<Vec<(String, String)>>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        let mut requests = Vec::new();
        for (status, headers, body) in replies {
            let response = format!(
                "HTTP/1.1 {status} Test\r\nContent-Length: {}\r\nConnection: close\r\n{headers}\r\n{body}",
                body.len(),
            );
            requests.push(
                tokio::time::timeout(
                    std::time::Duration::from_secs(5),
                    exchange(&listener, &response),
                )
                .await
                .unwrap(),
            );
        }
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(100), listener.accept())
                .await
                .is_err(),
            "unexpected additional request"
        );
        requests
    });
    (url, server)
}

fn network_at(url: String) -> NetworkHandle {
    let client = ApiClient::new(&authenticated(&url)).unwrap();
    let info: BoxResponse = serde_json::from_value(serde_json::json!({
        "box_id":"policy-box", "name":null, "status":"running",
        "created_at":"2026-07-14T00:00:00Z", "updated_at":"2026-07-14T00:00:00Z",
        "pid":null, "image":"alpine:latest", "cpus":1, "memory_mib":512
    }))
    .unwrap();
    NetworkHandle::new(
        Arc::new(RestBox::new(client, info.to_box_info().unwrap())),
        &Default::default(),
    )
}

#[tokio::test]
async fn managed_proxy_sends_only_the_binding_and_requires_an_exact_reply() {
    use ProxyMutationState::*;
    for (name, status, reply, expected) in [
        (
            None,
            200,
            r#"{"mode":{"enabled":null},"proxy":null}"#,
            Unknown,
        ),
        (
            Some("blue"),
            200,
            r#"{"mode":{"enabled":null},"proxy":"blue"}"#,
            Unknown,
        ),
        (None, 200, r#"["enabled",null]"#, Unknown),
        (Some("blue"), 200, r#"["enabled","blue"]"#, Unknown),
        (
            Some("blue"),
            200,
            r#"{"mode":"enabled","allow_net":["example.org"],"proxy":"blue"}"#,
            Accepted,
        ),
        (
            None,
            200,
            r#"{"mode":"enabled","allow_net":[],"proxy":null}"#,
            Accepted,
        ),
        (None, 200, r#"{"mode":"enabled","allow_net":[]}"#, Unknown),
        (
            Some("blue"),
            200,
            r#"{"mode":"enabled","allow_net":[],"proxy":"other"}"#,
            Unknown,
        ),
        (Some("blue"), 403, "{}", Rejected),
        (None, 409, "{}", Unknown),
        (None, 200, r#"{"proxy":null}"#, Unknown),
        (None, 502, "{}", Unknown),
    ] {
        let (url, server) =
            scripted_peer(vec![(200, "", MANAGED_CAPABILITY), (status, "", reply)]).await;
        let result = network_at(url).set_managed_proxy(name).await.unwrap();
        assert_eq!(result.state, expected);
        let requests = server.await.unwrap();
        assert!(requests[0].0.starts_with("GET /v1/config "));
        let (head, body) = &requests[1];
        assert_json_write(head, "PUT /v1/boxes/policy-box/network/outbound");
        assert!(!head.to_lowercase().contains("if-match"));
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(body).unwrap(),
            serde_json::json!({"proxy":name})
        );
    }
}

#[tokio::test]
async fn managed_proxy_requires_named_capability_members() {
    for config in [
        r#"[{"outbound_proxy_registry_enabled":true}]"#,
        r#"{"capabilities":[true,null,null,null,null,null,null,null,null,null,null,null,null,null,null,null]}"#,
    ] {
        let (url, server) = scripted_peer(vec![(200, "", config)]).await;
        let client = ApiClient::new(&authenticated(&url)).unwrap();
        assert!(client.require_managed_proxy().await.is_err());
        assert_eq!(server.await.unwrap().len(), 1);
    }
}

#[tokio::test]
async fn managed_proxy_inspection_distinguishes_missing_config_from_missing_box() {
    let (url, server) = scripted_peer(vec![(404, "", "{}")]).await;
    let rt = crate::BoxliteRuntime::rest(authenticated(&url)).unwrap();
    assert!(rt.get_details("policy-box", true).await.is_err());
    assert_eq!(server.await.unwrap().len(), 1);

    let (url, server) = scripted_peer(vec![(200, "", MANAGED_CAPABILITY), (404, "", "{}")]).await;
    let rt = crate::BoxliteRuntime::rest(authenticated(&url)).unwrap();
    assert!(rt.get_details("policy-box", true).await.unwrap().is_none());
    assert_eq!(server.await.unwrap().len(), 2);
}

#[tokio::test]
async fn managed_proxy_inspection_rejects_redirects_without_another_get() {
    let (url, server) = scripted_peer(vec![
        (200, "", MANAGED_CAPABILITY),
        (307, "Location: /elsewhere\r\n", ""),
    ])
    .await;
    let rt = crate::BoxliteRuntime::rest(authenticated(&url)).unwrap();
    assert!(rt.get_details("policy-box", true).await.is_err());
    assert_eq!(server.await.unwrap().len(), 2);
}

#[tokio::test]
async fn managed_proxy_inspection_redacts_invalid_bodies_only_for_verified_reads() {
    for verify in [false, true] {
        let mut replies = vec![];
        if verify {
            replies.push((200, "", MANAGED_CAPABILITY));
        }
        replies.push((200, "", "peer-marker"));
        let (url, server) = scripted_peer(replies).await;
        let rt = crate::BoxliteRuntime::rest(authenticated(&url)).unwrap();
        let err = rt.get_details("policy-box", verify).await.err().unwrap();
        assert_eq!(err.to_string().contains("peer-marker"), !verify);
        assert_eq!(server.await.unwrap().len(), 1 + usize::from(verify));
    }
}

#[tokio::test]
async fn managed_proxy_inspection_requires_string_fields() {
    macro_rules! details {
        ($fields:literal) => {
            concat!(r#"{"box_id":"office","status":"running","created_at":"","updated_at":"","image":"alpine","cpus":1,"memory_mib":512,"network":{"outbound":{"#, $fields, "}}}")
        };
    }
    for (body, valid) in [
        (details!(r#""mode":"enabled""#), true),
        (
            details!(r#""mode":"enabled","proxy":"blue","udp":"proxy""#),
            true,
        ),
        (
            details!(r#""mode":"disabled","proxy":"blue","udp":"blocked""#),
            true,
        ),
        (details!(r#""mode":"enabled","proxy":null"#), false),
        (details!(r#""mode":{"enabled":null}"#), false),
        (
            details!(r#""mode":"enabled","proxy":"blue","udp":{"proxy":null}"#),
            false,
        ),
    ] {
        let (url, peer) = scripted_peer(vec![(200, "", MANAGED_CAPABILITY), (200, "", body)]).await;
        let rt = crate::BoxliteRuntime::rest(authenticated(&url)).unwrap();
        let result = rt.get_details("office", true).await;
        assert_eq!(
            result.is_ok_and(|v| v.is_some_and(|d| d.binding.is_some())),
            valid,
            "{body}"
        );
        assert_eq!(peer.await.unwrap().len(), 2);
    }
}

#[tokio::test]
async fn managed_proxy_inspection_rejects_duplicate_fields() {
    macro_rules! details {
        ($extra:literal, $network:literal, $outbound:literal) => {
            concat!(r#"{"box_id":"office","name":"alias","status":"running","created_at":"","updated_at":"","image":"alpine","cpus":1,"memory_mib":512,"#, $extra,
                r#""network":{"#, $network, r#""outbound":{"mode":"enabled","#, $outbound, "}}}")
        };
    }
    for body in [
        details!(r#""box_id":"other","#, "", r#""proxy":"blue""#),
        details!(r#""name":"other","#, "", r#""proxy":"blue""#),
        details!(r#""network":null,"#, "", r#""proxy":"blue""#),
        details!("", r#""outbound":null,"#, r#""proxy":"blue""#),
        details!("", "", r#""proxy":"blue","proxy":null"#),
        details!("", "", r#""proxy":"blue","udp":"blocked","udp":"proxy""#),
    ] {
        for verify in [true, false] {
            let mut replies = Vec::new();
            if verify {
                replies.push((200, "", MANAGED_CAPABILITY));
            }
            replies.push((200, "", body));
            let (url, server) = scripted_peer(replies).await;
            let rt = crate::BoxliteRuntime::rest(authenticated(&url)).unwrap();
            let error = rt
                .get_details("office", verify)
                .await
                .err()
                .expect("ambiguous Box");
            assert_eq!(error.to_string().contains("blue"), !verify);
            assert_eq!(server.await.unwrap().len(), 1 + usize::from(verify));
        }
    }
}

#[tokio::test]
async fn managed_proxy_inspection_redacts_invalid_box_ids() {
    let body = r#"{"box_id":"peer-marker/invalid","name":"office","status":"running","created_at":"","updated_at":"","image":"alpine","cpus":1,"memory_mib":512,"network":{"outbound":{"mode":"enabled","proxy":"blue"}}}"#;
    let (url, server) = scripted_peer(vec![(200, "", MANAGED_CAPABILITY), (200, "", body)]).await;
    let rt = crate::BoxliteRuntime::rest(authenticated(&url)).unwrap();
    let error = rt.get_details("office", true).await.err().unwrap();
    assert!(!error.to_string().contains("peer-marker"));
    assert_eq!(server.await.unwrap().len(), 2);
}

#[tokio::test]
async fn managed_proxy_inspection_hides_another_id_on_name_collision() {
    let body = r#"{"box_id":"peer-marker","name":"created-box","status":"running","created_at":"","updated_at":"","image":"alpine","cpus":1,"memory_mib":512,"network":{"outbound":{"mode":"enabled","proxy":"blue"}}}"#;
    let (url, server) = scripted_peer(vec![
        (200, "", BOX),
        (200, "", MANAGED_CAPABILITY),
        (200, "", body),
    ])
    .await;
    let rt = crate::BoxliteRuntime::rest(authenticated(&url)).unwrap();
    let handle = rt.get("created-box").await.unwrap().unwrap();
    let error = handle.details(true).await.err().unwrap();
    assert!(!error.to_string().contains("peer-marker"), "{error}");
    assert_eq!(server.await.unwrap().len(), 3);
}

#[tokio::test]
async fn managed_proxy_inspection_preserves_ordinary_shape_diagnostics() {
    let body = r#"{"box_id":"office","status":"running","created_at":"","updated_at":"","image":"alpine","cpus":"invalid","memory_mib":512}"#;
    let (url, server) = scripted_peer(vec![(200, "", body)]).await;
    let rt = crate::BoxliteRuntime::rest(authenticated(&url)).unwrap();
    let error = rt.get_details("office", false).await.err().unwrap();
    assert!(
        error.to_string().contains("failed to parse response"),
        "{error}"
    );
    assert_eq!(server.await.unwrap().len(), 1);
}

#[tokio::test]
async fn managed_proxy_inspection_uses_one_literal_segment() {
    for verify in [true, false] {
        let mut replies = Vec::new();
        if verify {
            replies.push((200, "", MANAGED_CAPABILITY));
        }
        replies.push((404, "", "{}"));
        let (url, server) = scripted_peer(replies).await;
        let rt = crate::BoxliteRuntime::rest(authenticated(&url)).unwrap();
        assert!(
            rt.get_details("office#test?/x%20", verify)
                .await
                .unwrap()
                .is_none()
        );
        let requests = server.await.unwrap();
        assert!(
            requests
                .last()
                .unwrap()
                .0
                .starts_with("GET /v1/boxes/office%23test%3F%2Fx%2520 ")
        );
    }
}

#[tokio::test]
async fn managed_proxy_inspection_requires_verified_metadata() {
    for (status, config) in [
        (200, "{}"),
        (
            200,
            r#"{"capabilities":{"outbound_proxy_registry_enabled":false}}"#,
        ),
        (503, "{}"),
    ] {
        let (url, server) = scripted_peer(vec![(status, "", config)]).await;
        let rt = crate::BoxliteRuntime::rest(authenticated(&url)).unwrap();
        assert!(rt.get_details("policy-box", true).await.is_err());
        assert_eq!(server.await.unwrap().len(), 1);
    }
    for (key, body) in [
        ("created-box", BOX),
        (
            "created-box",
            r#"{"box_id":"created-box","status":"running","created_at":"","updated_at":"","image":"alpine","cpus":1,"memory_mib":512,"network":{"outbound":{"mode":"enabled","udp":"proxy"},"inbound":{"mode":"disabled"}}}"#,
        ),
        (
            "different",
            r#"{"box_id":"created-box","status":"running","created_at":"","updated_at":"","image":"alpine","cpus":1,"memory_mib":512,"network":{"outbound":{"mode":"enabled","proxy":"office"},"inbound":{"mode":"disabled"}}}"#,
        ),
    ] {
        let (url, server) =
            scripted_peer(vec![(200, "", MANAGED_CAPABILITY), (200, "", body)]).await;
        let rt = crate::BoxliteRuntime::rest(authenticated(&url)).unwrap();
        assert!(rt.get_details(key, true).await.is_err());
        assert_eq!(server.await.unwrap().len(), 2);
    }
}

#[tokio::test]
async fn managed_proxy_reads_only_the_box_details_and_refuses_old_servers() {
    let (url, server) = scripted_peer(vec![
        (200, "", MANAGED_CAPABILITY),
        (
            200,
            "",
            r#"{"box_id":"policy-box","status":"running","created_at":"","updated_at":"","image":"alpine","cpus":1,"memory_mib":512,"network":{"outbound":{"mode":"enabled","proxy":"blue","udp":"proxy"}}}"#,
        ),
    ])
    .await;
    let status = crate::BoxliteRuntime::rest(authenticated(&url))
        .unwrap()
        .get_details("policy-box", true)
        .await
        .unwrap()
        .unwrap()
        .binding
        .unwrap();
    assert_eq!(
        serde_json::to_value(status).unwrap(),
        serde_json::json!({"proxy":"blue","udp":"proxy"})
    );
    assert!(
        server.await.unwrap()[1]
            .0
            .starts_with("GET /v1/boxes/policy-box ")
    );
    let (url, server) = scripted_peer(vec![(200, "", "{}")]).await;
    assert!(
        network_at(url)
            .set_managed_proxy(Some("blue"))
            .await
            .is_err()
    );
    assert_eq!(server.await.unwrap().len(), 1);
}

#[tokio::test]
async fn managed_proxy_ordinary_create_and_put_keep_the_old_wire_format() {
    let (url, server) = scripted_peer(vec![(201, "", BOX), (200, "", "{}")]).await;
    let runtime = crate::BoxliteRuntime::rest(authenticated(&url)).unwrap();
    let handle = runtime
        .create(crate::BoxOptions::default(), None)
        .await
        .unwrap();
    handle
        .network()
        .update_outbound(crate::OutboundNetworkConfig {
            deny_net: None,
            mode: crate::NetworkMode::Enabled,
            allow_net: vec!["example.org".to_string()],
        })
        .await
        .unwrap();
    let requests = server.await.unwrap();
    assert_json_write(&requests[0].0, "POST /v1/boxes");
    assert_json_write(&requests[1].0, "PUT /v1/boxes/created-box/network/outbound");
    let body = |idx: usize| serde_json::from_str::<serde_json::Value>(&requests[idx].1).unwrap();
    assert_eq!(body(0)["network"], serde_json::json!({"mode":"enabled"}));
    assert_eq!(
        body(1),
        serde_json::json!({"mode":"enabled","allow_net":["example.org"]})
    );
}

const BOX: &str = r#"{"box_id":"created-box","status":"running","created_at":"","updated_at":"","image":"alpine","cpus":1,"memory_mib":512}"#;
#[tokio::test]
async fn managed_proxy_create_preserves_admission_and_optional_box_id() {
    use crate::{BoxOptions, BoxliteRuntime, ManagedCreateAdmission};
    for (proxy, status, body, expected, id) in [
        (
            None,
            408,
            r#"[null,"array-box"]"#,
            ManagedCreateAdmission::Unknown,
            None,
        ),
        (
            None,
            408,
            r#"{"boxId":"existing-box","network":"unavailable"}"#,
            ManagedCreateAdmission::Admitted,
            Some("existing-box"),
        ),
        (
            Some("blue"),
            502,
            r#"{"network":{"outbound":false},"box_id":"existing-box"}"#,
            ManagedCreateAdmission::Unknown,
            Some("existing-box"),
        ),
        (
            Some("blue"),
            201,
            r#"{"network":{"outbound":"invalid"},"box_id":"existing-box"}"#,
            ManagedCreateAdmission::Unknown,
            Some("existing-box"),
        ),
        (
            Some("blue"),
            201,
            r#"{"box_id":"created-box","status":"running","created_at":"","updated_at":"","image":"alpine","cpus":1,"memory_mib":512,"network":{"outbound":{"mode":"enabled","proxy":"red","proxy":"blue"}}}"#,
            ManagedCreateAdmission::Unknown,
            Some("created-box"),
        ),
        (
            None,
            408,
            r#"{"boxId":"other","boxId":"created-box"}"#,
            ManagedCreateAdmission::Unknown,
            None,
        ),
        (
            Some("build-egress"),
            400,
            r#"{"message":"invalid request"}"#,
            ManagedCreateAdmission::Rejected,
            None,
        ),
        (
            None,
            408,
            r#"{"boxId":"admitted-box"}"#,
            ManagedCreateAdmission::Admitted,
            Some("admitted-box"),
        ),
        (
            None,
            408,
            r#"{"boxId":1}"#,
            ManagedCreateAdmission::Unknown,
            None,
        ),
        (
            None,
            500,
            r#"{"box_id":"possible-box"}"#,
            ManagedCreateAdmission::Unknown,
            Some("possible-box"),
        ),
        (
            Some("build-egress"),
            201,
            r#"{"network":{"outbound":{"proxy":"build-egress"}},"box_id":"created-box","status":["malformed"],"boxId":"alternate-box"}"#,
            ManagedCreateAdmission::Unknown,
            Some("created-box"),
        ),
        (
            None,
            502,
            r#"{"code":123,"boxId":"recovered-box"}"#,
            ManagedCreateAdmission::Unknown,
            Some("recovered-box"),
        ),
    ] {
        let (url, server) =
            scripted_peer(vec![(200, "", MANAGED_CAPABILITY), (status, "", body)]).await;
        let runtime =
            BoxliteRuntime::rest(authenticated(&url).with_path_prefix("default")).unwrap();
        let result = runtime
            .create_with_proxy_preference(BoxOptions::default(), None, proxy, None)
            .await
            .err()
            .unwrap();
        assert_eq!(result.admission, expected);
        assert_eq!(result.http_status, Some(status));
        assert_eq!(result.box_id.as_ref().map(|id| id.as_str()), id);
        let requests = server.await.unwrap();
        assert!(requests[0].0.starts_with("GET /v1/config "));
        assert_json_write(&requests[1].0, "POST /v1/default/boxes");
        let body: serde_json::Value = serde_json::from_str(&requests[1].1).unwrap();
        assert!(body.pointer("/network/outbound/udp").is_none());
        assert_eq!(
            body.pointer("/network/outbound/proxy"),
            proxy.map(serde_json::Value::from).as_ref()
        );
    }
}

#[tokio::test]
async fn managed_proxy_create_confirms_fractional_cpu_without_repeating_post() {
    use crate::{BoxOptions, BoxliteRuntime, ManagedCreateAdmission};
    macro_rules! created {
        ($cpu:literal) => {
            concat!(r#"{"network":{"outbound":{"mode":"enabled","proxy":"office"},"inbound":{"mode":"disabled"}},"box_id":"created-box","status":"running","created_at":"","updated_at":"","image":"alpine","#,
                $cpu, r#""memory_mib":512}"#)
        };
    }
    for (body, confirmed) in [
        (created!(r#""cpus":0.125,"#), true),
        (created!(r#""cpus":1,"#), false),
        (created!(""), false),
    ] {
        let (url, peer) = scripted_peer(vec![(200, "", MANAGED_CAPABILITY), (201, "", body)]).await;
        let runtime = BoxliteRuntime::rest(authenticated(&url)).unwrap();
        let options = BoxOptions {
            cpus: Some(0.125),
            ..Default::default()
        };
        let result = runtime
            .create_with_proxy_preference(options, None, Some("office"), None)
            .await;
        let requests = peer.await.unwrap();
        assert_eq!(requests.len(), 2);
        assert!(requests[1].0.starts_with("POST "));
        let sent: serde_json::Value = serde_json::from_str(&requests[1].1).unwrap();
        assert_eq!(sent["cpus"], 0.125);
        if confirmed {
            assert_eq!(result.unwrap().id().as_str(), "created-box");
        } else {
            let failure = result.err().expect("unconfirmed CPU allocation");
            assert_eq!(failure.admission, ManagedCreateAdmission::Admitted);
            assert_eq!(failure.http_status, Some(201));
            assert_eq!(failure.box_id.unwrap().as_str(), "created-box");
            assert!(matches!(failure.source, BoxliteError::Unsupported(_)));
        }
    }
}

#[tokio::test]
async fn managed_proxy_create_returns_box_on_valid_acknowledgement() {
    use crate::{BoxOptions, BoxliteRuntime};
    let box_body = r#"{"network":{"outbound":{"mode":"enabled","proxy":"build-egress"},"inbound":{"mode":"disabled"}},"box_id":"created-box","status":"running","created_at":"","updated_at":"","image":"alpine","cpus":1,"memory_mib":512}"#;
    let (url, server) =
        scripted_peer(vec![(200, "", MANAGED_CAPABILITY), (201, "", box_body)]).await;
    let runtime =
        BoxliteRuntime::rest(BoxliteRestOptions::new(url).with_path_prefix("default")).unwrap();
    let box_handle = runtime
        .create_with_proxy_preference(BoxOptions::default(), None, Some("build-egress"), None)
        .await
        .unwrap();
    assert_eq!(box_handle.id().as_str(), "created-box");
    let requests = server.await.unwrap();
    assert_eq!(requests.len(), 2);
    assert!(requests[1].0.starts_with("POST /v1/default/boxes "));
}

#[tokio::test]
async fn managed_proxy_create_rejects_contradictions_before_detail_lookup() {
    use crate::{BoxOptions, BoxliteRuntime, OutboundUdpMode};
    macro_rules! created {
        ($fields:literal) => {
            concat!(r#"{"box_id":"created-box","status":"running","created_at":"","updated_at":"","image":"alpine","cpus":1,"memory_mib":512,"network":{"inbound":{"mode":"disabled"},"outbound":{"mode":"enabled","#,
                $fields, "}}}")
        };
    }
    for (body, udp, accepted) in [
        (created!(r#""proxy":"blue","udp":"proxy""#), None, false),
        (created!(r#""proxy":"blue","udp":null"#), None, false),
        (created!(r#""udp":"proxy""#), None, false),
        (
            created!(r#""udp":"blocked""#),
            Some(OutboundUdpMode::Proxy),
            false,
        ),
        (created!(r#""proxy":"blue","udp":"blocked""#), None, true),
        (created!(r#""proxy":"blue""#), None, true),
    ] {
        let (url, peer) = scripted_peer(vec![(200, "", MANAGED_CAPABILITY), (201, "", body)]).await;
        let runtime = BoxliteRuntime::rest(authenticated(&url)).unwrap();
        let result = runtime
            .create_with_proxy_preference(BoxOptions::default(), None, Some("blue"), udp)
            .await;
        assert_eq!(result.is_ok(), accepted, "{body}");
        if let Err(error) = result {
            assert_eq!(error.admission, ManagedCreateAdmission::Unknown);
            assert_eq!(error.box_id.unwrap().as_str(), "created-box");
        }
        let requests = peer.await.unwrap();
        assert_json_write(&requests[1].0, "POST /v1/boxes");
    }
}

#[tokio::test]
async fn managed_proxy_detail_confirms_binding_before_fractional_cpu_error() {
    let (url, peer) = scripted_peer(vec![
        (200, "", MANAGED_CAPABILITY),
        (201, "", BOX),
        (
            200,
            "",
            r#"{"box_id":"created-box","network":{"outbound":{"proxy":"blue","udp":"blocked"}}}"#,
        ),
    ])
    .await;
    let runtime = crate::BoxliteRuntime::rest(authenticated(&url)).unwrap();
    let options = crate::BoxOptions {
        cpus: Some(0.125),
        ..Default::default()
    };
    let error = runtime
        .create_with_proxy_preference(options, None, Some("blue"), None)
        .await
        .err()
        .expect("wrong CPU allocation");
    assert_eq!(error.admission, ManagedCreateAdmission::Admitted);
    assert_eq!(error.box_id.unwrap().as_str(), "created-box");
    assert!(matches!(error.source, BoxliteError::Unsupported(_)));
    let requests = peer.await.unwrap();
    assert_json_write(&requests[1].0, "POST /v1/boxes");
    assert!(requests[2].0.starts_with("GET /v1/boxes/created-box "));
}

#[tokio::test]
async fn managed_proxy_waiter_response_is_verified_by_box_id_without_recreating() {
    for (details, expected) in [
        (r#"["created-box",{"outbound":{"proxy":"blue"}}]"#, false),
        (
            r#"{"box_id":"created-box","network":[{"proxy":"blue"}]}"#,
            false,
        ),
        (
            r#"{"box_id":"created-box","network":{"outbound":{"proxy":"red","proxy":"blue"}}}"#,
            false,
        ),
        (
            r#"{"box_id":"created-box","network":{"outbound":{"proxy":"blue","udp":"proxy"}}}"#,
            false,
        ),
        (
            r#"{"box_id":"created-box","network":{"outbound":{"proxy":"blue","udp":null}}}"#,
            false,
        ),
        (
            r#"{"box_id":"created-box","network":{"outbound":{"proxy":"blue","udp":"blocked"}}}"#,
            true,
        ),
        (
            r#"{"box_id":"created-box","network":{"outbound":{"proxy":"blue","mode":"enabled"}}}"#,
            true,
        ),
        (
            r#"{"box_id":"created-box","network":{"outbound":{"proxy":"red","mode":"enabled"}}}"#,
            false,
        ),
        (
            r#"{"box_id":"other","network":{"outbound":{"proxy":"blue","mode":"enabled"}}}"#,
            false,
        ),
    ] {
        let (url, server) = scripted_peer(vec![
            (200, "", MANAGED_CAPABILITY),
            (201, "", BOX),
            (200, "", details),
        ])
        .await;
        let runtime = crate::BoxliteRuntime::rest(BoxliteRestOptions::new(url)).unwrap();
        let result = runtime
            .create_with_proxy_preference(crate::BoxOptions::default(), None, Some("blue"), None)
            .await;
        assert_eq!(result.is_ok(), expected);
        if let Err(err) = result {
            assert_eq!(err.admission, ManagedCreateAdmission::Unknown);
            assert_eq!(err.box_id.unwrap().as_str(), "created-box");
        }
        let requests = server.await.unwrap();
        assert!(requests[2].0.starts_with("GET /v1/boxes/created-box "));
    }
}

#[tokio::test]
async fn managed_proxy_udp_create_requires_the_exact_preference_on_the_same_box() {
    use crate::{BoxliteRuntime, OutboundUdpMode};
    for (udp, wire, details, expected) in [
        (
            OutboundUdpMode::Blocked,
            "blocked",
            r#"{"box_id":"created-box","network":{"outbound":{"proxy":"blue","udp":"blocked"}}}"#,
            true,
        ),
        (
            OutboundUdpMode::Proxy,
            "proxy",
            r#"{"box_id":"created-box","network":{"outbound":{"proxy":"blue","udp":"proxy"}}}"#,
            true,
        ),
        (
            OutboundUdpMode::Proxy,
            "proxy",
            r#"{"box_id":"created-box","network":{"outbound":{"proxy":"blue","udp":"blocked"}}}"#,
            false,
        ),
        (
            OutboundUdpMode::Proxy,
            "proxy",
            r#"{"box_id":"created-box","network":{"outbound":{"proxy":"blue"}}}"#,
            false,
        ),
    ] {
        let (url, server) = scripted_peer(vec![
            (200, "", MANAGED_CAPABILITY),
            (201, "", BOX),
            (200, "", details),
        ])
        .await;
        let runtime = BoxliteRuntime::rest(authenticated(&url)).unwrap();
        let result = runtime
            .create_with_proxy_preference(
                crate::BoxOptions::default(),
                None,
                Some("blue"),
                Some(udp),
            )
            .await;
        assert_eq!(result.is_ok(), expected);
        let requests = server.await.unwrap();
        assert_json_write(&requests[1].0, "POST /v1/boxes");
        let body: serde_json::Value = serde_json::from_str(&requests[1].1).unwrap();
        assert_eq!(body["network"]["outbound"]["udp"], wire);
        assert_eq!(body["network"]["outbound"]["proxy"], "blue");
        assert!(requests[2].0.starts_with("GET /v1/boxes/created-box "));
    }
}

#[tokio::test]
async fn managed_proxy_udp_put_keeps_binding_out_of_rule_replacement() {
    use crate::OutboundUdpMode::{Blocked, Proxy};
    for (udp, wire, reply, expected) in [
        (
            Proxy,
            "proxy",
            r#"{"mode":"enabled","allow_net":[],"udp":"blocked","udp":"proxy"}"#,
            false,
        ),
        (
            Blocked,
            "blocked",
            r#"{"mode":"enabled","allow_net":[],"udp":"blocked"}"#,
            true,
        ),
        (
            Proxy,
            "proxy",
            r#"{"mode":"enabled","allow_net":[],"udp":"proxy"}"#,
            true,
        ),
        (
            Proxy,
            "proxy",
            r#"{"mode":"enabled","allow_net":[]}"#,
            false,
        ),
        (
            Proxy,
            "proxy",
            r#"{"mode":"enabled","allow_net":[],"udp":"blocked"}"#,
            false,
        ),
    ] {
        let (url, server) =
            scripted_peer(vec![(200, "", MANAGED_CAPABILITY), (200, "", reply)]).await;
        let result = network_at(url)
            .update_outbound_with_udp(crate::OutboundNetworkConfig::default(), udp)
            .await;
        assert_eq!(result.is_ok(), expected);
        let requests = server.await.unwrap();
        assert_json_write(&requests[1].0, "PUT /v1/boxes/policy-box/network/outbound");
        let body: serde_json::Value = serde_json::from_str(&requests[1].1).unwrap();
        assert_eq!(
            body,
            serde_json::json!({"mode": "enabled", "allow_net": [], "udp":wire})
        );
    }
}

#[tokio::test]
async fn managed_proxy_put_compares_trimmed_rules_without_losing_denials() {
    let config = crate::OutboundNetworkConfig {
        allow_net: vec!["  example.org:443 ".into()],
        deny_net: Some(vec![" example.org:80 ".into()]),
        ..Default::default()
    };
    for (reply, accepted) in [
        (
            r#"{"mode":"enabled","allow_net":["example.org:443"],"deny_net":["example.org:80"],"udp":"proxy"}"#,
            true,
        ),
        (
            r#"{"mode":"enabled","allow_net":["example.org:444"],"deny_net":["example.org:80"],"udp":"proxy"}"#,
            false,
        ),
        (
            r#"{"mode":"enabled","allow_net":["example.org:443"],"deny_net":["example.org:81"],"udp":"proxy"}"#,
            false,
        ),
        (
            r#"{"mode":"enabled","allow_net":["example.org:443"],"udp":"proxy"}"#,
            false,
        ),
        (
            r#"{"mode":"enabled","allow_net":["example.org:443"],"deny_net":["example.org:80"],"udp":"blocked"}"#,
            false,
        ),
    ] {
        let (url, peer) =
            scripted_peer(vec![(200, "", MANAGED_CAPABILITY), (200, "", reply)]).await;
        let result = network_at(url)
            .update_outbound_with_udp(config.clone(), crate::OutboundUdpMode::Proxy)
            .await;
        let requests = peer.await.unwrap();
        assert_json_write(&requests[1].0, "PUT /v1/boxes/policy-box/network/outbound");
        assert_eq!(result.is_ok(), accepted, "{reply}: {result:?}");
    }
}

#[tokio::test]
async fn managed_proxy_put_verifies_extended_allow_marker() {
    let config = crate::OutboundNetworkConfig {
        allow_net: vec!["example.org:443".into()],
        ..Default::default()
    };
    for (reply, accepted) in [
        (
            r#"{"mode":"enabled","allow_net":["example.org:443"],"deny_net":[],"udp":"proxy"}"#,
            true,
        ),
        (
            r#"{"mode":"enabled","allow_net":["example.org:443"],"udp":"proxy"}"#,
            false,
        ),
    ] {
        let (url, server) =
            scripted_peer(vec![(200, "", MANAGED_CAPABILITY), (200, "", reply)]).await;
        let result = network_at(url)
            .update_outbound_with_udp(config.clone(), crate::OutboundUdpMode::Proxy)
            .await;
        let requests = server.await.unwrap();
        let sent: serde_json::Value = serde_json::from_str(&requests[1].1).unwrap();
        assert!(
            sent.get("deny_net").is_none(),
            "omission must not erase a denial"
        );
        assert_eq!(result.is_ok(), accepted);
    }
}
