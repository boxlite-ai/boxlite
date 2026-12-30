use super::*;
use cp_rpc::tls::MutualTls;
use std::num::NonZeroU16;

/// The native entry supplies a single credential set for both directions.
#[derive(Clone, Default)]
pub enum RunnerLinks {
    #[default]
    Loopback,
    Private {
        tls: MutualTls,
        runner_port: NonZeroU16,
    },
}

impl RunnerLinks {
    pub(super) fn port(&self) -> Option<u16> {
        match self {
            Self::Loopback => None,
            Self::Private { runner_port, .. } => Some(runner_port.get()),
        }
    }

    pub(crate) fn client(
        &self,
        env: &str,
        host: &crate::store::runner::Host,
        cfg: cp_rpc::Config,
    ) -> io::Result<cp_rpc::DispatchClient<cp_contracts::dispatch::RunnerRequest>> {
        match self {
            Self::Loopback => cp_rpc::DispatchClient::new(host.addr, cfg),
            Self::Private { tls, .. } => cp_rpc::DispatchClient::authenticated(
                host.addr,
                cfg,
                tls.clone(),
                format!("{}.runner.{env}.internal", host.id),
            ),
        }
    }
}

fn runner(peer: &str, suffix: &str) -> io::Result<Arc<str>> {
    let id = peer
        .strip_suffix(suffix)
        .ok_or(io::ErrorKind::PermissionDenied)?;
    if !Uuid::parse_str(id).is_ok_and(|uuid| uuid.to_string() == id && uuid.get_version_num() == 8)
    {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    Ok(Arc::from(id))
}

fn matches_runner(id: &str, request: &ControlPlaneRequest) -> bool {
    match request.msg.as_ref() {
        Some(Request::RegisterRunner(r)) => r.runner_id == id,
        Some(Request::ReportCapacityEvents(r)) => {
            r.runner_id == id && r.events.iter().all(|e| e.runner_id == id)
        }
        Some(Request::ReportImageDigest(r)) => r.runner_id == id,
        None => false,
    }
}

impl Boxes {
    /// A Runner may reconnect to another Pod and report without registering
    /// there. Bind every message to the authenticated connection identity.
    pub async fn listen(&self, addr: SocketAddr) -> io::Result<cp_rpc::Server> {
        let boxes = self.clone();
        let tls = match &self.core.cfg.links {
            RunnerLinks::Loopback => None,
            RunnerLinks::Private { tls, .. } => Some(tls.clone()),
        };
        let suffix = format!(".runner.{}.internal", self.core.cfg.environment);
        cp_rpc::Server::dispatch_on(addr, self.core.cfg.rpc.clone(), tls, move |peer| {
            let id = peer.map(|name| runner(name, &suffix)).transpose()?;
            let boxes = boxes.clone();
            Ok(move |r: ControlPlaneRequest| {
                let boxes = boxes.clone();
                let allowed = id.as_ref().is_none_or(|id| matches_runner(id, &r));
                async move {
                    if !allowed {
                        return Err(io::ErrorKind::PermissionDenied.into());
                    }
                    let msg = boxes
                        .core
                        .control(r)
                        .await
                        .unwrap_or_else(|e| Reply::Error(e.code.into()));
                    #[cfg(test)]
                    if matches!(&msg, Reply::ReportCapacityEvents(response) if response.ok)
                        && let Some(tx) = &boxes.observed
                    {
                        tx.send(boxes.core.clone()).unwrap();
                    }
                    Ok(ControlPlaneResponse { msg: Some(msg) })
                }
            })
        })
        .await
    }
}
