//! Only read the catalog already maintained by this Pod's scheduler.
use crate::Boxes;
use bytes::Bytes;
use http_body_util::Full;
use hyper::{Method, Request, Response, body::Incoming, server::conn::http1, service::service_fn};
use hyper_util::rt::TokioIo;
use std::{io, net::SocketAddr, time::Duration};
use tokio::{
    net::TcpListener,
    task::{JoinHandle, JoinSet},
    time::timeout,
};
use tokio_util::sync::CancellationToken;

pub(super) struct Probes {
    pub draining: CancellationToken,
    pub stopped: CancellationToken,
    task: JoinHandle<io::Result<()>>,
    pub addr: SocketAddr,
}

fn reply(request: Request<Incoming>, version: Option<u64>) -> Response<Full<Bytes>> {
    let (status, text) = if request.method() != Method::GET {
        (405, String::new())
    } else {
        match request.uri().path() {
            "/live" => (200, "ok".into()),
            "/ready" | "/config-version" => match version {
                Some(version) => (200, version.to_string()),
                None => (503, "unavailable".into()),
            },
            _ => (404, String::new()),
        }
    };
    Response::builder()
        .status(status)
        .body(Full::new(Bytes::from(text)))
        .unwrap()
}

impl Probes {
    pub async fn bind(addr: SocketAddr, boxes: Boxes, connections: usize) -> io::Result<Self> {
        let listener = TcpListener::bind(addr).await?;
        let addr = listener.local_addr()?;
        let draining = CancellationToken::new();
        let stopped = CancellationToken::new();
        let closing = draining.clone();
        let end = stopped.clone();
        let task = tokio::spawn(async move {
            let _exit = end.clone().drop_guard();
            let mut tasks = JoinSet::new();
            loop {
                tokio::select! {
                    biased;
                    _ = end.cancelled() => break,
                    Some(done) = tasks.join_next() => done?,
                    accepted = listener.accept(), if tasks.len() < connections => {
                        let (socket,_) = accepted?;
                        let boxes = boxes.clone();
                        let closing = closing.clone();
                        tasks.spawn(async move {
                            let service = service_fn(move |request| {
                                let version = if closing.is_cancelled() { None } else { boxes.config_version() };
                                std::future::ready(Ok::<_,io::Error>(reply(request,version)))
                            });
                            let _ = timeout(Duration::from_secs(3), http1::Builder::new()
                                .keep_alive(false).serve_connection(TokioIo::new(socket),service)).await;
                        });
                    }
                }
            }
            tasks.shutdown().await;
            Ok(())
        });
        Ok(Self {
            draining,
            stopped,
            task,
            addr,
        })
    }

    pub async fn shutdown(mut self) -> io::Result<()> {
        self.stopped.cancel();
        (&mut self.task).await?
    }
}

impl Drop for Probes {
    fn drop(&mut self) {
        self.stopped.cancel();
    }
}
