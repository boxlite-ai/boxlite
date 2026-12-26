//! High-level guest session.
//!
//! Thin facade over service interfaces.

use crate::portal::connection::Connection;
use crate::portal::interfaces::FilesInterface;
use crate::portal::interfaces::SshInterface;
use crate::portal::interfaces::{ContainerInterface, ExecutionInterface, GuestInterface};
use boxlite_shared::{BoxTransport, BoxliteResult};

/// High-level guest session.
///
/// Provides access to service interfaces.
#[derive(Clone)]
pub struct GuestSession {
    connection: Connection,
}

impl GuestSession {
    /// Create a session (connects lazily on first use).
    pub fn new(transport: BoxTransport) -> Self {
        Self {
            connection: Connection::new(transport),
        }
    }

    pub(crate) async fn log_channel(&self) -> BoxliteResult<tonic::transport::Channel> {
        self.connection.independent_channel().await
    }

    /// Start establishing the underlying transport channel in the background.
    pub(crate) fn preconnect(&self) {
        self.connection.preconnect();
    }

    /// Get execution interface.
    pub async fn execution(&self) -> BoxliteResult<ExecutionInterface> {
        let channel = self.connection.channel().await?;
        Ok(ExecutionInterface::new(channel))
    }

    /// Get container interface.
    pub async fn container(&self) -> BoxliteResult<ContainerInterface> {
        let channel = self.connection.channel().await?;
        Ok(ContainerInterface::new(channel))
    }

    /// Get guest interface.
    pub async fn guest(&self) -> BoxliteResult<GuestInterface> {
        let channel = self.connection.channel().await?;
        Ok(GuestInterface::new(channel))
    }

    /// Get files interface.
    pub async fn files(&self) -> BoxliteResult<FilesInterface> {
        let channel = self.connection.channel().await?;
        Ok(FilesInterface::new(channel))
    }

    /// Get SSH interface.
    pub(crate) async fn ssh(&self) -> BoxliteResult<SshInterface> {
        let channel = self.connection.channel().await?;
        Ok(SshInterface::new(channel))
    }

    /// Clear the cached transport channel so the next service interface lookup reconnects.
    ///
    /// Already-obtained interface handles keep their existing channel.
    pub async fn reset(&self) {
        self.connection.reset().await;
    }
}

// ============================================================================
// THREAD SAFETY ASSERTIONS
// ============================================================================

// Compile-time assertions to ensure GuestSession is Send + Sync
const _: () = {
    const fn assert_send_sync<T: Send + Sync>() {}
    let _ = assert_send_sync::<GuestSession>;
};
