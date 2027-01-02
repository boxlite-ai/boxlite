//! LandlockSandbox — native Linux isolation via Landlock LSM (ABI v6+) and cgroup v2.
//!
//! Peer backend to [`BwrapSandbox`](super::BwrapSandbox) with zero cross-dependency.
//! Applies cgroup v2 setup/membership via shared helpers in [`crate::jailer::cgroup`],
//! sanitizes the process environment to a minimal allowlist, drops all Linux
//! capabilities, and enforces a strict Landlock ABI v6 ruleset before `execve`.

use super::{PathAccess, Sandbox, SandboxContext};
use crate::jailer::{cgroup, landlock};
use boxlite_shared::errors::{BoxliteError, BoxliteResult};
use std::ffi::OsStr;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::path::{Path, PathBuf};
use std::process::Command;

/// Native Linux sandbox using Landlock ABI v6+, explicit capability drop, and cgroup v2.
#[derive(Debug)]
pub struct LandlockSandbox;

impl LandlockSandbox {
    pub fn new() -> Self {
        Self
    }

    pub(crate) async fn setup_async(
        &self,
        ctx: &SandboxContext<'_>,
        require_cgroup: bool,
    ) -> BoxliteResult<()> {
        let cgroup_config = cgroup::CgroupConfig::from(ctx.resource_limits);
        cgroup::handle_cgroup_setup_result(
            ctx.id,
            cgroup::setup_cgroup_for_sandbox_async(ctx.id, &cgroup_config).await,
            require_cgroup,
        )
    }

    fn apply_minimal_env(
        cmd: &mut Command,
        ld_library_path: &str,
        forward_krun_thp: bool,
        forward_vmm_thp: bool,
    ) {
        let preserved_keys = [
            "BOXLITE_BOX_ID",
            crate::net::gvproxy::link::SHIM_LINK,
            "TMPDIR",
            "TMP",
            "TEMP",
        ];
        let preserved: Vec<(String, std::ffi::OsString)> = cmd
            .get_envs()
            .filter_map(|(k, v)| {
                let name = k.to_str()?;
                if preserved_keys.contains(&name) {
                    v.map(|val| (name.to_owned(), val.to_os_string()))
                } else {
                    None
                }
            })
            .collect();
        let host_rust_log = std::env::var("RUST_LOG").ok();
        let host_rust_backtrace = std::env::var("RUST_BACKTRACE").ok();
        let host_shim_timing = std::env::var_os("BOXLITE_SHIM_TIMING");

        cmd.env_clear();
        cmd.env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin");
        cmd.env("HOME", "/root");
        if !ld_library_path.is_empty() {
            cmd.env("LD_LIBRARY_PATH", ld_library_path);
        }
        for (k, v) in preserved {
            cmd.env(k, v);
        }
        if let Some(rust_log) = host_rust_log {
            cmd.env("RUST_LOG", rust_log);
        }
        if let Some(rust_backtrace) = host_rust_backtrace {
            cmd.env("RUST_BACKTRACE", rust_backtrace);
        }
        if forward_krun_thp {
            cmd.env("KRUN_USE_THP", "1");
        }
        if forward_vmm_thp {
            cmd.env("BOXLITE_VMM_USE_THP", "1");
        }
        if host_shim_timing.as_deref() == Some(OsStr::new("1")) {
            cmd.env("BOXLITE_SHIM_TIMING", "1");
        }
    }

    fn try_apply_internal(
        &self,
        ctx: &SandboxContext,
        cmd: &mut Command,
        required_rw_paths: &[PathBuf],
        require_cgroup: bool,
    ) -> BoxliteResult<()> {
        if !self.is_available() {
            return Err(BoxliteError::Unsupported(
                landlock::native_landlock_unavailable_reason(),
            ));
        }

        let program = Path::new(cmd.get_program());
        let mut paths = ctx.paths.clone();
        if let Ok(canonical_bin) = program.canonicalize()
            && !paths.iter().any(|p| p.path == canonical_bin)
        {
            paths.push(PathAccess {
                path: canonical_bin,
                writable: false,
            });
        }
        let ld_library_path = crate::jailer::resolve_native_ld_library_path(program, program);

        let (forward_krun_thp, forward_vmm_thp, allow_thp_sysfs) =
            crate::jailer::resolve_host_thp_flags();

        let ruleset_fd = landlock::build_landlock_ruleset_fd_with_context(
            &paths,
            required_rw_paths,
            Some(&ctx.unix_sockets),
            ctx.network_enabled,
            allow_thp_sysfs,
        )
        .map_err(BoxliteError::from)?;

        let ruleset_fd = if ruleset_fd.as_raw_fd() < 3 {
            let duped = unsafe { libc::fcntl(ruleset_fd.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 3) };
            if duped < 0 {
                return Err(BoxliteError::Engine(format!(
                    "failed to duplicate Landlock ruleset fd: {}",
                    std::io::Error::last_os_error()
                )));
            }
            unsafe { OwnedFd::from_raw_fd(duped) }
        } else {
            ruleset_fd
        };

        Self::apply_minimal_env(cmd, &ld_library_path, forward_krun_thp, forward_vmm_thp);
        cgroup::apply_cgroup_pre_exec(
            cgroup::build_cgroup_procs_path(ctx.id),
            ctx.id,
            cmd,
            require_cgroup,
        )?;

        tracing::info!(
            id = %ctx.id,
            fd = ruleset_fd.as_raw_fd(),
            "Native Landlock ruleset created"
        );
        use std::os::unix::process::CommandExt;
        // SAFETY: drop_all_capabilities_raw and restrict_self_raw execute direct
        // inline-assembly syscalls only (zero libc/TLS/GOT/allocation).
        // `ruleset_fd` stays owned by the parent-side closure and drops cleanly
        // with `cmd` (no leak in parent); the child closes its copy inside
        // `restrict_self_raw`.
        unsafe {
            cmd.pre_exec(move || {
                crate::jailer::common::caps::drop_all_capabilities_raw()
                    .map_err(std::io::Error::from_raw_os_error)?;
                landlock::restrict_self_raw(ruleset_fd.as_raw_fd())
                    .map_err(std::io::Error::from_raw_os_error)?;
                Ok(())
            });
        }
        Ok(())
    }
}

impl Default for LandlockSandbox {
    fn default() -> Self {
        Self::new()
    }
}

impl Sandbox for LandlockSandbox {
    fn is_available(&self) -> bool {
        landlock::is_native_landlock_supported()
    }

    fn setup(&self, ctx: &SandboxContext) -> BoxliteResult<()> {
        let cgroup_config = cgroup::CgroupConfig::from(ctx.resource_limits);
        cgroup::handle_cgroup_setup_result(
            ctx.id,
            cgroup::setup_cgroup_for_sandbox(ctx.id, &cgroup_config),
            false,
        )
    }

    fn apply(&self, ctx: &SandboxContext, cmd: &mut Command) {
        if let Err(err) = self.try_apply_internal(ctx, cmd, &[], false) {
            tracing::error!(
                id = %ctx.id,
                error = %err,
                "Failed to apply native Landlock sandbox; failing closed in pre_exec"
            );
            cmd.env_clear();
            use std::os::unix::process::CommandExt;
            // SAFETY: Immediately returns a raw errno without touching libc state.
            unsafe {
                cmd.pre_exec(|| Err(std::io::Error::from_raw_os_error(libc::EIO)));
            }
        }
    }

    fn try_apply(
        &self,
        ctx: &SandboxContext,
        cmd: &mut Command,
        require_cgroup: bool,
    ) -> BoxliteResult<()> {
        self.try_apply_internal(ctx, cmd, &[], require_cgroup)
    }

    fn name(&self) -> &'static str {
        "landlock"
    }

    fn is_native_landlock(&self) -> bool {
        true
    }
}

// ============================================================================
// Tests
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;
    use crate::jailer::sandbox::SandboxContext;
    use crate::runtime::advanced_options::ResourceLimits;

    fn test_ctx() -> SandboxContext<'static> {
        let limits = Box::leak(Box::new(ResourceLimits::default()));
        SandboxContext {
            id: "test",
            paths: vec![],
            unix_sockets: Default::default(),
            resource_limits: limits,
            network_enabled: false,
            sandbox_profile: None,
            shim_cache_dir: None,
            detached: false,
        }
    }

    #[test]
    fn test_landlock_sandbox_name() {
        let sandbox = LandlockSandbox::new();
        assert_eq!(sandbox.name(), "landlock");
        assert!(sandbox.is_native_landlock());
    }

    #[test]
    fn test_landlock_sandbox_apply_preserves_command() {
        // LandlockSandbox should NOT replace the command — only add pre_exec.
        let sandbox = LandlockSandbox::new();
        let ctx = test_ctx();
        let mut cmd = Command::new("/usr/bin/test-binary");
        cmd.arg("--flag");

        sandbox.apply(&ctx, &mut cmd);

        // Binary and args must be unchanged (Landlock only adds pre_exec).
        assert_eq!(cmd.get_program(), "/usr/bin/test-binary");
        let args: Vec<_> = cmd.get_args().collect();
        assert_eq!(args, &["--flag"]);
    }

    #[test]
    fn test_apply_minimal_env_sanitizes_host_and_sets_shim_dir() {
        let mut cmd = Command::new("/var/lib/boxlite/shims/deadbeef/boxlite-shim");
        cmd.env("BOXLITE_BOX_ID", "box-1");
        cmd.env("TMPDIR", "/var/lib/boxlite/boxes/box-1/tmp");
        cmd.env("TMP", "/var/lib/boxlite/boxes/box-1/tmp");
        cmd.env("TEMP", "/var/lib/boxlite/boxes/box-1/tmp");
        cmd.env("SECRET_TOKEN", "should-be-dropped");

        LandlockSandbox::apply_minimal_env(
            &mut cmd,
            "/var/lib/boxlite/shims/deadbeef",
            false,
            false,
        );

        let envs: std::collections::HashMap<_, _> = cmd
            .get_envs()
            .filter_map(|(k, v)| {
                Some((
                    k.to_string_lossy().into_owned(),
                    v?.to_string_lossy().into_owned(),
                ))
            })
            .collect();
        assert_eq!(
            envs.get("PATH").map(String::as_str),
            Some("/usr/bin:/bin:/usr/sbin:/sbin")
        );
        assert_eq!(envs.get("HOME").map(String::as_str), Some("/root"));
        assert_eq!(
            envs.get("LD_LIBRARY_PATH").map(String::as_str),
            Some("/var/lib/boxlite/shims/deadbeef")
        );
        assert_eq!(
            envs.get("TMPDIR").map(String::as_str),
            Some("/var/lib/boxlite/boxes/box-1/tmp")
        );
        assert!(!envs.contains_key("SECRET_TOKEN"));
    }
}
