//! Reduce options to fixed keys before moving arguments into the backend.
//! Commit the keys only on success. Values never enter the journal.
use crate::{
    BoxCommand, CopyOptions,
    runtime::options::{CreateBoxOptions, MountType, NetworkSpec, RootfsSpec, SecretBinding},
};

type Keys = Vec<&'static str>;

fn select(mut keys: Keys, choices: &[(bool, &'static str)]) -> Keys {
    keys.extend(
        choices
            .iter()
            .filter_map(|&(enabled, key)| enabled.then_some(key)),
    );
    keys
}

#[allow(deprecated)] // Count auto_remove while callers can still select it.
pub(crate) fn create(o: &CreateBoxOptions, named: bool, local: bool) -> Keys {
    let source = match o.rootfs {
        RootfsSpec::Image(_) => "opt.create.image",
        RootfsSpec::RootfsPath(_) => "opt.create.rootfs",
        RootfsSpec::Checkpoint(_) => "opt.create.checkpoint",
    };
    let a = &o.advanced;
    let mounts: Vec<_> = o
        .volumes
        .iter()
        .map(|v| {
            (
                v.managed_volume.is_some() || v.cloud_volume,
                v.read_only,
                v.sub_path.is_some(),
            )
        })
        .chain(o.mounts.iter().map(|m| {
            (
                matches!(m.mount_type, MountType::Volume),
                m.read_only,
                m.sub_path.is_some(),
            )
        }))
        .collect();
    let allowlist = [&o.network, &o.inbound_network].into_iter().any(
        |network| matches!(network, NetworkSpec::Enabled { allow_net } if !allow_net.is_empty()),
    );
    select(
        vec!["box.create", source],
        &[
            (named, "opt.create.name"),
            (o.cpus.is_some(), "opt.create.cpu"),
            (
                o.cpus.is_some_and(|v| v.fract() != 0.0),
                "opt.create.fractional_cpu",
            ),
            (o.memory_mib.is_some(), "opt.create.memory"),
            (o.disk_size_gb.is_some(), "opt.create.disk"),
            (mounts.iter().any(|m| !m.0), "opt.create.bind"),
            (mounts.iter().any(|m| m.0), "opt.create.volume"),
            (mounts.iter().any(|m| m.1), "opt.create.readonly"),
            (mounts.iter().any(|m| m.2), "opt.create.subpath"),
            (o.detach, "opt.create.detach"),
            (o.tty, "opt.create.tty"),
            (o.entrypoint.is_some(), "opt.create.entrypoint"),
            (o.cmd.is_some(), "opt.create.cmd"),
            (o.user.is_some(), "opt.create.user"),
            (o.working_dir.is_some(), "opt.create.workdir"),
            (!o.env.is_empty(), "opt.create.env"),
            (o.auto_remove, "opt.create.auto_remove"),
            (o.auto_stop.is_some(), "opt.create.auto_stop"),
            (o.auto_delete.is_some(), "opt.create.auto_delete"),
            (o.auto_resume == Some(true), "opt.create.auto_resume"),
            (local && !o.ports.is_empty(), "opt.create.port"),
            (
                matches!(o.inbound_network, NetworkSpec::Enabled { .. }),
                "opt.create.inbound",
            ),
            (
                !matches!(&o.network, NetworkSpec::Enabled { allow_net } if allow_net.is_empty()),
                "opt.create.outbound",
            ),
            (allowlist, "opt.create.allowlist"),
            (
                o.secrets
                    .entries
                    .iter()
                    .any(|e| matches!(e, SecretBinding::Inline(_))),
                "opt.create.secret",
            ),
            (
                o.secrets
                    .entries
                    .iter()
                    .any(|e| matches!(e, SecretBinding::Named(_))),
                "opt.create.secret_ref",
            ),
            (a.health_check.is_some(), "opt.create.health_check"),
            (
                a.network_rate_limit != Default::default(),
                "opt.create.rate_limit",
            ),
            (a.kernel.is_some(), "opt.create.kernel"),
            (a.nested_virtualization, "opt.create.nested_virt"),
            (a.vmm.is_some(), "opt.create.engine"),
            (a.isolate_mounts, "opt.create.isolate_mounts"),
            (
                a.security != Default::default(),
                "opt.create.security_custom",
            ),
            (a.capabilities().is_some(), "opt.create.capabilities"),
            (a.privileged, "opt.create.privileged"),
        ],
    )
}

pub(crate) fn exec(cmd: &BoxCommand, sync: bool, limit: bool) -> Keys {
    select(
        vec![
            "execution.start",
            if sync {
                "opt.exec.sync"
            } else {
                "opt.exec.async"
            },
        ],
        &[
            (cmd.tty, "opt.exec.tty"),
            (cmd.timeout.is_some(), "opt.exec.timeout"),
            (limit, "opt.exec.output_limit"),
            (cmd.user.is_some(), "opt.exec.user"),
            (cmd.working_dir.is_some(), "opt.exec.workdir"),
            (
                cmd.env.as_ref().is_some_and(|env| !env.is_empty()),
                "opt.exec.env",
            ),
        ],
    )
}

pub(crate) fn copy(o: &CopyOptions, upload: bool, stream: bool) -> Keys {
    select(
        vec![if upload {
            "file.upload"
        } else {
            "file.download"
        }],
        &[
            (stream, "opt.copy.stream"),
            (!o.overwrite, "opt.copy.no_overwrite"),
            (!o.recursive, "opt.copy.non_recursive"),
            (o.follow_symlinks, "opt.copy.follow_symlinks"),
        ],
    )
}

pub(super) fn checkpoint(kind: Option<crate::runtime::CheckpointKind>) -> &'static [&'static str] {
    use crate::runtime::CheckpointKind;
    match kind {
        Some(CheckpointKind::Disk) => &["checkpoint.create", "opt.checkpoint.disk"],
        Some(CheckpointKind::Full) => &["checkpoint.create", "opt.checkpoint.full"],
        Some(CheckpointKind::Unknown) | None => &["checkpoint.create"],
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::options::MountSpec;

    #[test]
    fn counts_presence_once_without_user_values() {
        let mut options = crate::runtime::options::BoxOptions::default().into_entries();
        options.cpus = Some(0.5);
        options.env.push(("PRIVATE".into(), "secret-value".into()));
        options.mounts = vec![MountSpec::bind_mount("/private", "/target"); 2];
        let keys = create(&options, false, true);
        assert_eq!(keys.iter().filter(|&&k| k == "opt.create.bind").count(), 1);
        assert!(keys.contains(&"opt.create.fractional_cpu"));
        assert!(!keys.contains(&"opt.create.volume"));
        assert!(!keys.join(",").contains("private"));
        assert!(!keys.join(",").contains("secret-value"));
        assert!(!keys.contains(&"opt.create.engine"));
        options.advanced.vmm = Some(crate::vmm::VmmKind::Native);
        assert!(create(&options, false, true).contains(&"opt.create.engine"));
    }
}
