#[path = "../../http/tests/support/mod.rs"]
mod support;
use cp_common::error::Kind;
use cp_http::{Client as Http, Config};
use cp_storage::{Client, Version};
use std::sync::atomic::{AtomicBool, Ordering};
use support::{Server, reply};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

#[tokio::test]
async fn conditional_streaming_upload_and_generation_pinned_download() {
    let created = AtomicBool::new(false);
    let payload = vec![42u8; 300_000];
    let expected = payload.clone();
    let crc = crc32c::crc32c(&payload);
    let mut server = Server::start(move |req| match req.method().as_str() {
        "POST" if created.swap(true, Ordering::SeqCst) => reply(412, "conflict"),
        "POST" => {
            use base64::Engine;
            let check = base64::engine::general_purpose::STANDARD
                .encode(crc32c::crc32c(req.body()).to_be_bytes());
            reply(200, format!(r#"{{"generation":"7","crc32c":"{check}"}}"#))
        }
        _ => reply(200, expected.clone()),
    })
    .await;
    let client = Client::new(
        Http::local(&server.url, Config::default()).unwrap(),
        "bucket",
    )
    .unwrap();
    let version = client
        .upload("dir/key", 0, std::io::Cursor::new(payload.clone()))
        .await
        .unwrap();
    assert_eq!(
        version,
        Version {
            generation: 7,
            crc32c: crc
        }
    );
    let request = server.next().await.1;
    assert_eq!(
        request.uri(),
        "/upload/storage/v1/b/bucket/o?name=dir%2Fkey&uploadType=media&ifGenerationMatch=0"
    );
    assert_eq!(request.body().as_ref(), payload);
    let mut output = vec![];
    client
        .download("dir/key", version, &mut output)
        .await
        .unwrap();
    assert_eq!(output, payload);
    assert_eq!(
        server.next().await.1.uri(),
        "/storage/v1/b/bucket/o/dir%2Fkey?alt=media&generation=7"
    );
    assert_eq!(
        client
            .upload("dir/key", 0, b"old".as_slice())
            .await
            .unwrap_err()
            .kind(),
        Kind::Rejected
    );
    assert_eq!(
        client
            .download(
                "dir/key",
                Version {
                    crc32c: crc ^ 1,
                    ..version
                },
                &mut vec![]
            )
            .await
            .unwrap_err()
            .kind(),
        Kind::RetryableRead
    );
    client.close().await.unwrap();
}

#[tokio::test]
async fn interrupted_transfer_requires_fresh_staging_writer() {
    let server = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let http = Http::local(
        &format!("http://{}", server.local_addr().unwrap()),
        Config::default(),
    )
    .unwrap();
    let client = Client::new(http, "bucket").unwrap();
    let task = tokio::spawn(async move {
        for body in ["12", "123456789"] {
            let (mut socket, _) = server.accept().await.unwrap();
            let mut req = [0; 1024];
            let size = socket.read(&mut req).await.unwrap();
            assert!(String::from_utf8_lossy(&req[..size]).contains("generation=7"));
            socket
                .write_all(
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: 9\r\nConnection: close\r\n\r\n{body}"
                    )
                    .as_bytes(),
                )
                .await
                .unwrap();
        }
    });
    let version = Version {
        generation: 7,
        crc32c: 0xe3069283,
    };
    assert_eq!(
        client
            .download("blob", version, &mut vec![])
            .await
            .unwrap_err()
            .kind(),
        Kind::RetryableRead
    );
    let mut output = vec![];
    client.download("blob", version, &mut output).await.unwrap();
    assert_eq!(output, b"123456789");
    task.await.unwrap();
}
