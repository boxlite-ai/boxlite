//! BwrapSandbox — Linux isolation via bubblewrap.
//!
//! Implements the [`Sandbox`] trait using bubblewrap (bwrap) for
//! namespace isolation, bind mounts, and environment sanitization.

use super::{PathAccess, Sandbox, SandboxContext};
use crate::jailer::{bwrap, cgroup};
use boxlite_shared::errors::{BoxliteError, BoxliteResult};
use std::path::{Path, PathBuf};
use std::process::Command;

/// Linux sandbox using bubblewrap for namespace isolation.
#[derive(Debug)]
pub struct BwrapSandbox;

impl BwrapSandbox {
    pub fn new() -> Self {
        Self
    }
}

impl Default for BwrapSandbox {
    fn default() -> Self {
        Self::new()
    }
}

impl Sandbox for BwrapSandbox {
    fn is_available(&self) -> bool {
        bwrap::is_available()
    }

    fn setup(&self, ctx: &SandboxContext) -> BoxliteResult<()> {
        self.preflight_userns()?;
        let cgroup_config = cgroup::CgroupConfig::from(ctx.resource_limits);
        Self::handle_cgroup_setup_result(
            ctx.id,
            cgroup::setup_cgroup_for_sandbox(ctx.id, &cgroup_config),
            false,
        )
    }

    fn name(&self) -> &'static str {
        "bwrap"
    }

    fn apply(&self, ctx: &SandboxContext, cmd: &mut Command) {
        self.wrap_command(ctx, cmd);
        let _ = apply_cgroup_pre_exec(cgroup::build_cgroup_procs_path(ctx.id), ctx.id, cmd, false);
    }

    fn try_apply(
        &self,
        ctx: &SandboxContext,
        cmd: &mut Command,
        require_cgroup: bool,
    ) -> BoxliteResult<()> {
        if !require_cgroup {
            self.apply(ctx, cmd);
            return Ok(());
        }
        self.wrap_command(ctx, cmd);
        apply_cgroup_pre_exec(cgroup::build_cgroup_procs_path(ctx.id), ctx.id, cmd, true)
    }
}

fn apply_cgroup_pre_exec(
    cgroup_procs: Option<std::ffi::CString>,
    box_id: &str,
    cmd: &mut Command,
    require_cgroup: bool,
) -> BoxliteResult<()> {
    let Some(cgroup_procs) = cgroup_procs else {
        if require_cgroup {
            return Err(BoxliteError::Engine(format!(
                "jailed checkpoint restore requires cgroup.procs path for box {box_id}"
            )));
        }
        return Ok(());
    };
    use std::os::unix::process::CommandExt;
    unsafe {
        cmd.pre_exec(
            move || match cgroup::add_self_to_cgroup_raw(&cgroup_procs) {
                Ok(()) => Ok(()),
                Err(errno) if require_cgroup => Err(std::io::Error::from_raw_os_error(errno)),
                Err(_) => Ok(()),
            },
        );
    }
    Ok(())
}

impl BwrapSandbox {
    fn preflight_userns(&self) -> BoxliteResult<()> {
        // Preflight: verify bwrap can create user namespaces before proceeding.
        if bwrap::is_available()
            && let Err(diagnostic) = bwrap::can_create_user_namespace()
        {
            // The fix commands and the `SecurityOptions::disabled()` escape hatch
            // need a host shell — operator-only. The tenant gets one sentence.
            tracing::error!(
                "Sandbox preflight failed: bwrap cannot create user namespaces.\n{}\n\
                 To skip the sandbox (development only): SecurityOptions::disabled()",
                diagnostic.operator()
            );
            return Err(BoxliteError::Config(diagnostic.into_client()));
        }
        Ok(())
    }

    fn handle_cgroup_setup_result(
        box_id: &str,
        result: Result<PathBuf, cgroup::CgroupSetupError>,
        require_cgroup: bool,
    ) -> BoxliteResult<()> {
        match result {
            Ok(path) => {
                tracing::info!(id = %box_id, path = %path.display(), "Cgroup created");
            }
            Err(cgroup::CgroupSetupError::ReplaceFailed(detail)) => {
                let diagnostic = crate::util::HostDiagnostic::new(
                    "Failed to prepare box cgroup: previous box environment could not be reset",
                    format!("box_id={box_id}: {detail}"),
                );
                tracing::error!(id = %box_id, error = %detail, "{}", diagnostic.operator());
                return Err(BoxliteError::Engine(diagnostic.into_client()));
            }
            Err(cgroup::CgroupSetupError::Unavailable(e)) if require_cgroup => {
                tracing::error!(
                    id = %box_id,
                    error = %e,
                    "Cgroup setup failed for jailed checkpoint restore"
                );
                return Err(BoxliteError::Engine(format!(
                    "jailed checkpoint restore requires cgroup v2 setup for box {box_id}: {e}"
                )));
            }
            Err(cgroup::CgroupSetupError::Unavailable(e)) => {
                tracing::warn!(id = %box_id, error = %e,
                    "Cgroup setup failed (continuing without cgroup limits)");
            }
        }
        Ok(())
    }

    pub(crate) async fn setup_async(
        &self,
        ctx: &SandboxContext<'_>,
        require_cgroup: bool,
    ) -> BoxliteResult<()> {
        self.preflight_userns()?;
        let cgroup_config = cgroup::CgroupConfig::from(ctx.resource_limits);
        Self::handle_cgroup_setup_result(
            ctx.id,
            cgroup::setup_cgroup_for_sandbox_async(ctx.id, &cgroup_config).await,
            require_cgroup,
        )
    }

    pub(crate) fn wrap_command(&self, ctx: &SandboxContext, cmd: &mut Command) {
        let args: Vec<String> = cmd
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        let shim_plan =
            crate::jailer::shim_cache::plan_bwrap_shim_mounts(Path::new(cmd.get_program()));
        let mut bwrap_cmd = self.build_bwrap_command_with_plan(ctx, &shim_plan);
        // Command::get_envs excludes inherited values. Restore only the plan
        // generated by the host after bubblewrap clears its environment.
        let key = crate::net::gvproxy::link::SHIM_LINK;
        if let Some((_, Some(value))) = cmd.get_envs().find(|(name, _)| *name == key)
            && let Some(launch) = value.to_str()
        {
            bwrap_cmd.setenv(key, launch);
        }

        // Replace the command with bwrap-wrapped version.
        *cmd = bwrap_cmd.build(&shim_plan.executable, &args);
    }

    #[cfg(test)]
    pub(crate) fn build_bwrap_command(
        &self,
        ctx: &SandboxContext,
        cmd: &Command,
    ) -> bwrap::BwrapCommand {
        let shim_plan =
            crate::jailer::shim_cache::plan_bwrap_shim_mounts(Path::new(cmd.get_program()));
        self.build_bwrap_command_with_plan(ctx, &shim_plan)
    }

    fn build_bwrap_command_with_plan(
        &self,
        ctx: &SandboxContext,
        shim_plan: &crate::jailer::shim_cache::BwrapShimMountPlan,
    ) -> bwrap::BwrapCommand {
        let mut bwrap_cmd = bwrap::BwrapCommand::new();

        // =====================================================================
        // Namespace and session isolation
        // =====================================================================
        bwrap_cmd.with_default_namespaces();
        // A detached box (`run -d`) must outlive the launching process: bwrap's
        // --die-with-parent (PR_SET_PDEATHSIG) would otherwise kill the shim/VM
        // the instant the launcher returns, so the box is born Stopped. Only
        // foreground boxes — which should die with their launcher — get it.
        if !ctx.detached {
            bwrap_cmd.with_die_with_parent();
        }
        bwrap_cmd.with_new_session();

        // =====================================================================
        // System directories (read-only)
        // =====================================================================
        let paths: Vec<_> = ctx.writable_paths().chain(ctx.readonly_paths()).collect();
        let resolved_paths: Vec<Option<PathBuf>> =
            paths.iter().map(|pa| pa.path.canonicalize().ok()).collect();
        let extra_destinations: Vec<(&Path, Option<&Path>)> = paths
            .iter()
            .zip(&resolved_paths)
            .map(|(pa, resolved)| (pa.path.as_path(), resolved.as_deref()))
            .chain(
                shim_plan
                    .ro_binds
                    .iter()
                    .map(|(_, dest)| (dest.as_path(), None)),
            )
            .collect();
        bwrap_cmd.with_system_dirs_resolved(&extra_destinations);

        if ctx.network_enabled {
            // DNS resolver config: gvproxy runs in this shim. It forwards the
            // guest's DNS queries to the host resolver, and it re-resolves
            // every `allow_net` hostname at connect time to decide where to
            // dial. Both read these, for the box's whole lifetime. Without
            // them the sandbox has no /etc/resolv.conf, every lookup fails,
            // and allow-listed hosts neither resolve nor connect — the
            // allowlist silently blocks everything whenever the jailer is
            // enabled (#645).
            bwrap_cmd
                .ro_bind_if_exists("/etc/resolv.conf", "/etc/resolv.conf")
                .ro_bind_if_exists("/etc/hosts", "/etc/hosts")
                .ro_bind_if_exists("/etc/nsswitch.conf", "/etc/nsswitch.conf");
        }

        // =====================================================================
        // Devices and special mounts
        // =====================================================================
        bwrap_cmd
            .with_dev()
            .dev_bind_if_exists("/dev/kvm", "/dev/kvm");
        if ctx.network_enabled {
            bwrap_cmd.dev_bind_if_exists("/dev/net/tun", "/dev/net/tun");
        }
        bwrap_cmd.with_proc().tmpfs("/tmp");

        // =====================================================================
        // Bind all pre-computed paths (system dirs + user volumes)
        // =====================================================================
        for pa in bind_mounts_resolved(&paths, &resolved_paths) {
            if pa.writable {
                bwrap_cmd.bind(&pa.path, &pa.path);
                tracing::debug!(path = %pa.path.display(), "bwrap: bind (rw)");
            } else {
                bwrap_cmd.ro_bind(&pa.path, &pa.path);
                tracing::debug!(path = %pa.path.display(), "bwrap: ro-bind");
            }
        }
        for (src, dest) in &shim_plan.ro_binds {
            bwrap_cmd.ro_bind(src, dest);
            tracing::debug!(
                src = %src.display(),
                dest = %dest.display(),
                "bwrap: ro-bind shim runtime"
            );
        }

        // =====================================================================
        // Environment sanitization
        // =====================================================================
        // The statically-linked shim dlopen's libkrunfw via LD_LIBRARY_PATH (its
        // `$ORIGIN` rpath is ineffective), and `--clearenv` wipes it — without
        // this the VM fails to start ("Couldn't find or load libkrunfw.so.5",
        // libkrun status=-2). The staged shim and libkrunfw share a read-only
        // binding at `<home>/shims/<digest>`. When falling back to a symlinked
        // `runtime/` layout, resolved targets are mounted into a synthetic
        // read-only `/run/boxlite-shim` directory so symlinks do not dangle.
        bwrap_cmd
            .with_clearenv()
            .setenv("PATH", "/usr/bin:/bin:/usr/sbin:/sbin")
            .setenv("HOME", "/root")
            .setenv("LD_LIBRARY_PATH", shim_plan.ld_library_path.as_str());

        // Preserve debugging environment variables
        if let Ok(rust_log) = std::env::var("RUST_LOG") {
            bwrap_cmd.setenv("RUST_LOG", rust_log);
        }
        if let Ok(rust_backtrace) = std::env::var("RUST_BACKTRACE") {
            bwrap_cmd.setenv("RUST_BACKTRACE", rust_backtrace);
        }
        apply_thp_env(&mut bwrap_cmd, std::env::var_os("KRUN_USE_THP").as_deref());
        bwrap::apply_vmm_thp_env(
            &mut bwrap_cmd,
            std::env::var_os("BOXLITE_VMM_USE_THP").as_deref(),
        );
        apply_shim_timing_env(
            &mut bwrap_cmd,
            std::env::var_os("BOXLITE_SHIM_TIMING").as_deref(),
        );

        bwrap_cmd.chdir("/");
        bwrap_cmd
    }
}

fn paths_overlap(a: &Path, b: &Path) -> bool {
    a.starts_with(b) || b.starts_with(a)
}

/// Collapse redundant plain mounts per mode, emitting all writable mounts before
/// all read-only mounts so read-only mounts always take precedence.
#[cfg_attr(not(test), allow(dead_code))]
fn bind_mounts<'a>(ctx: &'a SandboxContext<'_>) -> Vec<&'a PathAccess> {
    let paths: Vec<_> = ctx.writable_paths().chain(ctx.readonly_paths()).collect();
    let resolved: Vec<_> = paths.iter().map(|pa| pa.path.canonicalize().ok()).collect();
    bind_mounts_resolved(&paths, &resolved)
}

fn bind_mounts_resolved<'a>(
    paths: &[&'a PathAccess],
    resolved: &[Option<PathBuf>],
) -> Vec<&'a PathAccess> {
    let plain = |i: usize| resolved[i].as_deref() == Some(paths[i].path.as_path());

    // Keep alias-dependent mounts and any transitively overlapping mounts in
    // their existing order so a sorted child cannot precede an opaque parent.
    let mut opaque: Vec<_> = (0..paths.len()).map(|i| !plain(i)).collect();
    while (0..paths.len()).fold(false, |changed, i| {
        let overlaps = |j: usize| {
            paths_overlap(&paths[i].path, &paths[j].path)
                || resolved[j]
                    .as_deref()
                    .is_some_and(|t| paths_overlap(&paths[i].path, t))
        };
        if !opaque[i] && (0..paths.len()).any(|j| opaque[j] && overlaps(j)) {
            opaque[i] = true;
            true
        } else {
            changed
        }
    }) {}

    // The same path mounted both read-write and read-only resolves to the
    // writable grant: per-mount read-only enforcement belongs to the VMM, so
    // a read-only twin must not strip the writable mount's host access.
    let writable_plain: std::collections::HashSet<&Path> = (0..paths.len())
        .filter(|&i| !opaque[i] && paths[i].writable)
        .map(|i| paths[i].path.as_path())
        .collect();

    let mut plain_ro: Vec<_> = (0..paths.len())
        .filter(|&i| {
            !opaque[i] && !paths[i].writable && !writable_plain.contains(paths[i].path.as_path())
        })
        .map(|i| paths[i])
        .collect();
    plain_ro.sort_by_key(|pa| (pa.path.components().count(), &pa.path));

    let mut kept_plain_ro: Vec<&PathAccess> = Vec::new();
    for pa in plain_ro {
        if !kept_plain_ro
            .iter()
            .any(|parent| pa.path.starts_with(&parent.path))
        {
            kept_plain_ro.push(pa);
        }
    }

    let mut plain_rw: Vec<_> = (0..paths.len())
        .filter(|&i| !opaque[i] && paths[i].writable)
        .map(|i| paths[i])
        .collect();
    plain_rw.sort_by_key(|pa| (pa.path.components().count(), &pa.path));

    let mut kept_plain_rw: Vec<&PathAccess> = Vec::new();
    for pa in plain_rw {
        if !kept_plain_rw
            .iter()
            .chain(kept_plain_ro.iter())
            .any(|parent| pa.path.starts_with(&parent.path))
        {
            kept_plain_rw.push(pa);
        }
    }

    let mut ordered = Vec::with_capacity(paths.len());
    ordered.extend(
        opaque
            .iter()
            .zip(paths.iter())
            .filter_map(|(&is_opaque, &pa)| (is_opaque && pa.writable).then_some(pa)),
    );
    ordered.extend(kept_plain_rw);
    ordered.extend(
        opaque
            .iter()
            .zip(paths.iter())
            .filter_map(|(&is_opaque, &pa)| (is_opaque && !pa.writable).then_some(pa)),
    );
    ordered.extend(kept_plain_ro);
    ordered
}

/// Forward `KRUN_USE_THP=1` only when explicitly enabled on the host.
fn apply_thp_env(bwrap_cmd: &mut bwrap::BwrapCommand, krun_use_thp: Option<&std::ffi::OsStr>) {
    if krun_use_thp == Some(std::ffi::OsStr::new("1")) {
        bwrap_cmd.setenv("KRUN_USE_THP", "1");
    }
}

/// Forward `BOXLITE_SHIM_TIMING=1` only when explicitly enabled on the host.
fn apply_shim_timing_env(
    bwrap_cmd: &mut bwrap::BwrapCommand,
    shim_timing: Option<&std::ffi::OsStr>,
) {
    if shim_timing == Some(std::ffi::OsStr::new("1")) {
        bwrap_cmd.setenv("BOXLITE_SHIM_TIMING", "1");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::advanced_options::ResourceLimits;

    /// The shim is statically linked, so libkrun's `dlopen` of `libkrunfw.so.5`
    /// can only be satisfied via `LD_LIBRARY_PATH` inside the `--clearenv`
    /// sandbox — the shim's `$ORIGIN` rpath is absent and the inherited
    /// `LD_LIBRARY_PATH` is wiped by `--clearenv`. Without this the VM fails to
    /// start ("Couldn't find or load libkrunfw.so.5", libkrun status=-2). This
    /// guards the env var the composable `apply()` dropped relative to the
    /// legacy `build_shim_command`.
    #[test]
    fn apply_sets_ld_library_path_to_shim_dir() {
        if !bwrap::is_available() {
            eprintln!("skipping apply_sets_ld_library_path_to_shim_dir: bwrap not available");
            return;
        }

        let limits = Box::leak(Box::new(ResourceLimits::default()));
        let ctx = SandboxContext {
            id: "test-box",
            paths: vec![],
            unix_sockets: Default::default(),
            resource_limits: limits,
            network_enabled: false,
            sandbox_profile: None,
            shim_cache_dir: None,
            detached: false,
        };

        let shim = "/var/lib/boxlite/shims/0123456789abcdef/boxlite-shim";
        let mut cmd = Command::new(shim);
        BwrapSandbox::new().apply(&ctx, &mut cmd);

        let args: Vec<String> = cmd
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();

        let pos = args
            .windows(3)
            .position(|w| w[0] == "--setenv" && w[1] == "LD_LIBRARY_PATH")
            .expect("bwrap must --setenv LD_LIBRARY_PATH so the static shim can dlopen libkrunfw");
        assert_eq!(
            args[pos + 2],
            "/var/lib/boxlite/shims/0123456789abcdef",
            "LD_LIBRARY_PATH must point at the staged shim and firmware directory"
        );
    }

    /// A detached box must outlive the launcher, so it must NOT get bwrap's
    /// `--die-with-parent` (PR_SET_PDEATHSIG kills the shim/VM the instant
    /// `run -d` returns, leaving the box born-Stopped). Foreground boxes keep it
    /// so they die with their launcher.
    #[test]
    fn apply_sets_die_with_parent_only_for_foreground() {
        if !bwrap::is_available() {
            eprintln!(
                "skipping apply_sets_die_with_parent_only_for_foreground: bwrap not available"
            );
            return;
        }

        fn has_die_with_parent(detached: bool) -> bool {
            let limits = Box::leak(Box::new(ResourceLimits::default()));
            let ctx = SandboxContext {
                id: "test-box",
                paths: vec![],
                unix_sockets: Default::default(),
                resource_limits: limits,
                network_enabled: false,
                sandbox_profile: None,
                shim_cache_dir: None,
                detached,
            };
            let mut cmd = Command::new("/var/lib/boxlite/shims/0123456789abcdef/boxlite-shim");
            BwrapSandbox::new().apply(&ctx, &mut cmd);
            cmd.get_args().any(|a| a == "--die-with-parent")
        }

        assert!(
            has_die_with_parent(false),
            "foreground box must get --die-with-parent so it dies with its launcher"
        );
        assert!(
            !has_die_with_parent(true),
            "detached box must not get --die-with-parent or it is killed when run -d returns"
        );
    }

    #[test]
    fn apply_mounts_symlinked_runtime_into_synthetic_shim_dir() {
        use crate::jailer::shim_cache::BWRAP_SANDBOX_SHIM_DIR;
        use std::os::unix::fs::{PermissionsExt, symlink};

        if !bwrap::is_available() {
            eprintln!(
                "skipping apply_mounts_symlinked_runtime_into_synthetic_shim_dir: bwrap not available"
            );
            return;
        }

        let root = tempfile::tempdir().unwrap();
        let target_dir = root.path().join("target/debug");
        let runtime_dir = target_dir.join("runtime");
        let build_out = target_dir.join("build/boxlite-hash/out/runtime");
        std::fs::create_dir_all(&runtime_dir).unwrap();
        std::fs::create_dir_all(&build_out).unwrap();

        let real_shim = target_dir.join("boxlite-shim");
        std::fs::write(
            &real_shim,
            "#!/bin/sh\nif [ \"$#\" -gt 0 ]; then\n  cat \"$1\"\nelse\n  printf '%s:' \"$LD_LIBRARY_PATH\"\n  cat /run/boxlite-shim/libkrunfw.so.5\nfi\n",
        )
        .unwrap();
        std::fs::set_permissions(&real_shim, std::fs::Permissions::from_mode(0o755)).unwrap();

        let real_fw = build_out.join("libkrunfw.so.5.4.0");
        std::fs::write(&real_fw, b"fw-ok").unwrap();
        let sibling = target_dir.join("sibling.txt");
        std::fs::write(&sibling, b"secret").unwrap();

        let runtime_shim = runtime_dir.join("boxlite-shim");
        let runtime_fw = runtime_dir.join("libkrunfw.so.5");
        symlink("../boxlite-shim", &runtime_shim).unwrap();
        symlink(
            "../build/boxlite-hash/out/runtime/libkrunfw.so.5.4.0",
            &runtime_fw,
        )
        .unwrap();

        let canonical_shim = real_shim.canonicalize().unwrap();
        let canonical_fw = real_fw.canonicalize().unwrap();
        let limits = Box::leak(Box::new(ResourceLimits::default()));
        let ctx = SandboxContext {
            id: "test-box",
            paths: vec![
                PathAccess {
                    path: runtime_dir.clone(),
                    writable: false,
                },
                PathAccess {
                    path: canonical_shim.clone(),
                    writable: false,
                },
                PathAccess {
                    path: canonical_fw.clone(),
                    writable: false,
                },
            ],
            unix_sockets: Default::default(),
            resource_limits: limits,
            network_enabled: false,
            sandbox_profile: None,
            shim_cache_dir: None,
            detached: true,
        };

        let mut cmd = Command::new(&runtime_shim);
        BwrapSandbox::new().apply(&ctx, &mut cmd);

        let args: Vec<String> = cmd
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        let expected_shim_dest = format!("{BWRAP_SANDBOX_SHIM_DIR}/boxlite-shim");
        let expected_fw_dest = format!("{BWRAP_SANDBOX_SHIM_DIR}/libkrunfw.so.5");
        let expected_ld = format!("{BWRAP_SANDBOX_SHIM_DIR}:{}", runtime_dir.display());
        assert!(args.windows(3).any(|w| {
            w[0] == "--ro-bind"
                && w[1] == canonical_shim.to_string_lossy()
                && w[2] == expected_shim_dest
        }));
        assert!(args.windows(3).any(|w| {
            w[0] == "--ro-bind"
                && w[1] == canonical_fw.to_string_lossy()
                && w[2] == expected_fw_dest
        }));
        assert!(
            args.windows(3)
                .any(|w| w[0] == "--setenv" && w[1] == "LD_LIBRARY_PATH" && w[2] == expected_ld)
        );
        assert_eq!(
            args.last().map(String::as_str),
            Some(expected_shim_dest.as_str())
        );

        if bwrap::can_create_user_namespace().is_ok() {
            let output = cmd.output().expect("execute bwrap symlinked runtime shim");
            assert!(
                output.status.success(),
                "bwrap execution failed: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            assert_eq!(
                String::from_utf8_lossy(&output.stdout),
                format!("{expected_ld}:fw-ok")
            );

            let mut sibling_cmd = Command::new(&runtime_shim);
            sibling_cmd.arg(&sibling);
            BwrapSandbox::new().apply(&ctx, &mut sibling_cmd);
            let sibling_out = sibling_cmd.output().expect("execute sibling probe");
            assert!(!sibling_out.status.success());
            assert!(sibling_out.stdout.is_empty());
        }
    }

    #[test]
    fn apply_thp_env_forwards_only_explicit_one() {
        use std::ffi::OsStr;

        let build_args = |val: Option<&OsStr>| -> Vec<String> {
            let mut bwrap_cmd = bwrap::BwrapCommand::new();
            apply_thp_env(&mut bwrap_cmd, val);
            bwrap_cmd.get_args().to_vec()
        };

        let enabled_args = build_args(Some(OsStr::new("1")));
        assert!(
            enabled_args
                .windows(3)
                .any(|w| w[0] == "--setenv" && w[1] == "KRUN_USE_THP" && w[2] == "1")
        );

        for disabled in [
            None,
            Some(OsStr::new("")),
            Some(OsStr::new("0")),
            Some(OsStr::new("true")),
        ] {
            let args = build_args(disabled);
            assert!(
                !args
                    .windows(2)
                    .any(|w| w[0] == "--setenv" && w[1] == "KRUN_USE_THP"),
                "unexpected KRUN_USE_THP for {disabled:?}"
            );
        }
    }

    #[test]
    fn apply_vmm_thp_env_gates_on_host_thp_status() {
        use std::ffi::OsStr;

        const THP_PATH: &str = "/sys/kernel/mm/transparent_hugepage/enabled";
        let build_args = |val: Option<&OsStr>, host_thp: Option<&str>| -> Vec<String> {
            let mut bwrap_cmd = bwrap::BwrapCommand::new();
            bwrap::apply_vmm_thp_env_with(&mut bwrap_cmd, val, || host_thp.map(str::to_owned));
            bwrap_cmd.get_args().to_vec()
        };
        let has_thp_ro_bind = |args: &[String]| {
            args.windows(3)
                .any(|w| w[0] == "--ro-bind" && w[1] == THP_PATH && w[2] == THP_PATH)
        };

        for active in ["[always] madvise never\n", "always [madvise] never\n"] {
            let args = build_args(Some(OsStr::new("1")), Some(active));
            assert!(
                has_thp_ro_bind(&args),
                "expected --ro-bind {THP_PATH} for host_thp={active:?}"
            );
            assert!(
                args.windows(3)
                    .any(|w| w[0] == "--setenv" && w[1] == "BOXLITE_VMM_USE_THP" && w[2] == "1"),
                "expected BOXLITE_VMM_USE_THP=1 for host_thp={active:?}"
            );
        }

        for inactive in [
            None,
            Some("always madvise [never]\n"),
            Some(""),
            Some("always madvise never\n"),
            Some("[unknown]\n"),
            Some("[always] [never]\n"),
        ] {
            let args = build_args(Some(OsStr::new("1")), inactive);
            assert!(
                !args
                    .windows(2)
                    .any(|w| w[0] == "--setenv" && w[1] == "BOXLITE_VMM_USE_THP"),
                "unexpected BOXLITE_VMM_USE_THP for host_thp={inactive:?}"
            );
            assert!(
                !has_thp_ro_bind(&args),
                "unexpected --ro-bind {THP_PATH} for host_thp={inactive:?}"
            );
        }

        let mut bwrap_cmd = bwrap::BwrapCommand::new();
        bwrap::apply_vmm_thp_env_with(&mut bwrap_cmd, Some(OsStr::new("0")), || {
            panic!("host THP sysfs must not be read when BOXLITE_VMM_USE_THP=0")
        });
        assert!(
            !bwrap_cmd
                .get_args()
                .windows(2)
                .any(|w| w[0] == "--setenv" && w[1] == "BOXLITE_VMM_USE_THP")
        );
        assert!(!has_thp_ro_bind(bwrap_cmd.get_args()));
    }

    #[test]
    fn apply_shim_timing_env_forwards_only_explicit_one() {
        use std::ffi::OsStr;

        let build_args = |val: Option<&OsStr>| -> Vec<String> {
            let mut bwrap_cmd = bwrap::BwrapCommand::new();
            apply_shim_timing_env(&mut bwrap_cmd, val);
            bwrap_cmd.get_args().to_vec()
        };

        let enabled_args = build_args(Some(OsStr::new("1")));
        assert!(
            enabled_args
                .windows(3)
                .any(|w| w[0] == "--setenv" && w[1] == "BOXLITE_SHIM_TIMING" && w[2] == "1")
        );

        for disabled in [
            None,
            Some(OsStr::new("")),
            Some(OsStr::new("0")),
            Some(OsStr::new("true")),
        ] {
            let args = build_args(disabled);
            assert!(
                !args
                    .windows(2)
                    .any(|w| w[0] == "--setenv" && w[1] == "BOXLITE_SHIM_TIMING"),
                "unexpected BOXLITE_SHIM_TIMING for {disabled:?}"
            );
        }
    }

    #[test]
    fn handle_cgroup_setup_result_fails_closed_when_cgroup_required() {
        let err = || {
            Err(cgroup::CgroupSetupError::Unavailable(
                crate::jailer::JailerError::Cgroup("delegation unavailable".into()),
            ))
        };
        BwrapSandbox::handle_cgroup_setup_result("box-cold", err(), false).unwrap();
        let failed = BwrapSandbox::handle_cgroup_setup_result("box-restore", err(), true)
            .expect_err("jailed restore must not degrade when cgroup setup is unavailable");
        assert!(matches!(failed, BoxliteError::Engine(_)));
        assert!(failed.to_string().contains("box-restore"));
    }

    #[test]
    fn apply_cgroup_pre_exec_fails_closed_when_cgroup_required() {
        use std::ffi::CString;

        let mut cold_cmd = Command::new("/bin/true");
        apply_cgroup_pre_exec(None, "box-cold", &mut cold_cmd, false).unwrap();

        let mut restore_cmd = Command::new("/bin/true");
        let err = apply_cgroup_pre_exec(None, "box-restore", &mut restore_cmd, true)
            .expect_err("jailed restore must reject missing cgroup.procs path");
        assert!(matches!(err, BoxliteError::Engine(_)));
        assert!(err.to_string().contains("box-restore"));

        let missing = CString::new("/nonexistent-boxlite-cgroup/cgroup.procs").unwrap();
        let mut cold_missing = Command::new("/bin/true");
        apply_cgroup_pre_exec(Some(missing.clone()), "box-cold", &mut cold_missing, false).unwrap();
        assert!(cold_missing.status().unwrap().success());

        let mut restore_missing = Command::new("/bin/true");
        apply_cgroup_pre_exec(Some(missing), "box-restore", &mut restore_missing, true).unwrap();
        assert!(
            restore_missing.status().is_err(),
            "jailed restore pre_exec must fail when cgroup.procs write fails"
        );
    }
}

#[cfg(test)]
#[path = "tests/bwrap_mounts.rs"]
mod bind_mounts_tests;
