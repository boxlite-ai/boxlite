//! Exercise the REST client against a loopback peer. Record only observed
//! outcomes here. The conformance runner owns the list of accepted deviations.
use super::*;
use crate::{AttachOptions, CopyOptions};
use boxlite_shared::tar::{PackContext, UnpackContext, pack_stream, unpack_stream};
use bytes::Bytes;
use futures::TryStreamExt;
use http_body_util::{BodyExt, Full};
use hyper::{Request, Response, body::Incoming, server::conn::http1, service::service_fn};
use hyper_util::rt::TokioIo;
use std::{cell::RefCell, convert::Infallible, fs, path::Path, time::Duration};

fn reply(status: u16, body: impl Into<Bytes>) -> Response<Full<Bytes>> {
    Response::builder()
        .status(status)
        .body(Full::new(body.into()))
        .unwrap()
}

// Poll both sides together. A preflight refusal can finish with zero requests,
// and a malformed request or unexpected extra call fails the test directly.
async fn observe<T>(
    call: impl AsyncFnOnce(RestRuntime) -> T,
    respond: impl Fn(&str, &[u8]) -> Response<Full<Bytes>>,
) -> (T, Vec<String>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let runtime = RestRuntime::new(&BoxliteRestOptions::new(url)).unwrap();
    let requests = RefCell::new(Vec::new());
    let serve = async {
        loop {
            let (socket, _) = listener.accept().await.unwrap();
            let handler = service_fn(|request: Request<Incoming>| async {
                let line = format!("{} {}", request.method(), request.uri());
                let body = request.into_body().collect().await.unwrap().to_bytes();
                let response = respond(&line, &body);
                requests.borrow_mut().push(line);
                Ok::<_, Infallible>(response)
            });
            http1::Builder::new()
                .keep_alive(false)
                .serve_connection(TokioIo::new(socket), handler)
                .await
                .unwrap();
        }
    };
    let result = tokio::select! {
        _ = serve => unreachable!(),
        result = tokio::time::timeout(Duration::from_secs(10), call(runtime)) => result.unwrap(),
    };
    (result, requests.into_inner())
}

fn existing(runtime: RestRuntime) -> LiteBox {
    let mut response: BoxResponse = serde_json::from_str(BOX_RESPONSE).unwrap();
    response.box_id = "box1".into();
    litebox_from_rest(Arc::new(RestBox::new(
        runtime.client,
        response.to_box_info().unwrap(),
    )))
}

#[tokio::test]
async fn remove_only_forces_on_request() {
    let (_, calls) = observe(
        async |runtime| {
            RuntimeBackend::remove(&runtime, "box1", false)
                .await
                .unwrap();
            RuntimeBackend::remove(&runtime, "box1", true)
                .await
                .unwrap();
        },
        |_, _| reply(204, ""),
    )
    .await;
    assert_eq!(calls.len(), 2);
    assert!(
        matches!(
            calls[0].as_str(),
            "DELETE /v1/boxes/box1" | "DELETE /v1/boxes/box1?force=false"
        ),
        "{calls:?}"
    );
    assert_eq!(calls[1], "DELETE /v1/boxes/box1?force=true");
    println!("CONFORMANCE remove.rest pass");
}

#[tokio::test]
async fn reuse_requires_verifiable_capabilities() {
    let mut ordinary: serde_json::Value = serde_json::from_str(BOX_RESPONSE).unwrap();
    ordinary["privileged"] = false.into();
    let (result, calls) = observe(
        async |runtime| {
            RuntimeBackend::get_or_create(
                &runtime,
                capability_options().into_entries(),
                Some("named".into()),
            )
            .await
        },
        |_, _| reply(200, ordinary.to_string()),
    )
    .await;
    match result {
        Err(BoxliteError::Unsupported(_)) => {
            assert!(
                calls.is_empty() || calls == ["GET /v1/boxes/named"],
                "{calls:?}"
            );
            println!("CONFORMANCE reuse.rest pass")
        }
        Ok((bx, false)) if bx.id().as_str() == ordinary["box_id"] && bx.name() == Some("named") => {
            assert_eq!(calls, ["GET /v1/boxes/named"]);
            println!("CONFORMANCE reuse.rest adopted")
        }
        Ok((_, created)) => panic!("unexpected handle, created={created}"),
        Err(error) => panic!("unexpected reuse error: {error:?}"),
    }
}

#[tokio::test]
async fn clone_rejects_more_names_than_requested() {
    let (result, calls) = observe(
        async |runtime| {
            existing(runtime)
                .clone_boxes(Default::default(), 1, vec!["one".into(), "two".into()])
                .await
        },
        |line, body| match line {
            "GET /v1/config" => reply(200, r#"{"capabilities":{"clone_enabled":true}}"#),
            "POST /v1/boxes/box1/clone" => {
                assert_eq!(
                    serde_json::from_slice::<serde_json::Value>(body).unwrap(),
                    serde_json::json!({"name":"one"})
                );
                reply(201, BOX_RESPONSE)
            }
            _ => panic!("unexpected clone request: {line}"),
        },
    )
    .await;
    match result {
        Err(BoxliteError::Config(_)) if calls.is_empty() || calls == ["GET /v1/config"] => {
            println!("CONFORMANCE clone.rest pass")
        }
        Ok(clones) => {
            assert_eq!(clones.len(), 1);
            assert_eq!(calls, ["GET /v1/config", "POST /v1/boxes/box1/clone"]);
            println!("CONFORMANCE clone.rest posted-first");
        }
        Err(error) => panic!("unexpected clone error: {error:?}, {calls:?}"),
    }
}

#[tokio::test]
async fn attach_distinguishes_archived_box_from_reader_contention() {
    let (result, calls) = observe(
        async |runtime| existing(runtime).attach(AttachOptions::main()).await,
        |_, _| {
            let mut response = reply(
                409,
                r#"{"code":"invalid_state","message":"Box is archived"}"#,
            );
            response
                .headers_mut()
                .insert("x-boxlite-error-code", "invalid_state".parse().unwrap());
            response
        },
    )
    .await;
    assert_eq!(calls, ["GET /v1/boxes/box1/attach"]);
    match result {
        Err(BoxliteError::InvalidState(message)) if !message.contains("another client") => {
            println!("CONFORMANCE attach.rest pass")
        }
        Err(BoxliteError::AlreadyExists(message))
            if message.contains("another client attached") =>
        {
            println!("CONFORMANCE attach.rest already-exists")
        }
        Err(error) => panic!("unexpected attach error: {error:?}"),
        Ok(_) => panic!("attached to archived box"),
    }
}

#[tokio::test]
async fn non_recursive_directory_never_leaves_the_host() {
    use std::io::Read;

    let dir = tempfile::tempdir().unwrap();
    let tree = dir.path().join("tree");
    let file = tree.join("child/payload");
    fs::create_dir_all(tree.join("child")).unwrap();
    fs::write(&file, "payload bytes").unwrap();
    for source in [&file, &tree] {
        let (result, calls) = observe(
            async |runtime| {
                existing(runtime)
                    .copy_into(source, "/dst", CopyOptions::default().non_recursive())
                    .await
            },
            |line, body| match line {
                "GET /v1/config" => reply(
                    200,
                    r#"{"capabilities":{"file_upload_chunks_enabled":false}}"#,
                ),
                "PUT /v1/boxes/box1/files?path=%2Fdst" => {
                    let mut archive = tar::Archive::new(body);
                    let mut files = Vec::new();
                    for entry in archive.entries().unwrap() {
                        let mut entry = entry.unwrap();
                        if entry.header().entry_type().is_file() {
                            let mut contents = String::new();
                            entry.read_to_string(&mut contents).unwrap();
                            assert_eq!(contents, "payload bytes");
                            files.push(entry.path().unwrap().into_owned());
                        }
                    }
                    assert_eq!(
                        files,
                        [Path::new(if source == &file {
                            "payload"
                        } else {
                            "tree/child/payload"
                        })]
                    );
                    reply(200, "")
                }
                _ => panic!("unexpected upload request: {line}"),
            },
        )
        .await;
        if source == &tree && matches!(result, Err(BoxliteError::Config(_))) {
            assert!(calls.is_empty(), "{calls:?}");
            println!("CONFORMANCE recursive.rest pass");
        } else {
            result.unwrap();
            assert_eq!(
                calls,
                ["GET /v1/config", "PUT /v1/boxes/box1/files?path=%2Fdst"]
            );
            if source == &tree {
                println!("CONFORMANCE recursive.rest uploaded");
            }
        }
    }
}

async fn packed(source: &Path, follow_symlinks: bool) -> Vec<u8> {
    let options = PackContext {
        follow_symlinks,
        include_parent: true,
    };
    pack_stream(source.into(), options)
        .await
        .unwrap()
        .try_concat()
        .await
        .unwrap()
}

#[tokio::test]
async fn protected_download_preserves_existing_file() {
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("source");
    let dest = dir.path().join("dest");
    fs::write(&source, "replacement").unwrap();
    let archive = packed(&source, false).await;
    for present in [false, true] {
        if present {
            fs::write(&dest, "original").unwrap();
        }
        let (result, calls) = observe(
            async |runtime| {
                existing(runtime)
                    .copy_out("/source", &dest, CopyOptions::default().no_overwrite())
                    .await
            },
            |_, _| reply(200, archive.clone()),
        )
        .await;
        if !calls.is_empty() || result.is_ok() {
            assert_eq!(calls, ["GET /v1/boxes/box1/files?path=%2Fsource"]);
        }
        let contents = fs::read_to_string(&dest).unwrap();
        match (present, result) {
            (false, Ok(())) => assert_eq!(contents, "replacement"),
            (true, Err(BoxliteError::AlreadyExists(_))) if contents == "original" => {
                println!("CONFORMANCE overwrite.rest pass")
            }
            (true, Ok(())) if contents == "replacement" => {
                println!("CONFORMANCE overwrite.rest replaced")
            }
            (_, result) => panic!(
                "unexpected copy result: {result:?}, present={present}, contents={contents:?}"
            ),
        }
    }
}

#[tokio::test]
async fn path_and_stream_honor_symlink_policy() {
    let dir = tempfile::tempdir().unwrap();
    let tree = dir.path().join("tree");
    fs::create_dir(&tree).unwrap();
    fs::write(tree.join("file"), "contents").unwrap();
    std::os::unix::fs::symlink("file", tree.join("link")).unwrap();
    let preserved = packed(&tree, false).await;
    let followed = packed(&tree, true).await;
    const GET: &str = "GET /v1/boxes/box1/files?path=%2Ftree";
    const PRESERVE: &str = "GET /v1/boxes/box1/files?path=%2Ftree&follow_symlinks=false";
    const FOLLOW: &str = "GET /v1/boxes/box1/files?path=%2Ftree&follow_symlinks=true";
    for mode in ["path", "stream"] {
        for follow in [false, true] {
            let dest = dir.path().join(format!("{mode}-{follow}"));
            let opts = CopyOptions::default().follow_symlinks(follow);
            let (result, calls) = observe(
                async |runtime| {
                    let bx = existing(runtime);
                    if mode == "path" {
                        return bx.copy_out("/tree", &dest, opts).await;
                    }
                    let stream = bx.copy_out_stream("/tree", opts).await?;
                    unpack_stream(
                        stream,
                        dest.clone(),
                        UnpackContext {
                            overwrite: true,
                            mkdir_parents: true,
                            force_directory: false,
                        },
                    )
                    .await
                    .map(|_| ())
                },
                |line, _| match line {
                    GET => reply(200, preserved.clone()),
                    PRESERVE if !follow => reply(200, preserved.clone()),
                    FOLLOW => reply(200, followed.clone()),
                    _ => panic!("unexpected download request: {line}"),
                },
            )
            .await;
            if follow && matches!(result, Err(BoxliteError::Unsupported(_))) && calls.is_empty() {
                assert!(!dest.exists());
                println!("CONFORMANCE symlink.{mode} pass");
                continue;
            }
            result.unwrap();
            assert_eq!(calls.len(), 1);
            assert_eq!(fs::read_to_string(dest.join("file")).unwrap(), "contents");
            let link = dest.join("link");
            assert_eq!(fs::read_to_string(&link).unwrap(), "contents");
            assert_eq!(link.is_symlink(), calls[0] != FOLLOW);
            if !follow {
                assert!(link.is_symlink());
            } else if link.is_symlink() {
                println!("CONFORMANCE symlink.{mode} omitted");
            } else {
                println!("CONFORMANCE symlink.{mode} pass");
            }
        }
    }
}
