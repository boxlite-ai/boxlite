//! Internal Runner access to the saved and observed outbound policy.
use super::NetworkHandle;
use crate::net::{OutboundReplaceOutcome, OutboundReplacement, OutboundSnapshot, OutboundStatus};
use boxlite_shared::errors::BoxliteResult;

pub enum ReadMode {
    Snapshot,
    Status,
    Recovery,
}

#[derive(Debug, serde::Serialize)]
#[serde(untagged)]
pub enum Readback {
    Snapshot(OutboundSnapshot),
    Status(OutboundStatus),
    Recovery(crate::net::OutboundRecoveryStatus),
}

pub async fn read(handle: &NetworkHandle, mode: ReadMode) -> BoxliteResult<Readback> {
    let backend = &handle.network_backend;
    match mode {
        ReadMode::Snapshot => backend.outbound_snapshot().await.map(Readback::Snapshot),
        ReadMode::Status => backend.outbound_status().await.map(Readback::Status),
        ReadMode::Recovery => {
            backend.require_outbound_recovery()?;
            Ok(Readback::Recovery(backend.outbound_status().await?.into()))
        }
    }
}

pub async fn replace(
    handle: &NetworkHandle,
    replacement: OutboundReplacement,
) -> BoxliteResult<OutboundReplaceOutcome> {
    if replacement.boot_id.is_some() {
        handle.network_backend.require_outbound_recovery()?;
    }
    handle
        .network_backend
        .replace_outbound_snapshot(replacement)
        .await
}

#[cfg(test)]
pub(crate) async fn read_snapshot(handle: &NetworkHandle) -> BoxliteResult<OutboundSnapshot> {
    let Readback::Snapshot(snapshot) = read(handle, ReadMode::Snapshot).await? else {
        panic!("expected a saved outbound snapshot");
    };
    Ok(snapshot)
}

#[cfg(test)]
pub(crate) async fn read_status(handle: &NetworkHandle) -> BoxliteResult<OutboundStatus> {
    let Readback::Status(status) = read(handle, ReadMode::Status).await? else {
        panic!("expected outbound status");
    };
    Ok(status)
}
