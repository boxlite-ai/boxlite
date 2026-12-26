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

pub(crate) fn mount(options: &crate::MountOptions) -> Keys {
    let source = if options.managed_volume.is_some() {
        "opt.mount.volume"
    } else {
        "opt.mount.bind"
    };
    select(
        vec!["mount.add", source],
        &[
            (options.read_only, "opt.mount.readonly"),
            (options.sub_path.is_some(), "opt.mount.subpath"),
        ],
    )
}

pub(crate) fn attach(options: &crate::AttachOptions) -> Keys {
    let target = if options.execution_id().is_some() {
        "opt.attach.execution"
    } else {
        "opt.attach.main"
    };
    select(
        vec!["execution.attach", target],
        &[(!options.wants_stdin(), "opt.attach.readonly")],
    )
}

pub(crate) fn tunnel(options: &crate::TunnelOptions) -> &'static [&'static str] {
    if options.is_public {
        &["tunnel.prepare", "opt.tunnel.public"]
    } else {
        &["tunnel.prepare", "opt.tunnel.private"]
    }
}

pub(crate) fn domain(target: &crate::runtime::DomainTarget) -> &'static [&'static str] {
    use crate::runtime::DomainTarget;
    match target {
        DomainTarget::Box { .. } => &["domain.bind", "opt.domain.box"],
        DomainTarget::App { .. } => &["domain.bind", "opt.domain.app"],
    }
}

pub(crate) fn respond(response: &crate::agents::AgentResponse) -> &'static [&'static str] {
    if matches!(
        response,
        crate::agents::AgentResponse::Permission { approved: false }
    ) {
        &["agent.respond", "opt.agent.reject"]
    } else {
        &["agent.respond"]
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::options::MountSpec;

    #[test]
    fn handles_reduce_arguments_to_registered_flags() {
        use crate::{
            AttachOptions, DomainTarget, MountOptions, TunnelOptions, agents::AgentResponse,
        };
        assert_eq!(
            attach(&AttachOptions::main()),
            ["execution.attach", "opt.attach.main"]
        );
        assert_eq!(
            attach(&AttachOptions::execution("private").read_only()),
            [
                "execution.attach",
                "opt.attach.execution",
                "opt.attach.readonly"
            ]
        );
        let mut volume = MountOptions {
            source: "/private".into(),
            target: "/guest".into(),
            read_only: false,
            managed_volume: None,
            sub_path: None,
        };
        assert_eq!(mount(&volume), ["mount.add", "opt.mount.bind"]);
        volume.source.clear();
        volume.managed_volume = Some("private".into());
        volume.read_only = true;
        volume.sub_path = Some("subdirectory".into());
        assert_eq!(
            mount(&volume),
            [
                "mount.add",
                "opt.mount.volume",
                "opt.mount.readonly",
                "opt.mount.subpath"
            ]
        );
        for flag in [true, false] {
            let keys = tunnel(&TunnelOptions { is_public: flag });
            assert_eq!(
                keys[1],
                if flag {
                    "opt.tunnel.public"
                } else {
                    "opt.tunnel.private"
                }
            );
            let keys = respond(&AgentResponse::Permission { approved: flag });
            assert_eq!(keys.contains(&"opt.agent.reject"), !flag);
        }
        assert_eq!(
            domain(&DomainTarget::Box {
                box_ref: "private".into(),
                port: 8443
            }),
            &["domain.bind", "opt.domain.box"]
        );
        assert_eq!(
            domain(&DomainTarget::App {
                app_ref: "private".into()
            }),
            &["domain.bind", "opt.domain.app"]
        );
    }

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
