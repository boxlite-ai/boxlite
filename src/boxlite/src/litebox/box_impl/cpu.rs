//! Verify staged CPU resources before publishing a new run.

use super::*;
use crate::jailer::cgroup;
use crate::portal::interfaces::GuestInterface;
use crate::runtime::cpu_count::{CPU_PERIOD_US, CpuCount};

const CPU_TIMEOUT: Duration = Duration::from_secs(30);

fn failure(reason: impl std::fmt::Display) -> BoxliteError {
    BoxliteError::Engine(format!("CPU resize: {reason}"))
}

struct Controls<'a> {
    bx: &'a BoxImpl,
    vm: &'a VmHandle,
    guest: GuestInterface,
}

impl Controls<'_> {
    fn quota(&self, cpus: CpuCount) -> u64 {
        let limits = &self.bx.config.options.advanced.security.resource_limits;
        cpus.cfs_quota_us(limits.max_cpu_time)
    }

    async fn inspect(&mut self) -> BoxliteResult<(u32, boxlite_shared::CpuResourcesResponse)> {
        let status = self.vm.vcpu_status().await?;
        let count = status.target;
        let state = self
            .guest
            .cpu_resources(self.bx.container_id(), None)
            .await
            .map_err(failure)?;
        let capacity = u32::from(self.bx.config.options.cpu_ceiling()?);
        if !state.present.iter().copied().eq(0..capacity)
            || state.online.iter().any(|&cpu| cpu >= count)
        {
            return Err(failure("guest topology does not match the reserved CPUs"));
        }
        Ok((count, state))
    }

    async fn verify(&mut self, cpus: CpuCount) -> BoxliteResult<bool> {
        let (count, state) = self.inspect().await?;
        let quota = format!("{} {CPU_PERIOD_US}", self.quota(cpus));
        if count != u32::from(cpus.vcpus())
            || !state.online.iter().copied().eq(0..count)
            || state.cpu_max.trim() != quota
        {
            return Err(failure("unexpected grants, online CPUs or guest cpu.max"));
        }
        if self.bx.config.options.advanced.security.jailer_enabled {
            let path = cgroup::cgroup_path(self.bx.id().as_str());
            let pid = self.vm.checked_record()?.pid.to_string();
            if !std::fs::read_to_string(path.join("cgroup.procs"))?
                .lines()
                .any(|p| p == pid)
            {
                return Err(failure(
                    "shim is outside the box cgroup, check CPU controller delegation",
                ));
            }
            if std::fs::read_to_string(path.join("cpu.max"))?.trim() != quota {
                return Err(failure(format!("host cpu.max does not match {quota}")));
            }
        }
        Ok(state.running)
    }
}

impl BoxImpl {
    pub(super) async fn check_cpu_boot(
        &self,
        vm: &VmHandle,
        session: &GuestSession,
        cpus: CpuCount,
    ) -> BoxliteResult<bool> {
        // Stop needs the lifecycle lock held by both startup and reconnect.
        tokio::time::timeout(CPU_TIMEOUT, async {
            Controls {
                bx: self,
                vm,
                guest: session.guest().await?,
            }
            .verify(cpus)
            .await
        })
        .await
        .map_err(|_| failure("boot verification timed out"))?
    }
}
