use std::path::{Path, PathBuf};

/// Resolved Linux seccomp profile selection outcome for `build.rs`.
#[derive(Debug, PartialEq, Eq)]
pub enum SeccompProfileResolution {
    /// Target OS is not Linux, so no Linux seccomp profile is compiled.
    SkipNonLinux { target_os: String },
    /// Exact `resources/seccomp/<TARGET>.json` profile matched.
    Exact(PathBuf),
    /// Canonical `resources/seccomp/x86_64-unknown-linux-<env>.json` profile matched
    /// for an x86_64 LP64 Linux vendor triple.
    Canonical(PathBuf),
}

/// Resolve the seccomp JSON profile path for the Cargo target.
///
/// Resolution order on Linux targets (`target_os == "linux"`):
/// 1. Exact `<seccomp_dir>/<target>.json`.
/// 2. Canonical `<seccomp_dir>/x86_64-unknown-linux-<target_env>.json` only for
///    x86_64 LP64 Linux targets (`target_arch == "x86_64"`, non-empty `target_env`,
///    empty `target_abi`, `target_pointer_width == "64"`).
/// 3. Fail closed with an actionable error instead of compiling an allow-all fallback.
pub fn resolve_seccomp_profile(
    seccomp_dir: &Path,
    target: &str,
    target_os: &str,
    target_arch: &str,
    target_env: &str,
    target_abi: &str,
    target_pointer_width: &str,
) -> Result<SeccompProfileResolution, String> {
    if target_os != "linux" {
        return Ok(SeccompProfileResolution::SkipNonLinux {
            target_os: target_os.to_string(),
        });
    }

    let exact_path = seccomp_dir.join(format!("{target}.json"));
    if exact_path.is_file() {
        return Ok(SeccompProfileResolution::Exact(exact_path));
    }

    let eligible_for_x86_64_canonical = target_arch == "x86_64"
        && !target_env.is_empty()
        && target_abi.is_empty()
        && target_pointer_width == "64";

    if eligible_for_x86_64_canonical {
        let canonical_path = seccomp_dir.join(format!("x86_64-unknown-linux-{target_env}.json"));
        if canonical_path.is_file() {
            return Ok(SeccompProfileResolution::Canonical(canonical_path));
        }
        return Err(format!(
            "No seccomp filter profile found for target '{target}' (checked '{}' and '{}'); \
             refusing to compile an allow-all fallback. \
             To proceed, add a seccomp profile at '{}' (see existing profiles under \
             'src/boxlite/resources/seccomp/'), or build with a supported x86_64 Linux target \
             such as 'x86_64-unknown-linux-gnu' or 'x86_64-unknown-linux-musl'.",
            exact_path.display(),
            canonical_path.display(),
            exact_path.display(),
        ));
    }

    if target_arch == "aarch64" {
        return Err(format!(
            "No seccomp filter profile found for target '{target}' (checked '{}'); \
             refusing to compile an allow-all fallback. \
             Canonical fallback is intentionally disabled for aarch64 vendor triples because \
             the shipped aarch64-unknown-linux-{{gnu,musl}}.json profiles do not yet have full \
             shim syscall parity (missing socketpair and SIGTERM rt_sigaction, which triggers \
             SIGSYS during shim startup). \
             To proceed, add a complete target seccomp profile at '{}' or build with a supported \
             x86_64 LP64 Linux target ('x86_64-unknown-linux-gnu' or 'x86_64-unknown-linux-musl').",
            exact_path.display(),
            exact_path.display(),
        ));
    }

    Err(format!(
        "No seccomp filter profile found for target '{target}' (target_os='{target_os}', \
         target_arch='{target_arch}', target_env='{target_env}', target_abi='{target_abi}', \
         pointer_width='{target_pointer_width}'; checked '{}'); \
         refusing to compile an allow-all fallback. \
         To proceed, add a seccomp profile at '{}' (see existing profiles under \
         'src/boxlite/resources/seccomp/'), or build with a supported x86_64 LP64 Linux target \
         ('x86_64-unknown-linux-gnu' or 'x86_64-unknown-linux-musl').",
        exact_path.display(),
        exact_path.display(),
    ))
}
