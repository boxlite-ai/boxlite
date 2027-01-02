use super::*;
use crate::{BoxliteRuntime, Secret, SecretHandle};
use serde_json::{Value, json};

const ID: &str = "75326e90-e11c-43bd-a322-5365ae2a313c";
const CREATED: &str = r#"{"id":"75326e90-e11c-43bd-a322-5365ae2a313c","name":"bot"}"#;
const PAGE: &str = r#"{"secrets":[{"id":"75326e90-e11c-43bd-a322-5365ae2a313c","name":"bot","hosts":["api.example.org"],"headers":{"Authorization":"Bearer {value}"},"placeholder":"demo","value":"unexpected"}],"next_page_token":"a+/="}"#;

fn store(port: u16) -> SecretHandle {
    let options = BoxliteRestOptions::new(format!("http://127.0.0.1:{port}/api/"))
        .with_path_prefix("team")
        .with_api_key("test-only");
    BoxliteRuntime::rest(options).unwrap().secrets().unwrap()
}

fn input() -> Secret {
    Secret {
        name: "bot".into(),
        value: "dummy-input".into(),
        hosts: vec!["api.example.org".into()],
        headers: Some([("Authorization".into(), "Bearer {value}".into())].into()),
        placeholder: "demo".into(),
    }
}

#[tokio::test]
async fn authenticated_lifecycle_uses_the_root_and_follows_opaque_cursors() {
    let (port, server) = capture_server(vec![
        (201, CREATED),
        (200, PAGE),
        (200, r#"{"secrets":[{"id":"75326e90-e11c-43bd-a322-5365ae2a313d","name":"second","hosts":["api.example.org"],"headers":{"X-Key":"{value}"},"placeholder":"custom"}]}"#),
        (204, ""),
    ]).await;
    let handle = store(port);
    let identity = handle.create(&input()).await.unwrap();
    assert_eq!(identity.id, ID);
    assert_eq!(identity.name, "bot");
    let listed = handle.list().await.unwrap();
    assert_eq!(listed.len(), 2);
    assert_eq!(listed[0].id, identity.id);
    assert_eq!(listed[0].hosts, ["api.example.org"]);
    assert_eq!(listed[0].headers["Authorization"], "Bearer {value}");
    assert_eq!(listed[1].placeholder, "custom");
    assert!(
        serde_json::to_value(&listed[0])
            .unwrap()
            .get("value")
            .is_none()
    );
    handle.remove(&identity.id).await.unwrap();

    let requests = server.await.unwrap();
    for (headers, _) in &requests {
        assert!(
            headers
                .to_lowercase()
                .contains("\r\nauthorization: bearer test-only\r\n")
        );
    }
    assert!(requests[0].0.starts_with("POST /api/v1/secrets HTTP/"));
    assert_eq!(
        serde_json::from_str::<Value>(&requests[0].1).unwrap(),
        json!({
            "name": "bot", "value": "dummy-input", "hosts": ["api.example.org"],
            "headers": {"Authorization": "Bearer {value}"}, "placeholder": "demo",
        })
    );
    assert!(requests[1].0.starts_with("GET /api/v1/secrets HTTP/"));
    assert!(
        requests[2]
            .0
            .starts_with("GET /api/v1/secrets?pageToken=a%2B%2F%3D HTTP/")
    );
    assert!(
        requests[3]
            .0
            .starts_with(&format!("DELETE /api/v1/secrets/{ID} HTTP/"))
    );
}

#[tokio::test]
async fn hosted_hosts_are_checked_before_sending_the_value() {
    let (port, server) = capture_server(vec![(201, CREATED)]).await;
    let handle = store(port);
    let mut secret = input();
    for host in [
        "https://api.example.org",
        "https://user:private@api.example.org/",
        "api.example.org/path",
        "api.example.org:443",
        " api.example.org",
        "127.0.0.1",
        "[::1]",
        "foo.*.example.org",
        "*",
        "a..example.org",
        &"x".repeat(64),
    ] {
        secret.hosts = vec!["allowed.example.org".into(), host.into()];
        let err = handle.create(&secret).await.unwrap_err();
        assert!(matches!(err, BoxliteError::InvalidArgument(_)));
        assert!(err.to_string().contains("hostname"));
        assert!(!err.to_string().contains("private"));
    }
    secret.hosts = vec!["*.Example.org".into(), "service".into(), "x".repeat(63)];
    handle.create(&secret).await.unwrap();
    let requests = server.await.unwrap();
    let body: Value = serde_json::from_str(&requests[0].1).unwrap();
    assert_eq!(body["hosts"], json!(secret.hosts));
}

#[tokio::test]
async fn invalid_bearer_fails_before_dispatch_without_exposing_credentials() {
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let options = BoxliteRestOptions::new(format!("http://{}", listener.local_addr().unwrap()))
        .with_api_key("invalid\nprivate-key");
    let handle = BoxliteRuntime::rest(options).unwrap().secrets().unwrap();
    let operations = async {
        for err in [
            handle.create(&input()).await.unwrap_err(),
            handle.list().await.unwrap_err(),
            handle.remove(ID).await.unwrap_err(),
        ] {
            assert!(matches!(err, BoxliteError::Config(_)), "{err}");
            let message = format!("{err:?}");
            assert!(!message.contains("private-key"));
            assert!(!message.contains("dummy-input"));
            assert!(!message.contains("could not confirm"));
        }
    };
    tokio::select! {
        () = operations => {}
        _ = listener.accept() => panic!("invalid credential reached the network"),
    }
}

#[tokio::test]
async fn lost_replies_give_operation_specific_recovery_guidance() {
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let handle = store(listener.local_addr().unwrap().port());
    let mut methods = Vec::new();
    let server = async {
        loop {
            let (mut socket, _) = listener.accept().await.unwrap();
            let (headers, body) = read_request(&mut socket).await;
            let method = headers.split_whitespace().next().unwrap();
            if method == "POST" {
                assert!(body.contains("dummy-input"));
            }
            methods.push(method.to_owned());
            // Drop every connection without replying, including any retries.
        }
    };
    let operations = async {
        [
            handle.create(&input()).await.unwrap_err(),
            handle.list().await.unwrap_err(),
            handle.remove(ID).await.unwrap_err(),
        ]
    };
    let [create, list, remove] = tokio::select! {
        () = server => unreachable!(),
        errors = operations => errors,
    };
    assert_eq!(methods, ["POST", "GET", "DELETE"]);
    assert!(create.to_string().contains("could not confirm"));
    assert!(list.to_string().contains("secret store request failed"));
    assert!(remove.to_string().contains("same UUID"));
    for err in [create, list, remove] {
        assert!(matches!(err, BoxliteError::Network(_)));
        assert!(!err.to_string().contains("dummy-input"));
        assert!(!err.to_string().contains("test-only"));
    }
}

#[tokio::test]
async fn truncated_create_reply_does_not_expose_partial_body() {
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let handle = store(listener.local_addr().unwrap().port());
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        read_request(&mut socket).await;
        socket
            .write_all(b"HTTP/1.1 201 Created\r\nContent-Length: 100\r\n\r\ndummy-input")
            .await
            .unwrap();
    });
    let err = handle.create(&input()).await.unwrap_err();
    server.await.unwrap();
    assert!(matches!(err, BoxliteError::Internal(_)));
    assert!(err.to_string().contains("could not confirm"));
    assert!(!err.to_string().contains("dummy-input"));
}

#[tokio::test]
async fn conflicting_creates_explain_normalized_names() {
    let (port, server) = capture_server(vec![(409, "dummy-input")]).await;
    let err = store(port).create(&input()).await.unwrap_err();
    assert!(err.to_string().contains("API_KEY"));
    assert!(!err.to_string().contains("dummy-input"));
    server.await.unwrap();
}

#[tokio::test]
async fn removal_conflicts_explain_pending_destruction() {
    let (port, server) = capture_server(vec![(409, "dummy-input")]).await;
    let err = store(port).remove(ID).await.unwrap_err();
    assert!(err.to_string().contains("destruction"));
    assert!(!err.to_string().contains("dummy-input"));
    server.await.unwrap();
}

#[tokio::test]
async fn rejects_invalid_inputs_before_transport_and_accepts_the_byte_limit() {
    let (port, server) = capture_server(vec![(201, CREATED)]).await;
    let handle = store(port);
    for invalid in [
        Secret {
            value: "".into(),
            ..input()
        },
        Secret {
            value: "é".repeat(32_769),
            ..input()
        },
        Secret {
            value: "one\ntwo".into(),
            ..input()
        },
        Secret {
            name: "x".repeat(65),
            ..input()
        },
        Secret {
            name: "a\0b".into(),
            ..input()
        },
        Secret {
            hosts: vec![],
            ..input()
        },
        Secret {
            hosts: vec!["a\0b".into()],
            ..input()
        },
        Secret {
            placeholder: String::new(),
            ..input()
        },
        Secret {
            placeholder: "a\0b".into(),
            ..input()
        },
        Secret {
            headers: None,
            ..input()
        },
        Secret {
            headers: Some([("X".into(), "bad".into())].into()),
            ..input()
        },
    ] {
        assert!(matches!(
            handle.create(&invalid).await,
            Err(BoxliteError::InvalidArgument(_))
        ));
    }
    for id in ["../boxes", "bot", "75326e90e11c43bda3225365ae2a313c", ""] {
        assert!(matches!(
            handle.remove(id).await,
            Err(BoxliteError::InvalidArgument(_))
        ));
    }
    let max = Secret {
        value: "é".repeat(32_768),
        ..input()
    };
    handle.create(&max).await.unwrap();
    let requests = server.await.unwrap();
    let body: Value = serde_json::from_str(&requests[0].1).unwrap();
    assert_eq!(body["value"].as_str().unwrap().len(), 65_536);
}

#[tokio::test]
async fn proxy_authentication_does_not_echo_secret_input() {
    let (port, server) = capture_server(vec![(407, "dummy-input")]).await;
    let error = store(port).create(&input()).await.unwrap_err();
    server.await.unwrap();
    assert!(
        matches!(&error, BoxliteError::Network(m) if m.contains("407") && !m.contains("dummy-input")),
        "{error:?}"
    );
}

#[tokio::test]
async fn errors_do_not_return_echoed_input_or_unverified_identities() {
    let (port, server) = capture_server(vec![
        (409, "dummy-input"),
        (401, "dummy-input"),
        (403, r#"{"message":"dummy-input"}"#),
        (400, "dummy-input"),
        (201, "dummy-input"),
        (201, r#"{"id":"dummy-input","name":"bot"}"#),
        (
            201,
            r#"{"id":"75326e90-e11c-43bd-a322-5365ae2a313c","name":"dummy-input"}"#,
        ),
        (404, "dummy-input"),
        (409, "dummy-input"),
        (404, "dummy-input"),
        (200, "{}"),
    ])
    .await;
    let handle = store(port);
    let mut errors = Vec::new();
    for _ in 0..7 {
        errors.push(handle.create(&input()).await.unwrap_err());
    }
    errors.push(handle.list().await.unwrap_err());
    for _ in 0..3 {
        errors.push(handle.remove(ID).await.unwrap_err());
    }
    server.await.unwrap();
    assert!(!format!("{errors:?}").contains("dummy-input"));
    assert!(matches!(errors[0], BoxliteError::AlreadyExists(_)));
    assert!(matches!(errors[1], BoxliteError::Config(_)));
    assert!(matches!(errors[2], BoxliteError::Config(_)));
    assert!(matches!(errors[3], BoxliteError::InvalidArgument(_)));
    assert!(matches!(errors[7], BoxliteError::Unsupported(_)));
    assert!(matches!(errors[8], BoxliteError::InvalidState(_)));
    assert!(matches!(errors[9], BoxliteError::NotFound(_)));
}

#[tokio::test]
async fn unavailable_store_preserves_the_error_class_without_echoing_the_server() {
    let (port, server) = capture_server(vec![
        (
            503,
            r#"{"code":"upstream_unavailable","message":"dummy-input"}"#,
        ),
        (502, "dummy-input"),
        (504, "dummy-input"),
    ])
    .await;
    let handle = store(port);
    let unavailable = handle.create(&input()).await.unwrap_err();
    assert!(
        matches!(unavailable, BoxliteError::Portal(_)),
        "{unavailable:?}"
    );
    assert!(!unavailable.to_string().contains("dummy-input"));
    for status in ["502", "504"] {
        let error = handle.list().await.unwrap_err().to_string();
        assert!(error.contains(status));
        assert!(!error.contains("dummy-input"));
        assert!(!error.contains("proxy"));
    }
    server.await.unwrap();
}

#[tokio::test]
async fn bad_second_page_and_repeated_tokens_discard_the_first_page() {
    for last in [
        PAGE,
        "bad-json",
        r#"{"secrets":[{"id":"bad","name":"x","headers":{},"hosts":[],"placeholder":"dummy"}]}"#,
    ] {
        let (port, server) = capture_server(vec![(200, PAGE), (200, last)]).await;
        assert!(matches!(
            store(port).list().await,
            Err(BoxliteError::Internal(_))
        ));
        server.await.unwrap();
    }
}

#[tokio::test]
async fn list_stops_after_the_thousandth_page_unless_it_is_terminal() {
    for terminal in [true, false] {
        let result = list_pages(1_000, |n| {
            let next = if n == 1_000 && terminal {
                String::new()
            } else {
                n.to_string()
            };
            (PAGE.replace("a+/=", &next), 0)
        })
        .await;
        if terminal {
            assert_eq!(result.unwrap().len(), 1_000);
        } else {
            assert!(matches!(result, Err(BoxliteError::ResourceExhausted(_))));
        }
    }
}

#[tokio::test]
async fn cursor_limit_is_checked_before_requesting_another_page() {
    let pages = |n| {
        (
            PAGE.replace("a+/=", &"x".repeat(if n == 1 { 2_048 } else { 0 })),
            0,
        )
    };
    assert_eq!(list_pages(2, pages).await.unwrap().len(), 2);
    let result = list_pages(1, |_| (PAGE.replace("a+/=", &"x".repeat(2_049)), 0)).await;
    assert!(matches!(result, Err(BoxliteError::Internal(_))));
}

#[tokio::test]
async fn list_limits_individual_pages_and_the_combined_body_size() {
    const MAX: usize = 16 * 1024 * 1024;
    for (last, excess) in [(5, 0), (5, 1), (2, 1)] {
        let result = list_pages(last, |n| {
            let size = match (last, n) {
                (2, 1) => 1024,
                (2, 2) => MAX + excess,
                (5, 4) => MAX - 1024,
                (5, 5) => 1024 + excess,
                _ => MAX,
            };
            let next = if n == last {
                String::new()
            } else {
                n.to_string()
            };
            let mut body = PAGE.replace("a+/=", &next);
            body.extend(std::iter::repeat_n(' ', size - body.len()));
            (body, 0)
        })
        .await;
        if excess == 0 {
            assert_eq!(result.unwrap().len(), last);
        } else {
            assert!(matches!(result, Err(BoxliteError::ResourceExhausted(_))));
        }
    }
}

#[tokio::test]
async fn list_deadline_spans_requests_that_individually_finish_in_time() {
    for seconds in [19, 21] {
        let result = list_pages(15, |n| {
            if n == 15 {
                (PAGE.replace("a+/=", ""), seconds)
            } else {
                (PAGE.replace("a+/=", &n.to_string()), 20)
            }
        })
        .await;
        if seconds == 19 {
            assert_eq!(result.unwrap().len(), 15);
        } else {
            assert!(
                matches!(result, Err(BoxliteError::Network(message)) if message.contains("listing"))
            );
        }
    }
}

// Generate one response at a time so that large lists never require a second
// copy of the full dataset. Advance time only after receiving a real request.
async fn list_pages(
    expected: usize,
    page: impl Fn(usize) -> (String, u64),
) -> BoxliteResult<Vec<crate::SecretMetadata>> {
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let handle = store(listener.local_addr().unwrap().port());
    let mut count = 0;
    let server = async {
        loop {
            let (mut socket, _) = listener.accept().await.unwrap();
            read_request(&mut socket).await;
            count += 1;
            assert!(count <= expected, "unexpected extra request");
            let (body, seconds) = page(count);
            if seconds > 0 {
                tokio::time::pause();
                tokio::time::advance(std::time::Duration::from_secs(seconds)).await;
                tokio::time::resume();
            }
            reply(&mut socket, 200, &body).await;
        }
    };
    let result = tokio::select! {
        result = handle.list() => result,
        () = server => unreachable!(),
    };
    assert_eq!(count, expected);
    result
}

#[tokio::test]
async fn secret_management_requires_an_authenticated_safe_endpoint() {
    for url in [
        "http://example.org",
        "https://user:pass@example.org",
        "https://example.org/?x=1",
        "https://example.org/#x",
    ] {
        let runtime =
            BoxliteRuntime::rest(BoxliteRestOptions::new(url).with_api_key("test")).unwrap();
        assert!(matches!(runtime.secrets(), Err(BoxliteError::Config(_))));
    }
    let runtime = BoxliteRuntime::rest(BoxliteRestOptions::new("https://example.org")).unwrap();
    assert!(matches!(runtime.secrets(), Err(BoxliteError::Config(_))));
    let runtime =
        BoxliteRuntime::rest(BoxliteRestOptions::new("https://example.org").with_api_key(" "))
            .unwrap();
    assert!(matches!(
        runtime.secrets().unwrap().create(&input()).await,
        Err(BoxliteError::Config(_))
    ));
}

#[tokio::test]
async fn redirect_never_receives_the_post() {
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let (_, body) = read_request(&mut socket).await;
        assert!(body.contains("dummy-input"));
        socket.write_all(format!(
            "HTTP/1.1 307 Temporary Redirect\r\nLocation: http://{address}/other\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
        ).as_bytes()).await.unwrap();
        drop(socket);
        if let Ok(Ok((mut other, _))) =
            tokio::time::timeout(std::time::Duration::from_millis(250), listener.accept()).await
        {
            reply(&mut other, 201, CREATED).await;
            panic!("redirected credential request");
        }
    });
    let error = store(address.port()).create(&input()).await.unwrap_err();
    assert!(error.to_string().contains("307"));
    server.await.unwrap();
}
