//! Initialization tasks.
//!
//! ## Dependency Graph
//!
//! ```text
//! Filesystem ───────┐
//!                   │
//! BootAssets ───────┤                              ┌─→ GuestInit
//! ContainerRootfs ──┼──→ VmmSpawn ──→ GuestConnect ─┤
//! GuestRootfs ──────┘                              └─→ PortPublish
//!
//! Starting (new box):
//! - Stage 1 (sequential): [Filesystem]
//! - Stage 2 (parallel):   [BootAssets, ContainerRootfs, GuestRootfs]
//! - Stage 3 (sequential): [VmmSpawn]
//! - Stage 4 (sequential): [GuestConnect]
//! - Stage 5 (parallel):   [GuestInit, PortPublish]
//!
//! Stopped (restart):
//! - Stage 1 (sequential): [Filesystem]
//! - Stage 2 (parallel):   [BootAssets, ContainerRootfs, GuestRootfs]
//! - Stage 3 (sequential): [VmmSpawn]
//! - Stage 4 (sequential): [GuestConnect]
//! - Stage 5 (parallel):   [GuestInit, PortPublish]
//!
//! Running (reattach):
//! - Stages 1-3 (sequential): [VmmAttach], [GuestConnect], [PortPublish]
//! ```

mod boot_assets;
mod container_rootfs;
mod filesystem;
mod guest_connect;
mod guest_entrypoint;
mod guest_init;
mod guest_rootfs;
mod port_publish;
pub(crate) mod snapshot_template;
mod vmm_attach;
mod vmm_spawn;
#[cfg_attr(
    not(any(
        test,
        all(feature = "native", target_os = "linux", target_arch = "x86_64")
    )),
    allow(unused_imports)
)]
pub(crate) use boot_assets::read_staged_boot_assets_digests;
pub(crate) use container_rootfs::target_disk_size;
#[cfg_attr(
    not(all(feature = "native", target_os = "linux", target_arch = "x86_64")),
    allow(unused_imports)
)]
pub(crate) use container_rootfs::{image_for_new_disk, pinned_ref};
#[cfg_attr(not(test), allow(unused_imports))]
pub(crate) use guest_init::container_resources;
pub(in crate::litebox) use vmm_spawn::build_network_backend;
pub(crate) use vmm_spawn::{build_guest_env, resolve_native_hotplug_mib};

use super::types::InitPipelineContext;
use crate::runtime::id::BoxID;
use boxlite_shared::errors::BoxliteError;
use std::sync::Arc;
use tokio::sync::Mutex;

pub type InitCtx = Arc<Mutex<InitPipelineContext>>;

async fn task_start(ctx: &InitCtx, task_name: &str) -> BoxID {
    let box_id = { ctx.lock().await.config.id.clone() };
    tracing::debug!(box_id = %box_id, task = %task_name, "Executing task");
    box_id
}

fn log_task_error(box_id: &BoxID, task_name: &str, err: &BoxliteError) {
    tracing::error!(box_id = %box_id, task = %task_name, "Task failed: {}", err);
}

pub use boot_assets::BootAssetsTask;
pub use container_rootfs::ContainerRootfsTask;
pub use filesystem::FilesystemTask;
pub use guest_connect::GuestConnectTask;
pub use guest_init::GuestInitTask;
pub use guest_rootfs::GuestRootfsTask;
pub use port_publish::PortPublishTask;
pub use vmm_attach::VmmAttachTask;
pub use vmm_spawn::VmmSpawnTask;
#[cfg(test)]
pub(in crate::litebox) use vmm_spawn::deliver_restore_permit;
