//! Scripted manager on a real Unix listener. A service exchange and its
//! ownership checks must all arrive on the same accepted connection.

use super::tests::read_captured_request;
use serde_json::{Value, json};
use std::os::unix::fs::{DirBuilderExt, MetadataExt};
use std::path::PathBuf;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{UnixListener, UnixStream};

pub const FIRST: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
pub const NEXT: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

pub struct Manager {
    listener: UnixListener,
    home: std::fs::Metadata,
}

impl Manager {
    pub fn new(home: &tempfile::TempDir) -> (PathBuf, Self) {
        let root = home.path().join("gvproxy");
        let data = root.join("box1/data");
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&data)
            .unwrap();
        let listener = UnixListener::bind(root.join("manager.sock")).unwrap();
        (
            data.join("net.sock"),
            Self {
                listener,
                home: root.metadata().unwrap(),
            },
        )
    }

    pub async fn accept(&self) -> UnixStream {
        self.listener.accept().await.unwrap().0
    }

    pub async fn management(stream: &mut UnixStream) -> Value {
        let request = read_captured_request(stream).await;
        assert_eq!(request.request_line, "POST /manage HTTP/1.1");
        serde_json::from_str(&request.body).unwrap()
    }

    pub async fn reply(stream: &mut UnixStream, body: &str) {
        stream
            .write_all(
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{body}",
                    body.len()
                )
                .as_bytes(),
            )
            .await
            .unwrap();
    }

    pub async fn query(&self, stream: &mut UnixStream, owner: &str) {
        let request = Self::management(stream).await;
        assert_eq!(request["op"], "query");
        assert_eq!(request["id"], "box1");
        let reply = json!({"version":1,"state":"active","handle":owner,"device":self.home.dev(),"inode":self.home.ino()});
        Self::reply(stream, &reply.to_string()).await;
    }

    pub async fn service(&self, stream: &mut UnixStream, path: &str, body: &str) {
        let req = read_captured_request(stream).await;
        assert_eq!(req.request_line, format!("{path} HTTP/1.1"));
        assert_eq!(req.id.as_deref(), Some("box1"));
        assert_eq!(req.handle.as_deref(), Some(FIRST));
        if path.starts_with("POST /tunnel?") {
            stream.write_all(b"OK").await.unwrap();
        } else if !body.is_empty() {
            Self::reply(stream, body).await;
        }
    }

    pub async fn reject_replacement(&self, owner: &str) {
        let mut replacement = self.accept().await;
        self.query(&mut replacement, owner).await;
        assert_eq!(replacement.read(&mut [0u8; 1]).await.unwrap(), 0);
    }
}
