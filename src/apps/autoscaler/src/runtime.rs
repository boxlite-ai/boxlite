//! Election renewal never waits for reconciliation. A term becomes writable
//! only after PostgreSQL has accepted the new holder.
use crate::{
    Result,
    leader_election::{Election, Grant, RENEW},
    plan_store::Store,
};
use cp_common::shutdown::Shutdown;
use std::{
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};
use tokio::{
    net::TcpListener,
    sync::watch,
    time::{MissedTickBehavior, interval, timeout},
};

pub async fn elect(election: Election, store: Store, tx: watch::Sender<Option<Grant>>) {
    let mut timer = interval(RENEW);
    timer.set_missed_tick_behavior(MissedTickBehavior::Delay);
    loop {
        timer.tick().await;
        let candidate = match election.tick().await {
            Ok(g) => g,
            Err(_) => {
                eprintln!("lease unavailable, suspending writes");
                None
            }
        };
        let same = candidate
            .as_ref()
            .is_some_and(|g| tx.borrow().as_ref().is_some_and(|old| g.id() == old.id()));
        if same {
            continue;
        }
        tx.send_replace(None);
        if let Some(g) = candidate
            && matches!(
                timeout(Duration::from_secs(4), store.takeover(&g)).await,
                Ok(Ok(_))
            )
            && g.check().is_ok()
        {
            eprintln!("acquired next-pool term {}", g.id());
            tx.send_replace(Some(g));
        }
    }
}

pub async fn health(
    listener: TcpListener,
    stop: Shutdown,
    leader: watch::Receiver<Option<Grant>>,
    version: Arc<AtomicU64>,
) -> Result<()> {
    use hyper::{Request, Response, body::Incoming, service::service_fn};
    let permits = Arc::new(tokio::sync::Semaphore::new(64));
    loop {
        let permit = permits.clone().acquire_owned().await?;
        let (socket, _) = listener.accept().await?;
        let health = stop.health();
        let leader = leader.clone();
        let version = version.clone();
        tokio::spawn(async move {
            let _permit = permit;
            let service = service_fn(move |request: Request<Incoming>| {
                let ready = health.is_ready();
                let ok = match request.uri().path() {
                    "/live" => health.is_live(),
                    "/ready" | "/config-version" => ready,
                    "/leader" => {
                        ready && leader.borrow().as_ref().is_some_and(|g| g.check().is_ok())
                    }
                    _ => false,
                };
                let text = if ok {
                    version.load(Ordering::Acquire).to_string()
                } else {
                    "unavailable".into()
                };
                std::future::ready(
                    Response::builder()
                        .status(if ok { 200 } else { 503 })
                        .body(http_body_util::Full::new(bytes::Bytes::from(text))),
                )
            });
            let _ = timeout(
                Duration::from_secs(3),
                hyper::server::conn::http1::Builder::new()
                    .keep_alive(false)
                    .serve_connection(hyper_util::rt::TokioIo::new(socket), service),
            )
            .await;
        });
    }
}
