//! Warm VM pool manager: spec keying, background replenishment, health probing,
//! LRU/TTL eviction, and parallel shutdown draining.

use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};

use boxlite_shared::errors::{BoxliteError, BoxliteResult};
use chrono::Utc;
use futures::future::{BoxFuture, join_all};
use parking_lot::Mutex;
use tokio::sync::Semaphore;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;

use crate::images::ImageObject;
use crate::litebox::config::{BoxConfig, ContainerRuntimeConfig};
use crate::litebox::{BoxBuilder, WarmVm};
use crate::metrics::RuntimeMetricsStorage;
use crate::runtime::advanced_options::{AdvancedBoxOptions, ContainerCapabilities};
use crate::runtime::carrier::mint_warm_vm_id;
use crate::runtime::constants::vm_defaults::{DEFAULT_CPUS, DEFAULT_MEMORY_MIB};
use crate::runtime::id::BoxID;
use crate::runtime::options::{BoxOptions, NetworkSpec, RootfsSpec};
use crate::runtime::rt_impl::RuntimeImpl;
use crate::runtime::types::ContainerID;
use crate::vmm::VmmKind;

const PING_TIMEOUT: Duration = Duration::from_secs(1);
const MAX_BACKOFF: Duration = Duration::from_secs(60);
const MIN_REAPER_INTERVAL: Duration = Duration::from_millis(100);
const MAX_REAPER_INTERVAL: Duration = Duration::from_secs(30);

// ============================================================================
// SPEC KEY, TEMPLATE, AND CONFIG
// ============================================================================

/// Hardware profile dimensions baked into a Stage 1 warm VM.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct HwProfile {
    pub(crate) cpus: u8,
    pub(crate) memory_mib: u32,
    /// Strictly distinguishes `None` (no resize) from `Some(n)` (explicit size).
    pub(crate) disk_size_gb: Option<u64>,
}

/// Canonical, hashable representation of `NetworkSpec` for pool keying.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) enum CanonicalNetworkSpec {
    Disabled,
    Enabled(Vec<String>),
}

impl CanonicalNetworkSpec {
    pub(crate) fn from_network_spec(spec: &NetworkSpec) -> Self {
        match spec {
            NetworkSpec::Disabled => Self::Disabled,
            NetworkSpec::Enabled { allow_net } => {
                let mut entries: Vec<String> = allow_net
                    .iter()
                    .map(|entry| entry.trim().to_string())
                    .collect();
                entries.sort();
                entries.dedup();
                Self::Enabled(entries)
            }
        }
    }
}

/// Canonical, hashable representation of `ContainerCapabilities`.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct CanonicalCapabilities {
    pub(crate) add: Vec<String>,
    pub(crate) drop: Vec<String>,
}

impl CanonicalCapabilities {
    pub(crate) fn from_container_capabilities(caps: &ContainerCapabilities) -> Self {
        let canonicalize = |items: &[String]| {
            let mut normalized: Vec<String> = items
                .iter()
                .map(|cap| canonical_capability_name(cap))
                .collect();
            normalized.sort();
            normalized.dedup();
            normalized
        };

        Self {
            add: canonicalize(&caps.add),
            drop: canonicalize(&caps.drop),
        }
    }
}

/// Uppercase a Linux capability name and strip any optional `CAP_` prefix.
fn canonical_capability_name(capability: &str) -> String {
    let normalized = capability.trim().to_ascii_uppercase();
    normalized
        .strip_prefix("CAP_")
        .unwrap_or(&normalized)
        .to_string()
}

/// Pin `image_ref` to `digest`, replacing any existing tag or digest while
/// preserving unqualified repository names for configured search registries.
pub(crate) fn pinned_ref(image_ref: &str, digest: &str) -> String {
    let name = image_ref
        .split_once('@')
        .map_or(image_ref, |(name, _)| name);
    let name = match name.rsplit_once(':') {
        Some((repository, tag)) if !tag.contains('/') => repository,
        _ => name,
    };
    format!("{name}@{digest}")
}

/// Pool lookup key matching every Stage 1 immutable VM/image dimension.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct WarmVmSpecKey {
    pub(crate) base_disk_digest: String,
    pub(crate) manifest_digest: String,
    pub(crate) hw_profile: HwProfile,
    pub(crate) inbound_network: CanonicalNetworkSpec,
    pub(crate) engine: VmmKind,
    pub(crate) privileged: bool,
    pub(crate) capabilities: Option<CanonicalCapabilities>,
}

impl WarmVmSpecKey {
    /// Build a canonical spec key from `BoxOptions`, a locally cached
    /// `ImageObject`, and the effective `disk_size_gb`.
    pub(crate) fn from_options(
        options: &BoxOptions,
        image: &ImageObject,
        effective_disk_size_gb: Option<u64>,
    ) -> BoxliteResult<Self> {
        let cpus = match options.cpu_count()? {
            None => DEFAULT_CPUS,
            Some(cpu) if cpu.is_fractional() => {
                return Err(BoxliteError::InvalidArgument(
                    "fractional cpus are not supported by warm pool".into(),
                ));
            }
            Some(cpu) => cpu.vcpus(),
        };

        Ok(Self {
            base_disk_digest: image.compute_image_digest(),
            manifest_digest: image.manifest_digest().to_string(),
            hw_profile: HwProfile {
                cpus,
                memory_mib: options.memory_mib.unwrap_or(DEFAULT_MEMORY_MIB),
                disk_size_gb: effective_disk_size_gb,
            },
            inbound_network: CanonicalNetworkSpec::from_network_spec(&options.inbound_network),
            engine: options.advanced.engine.unwrap_or_default(),
            privileged: options.advanced.privileged,
            capabilities: options
                .advanced
                .capabilities()
                .map(CanonicalCapabilities::from_container_capabilities),
        })
    }
}

/// Parameters required to background-warm a Stage 1 VM for a `WarmVmSpecKey`.
#[derive(Clone, Debug)]
pub(crate) struct WarmVmTemplate {
    pub(crate) pinned_image_ref: String,
    pub(crate) hw_profile: HwProfile,
    pub(crate) inbound_network: NetworkSpec,
    pub(crate) engine: VmmKind,
    pub(crate) privileged: bool,
    pub(crate) capabilities: Option<ContainerCapabilities>,
}

impl WarmVmTemplate {
    pub(crate) fn from_options(
        image_ref: &str,
        manifest_digest: &str,
        options: &BoxOptions,
        key: &WarmVmSpecKey,
    ) -> Self {
        Self {
            pinned_image_ref: pinned_ref(image_ref, manifest_digest),
            hw_profile: key.hw_profile,
            inbound_network: options.inbound_network.clone(),
            engine: key.engine,
            privileged: key.privileged,
            capabilities: options.advanced.capabilities().cloned(),
        }
    }

    /// Construct a Stage 1 `BoxConfig` for background warming.
    pub(crate) fn to_stage1_box_config(
        &self,
        vm_id: BoxID,
        home_dir: PathBuf,
    ) -> BoxliteResult<BoxConfig> {
        let mut advanced = AdvancedBoxOptions::default();
        // Only populate `advanced.engine` for non-default engines; leaving it
        // `None` for the default engine avoids tripping the experimental
        // `NativeVmm` gate in `validate_persisted_options` while `engine_kind`
        // still records the effective engine.
        advanced.engine = (self.engine != VmmKind::default()).then_some(self.engine);
        advanced.privileged = self.privileged;
        if let Some(caps) = &self.capabilities {
            advanced.set_capabilities(Some(caps.clone()))?;
        }

        let options = BoxOptions {
            cpus: Some(f64::from(self.hw_profile.cpus)),
            memory_mib: Some(self.hw_profile.memory_mib),
            disk_size_gb: self.hw_profile.disk_size_gb,
            rootfs: RootfsSpec::Image(self.pinned_image_ref.clone()),
            network: NetworkSpec::default(),
            inbound_network: self.inbound_network.clone(),
            advanced,
            ..BoxOptions::default()
        };

        Ok(BoxConfig {
            id: vm_id,
            name: None,
            created_at: Utc::now(),
            container: ContainerRuntimeConfig {
                id: ContainerID::new(),
            },
            options,
            engine_kind: self.engine,
            box_home: home_dir,
        })
    }
}

/// Internal configuration for `WarmPoolManager`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct WarmPoolConfig {
    pub(crate) target_size: usize,
    pub(crate) max_total_size: usize,
    pub(crate) idle_ttl: Duration,
    pub(crate) max_concurrent_warms: usize,
}

impl Default for WarmPoolConfig {
    fn default() -> Self {
        Self {
            target_size: 1,
            max_total_size: 4,
            idle_ttl: Duration::from_secs(300),
            max_concurrent_warms: 2,
        }
    }
}

impl WarmPoolConfig {
    pub(crate) fn validate(&self) -> BoxliteResult<()> {
        if self.target_size == 0 {
            return Err(BoxliteError::InvalidArgument(
                "warm_pool.target_size must be greater than 0".into(),
            ));
        }
        if self.max_total_size == 0 {
            return Err(BoxliteError::InvalidArgument(
                "warm_pool.max_total_size must be greater than 0".into(),
            ));
        }
        if self.target_size > self.max_total_size {
            return Err(BoxliteError::InvalidArgument(
                "warm_pool.target_size must not exceed warm_pool.max_total_size".into(),
            ));
        }
        if self.max_concurrent_warms == 0 {
            return Err(BoxliteError::InvalidArgument(
                "warm_pool.max_concurrent_warms must be greater than 0".into(),
            ));
        }
        if self.idle_ttl.is_zero() {
            return Err(BoxliteError::InvalidArgument(
                "warm_pool.idle_ttl must be greater than 0".into(),
            ));
        }
        Ok(())
    }
}

// ============================================================================
// WARM VM DRIVER SEAM
// ============================================================================

/// Abstraction over a Stage 1 warm VM carrier for testability without real VMs.
pub(crate) trait WarmVmHandle: Send + 'static {
    fn created_at(&self) -> Instant;
    fn is_alive(&self) -> bool;
    fn destroy(self);
}

impl WarmVmHandle for WarmVm {
    fn created_at(&self) -> Instant {
        self.created_at
    }

    fn is_alive(&self) -> bool {
        WarmVm::is_alive(self)
    }

    fn destroy(self) {
        WarmVm::destroy(self);
    }
}

/// Backend driver for booting and probing warm VMs.
pub(crate) trait WarmVmDriver: Send + Sync + 'static {
    type Vm: WarmVmHandle;

    fn build_stage1(
        &self,
        template: WarmVmTemplate,
        cancel: CancellationToken,
    ) -> BoxFuture<'static, BoxliteResult<Self::Vm>>;

    fn ping<'a>(&'a self, vm: &'a mut Self::Vm) -> BoxFuture<'a, BoxliteResult<()>>;
}

/// Production driver backed by `BoxBuilder::build_stage1` and `GuestInterface::ping`.
#[allow(dead_code, reason = "wired into RuntimeImpl in S3B")]
pub(crate) struct RuntimeWarmVmDriver {
    runtime: Weak<RuntimeImpl>,
}

impl WarmVmDriver for RuntimeWarmVmDriver {
    type Vm = WarmVm;

    fn build_stage1(
        &self,
        template: WarmVmTemplate,
        cancel: CancellationToken,
    ) -> BoxFuture<'static, BoxliteResult<Self::Vm>> {
        let runtime = self.runtime.upgrade();
        Box::pin(async move {
            let runtime = runtime
                .ok_or_else(|| BoxliteError::Stopped("runtime dropped before Stage 1".into()))?;
            runtime.layout.ensure_warm_vms_dir()?;
            let vm_id = mint_warm_vm_id();
            let layout = runtime.layout.warm_vm_layout(vm_id.as_str());
            let config =
                template.to_stage1_box_config(vm_id, runtime.layout.home_dir().to_path_buf())?;
            BoxBuilder::build_stage1(runtime, config, layout, cancel).await
        })
    }

    fn ping<'a>(&'a self, vm: &'a mut Self::Vm) -> BoxFuture<'a, BoxliteResult<()>> {
        Box::pin(async move {
            let mut guest = vm.guest_session.guest().await?;
            guest.ping().await
        })
    }
}

// ============================================================================
// WARM POOL MANAGER STATE MACHINE
// ============================================================================

struct SpecBucket<V> {
    idle: VecDeque<V>,
    in_flight: usize,
    backoff_until: Option<Instant>,
    consecutive_failures: u32,
    last_used: Instant,
    template: WarmVmTemplate,
}

struct PoolState<V> {
    pools: HashMap<WarmVmSpecKey, SpecBucket<V>>,
    total_idle: usize,
    total_in_flight: usize,
    shutting_down: bool,
    reaper_started: bool,
}

impl<V> Default for PoolState<V> {
    fn default() -> Self {
        Self {
            pools: HashMap::new(),
            total_idle: 0,
            total_in_flight: 0,
            shutting_down: false,
            reaper_started: false,
        }
    }
}

/// Manages warm Stage 1 VMs across spec buckets with bounded concurrency,
/// LRU/TTL eviction, health probing, and parallel shutdown draining.
pub(crate) struct WarmPoolManager<D: WarmVmDriver = RuntimeWarmVmDriver> {
    config: WarmPoolConfig,
    state: Mutex<PoolState<D::Vm>>,
    concurrency: Arc<Semaphore>,
    cancel: CancellationToken,
    tasks: TaskTracker,
    drained: AtomicBool,
    #[cfg(test)]
    skip_replenish: AtomicBool,
    metrics: RuntimeMetricsStorage,
    driver: D,
}

impl WarmPoolManager<RuntimeWarmVmDriver> {
    pub(crate) fn new(
        config: WarmPoolConfig,
        runtime: Weak<RuntimeImpl>,
        metrics: RuntimeMetricsStorage,
        shutdown_token: &CancellationToken,
    ) -> BoxliteResult<Arc<Self>> {
        Self::with_driver(
            config,
            metrics,
            shutdown_token,
            RuntimeWarmVmDriver { runtime },
        )
    }
}

impl<D: WarmVmDriver> WarmPoolManager<D> {
    pub(crate) fn with_driver(
        config: WarmPoolConfig,
        metrics: RuntimeMetricsStorage,
        shutdown_token: &CancellationToken,
        driver: D,
    ) -> BoxliteResult<Arc<Self>> {
        config.validate()?;
        let permits = config.max_concurrent_warms;
        Ok(Arc::new(Self {
            config,
            state: Mutex::new(PoolState::default()),
            concurrency: Arc::new(Semaphore::new(permits)),
            cancel: shutdown_token.child_token(),
            tasks: TaskTracker::new(),
            drained: AtomicBool::new(false),
            #[cfg(test)]
            skip_replenish: AtomicBool::new(false),
            metrics,
            driver,
        }))
    }

    /// Record a warm pool hit after the caller has successfully claimed the
    /// carrier (e.g. `carrier.mark_claimed(&box_id)` succeeded).
    pub(crate) fn record_hit(&self) {
        self.metrics.record_warm_pool_hit();
    }

    /// Schedule background Stage 1 replenishment up to `target_size` for `key`.
    ///
    /// Safe to call outside a Tokio runtime (no-op when no runtime is active).
    pub(crate) fn schedule_replenish(
        self: &Arc<Self>,
        key: WarmVmSpecKey,
        template: WarmVmTemplate,
    ) {
        #[cfg(test)]
        if self.skip_replenish.load(Ordering::Acquire) {
            return;
        }
        if tokio::runtime::Handle::try_current().is_err() {
            return;
        }
        self.ensure_reaper_started();

        let (to_spawn, evicted) = {
            let mut state = self.state.lock();
            if state.shutting_down {
                return;
            }

            let now = Instant::now();
            let bucket = state
                .pools
                .entry(key.clone())
                .or_insert_with(|| SpecBucket {
                    idle: VecDeque::new(),
                    in_flight: 0,
                    backoff_until: None,
                    consecutive_failures: 0,
                    last_used: now,
                    template: template.clone(),
                });
            bucket.last_used = now;
            bucket.template = template.clone();

            if bucket.backoff_until.is_some_and(|until| now < until) {
                return;
            }

            let needed = self
                .config
                .target_size
                .saturating_sub(bucket.idle.len() + bucket.in_flight);
            if needed == 0 {
                return;
            }

            let mut to_spawn = 0usize;
            let mut evicted = Vec::new();
            for _ in 0..needed {
                if state.total_idle + state.total_in_flight >= self.config.max_total_size {
                    if let Some(vm) = evict_lru_idle_locked(&mut state, &key) {
                        self.metrics.set_warm_pool_size(state.total_idle as u64);
                        self.metrics.record_warm_pool_evictions(1);
                        evicted.push(vm);
                    } else {
                        break;
                    }
                }
                if state.total_idle + state.total_in_flight >= self.config.max_total_size {
                    break;
                }
                if let Some(bucket) = state.pools.get_mut(&key) {
                    bucket.in_flight += 1;
                    state.total_in_flight += 1;
                    to_spawn += 1;
                }
            }
            (to_spawn, evicted)
        };

        self.spawn_destroy_all(evicted);

        for _ in 0..to_spawn {
            let pool = Arc::clone(self);
            let spec_key = key.clone();
            let warm_template = template.clone();
            self.tasks.spawn(async move {
                pool.run_warm_task(spec_key, warm_template).await;
            });
        }
    }

    /// Pop a healthy warm VM for `key` (FIFO), evicting any expired, dead, or
    /// unresponsive carriers along the way, and trigger replenishment.
    ///
    /// Does not increment `warm_pool_hits`; callers should call [`Self::record_hit`]
    /// only after `mark_claimed` succeeds.
    pub(crate) async fn try_claim(
        self: &Arc<Self>,
        key: &WarmVmSpecKey,
        template: WarmVmTemplate,
    ) -> Option<D::Vm> {
        self.ensure_reaper_started();

        loop {
            let (candidate, stale) = {
                let mut state = self.state.lock();
                if state.shutting_down {
                    return None;
                }

                let now = Instant::now();
                let bucket = state
                    .pools
                    .entry(key.clone())
                    .or_insert_with(|| SpecBucket {
                        idle: VecDeque::new(),
                        in_flight: 0,
                        backoff_until: None,
                        consecutive_failures: 0,
                        last_used: now,
                        template: template.clone(),
                    });
                bucket.last_used = now;
                bucket.template = template.clone();

                let mut stale = Vec::new();
                let mut candidate = None;
                let mut popped = 0usize;
                while let Some(vm) = bucket.idle.pop_front() {
                    popped += 1;
                    if vm.created_at().elapsed() >= self.config.idle_ttl || !vm.is_alive() {
                        stale.push(vm);
                    } else {
                        candidate = Some(vm);
                        break;
                    }
                }
                state.total_idle = state.total_idle.saturating_sub(popped);

                if popped > 0 {
                    self.metrics.set_warm_pool_size(state.total_idle as u64);
                }
                if !stale.is_empty() {
                    self.metrics.record_warm_pool_evictions(stale.len() as u64);
                }

                (candidate, stale)
            };

            self.spawn_destroy_all(stale);

            let Some(mut vm) = candidate else {
                self.metrics.record_warm_pool_miss();
                self.schedule_replenish(key.clone(), template);
                return None;
            };

            let healthy = tokio::time::timeout(PING_TIMEOUT, self.driver.ping(&mut vm))
                .await
                .is_ok_and(|res| res.is_ok());

            if healthy {
                self.schedule_replenish(key.clone(), template);
                return Some(vm);
            }

            self.metrics.record_warm_pool_evictions(1);
            self.spawn_destroy_all(vec![vm]);
        }
    }

    /// Asynchronously drain all idle carriers in parallel and wait up to
    /// `timeout` (or indefinitely when `None`) for background tasks to stop.
    /// Idempotent.
    pub(crate) async fn drain(&self, timeout: impl Into<Option<Duration>>) {
        self.drained.store(true, Ordering::Release);
        let idle_vms = {
            let mut state = self.state.lock();
            state.shutting_down = true;
            drain_idle_locked(&mut state)
        };
        self.cancel.cancel();

        let evicted = idle_vms.len() as u64;
        self.metrics.set_warm_pool_size(0);
        self.metrics.record_warm_pool_evictions(evicted);

        if !idle_vms.is_empty() {
            let tasks = idle_vms
                .into_iter()
                .map(|vm| tokio::task::spawn_blocking(move || vm.destroy()));
            let _ = join_all(tasks).await;
        }

        self.tasks.close();
        if let Some(duration) = timeout.into() {
            let _ = tokio::time::timeout(duration, self.tasks.wait()).await;
        } else {
            self.tasks.wait().await;
        }
    }

    /// Synchronously drain all idle carriers in parallel without depending on
    /// Tokio (safe for `Drop` / `shutdown_sync`). Idempotent.
    pub(crate) fn drain_sync(&self) {
        if self.drained.swap(true, Ordering::AcqRel) {
            return;
        }
        let idle_vms = {
            let mut state = self.state.lock();
            state.shutting_down = true;
            drain_idle_locked(&mut state)
        };
        self.cancel.cancel();

        let evicted = idle_vms.len() as u64;
        self.metrics.set_warm_pool_size(0);
        self.metrics.record_warm_pool_evictions(evicted);

        if !idle_vms.is_empty() {
            std::thread::scope(|scope| {
                for vm in idle_vms {
                    scope.spawn(move || vm.destroy());
                }
            });
        }
    }

    #[cfg(test)]
    pub(crate) fn is_drained(&self) -> bool {
        self.drained.load(Ordering::Acquire)
    }

    #[cfg(test)]
    pub(crate) fn is_shutting_down(&self) -> bool {
        self.state.lock().shutting_down
    }

    #[cfg(test)]
    pub(crate) fn is_cancelled(&self) -> bool {
        self.cancel.is_cancelled()
    }

    #[cfg(test)]
    pub(crate) fn disable_replenish_for_test(&self) {
        self.skip_replenish.store(true, Ordering::Release);
    }

    #[cfg(test)]
    pub(crate) fn insert_idle_for_test(
        &self,
        key: WarmVmSpecKey,
        template: WarmVmTemplate,
        vm: D::Vm,
    ) {
        let mut state = self.state.lock();
        let now = Instant::now();
        let bucket = state.pools.entry(key).or_insert_with(|| SpecBucket {
            idle: VecDeque::new(),
            in_flight: 0,
            backoff_until: None,
            consecutive_failures: 0,
            last_used: now,
            template: template.clone(),
        });
        bucket.last_used = now;
        bucket.template = template;
        bucket.idle.push_back(vm);
        state.total_idle += 1;
        self.metrics.set_warm_pool_size(state.total_idle as u64);
    }

    /// Lazily start the background TTL and health-probe reaper loop.
    fn ensure_reaper_started(self: &Arc<Self>) {
        if tokio::runtime::Handle::try_current().is_err() {
            return;
        }
        {
            let mut state = self.state.lock();
            if state.shutting_down || state.reaper_started {
                return;
            }
            state.reaper_started = true;
        }

        let interval = reaper_interval(self.config.idle_ttl);
        let pool = Arc::clone(self);
        self.tasks.spawn(async move {
            loop {
                tokio::select! {
                    biased;
                    _ = pool.cancel.cancelled() => break,
                    _ = tokio::time::sleep(interval) => {}
                }
                pool.reap_once().await;
            }
        });
    }

    /// Run one TTL/liveness/ping sweep across all idle carriers.
    async fn reap_once(&self) {
        let (expired_or_dead, to_probe) = {
            let mut state = self.state.lock();
            if state.shutting_down {
                return;
            }

            let mut expired_or_dead = Vec::new();
            let mut to_probe = Vec::new();
            let mut popped = 0usize;
            for (key, bucket) in &mut state.pools {
                while let Some(vm) = bucket.idle.pop_front() {
                    popped += 1;
                    if vm.created_at().elapsed() >= self.config.idle_ttl || !vm.is_alive() {
                        expired_or_dead.push(vm);
                    } else {
                        to_probe.push((key.clone(), vm));
                    }
                }
            }
            state.total_idle = state.total_idle.saturating_sub(popped);

            if !expired_or_dead.is_empty() {
                self.metrics
                    .record_warm_pool_evictions(expired_or_dead.len() as u64);
            }
            self.metrics.set_warm_pool_size(state.total_idle as u64);

            (expired_or_dead, to_probe)
        };

        self.destroy_async_parallel(expired_or_dead).await;

        if to_probe.is_empty() {
            return;
        }

        let probe_results = join_all(to_probe.into_iter().map(|(key, mut vm)| async move {
            if self.cancel.is_cancelled() {
                return (key, vm, false);
            }
            let ok = tokio::time::timeout(PING_TIMEOUT, self.driver.ping(&mut vm))
                .await
                .is_ok_and(|res| res.is_ok());
            (key, vm, ok)
        }))
        .await;

        let mut healthy = Vec::new();
        let mut failed = Vec::new();
        for (key, vm, ok) in probe_results {
            if ok {
                healthy.push((key, vm));
            } else {
                failed.push(vm);
            }
        }

        let mut returned_evicted = 0u64;
        if !healthy.is_empty() {
            let mut state = self.state.lock();
            for (key, vm) in healthy {
                let can_admit = !state.shutting_down
                    && state.total_idle < self.config.max_total_size
                    && state
                        .pools
                        .get(&key)
                        .is_some_and(|bucket| bucket.idle.len() < self.config.target_size);
                if can_admit {
                    if let Some(bucket) = state.pools.get_mut(&key) {
                        bucket.idle.push_back(vm);
                        state.total_idle += 1;
                    }
                } else {
                    returned_evicted += 1;
                    failed.push(vm);
                }
            }
            self.metrics.set_warm_pool_size(state.total_idle as u64);
        }

        let total_evicted = failed.len() as u64;
        if total_evicted > 0 {
            // `failed` contains ping failures + any carrier rejected on return
            // (e.g. shutdown raced with ping). All of them were idle before the sweep.
            let _ = returned_evicted;
            self.metrics.record_warm_pool_evictions(total_evicted);
            self.destroy_async_parallel(failed).await;
        }
    }

    async fn run_warm_task(self: Arc<Self>, key: WarmVmSpecKey, template: WarmVmTemplate) {
        let mut in_flight_guard = InFlightGuard {
            pool: Arc::clone(&self),
            key: key.clone(),
            active: true,
        };

        let _permit = tokio::select! {
            biased;
            _ = self.cancel.cancelled() => return,
            permit = Arc::clone(&self.concurrency).acquire_owned() => match permit {
                Ok(permit) => permit,
                Err(_) => return,
            },
        };

        if self.cancel.is_cancelled() {
            return;
        }

        let result = self
            .driver
            .build_stage1(template, self.cancel.child_token())
            .await;

        let overflow_vm = {
            let mut state = self.state.lock();
            in_flight_guard.disarm_locked(&mut state);

            match result {
                Ok(vm) => {
                    let can_admit = !state.shutting_down
                        && !self.cancel.is_cancelled()
                        && state.total_idle < self.config.max_total_size
                        && state
                            .pools
                            .get(&key)
                            .is_some_and(|bucket| bucket.idle.len() < self.config.target_size);

                    if can_admit {
                        if let Some(bucket) = state.pools.get_mut(&key) {
                            bucket.idle.push_back(vm);
                            bucket.consecutive_failures = 0;
                            bucket.backoff_until = None;
                            state.total_idle += 1;
                            self.metrics.set_warm_pool_size(state.total_idle as u64);
                        }
                        None
                    } else {
                        Some(vm)
                    }
                }
                Err(err) => {
                    if !state.shutting_down
                        && !self.cancel.is_cancelled()
                        && let Some(bucket) = state.pools.get_mut(&key)
                    {
                        let backoff = backoff_duration(bucket.consecutive_failures);
                        bucket.consecutive_failures = bucket.consecutive_failures.saturating_add(1);
                        bucket.backoff_until = Some(Instant::now() + backoff);
                        tracing::warn!(
                            error = %err,
                            consecutive_failures = bucket.consecutive_failures,
                            backoff_secs = backoff.as_secs(),
                            "Stage 1 warm VM build failed; applying exponential backoff"
                        );
                    }
                    None
                }
            }
        };

        if let Some(vm) = overflow_vm {
            let _ = tokio::task::spawn_blocking(move || vm.destroy()).await;
        }
    }

    fn spawn_destroy_all(&self, vms: Vec<D::Vm>) {
        if vms.is_empty() {
            return;
        }
        if tokio::runtime::Handle::try_current().is_ok() {
            self.tasks.spawn(async move {
                let tasks = vms
                    .into_iter()
                    .map(|vm| tokio::task::spawn_blocking(move || vm.destroy()));
                let _ = join_all(tasks).await;
            });
        } else {
            for vm in vms {
                vm.destroy();
            }
        }
    }

    async fn destroy_async_parallel(&self, vms: Vec<D::Vm>) {
        if vms.is_empty() {
            return;
        }
        let tasks = vms
            .into_iter()
            .map(|vm| tokio::task::spawn_blocking(move || vm.destroy()));
        let _ = join_all(tasks).await;
    }
}

/// Ensures `in_flight` and `total_in_flight` are decremented even if a warm
/// task is cancelled before completion.
struct InFlightGuard<D: WarmVmDriver> {
    pool: Arc<WarmPoolManager<D>>,
    key: WarmVmSpecKey,
    active: bool,
}

impl<D: WarmVmDriver> InFlightGuard<D> {
    fn disarm_locked(&mut self, state: &mut PoolState<D::Vm>) {
        if !self.active {
            return;
        }
        self.active = false;
        state.total_in_flight = state.total_in_flight.saturating_sub(1);
        if let Some(bucket) = state.pools.get_mut(&self.key) {
            bucket.in_flight = bucket.in_flight.saturating_sub(1);
        }
    }
}

impl<D: WarmVmDriver> Drop for InFlightGuard<D> {
    fn drop(&mut self) {
        if self.active {
            self.active = false;
            let mut state = self.pool.state.lock();
            state.total_in_flight = state.total_in_flight.saturating_sub(1);
            if let Some(bucket) = state.pools.get_mut(&self.key) {
                bucket.in_flight = bucket.in_flight.saturating_sub(1);
            }
        }
    }
}

fn evict_lru_idle_locked<V>(state: &mut PoolState<V>, exclude: &WarmVmSpecKey) -> Option<V> {
    let victim_key = state
        .pools
        .iter()
        .filter(|(k, bucket)| *k != exclude && !bucket.idle.is_empty())
        .min_by_key(|(_, bucket)| bucket.last_used)
        .map(|(k, _)| k.clone())?;

    let vm = state.pools.get_mut(&victim_key)?.idle.pop_front()?;
    state.total_idle = state.total_idle.saturating_sub(1);
    Some(vm)
}

fn drain_idle_locked<V>(state: &mut PoolState<V>) -> Vec<V> {
    let mut all = Vec::with_capacity(state.total_idle);
    for bucket in state.pools.values_mut() {
        all.extend(bucket.idle.drain(..));
    }
    state.total_idle = 0;
    all
}

fn backoff_duration(consecutive_failures: u32) -> Duration {
    let secs = 1u64 << consecutive_failures.min(6);
    Duration::from_secs(secs).min(MAX_BACKOFF)
}

fn reaper_interval(idle_ttl: Duration) -> Duration {
    idle_ttl
        .div_f64(2.0)
        .clamp(MIN_REAPER_INTERVAL, MAX_REAPER_INTERVAL)
}

// ============================================================================
// UNIT TESTS (VM-FREE)
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::Database;
    use crate::images::ImageManager;
    use std::sync::atomic::AtomicUsize;
    use tokio::sync::Notify;

    const DIGEST_A: &str =
        "sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const DIGEST_B: &str =
        "sha256:bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

    #[derive(Debug)]
    struct MockVm {
        id: usize,
        created_at: Instant,
        alive: Arc<AtomicBool>,
        ping_ok: Arc<AtomicBool>,
        ping_delay: Duration,
        destroyed: Arc<AtomicUsize>,
        destroy_delay: Duration,
    }

    impl WarmVmHandle for MockVm {
        fn created_at(&self) -> Instant {
            self.created_at
        }

        fn is_alive(&self) -> bool {
            self.alive.load(Ordering::Relaxed)
        }

        fn destroy(self) {
            if !self.destroy_delay.is_zero() {
                std::thread::sleep(self.destroy_delay);
            }
            self.destroyed.fetch_add(1, Ordering::SeqCst);
        }
    }

    type BuildFn = Arc<
        dyn Fn(
                usize,
                WarmVmTemplate,
                CancellationToken,
            ) -> BoxFuture<'static, BoxliteResult<MockVm>>
            + Send
            + Sync,
    >;

    struct MockDriver {
        next_id: AtomicUsize,
        build_fn: BuildFn,
    }

    impl MockDriver {
        fn new<F>(f: F) -> Self
        where
            F: Fn(
                    usize,
                    WarmVmTemplate,
                    CancellationToken,
                ) -> BoxFuture<'static, BoxliteResult<MockVm>>
                + Send
                + Sync
                + 'static,
        {
            Self {
                next_id: AtomicUsize::new(1),
                build_fn: Arc::new(f),
            }
        }
    }

    impl WarmVmDriver for MockDriver {
        type Vm = MockVm;

        fn build_stage1(
            &self,
            template: WarmVmTemplate,
            cancel: CancellationToken,
        ) -> BoxFuture<'static, BoxliteResult<Self::Vm>> {
            let id = self.next_id.fetch_add(1, Ordering::SeqCst);
            (self.build_fn)(id, template, cancel)
        }

        fn ping<'a>(&'a self, vm: &'a mut Self::Vm) -> BoxFuture<'a, BoxliteResult<()>> {
            let ok = vm.ping_ok.load(Ordering::Relaxed);
            let delay = vm.ping_delay;
            Box::pin(async move {
                if !delay.is_zero() {
                    tokio::time::sleep(delay).await;
                }
                if ok {
                    Ok(())
                } else {
                    Err(BoxliteError::Internal("mock ping failed".into()))
                }
            })
        }
    }

    fn sample_key(tag: &str) -> WarmVmSpecKey {
        WarmVmSpecKey {
            base_disk_digest: format!("disk-{tag}"),
            manifest_digest: format!("manifest-{tag}"),
            hw_profile: HwProfile {
                cpus: DEFAULT_CPUS,
                memory_mib: DEFAULT_MEMORY_MIB,
                disk_size_gb: None,
            },
            inbound_network: CanonicalNetworkSpec::Disabled,
            engine: VmmKind::Libkrun,
            privileged: false,
            capabilities: None,
        }
    }

    fn sample_template(tag: &str) -> WarmVmTemplate {
        WarmVmTemplate {
            pinned_image_ref: format!("alpine@sha256:{tag}"),
            hw_profile: HwProfile {
                cpus: DEFAULT_CPUS,
                memory_mib: DEFAULT_MEMORY_MIB,
                disk_size_gb: None,
            },
            inbound_network: NetworkSpec::Disabled,
            engine: VmmKind::Libkrun,
            privileged: false,
            capabilities: None,
        }
    }

    fn healthy_mock_vm(id: usize, destroyed: Arc<AtomicUsize>) -> MockVm {
        MockVm {
            id,
            created_at: Instant::now(),
            alive: Arc::new(AtomicBool::new(true)),
            ping_ok: Arc::new(AtomicBool::new(true)),
            ping_delay: Duration::ZERO,
            destroyed,
            destroy_delay: Duration::ZERO,
        }
    }

    async fn seeded_image(reference: &str, digest: &str) -> (tempfile::TempDir, ImageObject) {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open(&dir.path().join("test.db")).unwrap();
        let images = ImageManager::new(dir.path().join("images"), db, vec![], None).unwrap();
        images.seed_cached_build_for_test(reference, digest).await;
        let obj = images.get_cached(reference).await.unwrap().unwrap();
        (dir, obj)
    }

    #[tokio::test]
    async fn spec_key_normalization_covers_cpus_disk_caps_network_and_manifest() {
        let (_dir_a, image_a) = seeded_image("quay.io/acme/app:v1", DIGEST_A).await;
        let (_dir_b, image_b) = seeded_image("quay.io/acme/app:v2", DIGEST_B).await;

        // cpus=None vs Some(1.0) produce identical keys.
        let opt_default = BoxOptions::default();
        let opt_one_cpu = BoxOptions {
            cpus: Some(1.0),
            ..BoxOptions::default()
        };
        let key_default = WarmVmSpecKey::from_options(&opt_default, &image_a, None).unwrap();
        let key_one_cpu = WarmVmSpecKey::from_options(&opt_one_cpu, &image_a, None).unwrap();
        assert_eq!(key_default, key_one_cpu);

        // Fractional cpus are rejected.
        let opt_frac = BoxOptions {
            cpus: Some(0.5),
            ..BoxOptions::default()
        };
        assert!(WarmVmSpecKey::from_options(&opt_frac, &image_a, None).is_err());

        // disk_size_gb=None vs Some(10) are distinct.
        let key_disk_10 = WarmVmSpecKey::from_options(&opt_default, &image_a, Some(10)).unwrap();
        assert_ne!(key_default, key_disk_10);

        // capabilities: case, CAP_ prefix, order, and duplicates normalize;
        // None vs Some(empty) stay distinct.
        let mut opt_caps_1 = BoxOptions::default();
        opt_caps_1
            .advanced
            .set_capabilities(Some(ContainerCapabilities {
                add: vec!["net_raw".into(), "CAP_SYS_PTRACE".into(), "NET_RAW".into()],
                drop: vec!["CAP_CHOWN".into(), "chown".into()],
            }))
            .unwrap();
        let mut opt_caps_2 = BoxOptions::default();
        opt_caps_2
            .advanced
            .set_capabilities(Some(ContainerCapabilities {
                add: vec!["sys_ptrace".into(), "CAP_NET_RAW".into()],
                drop: vec!["CHOWN".into()],
            }))
            .unwrap();
        let mut opt_caps_empty = BoxOptions::default();
        opt_caps_empty
            .advanced
            .set_capabilities(Some(ContainerCapabilities::default()))
            .unwrap();

        let key_caps_1 = WarmVmSpecKey::from_options(&opt_caps_1, &image_a, None).unwrap();
        let key_caps_2 = WarmVmSpecKey::from_options(&opt_caps_2, &image_a, None).unwrap();
        let key_caps_empty = WarmVmSpecKey::from_options(&opt_caps_empty, &image_a, None).unwrap();
        assert_eq!(key_caps_1, key_caps_2);
        assert_ne!(key_default, key_caps_empty);

        // inbound_network: order, whitespace, and duplicates normalize.
        let opt_net_1 = BoxOptions {
            inbound_network: NetworkSpec::Enabled {
                allow_net: vec![" b.example ".into(), "a.example".into(), "a.example".into()],
            },
            ..BoxOptions::default()
        };
        let opt_net_2 = BoxOptions {
            inbound_network: NetworkSpec::Enabled {
                allow_net: vec!["a.example".into(), "b.example".into()],
            },
            ..BoxOptions::default()
        };
        assert_eq!(
            WarmVmSpecKey::from_options(&opt_net_1, &image_a, None).unwrap(),
            WarmVmSpecKey::from_options(&opt_net_2, &image_a, None).unwrap()
        );

        // inbound_network Disabled vs Enabled([]) remain distinct.
        let opt_net_disabled = BoxOptions {
            inbound_network: NetworkSpec::Disabled,
            ..BoxOptions::default()
        };
        let opt_net_enabled_empty = BoxOptions {
            inbound_network: NetworkSpec::Enabled { allow_net: vec![] },
            ..BoxOptions::default()
        };
        assert_ne!(
            WarmVmSpecKey::from_options(&opt_net_disabled, &image_a, None).unwrap(),
            WarmVmSpecKey::from_options(&opt_net_enabled_empty, &image_a, None).unwrap()
        );

        // memory_mib, privileged, and engine each isolate buckets.
        let opt_mem_2048 = BoxOptions {
            memory_mib: Some(2048),
            ..BoxOptions::default()
        };
        assert_ne!(
            key_default,
            WarmVmSpecKey::from_options(&opt_mem_2048, &image_a, None).unwrap()
        );

        let mut opt_priv = BoxOptions::default();
        opt_priv.advanced.privileged = true;
        assert_ne!(
            key_default,
            WarmVmSpecKey::from_options(&opt_priv, &image_a, None).unwrap()
        );

        let mut opt_native = BoxOptions::default();
        opt_native.advanced.engine = Some(VmmKind::Native);
        let mut opt_libkrun = BoxOptions::default();
        opt_libkrun.advanced.engine = Some(VmmKind::Libkrun);
        assert_ne!(
            WarmVmSpecKey::from_options(&opt_native, &image_a, None).unwrap(),
            WarmVmSpecKey::from_options(&opt_libkrun, &image_a, None).unwrap()
        );

        // Different manifest_digest never shares a bucket.
        let key_b = WarmVmSpecKey::from_options(&opt_default, &image_b, None).unwrap();
        assert_ne!(key_default, key_b);
    }

    #[test]
    fn config_validation_and_pinned_ref_work() {
        assert!(WarmPoolConfig::default().validate().is_ok());
        assert!(
            WarmPoolConfig {
                target_size: 0,
                ..WarmPoolConfig::default()
            }
            .validate()
            .is_err()
        );
        assert!(
            WarmPoolConfig {
                target_size: 5,
                max_total_size: 4,
                ..WarmPoolConfig::default()
            }
            .validate()
            .is_err()
        );
        assert!(
            WarmPoolConfig {
                max_concurrent_warms: 0,
                ..WarmPoolConfig::default()
            }
            .validate()
            .is_err()
        );
        assert!(
            WarmPoolConfig {
                idle_ttl: Duration::ZERO,
                ..WarmPoolConfig::default()
            }
            .validate()
            .is_err()
        );

        assert_eq!(
            pinned_ref("alpine:3.21", DIGEST_A),
            format!("alpine@{DIGEST_A}")
        );
        assert_eq!(
            pinned_ref("localhost:5000/acme/app:v1", DIGEST_A),
            format!("localhost:5000/acme/app@{DIGEST_A}")
        );
        assert_eq!(
            pinned_ref(&format!("alpine:3.21@{DIGEST_B}"), DIGEST_A),
            format!("alpine@{DIGEST_A}")
        );
    }

    #[tokio::test]
    async fn concurrency_is_capped_at_max_concurrent_warms() {
        let active = Arc::new(AtomicUsize::new(0));
        let max_seen = Arc::new(AtomicUsize::new(0));
        let destroyed = Arc::new(AtomicUsize::new(0));
        let gate = Arc::new(Notify::new());

        let active_c = Arc::clone(&active);
        let max_seen_c = Arc::clone(&max_seen);
        let destroyed_c = Arc::clone(&destroyed);
        let gate_c = Arc::clone(&gate);

        let driver = MockDriver::new(move |id, _tpl, _cancel| {
            let active = Arc::clone(&active_c);
            let max_seen = Arc::clone(&max_seen_c);
            let destroyed = Arc::clone(&destroyed_c);
            let gate = Arc::clone(&gate_c);
            Box::pin(async move {
                let current = active.fetch_add(1, Ordering::SeqCst) + 1;
                max_seen.fetch_max(current, Ordering::SeqCst);
                gate.notified().await;
                active.fetch_sub(1, Ordering::SeqCst);
                Ok(healthy_mock_vm(id, destroyed))
            })
        });

        let metrics = RuntimeMetricsStorage::new();
        let token = CancellationToken::new();
        let pool = WarmPoolManager::with_driver(
            WarmPoolConfig {
                target_size: 4,
                max_total_size: 4,
                idle_ttl: Duration::from_secs(60),
                max_concurrent_warms: 2,
            },
            metrics.clone(),
            &token,
            driver,
        )
        .unwrap();

        pool.schedule_replenish(sample_key("a"), sample_template("a"));

        // Wait until 2 concurrent builds enter the gate.
        tokio::time::timeout(Duration::from_secs(2), async {
            while active.load(Ordering::SeqCst) < 2 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();

        tokio::time::sleep(Duration::from_millis(30)).await;
        assert_eq!(max_seen.load(Ordering::SeqCst), 2);

        // Release all 4 builds.
        for _ in 0..4 {
            gate.notify_one();
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        tokio::time::timeout(Duration::from_secs(2), async {
            while metrics.warm_pool_size.load(Ordering::Relaxed) < 4 {
                gate.notify_waiters();
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();

        assert_eq!(max_seen.load(Ordering::SeqCst), 2);
        pool.drain(Duration::from_secs(2)).await;
        assert_eq!(destroyed.load(Ordering::SeqCst), 4);
    }

    #[tokio::test]
    async fn lru_evicts_oldest_bucket_when_max_total_size_reached() {
        let destroyed = Arc::new(AtomicUsize::new(0));
        let destroyed_c = Arc::clone(&destroyed);
        let driver = MockDriver::new(move |id, _tpl, _cancel| {
            let destroyed = Arc::clone(&destroyed_c);
            Box::pin(async move { Ok(healthy_mock_vm(id, destroyed)) })
        });

        let metrics = RuntimeMetricsStorage::new();
        let token = CancellationToken::new();
        let pool = WarmPoolManager::with_driver(
            WarmPoolConfig {
                target_size: 1,
                max_total_size: 2,
                idle_ttl: Duration::from_secs(60),
                max_concurrent_warms: 2,
            },
            metrics.clone(),
            &token,
            driver,
        )
        .unwrap();

        let key_a = sample_key("a");
        let key_b = sample_key("b");
        let key_c = sample_key("c");

        pool.schedule_replenish(key_a.clone(), sample_template("a"));
        tokio::time::timeout(Duration::from_secs(2), async {
            while metrics.warm_pool_size.load(Ordering::Relaxed) < 1 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();

        tokio::time::sleep(Duration::from_millis(10)).await;
        pool.schedule_replenish(key_b.clone(), sample_template("b"));
        tokio::time::timeout(Duration::from_secs(2), async {
            while metrics.warm_pool_size.load(Ordering::Relaxed) < 2 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();

        // Scheduling key_c must evict key_a (oldest last_used).
        pool.schedule_replenish(key_c.clone(), sample_template("c"));
        tokio::time::timeout(Duration::from_secs(2), async {
            while destroyed.load(Ordering::SeqCst) < 1
                || metrics.warm_pool_size.load(Ordering::Relaxed) < 2
            {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();

        assert_eq!(metrics.warm_pool_evictions.load(Ordering::Relaxed), 1);
        assert_eq!(metrics.warm_pool_size.load(Ordering::Relaxed), 2);
        {
            let state = pool.state.lock();
            assert_eq!(state.pools[&key_a].idle.len(), 0);
            assert_eq!(state.pools[&key_b].idle.len(), 1);
            assert_eq!(state.pools[&key_c].idle.len(), 1);
        }

        pool.drain(Duration::from_secs(2)).await;
    }

    #[tokio::test]
    async fn stage1_failure_applies_exponential_backoff_without_incrementing_boxes_failed() {
        assert_eq!(backoff_duration(0), Duration::from_secs(1));
        assert_eq!(backoff_duration(1), Duration::from_secs(2));
        assert_eq!(backoff_duration(5), Duration::from_secs(32));
        assert_eq!(backoff_duration(6), Duration::from_secs(60));
        assert_eq!(backoff_duration(20), Duration::from_secs(60));

        let attempts = Arc::new(AtomicUsize::new(0));
        let attempts_c = Arc::clone(&attempts);
        let driver = MockDriver::new(move |_id, _tpl, _cancel| {
            let attempts = Arc::clone(&attempts_c);
            Box::pin(async move {
                attempts.fetch_add(1, Ordering::SeqCst);
                Err(BoxliteError::Internal("boom".into()))
            })
        });

        let metrics = RuntimeMetricsStorage::new();
        let token = CancellationToken::new();
        let pool = WarmPoolManager::with_driver(
            WarmPoolConfig {
                target_size: 1,
                max_total_size: 2,
                idle_ttl: Duration::from_secs(60),
                max_concurrent_warms: 1,
            },
            metrics.clone(),
            &token,
            driver,
        )
        .unwrap();

        let key = sample_key("fail");
        let tpl = sample_template("fail");
        pool.schedule_replenish(key.clone(), tpl.clone());

        tokio::time::timeout(Duration::from_secs(2), async {
            while pool.state.lock().pools[&key].consecutive_failures == 0 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();

        assert_eq!(attempts.load(Ordering::SeqCst), 1);
        assert_eq!(metrics.boxes_failed.load(Ordering::Relaxed), 0);

        // Immediately rescheduling during backoff must be suppressed.
        pool.schedule_replenish(key.clone(), tpl);
        tokio::time::sleep(Duration::from_millis(30)).await;
        assert_eq!(attempts.load(Ordering::SeqCst), 1);

        pool.drain(Duration::from_secs(2)).await;
    }

    #[tokio::test]
    async fn ttl_reaper_and_ping_failure_evict_and_claim_skips_unhealthy() {
        let destroyed = Arc::new(AtomicUsize::new(0));
        let destroyed_c = Arc::clone(&destroyed);
        let driver = MockDriver::new(move |id, _tpl, _cancel| {
            let destroyed = Arc::clone(&destroyed_c);
            Box::pin(async move { Ok(healthy_mock_vm(id, destroyed)) })
        });

        let metrics = RuntimeMetricsStorage::new();
        let token = CancellationToken::new();
        let pool = WarmPoolManager::with_driver(
            WarmPoolConfig {
                target_size: 2,
                max_total_size: 4,
                idle_ttl: Duration::from_millis(200),
                max_concurrent_warms: 2,
            },
            metrics.clone(),
            &token,
            driver,
        )
        .unwrap();

        let key = sample_key("health");
        let tpl = sample_template("health");

        // Seed 3 carriers manually: 1 expired, 1 ping-failing, 1 healthy.
        {
            let mut state = pool.state.lock();
            let mut idle = VecDeque::new();
            idle.push_back(MockVm {
                id: 101,
                created_at: Instant::now() - Duration::from_secs(5),
                alive: Arc::new(AtomicBool::new(true)),
                ping_ok: Arc::new(AtomicBool::new(true)),
                ping_delay: Duration::ZERO,
                destroyed: Arc::clone(&destroyed),
                destroy_delay: Duration::ZERO,
            });
            idle.push_back(MockVm {
                id: 102,
                created_at: Instant::now(),
                alive: Arc::new(AtomicBool::new(true)),
                ping_ok: Arc::new(AtomicBool::new(false)),
                ping_delay: Duration::ZERO,
                destroyed: Arc::clone(&destroyed),
                destroy_delay: Duration::ZERO,
            });
            idle.push_back(MockVm {
                id: 103,
                created_at: Instant::now(),
                alive: Arc::new(AtomicBool::new(true)),
                ping_ok: Arc::new(AtomicBool::new(true)),
                ping_delay: Duration::ZERO,
                destroyed: Arc::clone(&destroyed),
                destroy_delay: Duration::ZERO,
            });
            state.pools.insert(
                key.clone(),
                SpecBucket {
                    idle,
                    in_flight: 0,
                    backoff_until: None,
                    consecutive_failures: 0,
                    last_used: Instant::now(),
                    template: tpl.clone(),
                },
            );
            state.total_idle = 3;
            metrics.set_warm_pool_size(3);
        }

        // try_claim evicts #101 (expired) and #102 (ping fail), returns #103.
        let claimed = pool.try_claim(&key, tpl.clone()).await.unwrap();
        assert_eq!(claimed.id, 103);
        // Hits are not incremented until caller invokes record_hit().
        assert_eq!(metrics.warm_pool_hits.load(Ordering::Relaxed), 0);
        pool.record_hit();
        assert_eq!(metrics.warm_pool_hits.load(Ordering::Relaxed), 1);
        assert_eq!(metrics.warm_pool_evictions.load(Ordering::Relaxed), 2);
        claimed.destroy();

        // Wait for background replenish + TTL reaper to expire replenished VMs.
        tokio::time::sleep(Duration::from_millis(450)).await;
        pool.reap_once().await;
        assert_eq!(metrics.warm_pool_size.load(Ordering::Relaxed), 0);

        pool.drain(Duration::from_secs(2)).await;
    }

    #[tokio::test]
    async fn drain_is_idempotent_and_destroys_in_flight_completion_after_shutdown() {
        let destroyed = Arc::new(AtomicUsize::new(0));
        let started = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());

        let destroyed_c = Arc::clone(&destroyed);
        let started_c = Arc::clone(&started);
        let release_c = Arc::clone(&release);

        // Driver ignores cancellation and returns Ok(vm) after drain begins,
        // proving the post-build shutting_down check destroys it outside the lock.
        let driver = MockDriver::new(move |id, _tpl, _cancel| {
            let destroyed = Arc::clone(&destroyed_c);
            let started = Arc::clone(&started_c);
            let release = Arc::clone(&release_c);
            Box::pin(async move {
                started.notify_one();
                release.notified().await;
                Ok(healthy_mock_vm(id, destroyed))
            })
        });

        let metrics = RuntimeMetricsStorage::new();
        let token = CancellationToken::new();
        let pool = WarmPoolManager::with_driver(
            WarmPoolConfig {
                target_size: 1,
                max_total_size: 2,
                idle_ttl: Duration::from_secs(60),
                max_concurrent_warms: 1,
            },
            metrics.clone(),
            &token,
            driver,
        )
        .unwrap();

        pool.schedule_replenish(sample_key("race"), sample_template("race"));
        started.notified().await;

        // Release the in-flight build shortly after drain starts.
        let release_task = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(20)).await;
            release.notify_one();
        });

        pool.drain(Duration::from_secs(2)).await;
        release_task.await.unwrap();

        assert_eq!(metrics.warm_pool_size.load(Ordering::Relaxed), 0);
        assert_eq!(destroyed.load(Ordering::SeqCst), 1);

        // Second drain and drain_sync are no-ops.
        pool.drain(Duration::from_secs(1)).await;
        pool.drain_sync();
        assert_eq!(destroyed.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn drain_sync_works_outside_tokio_in_parallel_and_is_idempotent() {
        let destroyed = Arc::new(AtomicUsize::new(0));
        let driver = MockDriver::new(|id, _tpl, _cancel| {
            let destroyed = Arc::new(AtomicUsize::new(0));
            Box::pin(async move { Ok(healthy_mock_vm(id, destroyed)) })
        });

        let metrics = RuntimeMetricsStorage::new();
        let token = CancellationToken::new();
        let pool = WarmPoolManager::with_driver(
            WarmPoolConfig::default(),
            metrics.clone(),
            &token,
            driver,
        )
        .unwrap();

        let key = sample_key("sync");
        let tpl = sample_template("sync");
        {
            let mut state = pool.state.lock();
            let mut idle = VecDeque::new();
            for id in 1..=3 {
                idle.push_back(MockVm {
                    id,
                    created_at: Instant::now(),
                    alive: Arc::new(AtomicBool::new(true)),
                    ping_ok: Arc::new(AtomicBool::new(true)),
                    ping_delay: Duration::ZERO,
                    destroyed: Arc::clone(&destroyed),
                    destroy_delay: Duration::from_millis(20),
                });
            }
            state.pools.insert(
                key,
                SpecBucket {
                    idle,
                    in_flight: 0,
                    backoff_until: None,
                    consecutive_failures: 0,
                    last_used: Instant::now(),
                    template: tpl,
                },
            );
            state.total_idle = 3;
            metrics.set_warm_pool_size(3);
        }

        // schedule_replenish outside Tokio is a safe no-op.
        pool.schedule_replenish(sample_key("noop"), sample_template("noop"));

        pool.drain_sync();
        assert_eq!(destroyed.load(Ordering::SeqCst), 3);
        assert_eq!(metrics.warm_pool_size.load(Ordering::Relaxed), 0);
        assert_eq!(metrics.warm_pool_evictions.load(Ordering::Relaxed), 3);

        // Idempotent second call.
        pool.drain_sync();
        assert_eq!(destroyed.load(Ordering::SeqCst), 3);
        assert_eq!(metrics.warm_pool_evictions.load(Ordering::Relaxed), 3);
    }

    #[tokio::test]
    async fn stage1_box_config_engine_respects_experimental_gate() {
        use crate::experimental::ExperimentalFeatures;

        let (_dir, image) = seeded_image("quay.io/acme/app:v1", DIGEST_A).await;

        // Default BoxOptions (advanced.engine == None) must produce a Stage 1
        // config that passes default experimental feature and persisted option
        // validation while keeping engine_kind set to the effective engine.
        let default_options = BoxOptions::default();
        assert_eq!(default_options.advanced.engine, None);

        let default_key = WarmVmSpecKey::from_options(&default_options, &image, None).unwrap();
        let default_template = WarmVmTemplate::from_options(
            "quay.io/acme/app:v1",
            image.manifest_digest(),
            &default_options,
            &default_key,
        );
        let default_stage1 = default_template
            .to_stage1_box_config(mint_warm_vm_id(), PathBuf::from("/tmp/warm-default"))
            .unwrap();

        ExperimentalFeatures::default()
            .require_for_options(&default_stage1.options)
            .expect("default Stage 1 options must pass experimental feature check");
        default_stage1
            .options
            .sanitize_persisted()
            .expect("default Stage 1 options must pass persisted option sanitization");
        assert_eq!(default_stage1.engine_kind, VmmKind::default());
        assert_eq!(default_stage1.options.advanced.engine, None);

        // Explicit Some(VmmKind::Native) must preserve advanced.engine == Some(VmmKind::Native)
        // so the experimental NativeVmm gate remains enforced.
        let mut native_options = BoxOptions::default();
        native_options.advanced.engine = Some(VmmKind::Native);

        let native_key = WarmVmSpecKey::from_options(&native_options, &image, None).unwrap();
        let native_template = WarmVmTemplate::from_options(
            "quay.io/acme/app:v1",
            image.manifest_digest(),
            &native_options,
            &native_key,
        );
        let native_stage1 = native_template
            .to_stage1_box_config(mint_warm_vm_id(), PathBuf::from("/tmp/warm-native"))
            .unwrap();

        assert_eq!(native_stage1.engine_kind, VmmKind::Native);
        assert_eq!(native_stage1.options.advanced.engine, Some(VmmKind::Native));
        assert!(
            ExperimentalFeatures::default()
                .require_for_options(&native_stage1.options)
                .is_err()
        );
        ExperimentalFeatures::parse("native-vmm")
            .unwrap()
            .require_for_options(&native_stage1.options)
            .expect("native Stage 1 options must pass when native-vmm is enabled");
        native_stage1
            .options
            .sanitize_persisted()
            .expect("native Stage 1 options must pass persisted option sanitization");
    }
}
