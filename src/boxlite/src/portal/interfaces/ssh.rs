//! Internal SSH wire boundary. No retry: a Control configuration update restarts the listener.

use boxlite_shared as proto;
use tonic::transport::Channel;

pub(crate) struct SshInterface {
    client: proto::SshClient<Channel>,
}

impl SshInterface {
    pub(crate) async fn watch_usage(
        &mut self,
    ) -> Result<tonic::Streaming<proto::SshUsageResponse>, Box<tonic::Status>> {
        Ok(self
            .client
            .watch_usage(proto::SshUsageRequest {})
            .await
            .map_err(Box::new)?
            .into_inner())
    }

    pub(crate) async fn take_usage(
        &mut self,
    ) -> Result<proto::SshUsageResponse, Box<tonic::Status>> {
        Ok(self
            .client
            .take_usage(proto::SshUsageRequest {})
            .await
            .map_err(Box::new)?
            .into_inner())
    }

    /// Reuse an established guest channel; connection setup belongs to the session.
    pub(crate) fn new(channel: Channel) -> Self {
        Self {
            client: proto::SshClient::new(channel),
        }
    }

    /// Send one request; retrying a configuration update could disconnect clients again.
    pub(crate) async fn control(
        &mut self,
        request: proto::SshControlRequest,
    ) -> Result<proto::SshControlResponse, Box<tonic::Status>> {
        Ok(self
            .client
            .control(request)
            .await
            .map_err(Box::new)?
            .into_inner())
    }
}
