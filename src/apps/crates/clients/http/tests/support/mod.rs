//! Loopback protocol recorder for the three outbound clients.
use bytes::Bytes;
use http_body_util::{BodyExt, Full};
use hyper::{Request, Response, body::Incoming, server::conn::http1, service::service_fn};
use hyper_util::rt::TokioIo;
use std::{io, sync::Arc, time::Duration};
use tokio::{net::TcpListener, sync::mpsc, task::JoinHandle};

pub struct Server {
    pub url: String,
    rx: mpsc::Receiver<(usize, Request<Bytes>)>,
    task: JoinHandle<()>,
}

impl Drop for Server {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl Server {
    pub async fn start(
        respond: impl Fn(&Request<Bytes>) -> Response<Full<Bytes>> + Send + Sync + 'static,
    ) -> Self {
        Self::try_respond(move |request| Ok(respond(request))).await
    }

    /// Returning an error closes the connection after recording the request.
    pub async fn try_respond(
        respond: impl Fn(&Request<Bytes>) -> io::Result<Response<Full<Bytes>>> + Send + Sync + 'static,
    ) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let (tx, rx) = mpsc::channel(32);
        let respond = Arc::new(respond);
        let task = tokio::spawn(async move {
            let mut id = 0usize;
            while let Ok((stream, _)) = listener.accept().await {
                id += 1;
                let tx = tx.clone();
                let respond = respond.clone();
                tokio::spawn(async move {
                    let service = service_fn(move |req: Request<Incoming>| {
                        let tx = tx.clone();
                        let respond = respond.clone();
                        async move {
                            let (parts, body) = req.into_parts();
                            let body = body.collect().await.map_err(io::Error::other)?.to_bytes();
                            let req = Request::from_parts(parts, body);
                            let reply = respond(&req);
                            let wait = req.uri().path() == "/stall";
                            tx.send((id, req)).await.map_err(io::Error::other)?;
                            if wait {
                                tokio::time::sleep(Duration::from_secs(30)).await;
                            }
                            reply
                        }
                    });
                    let _ = http1::Builder::new()
                        .serve_connection(TokioIo::new(stream), service)
                        .await;
                });
            }
        });
        Self { url, rx, task }
    }

    pub async fn next(&mut self) -> (usize, Request<Bytes>) {
        tokio::time::timeout(Duration::from_secs(2), self.receive())
            .await
            .unwrap()
    }

    pub async fn receive(&mut self) -> (usize, Request<Bytes>) {
        self.rx.recv().await.unwrap()
    }
}

pub fn reply(status: u16, data: impl Into<Bytes>) -> Response<Full<Bytes>> {
    Response::builder()
        .status(status)
        .body(Full::new(data.into()))
        .unwrap()
}
