use crate::{Result, Sample};
use cp_contracts::rpc::{Call, Event, Item, Method, Reply, ReservationRef};
use cp_rpc::{Pool, Server};
use http_body_util::{BodyExt, Full};
use hyper::{
    Request, Response,
    body::{Bytes, Incoming},
    server::conn::http1,
};
use hyper_util::{rt::TokioIo, service::TowerToHyperService};
use std::{
    io,
    net::SocketAddr,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::{
    net::TcpListener,
    sync::{Mutex, mpsc},
    task::{JoinHandle, JoinSet},
};

pub struct Http {
    url: String,
    client: reqwest::Client,
    listener: JoinHandle<io::Result<()>>,
}

async fn echo(req: Request<Incoming>) -> Result<Response<Full<Bytes>>> {
    let body = req.into_body().collect().await?.to_bytes();
    Ok(Response::new(Full::new(body)))
}

impl Http {
    pub async fn start(layers: bool, workers: usize) -> Result<Self> {
        let socket = TcpListener::bind("127.0.0.1:0").await?;
        let url = format!("http://{}/echo", socket.local_addr()?);
        let client = reqwest::Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(5))
            .build()?;
        let listener = tokio::spawn(async move {
            let mut tasks = JoinSet::new();
            let service = tower::ServiceBuilder::new()
                .concurrency_limit(workers)
                .timeout(Duration::from_secs(5))
                .service(tower::service_fn(echo));
            loop {
                let (stream, _) = socket.accept().await?;
                stream.set_nodelay(true)?;
                let io = TokioIo::new(stream);
                let service = service.clone();
                tasks.spawn(async move {
                    if layers {
                        http1::Builder::new()
                            .serve_connection(io, TowerToHyperService::new(service))
                            .await
                    } else {
                        http1::Builder::new()
                            .serve_connection(io, hyper::service::service_fn(echo))
                            .await
                    }
                });
                while let Some(done) = tasks.try_join_next() {
                    done?.map_err(io::Error::other)?;
                }
            }
        });
        Ok(Self {
            url,
            client,
            listener,
        })
    }
    pub async fn send(&self) -> Result<()> {
        let bytes = self
            .client
            .post(&self.url)
            .body(vec![1; 128])
            .send()
            .await?
            .error_for_status()?
            .bytes()
            .await?;
        if bytes.as_ref() != [1u8; 128] {
            return Err("HTTP payload mismatch".into());
        }
        Ok(())
    }

    pub async fn close(self) -> Result<()> {
        self.listener.abort();
        match self.listener.await {
            Err(e) if e.is_cancelled() => Ok(()),
            other => Ok(other??),
        }
    }
}

pub struct Rpc {
    pool: Pool,
    server: Server,
    double: bool,
}

impl Rpc {
    pub async fn start(double: bool) -> Result<Self> {
        let config = cp_rpc::Config {
            connections: 1,
            ..Default::default()
        };
        let addr: SocketAddr = "127.0.0.1:0".parse()?;
        let (tx, rx) = mpsc::channel::<Event>(512);
        let rx = Arc::new(Mutex::new(rx));
        let server = Server::bind(addr, config.clone(), move |call| {
            let tx = tx.clone();
            let rx = rx.clone();
            async move {
                let mut reply = Reply::default();
                match call.method() {
                    Method::Submit | Method::Exec => {
                        let route = call.items[0]
                            .reservation
                            .as_ref()
                            .ok_or(io::ErrorKind::InvalidInput)?;
                        let mut event = Event {
                            org_id: route.org_id.clone(),
                            operation_id: route.operation_id.clone(),
                            attempt_no: 1,
                            status: "STARTED".into(),
                            ..Default::default()
                        };
                        if call.method() == Method::Submit {
                            event.status = "ACK".into();
                            tx.send(event.clone()).await.map_err(io::Error::other)?;
                            event.status = "STARTED".into();
                            tx.send(event).await.map_err(io::Error::other)?;
                        } else {
                            reply.events.push(event);
                        }
                    }
                    Method::Events => {
                        let event = rx
                            .lock()
                            .await
                            .recv()
                            .await
                            .ok_or(io::ErrorKind::BrokenPipe)?;
                        reply.events.push(event);
                    }
                    _ => return Err(io::ErrorKind::InvalidInput.into()),
                }
                Ok(reply)
            }
        })
        .await?;
        let pool = Pool::new(config)?;
        pool.connection(server.addr()).await?;
        Ok(Self {
            pool,
            server,
            double,
        })
    }

    pub async fn send(&self, id: u64, sample: &mut Sample) -> Result<()> {
        let now = Instant::now();
        let peer = self.pool.connection(self.server.addr()).await?;
        sample.wait += now.elapsed();
        let operation_id = id.to_string();
        let item = Item {
            reservation: Some(ReservationRef {
                org_id: "bench".into(),
                operation_id: operation_id.clone(),
                attempt_no: 1,
                ..Default::default()
            }),
            payload: vec![1; 128],
            ..Default::default()
        };
        let valid = if self.double {
            let replies = peer.create(vec![item], None).await?;
            matches!(replies[0].as_slice(),[ack,done] if ack.status=="ACK" && done.status=="STARTED" && done.operation_id==operation_id)
        } else {
            let reply = peer
                .call(Call {
                    method: Method::Exec as i32,
                    items: vec![item],
                    ..Default::default()
                })
                .await?;
            matches!(reply.events.as_slice(),[done] if done.status=="STARTED" && done.operation_id==operation_id)
        };
        if !valid {
            return Err("RPC response mismatch".into());
        }
        Ok(())
    }

    pub async fn close(self) -> Result<()> {
        self.pool.close().await;
        self.server.shutdown().await?;
        Ok(())
    }
}
