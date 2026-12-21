use super::*;
use crate::rest::options::BoxliteRestOptions;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;

struct RecordedRequest {
    method: String,
    path: String,
    headers: HashMap<String, String>,
    body: Vec<u8>,
}

async fn read_http_request(
    reader: &mut BufReader<tokio::net::tcp::OwnedReadHalf>,
) -> Option<RecordedRequest> {
    let mut request_line = String::new();
    if reader.read_line(&mut request_line).await.ok()? == 0 {
        return None;
    }
    let mut parts = request_line.split_whitespace();
    let method = parts.next()?.to_string();
    let path = parts.next()?.to_string();

    let mut headers = HashMap::new();
    loop {
        let mut line = String::new();
        reader.read_line(&mut line).await.ok()?;
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
            break;
        }
        if let Some((k, v)) = trimmed.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
        }
    }

    let mut body = Vec::new();
    if headers
        .get("transfer-encoding")
        .is_some_and(|v| v.to_ascii_lowercase().contains("chunked"))
    {
        loop {
            let mut size_line = String::new();
            reader.read_line(&mut size_line).await.ok()?;
            let size_hex = size_line.trim().split(';').next().unwrap_or("");
            let size = usize::from_str_radix(size_hex, 16).ok()?;
            if size == 0 {
                let mut end = String::new();
                let _ = reader.read_line(&mut end).await;
                break;
            }
            let mut chunk = vec![0u8; size];
            reader.read_exact(&mut chunk).await.ok()?;
            body.extend_from_slice(&chunk);
            let mut crlf = [0u8; 2];
            reader.read_exact(&mut crlf).await.ok()?;
        }
    } else if let Some(len) = headers
        .get("content-length")
        .and_then(|v| v.parse::<usize>().ok())
    {
        body.resize(len, 0);
        reader.read_exact(&mut body).await.ok()?;
    }

    Some(RecordedRequest {
        method,
        path,
        headers,
        body,
    })
}

async fn send_http_response(
    writer: &mut tokio::net::tcp::OwnedWriteHalf,
    status: &str,
    extra_headers: &[(&str, &str)],
    body: &str,
) {
    let mut resp = format!(
        "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n",
        body.len()
    );
    for (k, v) in extra_headers {
        resp.push_str(&format!("{k}: {v}\r\n"));
    }
    resp.push_str("\r\n");
    resp.push_str(body);
    let _ = writer.write_all(resp.as_bytes()).await;
    let _ = writer.shutdown().await;
}

fn client_for(port: u16) -> ApiClient {
    let opts = BoxliteRestOptions::new(format!("http://127.0.0.1:{port}"));
    ApiClient::new(&opts).expect("ApiClient::new")
}

fn byte_stream(items: Vec<std::io::Result<Vec<u8>>>) -> BoxByteStream {
    Box::pin(futures::stream::iter(items))
}

#[tokio::test]
async fn chunked_upload_splits_coalesces_and_completes() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let recorded = Arc::new(Mutex::new(Vec::<RecordedRequest>::new()));
    let recorded_srv = recorded.clone();

    let server = tokio::spawn(async move {
        let mut next_offset: u64 = 0;
        loop {
            let Ok((socket, _)) = listener.accept().await else {
                break;
            };
            let (read_half, mut write_half) = socket.into_split();
            let mut reader = BufReader::new(read_half);
            let Some(req) = read_http_request(&mut reader).await else {
                continue;
            };
            let method = req.method.clone();
            let path = req.path.clone();
            let body_len = req.body.len() as u64;
            recorded_srv.lock().unwrap().push(req);

            if method == "GET" && path == "/v1/config" {
                send_http_response(
                    &mut write_half,
                    "200 OK",
                    &[("Content-Type", "application/json")],
                    r#"{"capabilities":{"file_upload_chunks_enabled":true}}"#,
                )
                .await;
            } else if method == "POST" && path == "/v1/boxes/b1/file-uploads" {
                send_http_response(
                    &mut write_half,
                    "201 Created",
                    &[
                        ("Content-Type", "application/json"),
                        ("Location", "/v1/boxes/b1/file-uploads/u1"),
                    ],
                    r#"{"upload_id":"u1","upload_url":"/v1/boxes/b1/file-uploads/u1","chunk_size_bytes":4}"#,
                )
                .await;
            } else if method == "PATCH" && path == "/v1/boxes/b1/file-uploads/u1" {
                next_offset += body_len;
                let offset_str = next_offset.to_string();
                send_http_response(
                    &mut write_half,
                    "204 No Content",
                    &[("Upload-Offset", &offset_str)],
                    "",
                )
                .await;
            } else if method == "POST" && path == "/v1/boxes/b1/file-uploads/u1/complete" {
                send_http_response(&mut write_half, "204 No Content", &[], "").await;
                break;
            } else {
                send_http_response(&mut write_half, "404 Not Found", &[], "").await;
                break;
            }
        }
    });

    let client = client_for(port);
    // Input: "ab" (2), "" (0), "cdefghijk" (9), "lm" (2) => 13 bytes total
    // With chunk_size_bytes = 4: "abcd", "efgh", "ijkl", "m"
    let stream = byte_stream(vec![
        Ok(b"ab".to_vec()),
        Ok(Vec::new()),
        Ok(b"cdefghijk".to_vec()),
        Ok(b"lm".to_vec()),
    ]);

    upload_stream(&client, "b1", stream, "/dst/file.tar", false)
        .await
        .expect("chunked upload succeeds");
    server.await.unwrap();

    let reqs = recorded.lock().unwrap();
    assert_eq!(reqs.len(), 7);
    assert_eq!(reqs[1].method, "POST");
    let create_json: serde_json::Value = serde_json::from_slice(&reqs[1].body).unwrap();
    assert_eq!(create_json["path"], "/dst/file.tar");
    assert_eq!(create_json["overwrite"], false);

    let patches: Vec<&RecordedRequest> = reqs.iter().filter(|r| r.method == "PATCH").collect();
    assert_eq!(patches.len(), 4);
    assert_eq!(patches[0].body, b"abcd");
    assert_eq!(patches[0].headers.get("upload-offset").unwrap(), "0");
    assert_eq!(patches[0].headers.get("content-length").unwrap(), "4");
    assert_eq!(
        patches[0].headers.get("content-type").unwrap(),
        "application/octet-stream"
    );
    assert_eq!(patches[1].body, b"efgh");
    assert_eq!(patches[1].headers.get("upload-offset").unwrap(), "4");
    assert_eq!(patches[2].body, b"ijkl");
    assert_eq!(patches[2].headers.get("upload-offset").unwrap(), "8");
    assert_eq!(patches[3].body, b"m");
    assert_eq!(patches[3].headers.get("upload-offset").unwrap(), "12");
    assert_eq!(patches[3].headers.get("content-length").unwrap(), "1");

    let complete_json: serde_json::Value = serde_json::from_slice(&reqs[6].body).unwrap();
    assert_eq!(complete_json["total_bytes"], 13);
}

#[tokio::test]
async fn empty_stream_does_not_create_session() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let recorded = Arc::new(Mutex::new(Vec::<String>::new()));
    let recorded_srv = recorded.clone();

    let server = tokio::spawn(async move {
        let (socket, _) = listener.accept().await.unwrap();
        let (read_half, mut write_half) = socket.into_split();
        let mut reader = BufReader::new(read_half);
        if let Some(req) = read_http_request(&mut reader).await {
            recorded_srv
                .lock()
                .unwrap()
                .push(format!("{} {}", req.method, req.path));
            send_http_response(
                &mut write_half,
                "200 OK",
                &[("Content-Type", "application/json")],
                r#"{"capabilities":{"file_upload_chunks_enabled":true}}"#,
            )
            .await;
        }
    });

    let client = client_for(port);
    let stream = byte_stream(vec![Ok(Vec::new())]);
    let err = upload_stream(&client, "b1", stream, "/dst", true)
        .await
        .expect_err("0-byte stream must fail");
    assert!(matches!(err, BoxliteError::InvalidArgument(_)));
    server.await.unwrap();

    let reqs = recorded.lock().unwrap();
    assert_eq!(reqs.as_slice(), ["GET /v1/config"]);
}

#[tokio::test]
async fn not_implemented_falls_back_for_overwrite_true_and_preserves_first_chunk() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let uploaded = Arc::new(Mutex::new(Vec::<u8>::new()));
    let uploaded_srv = uploaded.clone();

    let server = tokio::spawn(async move {
        for _ in 0..3 {
            let (socket, _) = listener.accept().await.unwrap();
            let (read_half, mut write_half) = socket.into_split();
            let mut reader = BufReader::new(read_half);
            let req = read_http_request(&mut reader).await.unwrap();
            if req.method == "GET" && req.path == "/v1/config" {
                send_http_response(
                    &mut write_half,
                    "200 OK",
                    &[("Content-Type", "application/json")],
                    r#"{"capabilities":{"file_upload_chunks_enabled":true}}"#,
                )
                .await;
            } else if req.method == "POST" && req.path == "/v1/boxes/b1/file-uploads" {
                send_http_response(
                    &mut write_half,
                    "501 Not Implemented",
                    &[("Content-Type", "application/json")],
                    r#"{"error":{"code":"file_upload_chunks_unavailable","message":"disabled"}}"#,
                )
                .await;
            } else if req.method == "PUT" && req.path.starts_with("/v1/boxes/b1/files") {
                *uploaded_srv.lock().unwrap() = req.body;
                send_http_response(&mut write_half, "200 OK", &[], "").await;
            }
        }
    });

    let client = client_for(port);
    let stream = byte_stream(vec![Ok(b"first-".to_vec()), Ok(b"second".to_vec())]);
    upload_stream(&client, "b1", stream, "/dst", true)
        .await
        .expect("fallback PUT succeeds");
    server.await.unwrap();

    assert_eq!(uploaded.lock().unwrap().as_slice(), b"first-second");
}

#[tokio::test]
async fn not_implemented_refuses_fallback_when_overwrite_false() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();

    let server = tokio::spawn(async move {
        for _ in 0..2 {
            let (socket, _) = listener.accept().await.unwrap();
            let (read_half, mut write_half) = socket.into_split();
            let mut reader = BufReader::new(read_half);
            let req = read_http_request(&mut reader).await.unwrap();
            if req.method == "GET" && req.path == "/v1/config" {
                send_http_response(
                    &mut write_half,
                    "200 OK",
                    &[("Content-Type", "application/json")],
                    r#"{"capabilities":{"file_upload_chunks_enabled":true}}"#,
                )
                .await;
            } else if req.method == "POST" && req.path == "/v1/boxes/b1/file-uploads" {
                send_http_response(
                    &mut write_half,
                    "501 Not Implemented",
                    &[("Content-Type", "application/json")],
                    r#"{"error":{"code":"file_upload_chunks_unavailable","message":"disabled"}}"#,
                )
                .await;
            }
        }
    });

    let client = client_for(port);
    let stream = byte_stream(vec![Ok(b"data".to_vec())]);
    let err = upload_stream(&client, "b1", stream, "/dst", false)
        .await
        .expect_err("501 with overwrite=false must fail");
    assert!(matches!(err, BoxliteError::Unsupported(_)));
    server.await.unwrap();
}

#[tokio::test]
async fn stream_error_mid_upload_triggers_delete_cancellation() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let methods = Arc::new(Mutex::new(Vec::<String>::new()));
    let methods_srv = methods.clone();

    let server = tokio::spawn(async move {
        loop {
            let Ok((socket, _)) = listener.accept().await else {
                break;
            };
            let (read_half, mut write_half) = socket.into_split();
            let mut reader = BufReader::new(read_half);
            let Some(req) = read_http_request(&mut reader).await else {
                continue;
            };
            let method = req.method.clone();
            let path = req.path.clone();
            methods_srv.lock().unwrap().push(format!("{method} {path}"));

            if method == "GET" && path == "/v1/config" {
                send_http_response(
                    &mut write_half,
                    "200 OK",
                    &[("Content-Type", "application/json")],
                    r#"{"capabilities":{"file_upload_chunks_enabled":true}}"#,
                )
                .await;
            } else if method == "POST" && path == "/v1/boxes/b1/file-uploads" {
                send_http_response(
                    &mut write_half,
                    "201 Created",
                    &[("Content-Type", "application/json")],
                    r#"{"upload_id":"u1","upload_url":"/v1/boxes/b1/file-uploads/u1","chunk_size_bytes":4}"#,
                )
                .await;
            } else if method == "PATCH" {
                send_http_response(
                    &mut write_half,
                    "204 No Content",
                    &[("Upload-Offset", "4")],
                    "",
                )
                .await;
            } else if method == "DELETE" && path == "/v1/boxes/b1/file-uploads/u1" {
                send_http_response(&mut write_half, "204 No Content", &[], "").await;
                break;
            }
        }
    });

    let client = client_for(port);
    let stream = byte_stream(vec![
        Ok(b"abcd".to_vec()),
        Err(std::io::Error::other("disk read failed")),
    ]);
    let err = upload_stream(&client, "b1", stream, "/dst", true)
        .await
        .expect_err("mid-stream error must propagate");
    assert!(matches!(err, BoxliteError::Internal(_)));
    server.await.unwrap();

    let calls = methods.lock().unwrap();
    assert_eq!(
        calls.as_slice(),
        [
            "GET /v1/config",
            "POST /v1/boxes/b1/file-uploads",
            "PATCH /v1/boxes/b1/file-uploads/u1",
            "DELETE /v1/boxes/b1/file-uploads/u1",
        ]
    );
}

#[tokio::test]
async fn capability_disabled_uses_legacy_put_for_overwrite_true_and_refuses_false() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let calls = Arc::new(Mutex::new(Vec::<String>::new()));
    let calls_srv = calls.clone();

    let server = tokio::spawn(async move {
        for _ in 0..2 {
            let (socket, _) = listener.accept().await.unwrap();
            let (read_half, mut write_half) = socket.into_split();
            let mut reader = BufReader::new(read_half);
            let req = read_http_request(&mut reader).await.unwrap();
            calls_srv
                .lock()
                .unwrap()
                .push(format!("{} {}", req.method, req.path));
            if req.method == "GET" && req.path == "/v1/config" {
                send_http_response(
                    &mut write_half,
                    "200 OK",
                    &[("Content-Type", "application/json")],
                    r#"{"capabilities":{"file_upload_chunks_enabled":false}}"#,
                )
                .await;
            } else if req.method == "PUT" {
                assert_eq!(req.body, b"payload");
                send_http_response(&mut write_half, "200 OK", &[], "").await;
            }
        }
    });

    let client = client_for(port);
    let err = upload_stream(
        &client,
        "b1",
        byte_stream(vec![Ok(b"payload".to_vec())]),
        "/dst",
        false,
    )
    .await
    .expect_err("overwrite=false must be refused when capability is false");
    assert!(matches!(err, BoxliteError::Unsupported(_)));

    upload_stream(
        &client,
        "b1",
        byte_stream(vec![Ok(b"payload".to_vec())]),
        "/dst",
        true,
    )
    .await
    .expect("overwrite=true goes straight to PUT /files");
    server.await.unwrap();

    let recorded = calls.lock().unwrap();
    assert_eq!(
        recorded.as_slice(),
        ["GET /v1/config", "PUT /v1/boxes/b1/files?path=%2Fdst",]
    );
}

#[tokio::test]
async fn config_404_degrades_to_disabled_capability() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let calls = Arc::new(Mutex::new(Vec::<String>::new()));
    let calls_srv = calls.clone();

    let server = tokio::spawn(async move {
        for _ in 0..3 {
            let (socket, _) = listener.accept().await.unwrap();
            let (read_half, mut write_half) = socket.into_split();
            let mut reader = BufReader::new(read_half);
            let req = read_http_request(&mut reader).await.unwrap();
            calls_srv
                .lock()
                .unwrap()
                .push(format!("{} {}", req.method, req.path));
            if req.method == "GET" && req.path == "/v1/config" {
                send_http_response(&mut write_half, "404 Not Found", &[], "").await;
            } else if req.method == "PUT" {
                assert_eq!(req.body, b"payload");
                send_http_response(&mut write_half, "200 OK", &[], "").await;
            }
        }
    });

    let client = client_for(port);
    let err = upload_stream(
        &client,
        "b1",
        byte_stream(vec![Ok(b"payload".to_vec())]),
        "/dst",
        false,
    )
    .await
    .expect_err("overwrite=false must be refused when /v1/config returns 404");
    assert!(matches!(err, BoxliteError::Unsupported(_)));

    upload_stream(
        &client,
        "b1",
        byte_stream(vec![Ok(b"payload".to_vec())]),
        "/dst",
        true,
    )
    .await
    .expect("overwrite=true falls back to PUT /files on 404 config");
    server.await.unwrap();

    assert_eq!(
        calls.lock().unwrap().as_slice(),
        [
            "GET /v1/config",
            "GET /v1/config",
            "PUT /v1/boxes/b1/files?path=%2Fdst",
        ]
    );
}

#[tokio::test]
async fn create_non_201_and_empty_upload_id_return_internal_without_patch_or_delete() {
    for (status, body) in [
        (
            "200 OK",
            r#"{"upload_id":"u1","upload_url":"/v1/boxes/b1/file-uploads/u1","chunk_size_bytes":4}"#,
        ),
        (
            "201 Created",
            r#"{"upload_id":"","upload_url":"/v1/boxes/b1/file-uploads/","chunk_size_bytes":4}"#,
        ),
    ] {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let calls = Arc::new(Mutex::new(Vec::<String>::new()));
        let calls_srv = calls.clone();

        let server = tokio::spawn(async move {
            loop {
                let Ok((socket, _)) = listener.accept().await else {
                    break;
                };
                let (read_half, mut write_half) = socket.into_split();
                let mut reader = BufReader::new(read_half);
                let Some(req) = read_http_request(&mut reader).await else {
                    continue;
                };
                calls_srv
                    .lock()
                    .unwrap()
                    .push(format!("{} {}", req.method, req.path));
                if req.method == "GET" && req.path == "/v1/config" {
                    send_http_response(
                        &mut write_half,
                        "200 OK",
                        &[("Content-Type", "application/json")],
                        r#"{"capabilities":{"file_upload_chunks_enabled":true}}"#,
                    )
                    .await;
                } else if req.method == "POST" && req.path == "/v1/boxes/b1/file-uploads" {
                    send_http_response(
                        &mut write_half,
                        status,
                        &[("Content-Type", "application/json")],
                        body,
                    )
                    .await;
                } else {
                    send_http_response(&mut write_half, "204 No Content", &[], "").await;
                }
            }
        });

        let client = client_for(port);
        let err = upload_stream(
            &client,
            "b1",
            byte_stream(vec![Ok(b"data".to_vec())]),
            "/dst",
            true,
        )
        .await
        .expect_err("invalid create response must fail");
        assert!(matches!(err, BoxliteError::Internal(_)));
        server.abort();
        let _ = server.await;

        assert_eq!(
            calls.lock().unwrap().as_slice(),
            ["GET /v1/config", "POST /v1/boxes/b1/file-uploads",]
        );
    }
}

#[tokio::test]
async fn zero_chunk_size_cancels_session_and_returns_internal() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let calls = Arc::new(Mutex::new(Vec::<String>::new()));
    let calls_srv = calls.clone();

    let server = tokio::spawn(async move {
        for _ in 0..3 {
            let (socket, _) = listener.accept().await.unwrap();
            let (read_half, mut write_half) = socket.into_split();
            let mut reader = BufReader::new(read_half);
            let req = read_http_request(&mut reader).await.unwrap();
            calls_srv
                .lock()
                .unwrap()
                .push(format!("{} {}", req.method, req.path));
            if req.method == "GET" && req.path == "/v1/config" {
                send_http_response(
                    &mut write_half,
                    "200 OK",
                    &[("Content-Type", "application/json")],
                    r#"{"capabilities":{"file_upload_chunks_enabled":true}}"#,
                )
                .await;
            } else if req.method == "POST" && req.path == "/v1/boxes/b1/file-uploads" {
                send_http_response(
                    &mut write_half,
                    "201 Created",
                    &[("Content-Type", "application/json")],
                    r#"{"upload_id":"u1","upload_url":"/v1/boxes/b1/file-uploads/u1","chunk_size_bytes":0}"#,
                )
                .await;
            } else if req.method == "DELETE" && req.path == "/v1/boxes/b1/file-uploads/u1" {
                send_http_response(&mut write_half, "204 No Content", &[], "").await;
            }
        }
    });

    let client = client_for(port);
    let err = upload_stream(
        &client,
        "b1",
        byte_stream(vec![Ok(b"data".to_vec())]),
        "/dst",
        true,
    )
    .await
    .expect_err("chunk_size_bytes=0 must fail");
    assert!(matches!(err, BoxliteError::Internal(_)));
    server.await.unwrap();

    assert_eq!(
        calls.lock().unwrap().as_slice(),
        [
            "GET /v1/config",
            "POST /v1/boxes/b1/file-uploads",
            "DELETE /v1/boxes/b1/file-uploads/u1",
        ]
    );
}

#[tokio::test]
async fn huge_chunk_size_is_capped_and_completes_without_oom() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();

    let server = tokio::spawn(async move {
        for _ in 0..4 {
            let (socket, _) = listener.accept().await.unwrap();
            let (read_half, mut write_half) = socket.into_split();
            let mut reader = BufReader::new(read_half);
            let req = read_http_request(&mut reader).await.unwrap();
            if req.method == "GET" && req.path == "/v1/config" {
                send_http_response(
                    &mut write_half,
                    "200 OK",
                    &[("Content-Type", "application/json")],
                    r#"{"capabilities":{"file_upload_chunks_enabled":true}}"#,
                )
                .await;
            } else if req.method == "POST" && req.path == "/v1/boxes/b1/file-uploads" {
                let body = format!(
                    r#"{{"upload_id":"u1","upload_url":"/v1/boxes/b1/file-uploads/u1","chunk_size_bytes":{}}}"#,
                    usize::MAX
                );
                send_http_response(
                    &mut write_half,
                    "201 Created",
                    &[("Content-Type", "application/json")],
                    &body,
                )
                .await;
            } else if req.method == "PATCH" && req.path == "/v1/boxes/b1/file-uploads/u1" {
                assert_eq!(req.body, b"hello");
                send_http_response(
                    &mut write_half,
                    "204 No Content",
                    &[("Upload-Offset", "5")],
                    "",
                )
                .await;
            } else if req.method == "POST" && req.path == "/v1/boxes/b1/file-uploads/u1/complete" {
                send_http_response(&mut write_half, "204 No Content", &[], "").await;
            }
        }
    });

    let client = client_for(port);
    upload_stream(
        &client,
        "b1",
        byte_stream(vec![Ok(b"hello".to_vec())]),
        "/dst",
        true,
    )
    .await
    .expect("capped chunk size upload succeeds");
    server.await.unwrap();
}

#[tokio::test]
async fn patch_errors_and_bad_offsets_trigger_delete_cancellation() {
    enum PatchOutcome {
        Status(&'static str, &'static str),
        NoOffsetHeader,
        MismatchedOffset,
    }

    let cases = [
        (
            PatchOutcome::Status(
                "409 Conflict",
                r#"{"error":{"code":"invalid_state","message":"offset conflict"}}"#,
            ),
            "invalid_state",
            true,
        ),
        (
            PatchOutcome::Status("413 Payload Too Large", "payload too large"),
            "internal",
            false,
        ),
        (PatchOutcome::NoOffsetHeader, "internal", false),
        (PatchOutcome::MismatchedOffset, "internal", false),
    ];

    for (outcome, expected_kind, probes_status) in cases {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let calls = Arc::new(Mutex::new(Vec::<String>::new()));
        let calls_srv = calls.clone();

        let server = tokio::spawn(async move {
            loop {
                let Ok((socket, _)) = listener.accept().await else {
                    break;
                };
                let (read_half, mut write_half) = socket.into_split();
                let mut reader = BufReader::new(read_half);
                let Some(req) = read_http_request(&mut reader).await else {
                    continue;
                };
                calls_srv
                    .lock()
                    .unwrap()
                    .push(format!("{} {}", req.method, req.path));
                if req.method == "GET" && req.path == "/v1/config" {
                    send_http_response(
                        &mut write_half,
                        "200 OK",
                        &[("Content-Type", "application/json")],
                        r#"{"capabilities":{"file_upload_chunks_enabled":true}}"#,
                    )
                    .await;
                } else if req.method == "POST" && req.path == "/v1/boxes/b1/file-uploads" {
                    send_http_response(
                        &mut write_half,
                        "201 Created",
                        &[("Content-Type", "application/json")],
                        r#"{"upload_id":"u1","upload_url":"/v1/boxes/b1/file-uploads/u1","chunk_size_bytes":4}"#,
                    )
                    .await;
                } else if req.method == "GET" && req.path == "/v1/boxes/b1/file-uploads/u1" {
                    send_http_response(
                        &mut write_half,
                        "200 OK",
                        &[("Content-Type", "application/json")],
                        r#"{"next_offset":0,"state":"receiving"}"#,
                    )
                    .await;
                } else if req.method == "PATCH" {
                    match &outcome {
                        PatchOutcome::Status(status, body) => {
                            send_http_response(&mut write_half, status, &[], body).await;
                        }
                        PatchOutcome::NoOffsetHeader => {
                            send_http_response(&mut write_half, "204 No Content", &[], "").await;
                        }
                        PatchOutcome::MismatchedOffset => {
                            send_http_response(
                                &mut write_half,
                                "204 No Content",
                                &[("Upload-Offset", "99")],
                                "",
                            )
                            .await;
                        }
                    }
                } else if req.method == "DELETE" && req.path == "/v1/boxes/b1/file-uploads/u1" {
                    send_http_response(&mut write_half, "204 No Content", &[], "").await;
                    break;
                }
            }
        });

        let client = client_for(port);
        let err = upload_stream(
            &client,
            "b1",
            byte_stream(vec![Ok(b"abcd".to_vec())]),
            "/dst",
            true,
        )
        .await
        .expect_err("bad PATCH response must fail");

        match expected_kind {
            "invalid_state" => assert!(matches!(err, BoxliteError::InvalidState(_))),
            "internal" => assert!(matches!(err, BoxliteError::Internal(_))),
            _ => unreachable!(),
        }
        server.await.unwrap();

        let expected_calls: Vec<&str> = if probes_status {
            vec![
                "GET /v1/config",
                "POST /v1/boxes/b1/file-uploads",
                "PATCH /v1/boxes/b1/file-uploads/u1",
                "GET /v1/boxes/b1/file-uploads/u1",
                "DELETE /v1/boxes/b1/file-uploads/u1",
            ]
        } else {
            vec![
                "GET /v1/config",
                "POST /v1/boxes/b1/file-uploads",
                "PATCH /v1/boxes/b1/file-uploads/u1",
                "DELETE /v1/boxes/b1/file-uploads/u1",
            ]
        };
        assert_eq!(calls.lock().unwrap().as_slice(), expected_calls.as_slice());
    }
}

#[tokio::test]
async fn complete_error_and_non_204_do_not_send_delete() {
    for (status, body, expect_already_exists) in [
        (
            "409 Conflict",
            r#"{"error":{"code":"already_exists","message":"exists"}}"#,
            true,
        ),
        ("200 OK", "", false),
    ] {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let calls = Arc::new(Mutex::new(Vec::<String>::new()));
        let calls_srv = calls.clone();

        let server = tokio::spawn(async move {
            loop {
                let Ok((socket, _)) = listener.accept().await else {
                    break;
                };
                let (read_half, mut write_half) = socket.into_split();
                let mut reader = BufReader::new(read_half);
                let Some(req) = read_http_request(&mut reader).await else {
                    continue;
                };
                calls_srv
                    .lock()
                    .unwrap()
                    .push(format!("{} {}", req.method, req.path));
                if req.method == "GET" && req.path == "/v1/config" {
                    send_http_response(
                        &mut write_half,
                        "200 OK",
                        &[("Content-Type", "application/json")],
                        r#"{"capabilities":{"file_upload_chunks_enabled":true}}"#,
                    )
                    .await;
                } else if req.method == "POST" && req.path == "/v1/boxes/b1/file-uploads" {
                    send_http_response(
                        &mut write_half,
                        "201 Created",
                        &[("Content-Type", "application/json")],
                        r#"{"upload_id":"u1","upload_url":"/v1/boxes/b1/file-uploads/u1","chunk_size_bytes":4}"#,
                    )
                    .await;
                } else if req.method == "PATCH" {
                    send_http_response(
                        &mut write_half,
                        "204 No Content",
                        &[("Upload-Offset", "4")],
                        "",
                    )
                    .await;
                } else if req.method == "POST"
                    && req.path == "/v1/boxes/b1/file-uploads/u1/complete"
                {
                    send_http_response(
                        &mut write_half,
                        status,
                        &[("Content-Type", "application/json")],
                        body,
                    )
                    .await;
                } else {
                    send_http_response(&mut write_half, "204 No Content", &[], "").await;
                }
            }
        });

        let client = client_for(port);
        let err = upload_stream(
            &client,
            "b1",
            byte_stream(vec![Ok(b"abcd".to_vec())]),
            "/dst",
            false,
        )
        .await
        .expect_err("complete failure must propagate");
        if expect_already_exists {
            assert!(matches!(err, BoxliteError::AlreadyExists(_)));
        } else {
            assert!(matches!(err, BoxliteError::Internal(_)));
        }
        server.abort();
        let _ = server.await;

        assert_eq!(
            calls.lock().unwrap().as_slice(),
            [
                "GET /v1/config",
                "POST /v1/boxes/b1/file-uploads",
                "PATCH /v1/boxes/b1/file-uploads/u1",
                "POST /v1/boxes/b1/file-uploads/u1/complete",
            ]
        );
    }
}

#[tokio::test]
async fn upload_id_is_url_encoded_in_patch_and_complete_paths() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let calls = Arc::new(Mutex::new(Vec::<String>::new()));
    let calls_srv = calls.clone();

    let server = tokio::spawn(async move {
        for _ in 0..4 {
            let (socket, _) = listener.accept().await.unwrap();
            let (read_half, mut write_half) = socket.into_split();
            let mut reader = BufReader::new(read_half);
            let req = read_http_request(&mut reader).await.unwrap();
            calls_srv
                .lock()
                .unwrap()
                .push(format!("{} {}", req.method, req.path));
            if req.method == "GET" && req.path == "/v1/config" {
                send_http_response(
                    &mut write_half,
                    "200 OK",
                    &[("Content-Type", "application/json")],
                    r#"{"capabilities":{"file_upload_chunks_enabled":true}}"#,
                )
                .await;
            } else if req.method == "POST" && req.path == "/v1/boxes/b1/file-uploads" {
                send_http_response(
                    &mut write_half,
                    "201 Created",
                    &[("Content-Type", "application/json")],
                    r#"{"upload_id":"u/1","upload_url":"/v1/boxes/b1/file-uploads/u%2F1","chunk_size_bytes":4}"#,
                )
                .await;
            } else if req.method == "PATCH" && req.path == "/v1/boxes/b1/file-uploads/u%2F1" {
                send_http_response(
                    &mut write_half,
                    "204 No Content",
                    &[("Upload-Offset", "4")],
                    "",
                )
                .await;
            } else if req.method == "POST" && req.path == "/v1/boxes/b1/file-uploads/u%2F1/complete"
            {
                send_http_response(&mut write_half, "204 No Content", &[], "").await;
            } else {
                send_http_response(&mut write_half, "404 Not Found", &[], "").await;
            }
        }
    });

    let client = client_for(port);
    upload_stream(
        &client,
        "b1",
        byte_stream(vec![Ok(b"abcd".to_vec())]),
        "/dst",
        true,
    )
    .await
    .expect("encoded upload_id succeeds");
    server.await.unwrap();

    assert_eq!(
        calls.lock().unwrap().as_slice(),
        [
            "GET /v1/config",
            "POST /v1/boxes/b1/file-uploads",
            "PATCH /v1/boxes/b1/file-uploads/u%2F1",
            "POST /v1/boxes/b1/file-uploads/u%2F1/complete",
        ]
    );
}

#[tokio::test]
async fn rest_box_copy_in_stream_forwards_overwrite_false_over_chunked_upload() {
    use crate::litebox::copy::CopyOptions;
    use crate::rest::litebox::RestBox;
    use crate::rest::types::BoxResponse;
    use crate::runtime::backend::BoxBackend;
    use std::sync::Arc;

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let create_body = Arc::new(Mutex::new(None::<serde_json::Value>));
    let create_body_srv = create_body.clone();

    let server = tokio::spawn(async move {
        for _ in 0..4 {
            let (socket, _) = listener.accept().await.unwrap();
            let (read_half, mut write_half) = socket.into_split();
            let mut reader = BufReader::new(read_half);
            let req = read_http_request(&mut reader).await.unwrap();
            if req.method == "GET" && req.path == "/v1/config" {
                send_http_response(
                    &mut write_half,
                    "200 OK",
                    &[("Content-Type", "application/json")],
                    r#"{"capabilities":{"file_upload_chunks_enabled":true}}"#,
                )
                .await;
            } else if req.method == "POST" && req.path == "/v1/boxes/b1/file-uploads" {
                *create_body_srv.lock().unwrap() = Some(serde_json::from_slice(&req.body).unwrap());
                send_http_response(
                    &mut write_half,
                    "201 Created",
                    &[("Content-Type", "application/json")],
                    r#"{"upload_id":"u1","upload_url":"/v1/boxes/b1/file-uploads/u1","chunk_size_bytes":8}"#,
                )
                .await;
            } else if req.method == "PATCH" && req.path == "/v1/boxes/b1/file-uploads/u1" {
                send_http_response(
                    &mut write_half,
                    "204 No Content",
                    &[("Upload-Offset", "5")],
                    "",
                )
                .await;
            } else if req.method == "POST" && req.path == "/v1/boxes/b1/file-uploads/u1/complete" {
                send_http_response(&mut write_half, "204 No Content", &[], "").await;
            }
        }
    });

    let resp: BoxResponse = serde_json::from_str(
        r#"{"box_id":"b1","name":"test","status":"running","created_at":"2026-07-14T00:00:00Z","updated_at":"2026-07-14T00:00:00Z","pid":null,"image":"alpine:latest","cpus":1,"memory_mib":512}"#,
    )
    .unwrap();
    let rest_box = Arc::new(RestBox::new(client_for(port), resp.to_box_info().unwrap()));
    rest_box
        .copy_in_stream(
            byte_stream(vec![Ok(b"hello".to_vec())]),
            "/dst/file.tar".to_string(),
            CopyOptions {
                overwrite: false,
                ..Default::default()
            },
        )
        .await
        .expect("RestBox::copy_in_stream succeeds");
    server.await.unwrap();

    let recorded = create_body.lock().unwrap().clone().unwrap();
    assert_eq!(recorded["path"], "/dst/file.tar");
    assert_eq!(recorded["overwrite"], false);
}

#[tokio::test]
async fn patch_409_fetches_terminal_status_error_without_delete() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let calls = Arc::new(Mutex::new(Vec::<String>::new()));
    let calls_srv = calls.clone();

    let server = tokio::spawn(async move {
        loop {
            let Ok((socket, _)) = listener.accept().await else {
                break;
            };
            let (read_half, mut write_half) = socket.into_split();
            let mut reader = BufReader::new(read_half);
            let Some(req) = read_http_request(&mut reader).await else {
                continue;
            };
            calls_srv
                .lock()
                .unwrap()
                .push(format!("{} {}", req.method, req.path));
            if req.method == "GET" && req.path == "/v1/config" {
                send_http_response(
                    &mut write_half,
                    "200 OK",
                    &[("Content-Type", "application/json")],
                    r#"{"capabilities":{"file_upload_chunks_enabled":true}}"#,
                )
                .await;
            } else if req.method == "POST" && req.path == "/v1/boxes/b1/file-uploads" {
                send_http_response(
                    &mut write_half,
                    "201 Created",
                    &[("Content-Type", "application/json")],
                    r#"{"upload_id":"u1","chunk_size_bytes":4}"#,
                )
                .await;
            } else if req.method == "PATCH" && req.path == "/v1/boxes/b1/file-uploads/u1" {
                send_http_response(
                    &mut write_half,
                    "409 Conflict",
                    &[("Content-Type", "application/json")],
                    r#"{"error":{"code":"upload_state_conflict","message":"upload is not receiving chunks"}}"#,
                )
                .await;
            } else if req.method == "GET" && req.path == "/v1/boxes/b1/file-uploads/u1" {
                send_http_response(
                    &mut write_half,
                    "200 OK",
                    &[("Content-Type", "application/json")],
                    r#"{"next_offset":4,"state":"failed","error":{"type":"AlreadyExistsError","code":"already_exists","message":"file exists"}}"#,
                )
                .await;
            } else {
                send_http_response(&mut write_half, "204 No Content", &[], "").await;
            }
        }
    });

    let client = client_for(port);
    let err = upload_stream(
        &client,
        "b1",
        byte_stream(vec![Ok(b"abcd".to_vec())]),
        "/dst",
        false,
    )
    .await
    .expect_err("terminal session error must propagate");
    assert!(matches!(err, BoxliteError::AlreadyExists(_)));
    server.abort();
    let _ = server.await;

    assert_eq!(
        calls.lock().unwrap().as_slice(),
        [
            "GET /v1/config",
            "POST /v1/boxes/b1/file-uploads",
            "PATCH /v1/boxes/b1/file-uploads/u1",
            "GET /v1/boxes/b1/file-uploads/u1",
        ]
    );
}

#[tokio::test]
async fn config_auth_error_propagates_for_both_overwrite_modes() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let calls = Arc::new(Mutex::new(Vec::<String>::new()));
    let calls_srv = calls.clone();

    let server = tokio::spawn(async move {
        loop {
            let Ok((socket, _)) = listener.accept().await else {
                break;
            };
            let (read_half, mut write_half) = socket.into_split();
            let mut reader = BufReader::new(read_half);
            let Some(req) = read_http_request(&mut reader).await else {
                continue;
            };
            calls_srv
                .lock()
                .unwrap()
                .push(format!("{} {}", req.method, req.path));
            if req.method == "GET" && req.path == "/v1/config" {
                send_http_response(
                    &mut write_half,
                    "401 Unauthorized",
                    &[("Content-Type", "application/json")],
                    r#"{"error":{"code":"unauthenticated","message":"bad token"}}"#,
                )
                .await;
            } else {
                send_http_response(&mut write_half, "200 OK", &[], "").await;
            }
        }
    });

    let client = client_for(port);
    for overwrite in [false, true] {
        let err = upload_stream(
            &client,
            "b1",
            byte_stream(vec![Ok(b"data".to_vec())]),
            "/dst",
            overwrite,
        )
        .await
        .expect_err("401 from /v1/config must propagate");
        assert!(matches!(err, BoxliteError::Config(_)));
    }
    server.abort();
    let _ = server.await;

    assert_eq!(
        calls.lock().unwrap().as_slice(),
        ["GET /v1/config", "GET /v1/config"]
    );
}

#[tokio::test]
async fn first_chunk_stream_error_does_not_create_session() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let calls = Arc::new(Mutex::new(Vec::<String>::new()));
    let calls_srv = calls.clone();

    let server = tokio::spawn(async move {
        loop {
            let Ok((socket, _)) = listener.accept().await else {
                break;
            };
            let (read_half, mut write_half) = socket.into_split();
            let mut reader = BufReader::new(read_half);
            let Some(req) = read_http_request(&mut reader).await else {
                continue;
            };
            calls_srv
                .lock()
                .unwrap()
                .push(format!("{} {}", req.method, req.path));
            if req.method == "GET" && req.path == "/v1/config" {
                send_http_response(
                    &mut write_half,
                    "200 OK",
                    &[("Content-Type", "application/json")],
                    r#"{"capabilities":{"file_upload_chunks_enabled":true}}"#,
                )
                .await;
            } else {
                send_http_response(&mut write_half, "201 Created", &[], "").await;
            }
        }
    });

    let client = client_for(port);
    let err = upload_stream(
        &client,
        "b1",
        byte_stream(vec![Err(std::io::Error::other("disk read failed"))]),
        "/dst",
        true,
    )
    .await
    .expect_err("first-chunk stream error must propagate");
    assert!(matches!(err, BoxliteError::Internal(_)));
    server.abort();
    let _ = server.await;

    assert_eq!(calls.lock().unwrap().as_slice(), ["GET /v1/config"]);
}
