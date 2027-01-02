//! CompositeSandbox — platform sandbox wrapper and generic sandbox chain.
//!
//! On Linux, [`CompositeSandbox::try_platform_new`] wraps a single peer backend
//! selected by `BOXLITE_LINUX_SANDBOX`:
//!
//! - [`BwrapSandbox`](super::BwrapSandbox) (default) — bubblewrap namespaces
//! - [`LandlockSandbox`](super::LandlockSandbox) — native Landlock ABI v6 +
//!   seccomp + explicit capability drop + cgroup v2
//!
//! These two Linux backends are mutually exclusive peers (not chained). Generic
//! callers and unit tests may still pass multiple sandboxes to
//! [`CompositeSandbox::new`].

#[cfg(target_os = "linux")]
use super::{LINUX_SANDBOX_ENV, LinuxSandboxMode, resolve_linux_sandbox_mode};
use super::{Sandbox, SandboxContext};
use boxlite_shared::errors::{BoxliteError, BoxliteResult};
use std::process::Command;

/// Sandbox that chains multiple sandbox implementations.
///
/// Each child's `apply()` is called in order on the same `Command`.
/// The first child typically wraps the command (bwrap replaces it),
/// subsequent children add restrictions (Landlock adds pre_exec hooks).
pub struct CompositeSandbox {
    sandboxes: Vec<Box<dyn Sandbox>>,
    name: &'static str,
    #[cfg(target_os = "linux")]
    mode: Option<LinuxSandboxMode>,
}

impl std::fmt::Debug for CompositeSandbox {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CompositeSandbox")
            .field("name", &self.name)
            .field("count", &self.sandboxes.len())
            .finish()
    }
}

impl CompositeSandbox {
    /// Create a composite sandbox from a list of child sandboxes.
    ///
    /// Children are applied in order — put wrapping sandboxes first,
    /// restriction sandboxes second.
    pub fn new(sandboxes: Vec<Box<dyn Sandbox>>) -> Self {
        let name = sandboxes
            .iter()
            .map(|s| s.name())
            .collect::<Vec<_>>()
            .join("+");
        // Leak the name string — one-time allocation, lives for process lifetime.
        let name: &'static str = Box::leak(name.into_boxed_str());
        Self {
            sandboxes,
            name,
            #[cfg(target_os = "linux")]
            mode: None,
        }
    }
}

impl Sandbox for CompositeSandbox {
    fn is_available(&self) -> bool {
        self.sandboxes.first().is_some_and(|s| s.is_available())
    }

    fn validate_composition(&self) -> BoxliteResult<()> {
        for s in &self.sandboxes {
            s.validate_composition()?;
        }
        #[cfg(target_os = "linux")]
        if self.mode.is_none()
            && self.sandboxes.len() > 1
            && self.sandboxes.iter().any(|s| s.contains_native_landlock())
        {
            return Err(BoxliteError::Config(
                "LandlockSandbox cannot be combined with other sandboxes in CompositeSandbox"
                    .into(),
            ));
        }
        Ok(())
    }

    fn setup(&self, ctx: &SandboxContext) -> BoxliteResult<()> {
        self.validate_composition()?;
        for s in &self.sandboxes {
            s.setup(ctx)?;
        }
        Ok(())
    }

    fn apply(&self, ctx: &SandboxContext, cmd: &mut Command) {
        if let Err(err) = self.validate_composition() {
            tracing::error!(
                sandbox = self.name,
                error = %err,
                "Invalid sandbox composition; failing closed in pre_exec"
            );
            cmd.env_clear();
            use std::os::unix::process::CommandExt;
            // SAFETY: Immediately returns a raw errno without touching libc state.
            unsafe {
                cmd.pre_exec(|| Err(std::io::Error::from_raw_os_error(libc::EIO)));
            }
            return;
        }
        for child in &self.sandboxes {
            if child.is_available() {
                child.apply(ctx, cmd);
            }
        }
    }

    fn try_apply(
        &self,
        ctx: &SandboxContext,
        cmd: &mut Command,
        require_cgroup: bool,
    ) -> BoxliteResult<()> {
        self.validate_composition()?;
        #[cfg(target_os = "linux")]
        if let Some(mode) = self.mode {
            if !self.is_available() {
                return Err(BoxliteError::Unsupported(match mode {
                    LinuxSandboxMode::Bwrap => "bwrap sandbox is not available on this host".into(),
                    LinuxSandboxMode::NativeLandlock => {
                        crate::jailer::landlock::native_landlock_unavailable_reason()
                    }
                }));
            }
            return self.sandboxes[0].try_apply(ctx, cmd, require_cgroup);
        }
        if !require_cgroup {
            for child in &self.sandboxes {
                child.try_apply(ctx, cmd, false)?;
            }
            return Ok(());
        }
        Err(BoxliteError::Unsupported(
            crate::jailer::JAILED_RESTORE_UNSUPPORTED.into(),
        ))
    }

    fn name(&self) -> &'static str {
        self.name
    }

    #[cfg(target_os = "linux")]
    fn is_native_landlock(&self) -> bool {
        self.mode == Some(LinuxSandboxMode::NativeLandlock)
            || (self.mode.is_none()
                && self.sandboxes.len() == 1
                && self.sandboxes[0].is_native_landlock())
    }

    #[cfg(target_os = "linux")]
    fn contains_native_landlock(&self) -> bool {
        self.mode == Some(LinuxSandboxMode::NativeLandlock)
            || (self.mode.is_none() && self.sandboxes.iter().any(|s| s.contains_native_landlock()))
    }
}

// ============================================================================
// Platform-specific constructors
// ============================================================================

#[cfg(target_os = "linux")]
#[derive(Debug)]
struct FailClosedSandbox(String);

#[cfg(target_os = "linux")]
impl Sandbox for FailClosedSandbox {
    fn is_available(&self) -> bool {
        false
    }

    fn validate_composition(&self) -> BoxliteResult<()> {
        Err(BoxliteError::Config(self.0.clone()))
    }

    fn setup(&self, _ctx: &SandboxContext) -> BoxliteResult<()> {
        Err(BoxliteError::Config(self.0.clone()))
    }

    fn apply(&self, _ctx: &SandboxContext, cmd: &mut Command) {
        tracing::error!(
            error = %self.0,
            "Linux platform sandbox initialization failed; failing closed in pre_exec"
        );
        cmd.env_clear();
        use std::os::unix::process::CommandExt;
        // SAFETY: Immediately returns a raw errno without touching libc state.
        unsafe {
            cmd.pre_exec(|| Err(std::io::Error::from_raw_os_error(libc::EIO)));
        }
    }

    fn try_apply(
        &self,
        _ctx: &SandboxContext,
        _cmd: &mut Command,
        _require_cgroup: bool,
    ) -> BoxliteResult<()> {
        Err(BoxliteError::Config(self.0.clone()))
    }

    fn name(&self) -> &'static str {
        "fail-closed"
    }
}

#[cfg(target_os = "linux")]
impl CompositeSandbox {
    /// Construct the Linux platform sandbox selected by `BOXLITE_LINUX_SANDBOX`.
    ///
    /// Fails closed on invalid environment values, explicit `native`/`landlock`
    /// requests on kernels below Landlock ABI v6, or `auto` when neither native
    /// Landlock nor bwrap is available.
    pub fn try_platform_new() -> Result<Self, crate::jailer::JailerError> {
        let mode = resolve_linux_sandbox_mode(
            std::env::var_os(LINUX_SANDBOX_ENV).as_deref(),
            crate::jailer::landlock::is_native_landlock_supported,
            crate::jailer::bwrap::is_available,
            crate::jailer::landlock::native_landlock_unavailable_reason,
        )?;
        Ok(Self::with_linux_mode(mode))
    }

    /// Non-fallible platform constructor kept for public API compatibility.
    ///
    /// Prefer [`try_platform_new`](Self::try_platform_new) in fallible callers so
    /// invalid configuration or unsupported kernels return structured errors.
    /// When initialization fails, this returns a fail-closed sandbox whose
    /// `validate_composition`, `setup`, `try_apply`, and `apply` all fail
    /// without panicking.
    pub fn platform_new() -> Self {
        match Self::try_platform_new() {
            Ok(sandbox) => sandbox,
            Err(err) => {
                let msg = format!("failed to initialize Linux platform sandbox: {err}");
                tracing::error!(error = %msg);
                Self::new(vec![Box::new(FailClosedSandbox(msg))])
            }
        }
    }

    /// Construct a Linux platform sandbox for a specific backend mode without
    /// reading process environment variables (used by tests and `try_platform_new`).
    pub(crate) fn with_linux_mode(mode: LinuxSandboxMode) -> Self {
        let sandbox: Box<dyn Sandbox> = match mode {
            LinuxSandboxMode::Bwrap => Box::new(super::BwrapSandbox::new()),
            LinuxSandboxMode::NativeLandlock => Box::new(super::LandlockSandbox::new()),
        };
        let mut composite = Self::new(vec![sandbox]);
        composite.mode = Some(mode);
        composite
    }

    pub(crate) fn is_bwrap_only(&self) -> bool {
        self.mode == Some(LinuxSandboxMode::Bwrap)
    }

    pub(crate) fn is_native_landlock(&self) -> bool {
        self.mode == Some(LinuxSandboxMode::NativeLandlock)
            || (self.mode.is_none()
                && self.sandboxes.len() == 1
                && self.sandboxes[0].is_native_landlock())
    }

    pub(crate) fn wrap_bwrap_command(&self, ctx: &SandboxContext, cmd: &mut Command) {
        if self.mode != Some(LinuxSandboxMode::Bwrap) || !self.is_available() {
            return;
        }
        super::BwrapSandbox::new().wrap_command(ctx, cmd);
    }

    pub(crate) async fn setup_async(
        &self,
        ctx: &SandboxContext<'_>,
        require_cgroup: bool,
    ) -> BoxliteResult<()> {
        match self.mode {
            Some(LinuxSandboxMode::Bwrap) => {
                super::BwrapSandbox::new()
                    .setup_async(ctx, require_cgroup)
                    .await
            }
            Some(LinuxSandboxMode::NativeLandlock) => {
                super::LandlockSandbox::new()
                    .setup_async(ctx, require_cgroup)
                    .await
            }
            None => {
                if require_cgroup {
                    return Err(BoxliteError::Unsupported(
                        crate::jailer::JAILED_RESTORE_UNSUPPORTED.into(),
                    ));
                }
                self.setup(ctx)
            }
        }
    }
}

// macOS doesn't use CompositeSandbox as PlatformSandbox.
#[cfg(not(target_os = "linux"))]
impl CompositeSandbox {
    /// No-arg constructor for non-Linux platforms (empty composite).
    pub fn platform_new() -> Self {
        Self::new(vec![])
    }
}

// ============================================================================
// Tests
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;
    use crate::jailer::sandbox::{NoopSandbox, SandboxContext};
    use crate::runtime::advanced_options::ResourceLimits;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    fn test_ctx() -> SandboxContext<'static> {
        // Leak a ResourceLimits so we can return a 'static SandboxContext.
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

    /// Mock sandbox that tracks calls.
    #[derive(Debug)]
    struct MockSandbox {
        available: bool,
        setup_called: Arc<AtomicBool>,
        apply_called: Arc<AtomicBool>,
        apply_order: Arc<AtomicUsize>,
        order_counter: Arc<AtomicUsize>,
        sandbox_name: &'static str,
    }

    impl MockSandbox {
        fn new(name: &'static str, available: bool, counter: Arc<AtomicUsize>) -> Self {
            Self {
                available,
                setup_called: Arc::new(AtomicBool::new(false)),
                apply_called: Arc::new(AtomicBool::new(false)),
                apply_order: Arc::new(AtomicUsize::new(0)),
                order_counter: counter,
                sandbox_name: name,
            }
        }
    }

    impl Sandbox for MockSandbox {
        fn is_available(&self) -> bool {
            self.available
        }
        fn setup(&self, _ctx: &SandboxContext) -> BoxliteResult<()> {
            self.setup_called.store(true, Ordering::SeqCst);
            Ok(())
        }
        fn apply(&self, _ctx: &SandboxContext, _cmd: &mut Command) {
            self.apply_called.store(true, Ordering::SeqCst);
            let order = self.order_counter.fetch_add(1, Ordering::SeqCst);
            self.apply_order.store(order, Ordering::SeqCst);
        }
        fn name(&self) -> &'static str {
            self.sandbox_name
        }
    }

    #[test]
    fn test_composite_name_joined() {
        let composite = CompositeSandbox::new(vec![
            Box::new(NoopSandbox::new()),
            Box::new(NoopSandbox::new()),
        ]);
        assert_eq!(composite.name(), "noop+noop");
    }

    #[test]
    fn test_composite_is_available_follows_first() {
        let counter = Arc::new(AtomicUsize::new(0));
        let composite = CompositeSandbox::new(vec![
            Box::new(MockSandbox::new("first", true, counter.clone())),
            Box::new(MockSandbox::new("second", false, counter)),
        ]);
        assert!(composite.is_available());

        let counter2 = Arc::new(AtomicUsize::new(0));
        let composite2 = CompositeSandbox::new(vec![
            Box::new(MockSandbox::new("first", false, counter2.clone())),
            Box::new(MockSandbox::new("second", true, counter2)),
        ]);
        assert!(!composite2.is_available());
    }

    #[test]
    fn test_composite_setup_calls_all() {
        let counter = Arc::new(AtomicUsize::new(0));
        let s1 = MockSandbox::new("a", true, counter.clone());
        let s2 = MockSandbox::new("b", true, counter);
        let s1_setup = s1.setup_called.clone();
        let s2_setup = s2.setup_called.clone();

        let composite = CompositeSandbox::new(vec![Box::new(s1), Box::new(s2)]);
        let ctx = test_ctx();
        composite.setup(&ctx).unwrap();

        assert!(
            s1_setup.load(Ordering::SeqCst),
            "first sandbox setup called"
        );
        assert!(
            s2_setup.load(Ordering::SeqCst),
            "second sandbox setup called"
        );
    }

    #[test]
    fn test_composite_apply_chains_in_order() {
        let counter = Arc::new(AtomicUsize::new(0));
        let s1 = MockSandbox::new("first", true, counter.clone());
        let s2 = MockSandbox::new("second", true, counter);
        let s1_order = s1.apply_order.clone();
        let s2_order = s2.apply_order.clone();

        let composite = CompositeSandbox::new(vec![Box::new(s1), Box::new(s2)]);
        let ctx = test_ctx();
        let mut cmd = Command::new("/bin/echo");
        composite.apply(&ctx, &mut cmd);

        assert_eq!(s1_order.load(Ordering::SeqCst), 0, "first applied first");
        assert_eq!(s2_order.load(Ordering::SeqCst), 1, "second applied second");
    }

    #[test]
    fn test_composite_apply_skips_unavailable() {
        let counter = Arc::new(AtomicUsize::new(0));
        let s1 = MockSandbox::new("available", true, counter.clone());
        let s2 = MockSandbox::new("unavailable", false, counter);
        let s1_applied = s1.apply_called.clone();
        let s2_applied = s2.apply_called.clone();

        let composite = CompositeSandbox::new(vec![Box::new(s1), Box::new(s2)]);
        let ctx = test_ctx();
        let mut cmd = Command::new("/bin/echo");
        composite.apply(&ctx, &mut cmd);

        assert!(
            s1_applied.load(Ordering::SeqCst),
            "available sandbox applied"
        );
        assert!(
            !s2_applied.load(Ordering::SeqCst),
            "unavailable sandbox skipped"
        );
    }

    #[test]
    fn test_composite_empty_sandboxes() {
        let composite = CompositeSandbox::new(vec![]);
        assert!(!composite.is_available());
        assert_eq!(composite.name(), "");

        let ctx = test_ctx();
        composite.setup(&ctx).unwrap();
        let mut cmd = Command::new("/bin/echo");
        composite.apply(&ctx, &mut cmd);
        // Should not panic
    }

    #[test]
    fn test_resolve_linux_sandbox_mode_all_branches() {
        use crate::jailer::sandbox::{LinuxSandboxMode, resolve_linux_sandbox_mode};
        use crate::jailer::{ConfigError, IsolationError, JailerError};
        use std::ffi::OsStr;

        let reason = || "kernel supports Landlock ABI v5; missing Scope (v6)".to_string();

        // Unset/empty default must never probe Landlock or bwrap.
        for val in [None, Some(OsStr::new(""))] {
            let mut landlock_probed = false;
            let mut bwrap_probed = false;
            let mode = resolve_linux_sandbox_mode(
                val,
                || {
                    landlock_probed = true;
                    true
                },
                || {
                    bwrap_probed = true;
                    true
                },
                reason,
            )
            .unwrap();
            assert_eq!(mode, LinuxSandboxMode::Bwrap);
            assert!(!landlock_probed, "default path must not probe Landlock");
            assert!(!bwrap_probed, "default path must not probe bwrap");
        }

        // Explicit "bwrap" never probes Landlock and fails closed when bwrap is unavailable.
        let mut landlock_probed = false;
        assert_eq!(
            resolve_linux_sandbox_mode(
                Some(OsStr::new("bwrap")),
                || {
                    landlock_probed = true;
                    true
                },
                || true,
                reason,
            )
            .unwrap(),
            LinuxSandboxMode::Bwrap
        );
        assert!(!landlock_probed, "explicit bwrap must not probe Landlock");
        let bwrap_err =
            resolve_linux_sandbox_mode(Some(OsStr::new("bwrap")), || true, || false, reason)
                .expect_err("explicit bwrap must fail closed when bubblewrap is unavailable");
        assert!(matches!(
            bwrap_err,
            JailerError::Config(ConfigError::InvalidConfig(_))
        ));

        for explicit in ["native", "landlock"] {
            assert_eq!(
                resolve_linux_sandbox_mode(Some(OsStr::new(explicit)), || true, || false, reason)
                    .unwrap(),
                LinuxSandboxMode::NativeLandlock
            );
            let err =
                resolve_linux_sandbox_mode(Some(OsStr::new(explicit)), || false, || true, reason)
                    .expect_err("explicit native/landlock must fail closed below ABI v6");
            assert!(
                matches!(err, JailerError::Isolation(IsolationError::Landlock(_))),
                "unexpected error for {explicit}: {err:?}"
            );
            assert!(err.to_string().contains("ABI v5"));
        }

        assert_eq!(
            resolve_linux_sandbox_mode(Some(OsStr::new("auto")), || true, || false, reason)
                .unwrap(),
            LinuxSandboxMode::NativeLandlock
        );
        assert_eq!(
            resolve_linux_sandbox_mode(Some(OsStr::new("auto")), || false, || true, reason)
                .unwrap(),
            LinuxSandboxMode::Bwrap
        );
        let auto_err =
            resolve_linux_sandbox_mode(Some(OsStr::new("auto")), || false, || false, reason)
                .expect_err("auto must fail closed when neither Landlock nor bwrap is available");
        assert!(matches!(
            auto_err,
            JailerError::Isolation(IsolationError::Landlock(_))
        ));
        assert!(auto_err.to_string().contains("bwrap is also unavailable"));

        let invalid =
            resolve_linux_sandbox_mode(Some(OsStr::new("invalid-mode")), || true, || true, reason)
                .expect_err("invalid BOXLITE_LINUX_SANDBOX must fail closed");
        assert!(matches!(
            invalid,
            JailerError::Config(ConfigError::InvalidConfig(_))
        ));

        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStrExt;
            let non_utf8 = OsStr::from_bytes(b"\xff\xfe");
            let err = resolve_linux_sandbox_mode(Some(non_utf8), || true, || true, reason)
                .expect_err("non-UTF-8 BOXLITE_LINUX_SANDBOX must fail closed");
            assert!(matches!(
                err,
                JailerError::Config(ConfigError::InvalidConfig(_))
            ));
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn test_composite_with_linux_mode() {
        use crate::jailer::sandbox::LinuxSandboxMode;

        let bwrap = CompositeSandbox::with_linux_mode(LinuxSandboxMode::Bwrap);
        assert!(bwrap.is_bwrap_only());
        assert!(!bwrap.is_native_landlock());
        assert_eq!(bwrap.name(), "bwrap");

        let native = CompositeSandbox::with_linux_mode(LinuxSandboxMode::NativeLandlock);
        assert!(!native.is_bwrap_only());
        assert!(native.is_native_landlock());
        assert_eq!(native.name(), "landlock");

        let wrapped_native = CompositeSandbox::new(vec![Box::new(
            crate::jailer::sandbox::LandlockSandbox::new(),
        )]);
        assert!(wrapped_native.is_native_landlock());

        let mixed = CompositeSandbox::new(vec![
            Box::new(crate::jailer::sandbox::LandlockSandbox::new()),
            Box::new(NoopSandbox::new()),
        ]);
        assert!(
            !mixed.is_native_landlock(),
            "multi-element composite must not collapse to native Landlock fast path"
        );
        let ctx = test_ctx();
        let mut cmd = Command::new("/bin/true");
        let err = mixed
            .try_apply(&ctx, &mut cmd, false)
            .expect_err("multi-element composite containing LandlockSandbox must fail closed");
        assert!(matches!(err, BoxliteError::Config(_)));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn test_fail_closed_sandbox_rejects_without_panicking() {
        let failed = CompositeSandbox::new(vec![Box::new(FailClosedSandbox(
            "invalid backend".to_owned(),
        ))]);
        assert!(!failed.is_available());
        assert!(matches!(
            failed.validate_composition(),
            Err(BoxliteError::Config(ref msg)) if msg.contains("invalid backend")
        ));
        let ctx = test_ctx();
        assert!(matches!(
            failed.setup(&ctx),
            Err(BoxliteError::Config(ref msg)) if msg.contains("invalid backend")
        ));
        let mut cmd = Command::new("/bin/true");
        assert!(matches!(
            failed.try_apply(&ctx, &mut cmd, false),
            Err(BoxliteError::Config(ref msg)) if msg.contains("invalid backend")
        ));
    }
}
