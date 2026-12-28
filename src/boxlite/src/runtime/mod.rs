pub mod advanced_options;
pub(crate) mod app_snapshot;
pub mod auth;
pub(crate) mod backend;
pub mod checkpoints;
pub mod constants;
pub mod cpu_count;
pub mod domains;
pub mod id;
pub mod images;
pub mod layout;
pub(crate) mod lock;
pub mod options;
pub mod outbound_proxy;
pub mod registries;
pub mod secrets;
pub(crate) mod signal_handler;
pub mod types;
pub mod volumes;

mod app_snapshot_prepare;
mod core;
#[cfg(feature = "embedded-runtime")]
pub(crate) mod embedded;
mod import;
#[cfg(test)]
pub(crate) use import::import_box_with_platform;
pub(crate) mod rt_impl;

pub use auth::{AuthHandle, Principal};
pub use checkpoints::{
    CheckpointHandle, CheckpointInfo, CheckpointKind, CheckpointOptions, CheckpointState,
};
pub use core::BoxliteRuntime;
pub use domains::{Domain, DomainHandle, DomainList, DomainTarget};
pub use images::ImageHandle;
pub use registries::{NewRegistryCredential, RegistryCredential, RegistryHandle};
pub use secrets::{SecretHandle, SecretIdentity, SecretMetadata};
pub use volumes::VolumeHandle;
