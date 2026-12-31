//! One set of listeners per API Pod. Clone the same Boxes for both ingress
//! paths so operations and Runner reports always share a scheduler.
use super::{Ingress, probes::Probes};
use crate::{Boxes, HttpServer};
use cp_common::telemetry::Telemetry;
use std::{io, net::SocketAddr, time::SystemTime};

pub struct Listeners {
    http: HttpServer,
    rpc: cp_rpc::Server,
    probes: Probes,
    expires: SystemTime,
    #[cfg(unix)]
    term: tokio::signal::unix::Signal,
}

impl Listeners {
    pub async fn bind(boxes: &Boxes, config: Ingress) -> io::Result<Self> {
        Self::bind_with_telemetry(boxes, config, None).await
    }

    pub(super) async fn bind_with_telemetry(
        boxes: &Boxes,
        config: Ingress,
        telemetry: Option<Telemetry>,
    ) -> io::Result<Self> {
        #[cfg(unix)]
        let term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
        let rpc = boxes.listen(config.reports).await?;
        let connections = config.limits.connections;
        let http = HttpServer::bind_https(
            config.https,
            config.limits,
            boxes.clone(),
            &config.otlp,
            config.acceptor,
            telemetry,
        )
        .await?;
        let probes = Probes::bind(config.probes, boxes.clone(), connections).await?;
        Ok(Self {
            http,
            rpc,
            probes,
            expires: config.expires,
            #[cfg(unix)]
            term,
        })
    }

    pub fn https_addr(&self) -> SocketAddr {
        self.http.addr()
    }
    pub fn reports_addr(&self) -> SocketAddr {
        self.rpc.addr()
    }
    pub fn probe_addr(&self) -> SocketAddr {
        self.probes.addr
    }

    async fn wait(&mut self) -> io::Result<()> {
        let remaining = self
            .expires
            .duration_since(SystemTime::now())
            .unwrap_or_default();
        let term = async {
            #[cfg(unix)]
            self.term.recv().await;
            #[cfg(not(unix))]
            std::future::pending::<()>().await;
        };
        tokio::select! {
            _ = term => Ok(()),
            result = tokio::signal::ctrl_c() => result,
            _ = tokio::time::sleep(remaining) => Err(io::Error::other("API credentials expired")),
            _ = self.http.closed() => Err(io::Error::other("HTTPS listener stopped")),
            _ = self.rpc.closed() => Err(io::Error::other("RPC listener stopped")),
            _ = self.probes.stopped.cancelled() => Err(io::Error::other("probe listener stopped")),
        }
    }

    /// Keep reports available while admitted HTTPS requests complete.
    /// The owner drains background tasks and pools before liveness stops.
    pub async fn run(mut self, finish: impl Future<Output = io::Result<()>>) -> io::Result<()> {
        let result = self.wait().await;
        self.probes.draining.cancel();
        let http = self.http.shutdown().await;
        let rpc = self.rpc.shutdown().await;
        let finished = finish.await;
        let health = self.probes.shutdown().await;
        result.and(http).and(rpc).and(finished).and(health)
    }
}
