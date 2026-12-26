//! Apply one CPU target under the disk and lifecycle locks.

use super::*;
use crate::jailer::cgroup;
use crate::runtime::cpu_count::CpuCount;
use crate::{BoxOptions, BoxResources};
use tokio::time::timeout;

const CPU_TIMEOUT: Duration = Duration::from_secs(30);

impl BoxImpl {
    pub(crate) fn validate_cpu_resize(
        &self,
        options: &BoxOptions,
        target: CpuCount,
        online: bool,
    ) -> BoxliteResult<()> {
        if target.vcpus() > 64 {
            return Err(BoxliteError::InvalidArgument(
                "cpus exceeds native limit (64)".into(),
            ));
        }
        if online && target.vcpus() > options.native_cpu_ceiling(self.config.engine_kind)? {
            return Err(BoxliteError::InvalidState(
                "CPU target exceeds the online limit. Stop the box before resizing.".into(),
            ));
        }
        if target.is_fractional() && !options.advanced.security.jailer_enabled {
            return Err(BoxliteError::Unsupported(
                "fractional cpus requires the jailer".into(),
            ));
        }
        if online && !options.advanced.permits_aggregate_mounts() {
            return Err(BoxliteError::Unsupported(
                "CPU resize requires a workload without SYS_ADMIN".into(),
            ));
        }
        Ok(())
    }

    pub(crate) async fn apply_cpus_online_locked(
        &self,
        live: &LiveState,
        state: &BoxState,
        target: CpuCount,
        resources: &mut BoxResources,
    ) -> BoxliteResult<()> {
        let boot_options = live
            .boot_config
            .as_ref()
            .map(|cfg| &cfg.options)
            .unwrap_or(&self.config.options);
        self.validate_cpu_resize(boot_options, target, true)?;
        timeout(CPU_TIMEOUT, async {
            let manager = &self.runtime.box_manager;
            let vm = &live.vm;
            let record = vm.checked_record()?;
            if record.start_time.is_none() || state.pid != Some(record.pid) {
                return Err(BoxliteError::InvalidState("stale VM identity".into()));
            }
            let options = &self.config.options;
            let security = &options.advanced.security;
            let current = vm.vcpu_status().await?.target;
            let count = u32::from(target.vcpus());
            let quota = target.cfs_quota_us(security.resource_limits.max_cpu_time);
            let mut guest = live.guest_session.guest().await?;

            // Grant workers before guest online and retire them only after guest offline.
            if count > current {
                vm.set_vcpu_count(count, CPU_TIMEOUT).await?;
            }
            guest
                .cpu_resources(self.container_id(), count, quota)
                .await?;
            if count < current {
                vm.set_vcpu_count(count, CPU_TIMEOUT).await?;
            }
            if security.jailer_enabled {
                cgroup::set_cpu_max(self.id().as_str(), target, &security.resource_limits)
                    .map_err(|err| {
                        BoxliteError::Engine(format!("host CPU resize failed: {err}"))
                    })?;
            }
            manager.save_cpu_resize(self.id(), record.pid, target)?;
            self.state.write().cpu_allocation = Some(target);
            resources.cpus = Some(target);
            Ok(())
        })
        .await
        .map_err(|_| BoxliteError::Engine("CPU resize timed out".into()))?
    }
}
