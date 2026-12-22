//! Reconcile one absolute CPU target under the disk and lifecycle locks.

use super::*;
use crate::BoxResources;
use crate::jailer::cgroup;
use crate::portal::interfaces::GuestInterface;
use crate::runtime::cpu_count::{CPU_PERIOD_US, CpuCount};
use crate::vmm::VcpuStatus;
use boxlite_shared::CpuResourcesResponse;
use tokio::time::timeout;

const CPU_TIMEOUT: Duration = Duration::from_secs(30);

fn failure(reason: impl std::fmt::Display) -> BoxliteError {
    BoxliteError::Engine(format!("CPU resize: {reason}"))
}

struct CpuSample {
    grants: VcpuStatus,
    guest: CpuResourcesResponse,
    host_limit: Option<String>,
}

impl CpuSample {
    fn host_needs_update(&self, limit: &str) -> bool {
        self.host_limit.as_ref().is_some_and(|s| s.trim() != limit)
    }

    fn verify(&self, cpus: CpuCount, limit: &str) -> BoxliteResult<()> {
        if self.host_needs_update(limit) {
            return Err(failure(format!("host cpu.max does not match {limit}")));
        }
        let count = u32::from(cpus.vcpus());
        if self.grants.target != count
            || !self.guest.online.iter().copied().eq(0..count)
            || self.guest.cpu_max.trim() != limit
        {
            return Err(failure("unexpected grants, online CPUs or guest cpu.max"));
        }
        Ok(())
    }
}

impl BoxImpl {
    fn cpu_quota(&self, cpus: CpuCount) -> u64 {
        cpus.cfs_quota_us(
            self.config
                .options
                .advanced
                .security
                .resource_limits
                .max_cpu_time,
        )
    }

    fn cpu_limit(&self, cpus: CpuCount) -> String {
        format!("{} {CPU_PERIOD_US}", self.cpu_quota(cpus))
    }

    async fn sample_cpus(
        &self,
        vm: &VmHandle,
        guest: &mut GuestInterface,
    ) -> BoxliteResult<CpuSample> {
        let grants = vm.vcpu_status().await?;
        let guest = guest
            .cpu_resources(self.container_id(), 0, None, None)
            .await
            .map_err(failure)?;
        let options = &self.config.options;
        if !guest
            .present
            .iter()
            .copied()
            .eq(0..u32::from(options.cpu_ceiling()?))
            || guest.online.iter().any(|&cpu| cpu >= grants.target)
        {
            return Err(failure("guest topology does not match the reserved CPUs"));
        }
        let host_limit = if options.advanced.security.jailer_enabled {
            let path = cgroup::cgroup_path(self.id().as_str());
            let pid = vm.checked_record()?.pid.to_string();
            if !std::fs::read_to_string(path.join("cgroup.procs"))?
                .lines()
                .any(|p| p == pid)
            {
                return Err(failure(
                    "shim is outside the box cgroup, check CPU controller delegation",
                ));
            }
            Some(std::fs::read_to_string(path.join("cpu.max"))?)
        } else {
            None
        };
        Ok(CpuSample {
            grants,
            guest,
            host_limit,
        })
    }

    async fn apply_cpus(
        &self,
        vm: &VmHandle,
        guest: &mut GuestInterface,
        sample: &CpuSample,
        cpus: CpuCount,
    ) -> BoxliteResult<()> {
        let target = u32::from(cpus.vcpus());
        let granted = sample.grants.target;
        let id = self.container_id();
        let revision = sample.guest.revision;
        if target > granted {
            vm.set_vcpu_count(target, CPU_TIMEOUT).await?;
        }
        if !sample.guest.online.iter().copied().eq(0..target) {
            let actual = guest
                .cpu_resources(id, revision, Some(target), None)
                .await
                .map_err(failure)?;
            if !actual.online.into_iter().eq(0..target) {
                return Err(failure("guest did not confirm the requested CPUs"));
            }
        }
        if target < granted {
            vm.set_vcpu_count(target, CPU_TIMEOUT).await?;
        }
        let limit = self.cpu_limit(cpus);
        if sample.guest.cpu_max.trim() != limit {
            guest
                .cpu_resources(id, revision, None, Some(self.cpu_quota(cpus)))
                .await
                .map_err(failure)?;
        }
        if sample.host_needs_update(&limit) {
            let security = &self.config.options.advanced.security;
            cgroup::set_cpu_max(self.id().as_str(), cpus, &security.resource_limits)
                .map_err(failure)?;
        }
        let actual = self.sample_cpus(vm, guest).await?;
        actual.verify(cpus, &limit)?;
        if !actual.guest.running {
            return Err(failure("container stopped during resize"));
        }
        Ok(())
    }

    pub(super) async fn check_cpu_boot(
        &self,
        vm: &VmHandle,
        session: &GuestSession,
        cpus: CpuCount,
    ) -> BoxliteResult<bool> {
        timeout(CPU_TIMEOUT, async {
            let sample = self.sample_cpus(vm, &mut session.guest().await?).await?;
            sample.verify(cpus, &self.cpu_limit(cpus))?;
            Ok(sample.guest.running)
        })
        .await
        .map_err(|_| failure("boot verification timed out"))?
    }

    pub(crate) async fn resize_cpus(&self, target: CpuCount) -> BoxliteResult<BoxResources> {
        let options = &self.config.options;
        if target.vcpus() > options.cpu_ceiling()?.min(64) {
            return Err(BoxliteError::InvalidArgument(
                "cpus exceeds max_cpus".into(),
            ));
        }
        if target.is_fractional() && !options.advanced.security.jailer_enabled {
            return Err(BoxliteError::Unsupported(
                "fractional cpus requires the jailer".into(),
            ));
        }
        if !options.advanced.permits_aggregate_mounts() {
            return Err(BoxliteError::Unsupported(
                "CPU resize requires a workload without SYS_ADMIN".into(),
            ));
        }
        if !self.live.initialized() {
            let _guard = self.acquire_operation_lock().await?;
            timeout(
                CPU_TIMEOUT,
                self.live.get_or_try_init(|| async {
                    let state = self
                        .runtime
                        .box_manager
                        .store()
                        .try_load_state(self.id().as_str())?;
                    self.refresh_cached_state(&state)?;
                    if self.shutdown_token.is_cancelled() {
                        return Err(BoxliteError::Stopped("Box handle has been stopped".into()));
                    }
                    let (live, _, _) = self
                        .init_live_state(InitMode::CpuResize, false, None)
                        .await?;
                    Ok(live)
                }),
            )
            .await
            .map_err(|_| failure("reattach timed out"))??;
        }
        let _disk = OwnedLockGuard::new_async(self.disk_locker()?).await;
        let _guard = self.acquire_operation_lock().await?;
        timeout(CPU_TIMEOUT, self.resize_cpus_locked(target))
            .await
            .map_err(|_| failure("timed out, retry the same CPU target"))?
    }

    async fn resize_cpus_locked(&self, target: CpuCount) -> BoxliteResult<BoxResources> {
        // Stop needs the lifecycle lock, so refresh without waiting on the shared connection.
        let manager = &self.runtime.box_manager;
        let state = manager.store().try_load_state(self.id().as_str())?;
        self.refresh_cached_state(&state)?;
        let live = self.existing_live_state_locked().await?;
        let vm = &live.vm;
        let record = vm.checked_record()?;
        if record.start_time.is_none() || state.pid != Some(record.pid) {
            return Err(failure("stale VM identity"));
        }
        let options = &self.config.options;
        let mut resources = BoxResources::from_disk(&self.layout.disk_path(), options, &state)?;
        let requested = target.cores().to_string();
        if let Some(value) = &state.cpu_pending
            && value != &requested
        {
            return Err(failure(format!(
                "retry pending CPU target {value} or restart the box"
            )));
        }
        let mut guest = live.guest_session.guest().await?;
        let sample = self.sample_cpus(vm, &mut guest).await?;
        if !sample.guest.running {
            return Err(failure("container init has not started"));
        }
        if let Some(current) = resources.cpus {
            sample.verify(current, &self.cpu_limit(current))?;
            if current == target {
                return Ok(resources);
            }
        }
        let conflict = options
            .advanced
            .kernel
            .as_ref()
            .and_then(|k| k.command_line.as_deref())
            .is_some_and(|line| {
                line.split_ascii_whitespace().any(|arg| {
                    matches!(
                        arg.trim_matches('"').split('=').next(),
                        Some("maxcpus" | "nr_cpus" | "nosmp")
                    )
                })
            });
        if sample.grants.boot_targets & (1u64 << (target.vcpus() - 1)) == 0 || conflict {
            return Err(BoxliteError::InvalidArgument(
                "cannot boot the requested CPUs with this kernel command line".into(),
            ));
        }
        if sample.guest.revision == 0 {
            return Err(BoxliteError::Unsupported(
                "guest lacks retryable CPU resize".into(),
            ));
        }
        if state.cpu_pending.is_none() {
            manager.save_cpu_resize(
                self.id(),
                record.pid,
                state.cpu_allocation,
                Some(&requested),
            )?;
            self.state.write().cpu_pending = Some(requested);
        }
        self.apply_cpus(vm, &mut guest, &sample, target).await?;
        manager.save_cpu_resize(self.id(), record.pid, Some(target), None)?;
        let mut state = self.state.write();
        state.cpu_allocation = Some(target);
        state.cpu_pending = None;
        resources.cpus = Some(target);
        Ok(resources)
    }
}
