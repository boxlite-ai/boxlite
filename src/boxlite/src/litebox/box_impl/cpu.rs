//! Apply one allocation under lifecycle admission. The persisted marker fences
//! retries if a remote writer might still complete after its caller timed out.

use super::*;
use crate::BoxResources;
use crate::jailer::cgroup;
use crate::portal::interfaces::GuestInterface;
use crate::runtime::cpu_count::{CPU_PERIOD_US, CpuCount};
use rusqlite::{OpenFlags, params};
use tokio::time::{Instant as Deadline, timeout_at};

const CPU_TIMEOUT: Duration = Duration::from_secs(30);

fn failure(reason: impl std::fmt::Display) -> BoxliteError {
    BoxliteError::Engine(format!("CPU resize: {reason}"))
}

struct Controls<'a> {
    bx: &'a BoxImpl,
    vm: &'a VmHandle,
    guest: GuestInterface,
    // Cancellation while awaiting a write leaves its completion unknown.
    writing: bool,
    boot_targets: u64,
}

impl Controls<'_> {
    fn quota(&self, cpus: CpuCount) -> u64 {
        let limits = &self.bx.config.options.advanced.security.resource_limits;
        cpus.cfs_quota_us(limits.max_cpu_time)
    }

    async fn inspect(&mut self) -> BoxliteResult<(u32, boxlite_shared::CpuResourcesResponse)> {
        let status = self.vm.vcpu_status().await?;
        self.boot_targets = status.boot_targets;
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

    async fn grant(&mut self, count: u32, deadline: Deadline) -> BoxliteResult<()> {
        self.writing = true;
        let result = self
            .vm
            .set_vcpu_count(count, deadline.saturating_duration_since(Deadline::now()))
            .await;
        self.writing = matches!(result, Err(VmmError::Io(_) | VmmError::Worker(_)));
        result.map_err(Into::into)
    }

    fn received<T>(&mut self, reply: Result<T, Box<tonic::Status>>) -> BoxliteResult<T> {
        self.writing = reply.as_ref().is_err_and(|s| {
            !matches!(
                s.code(),
                tonic::Code::FailedPrecondition | tonic::Code::InvalidArgument
            )
        });
        reply.map_err(failure)
    }

    // Use fresh observations for both forward work and rollback. In particular,
    // a failed guest operation can have changed a subset of the CPUs.
    async fn apply(&mut self, cpus: CpuCount, deadline: Deadline) -> BoxliteResult<()> {
        let (count, state) = self.inspect().await?;
        if !state.running {
            return Err(failure("container init is not running"));
        }
        let target = u32::from(cpus.vcpus());
        if target > count {
            self.grant(target, deadline).await?;
        }
        if !state.online.iter().copied().eq(0..target) {
            self.writing = true;
            let reply = self.guest.set_online_cpus(cpus.vcpus()).await;
            if !self.received(reply)?.into_iter().eq(0..target) {
                return Err(failure("guest did not confirm the requested CPUs"));
            }
        }
        if target < count {
            self.grant(target, deadline).await?;
        }
        self.writing = true;
        let reply = self
            .guest
            .cpu_resources(self.bx.container_id(), Some(self.quota(cpus)))
            .await;
        self.received(reply)?;
        let security = &self.bx.config.options.advanced.security;
        if security.jailer_enabled {
            cgroup::set_cpu_max(self.bx.id().as_str(), cpus, &security.resource_limits)
                .map_err(failure)?;
        }
        if !self.verify(cpus).await? {
            return Err(failure("container stopped during resize"));
        }
        Ok(())
    }
}

// A separate connection with no busy wait keeps the lifecycle lock independent
// of unrelated database users. Compare the complete row to protect stale runs.
struct Saved {
    json: String,
    state: BoxState,
}

impl BoxImpl {
    fn cpu_connection(&self) -> BoxliteResult<rusqlite::Connection> {
        self.runtime
            .box_manager
            .db()
            .open_separate(OpenFlags::SQLITE_OPEN_READ_WRITE, Duration::ZERO)
            .map_err(|e| BoxliteError::Database(e.to_string()))
    }

    fn saved_cpus(&self) -> BoxliteResult<Saved> {
        let json: String = self
            .cpu_connection()?
            .query_row(
                "SELECT json FROM box_state WHERE id=?1",
                [self.id().as_str()],
                |row| row.get(0),
            )
            .map_err(|e| BoxliteError::Database(e.to_string()))?;
        let state = serde_json::from_str(&json)
            .map_err(|e| BoxliteError::Database(format!("invalid CPU state: {e}")))?;
        self.refresh_cached_state(&state)?;
        Ok(Saved { json, state })
    }

    fn save_cpus(
        &self,
        before: &Saved,
        pending: Option<&str>,
        allocation: Option<CpuCount>,
        deadline: Deadline,
    ) -> BoxliteResult<Saved> {
        if Deadline::now() >= deadline {
            return Err(failure("persistence deadline exceeded"));
        }
        let result = self.cpu_connection()?.execute(
            "UPDATE box_state SET json=json_set(json,'$.cpu_pending',?1,'$.cpu_allocation',?2)
             WHERE id=?3 AND json=?4",
            params![
                pending,
                allocation.map(CpuCount::cores),
                self.id().as_str(),
                before.json
            ],
        );
        // Read independently even after a failed acknowledgement.
        if let Err(error) = result {
            tracing::warn!(%error, "checking CPU write outcome");
        }
        let saved = self.saved_cpus()?;
        if saved.state.status != BoxStatus::Running
            || saved.state.pid != before.state.pid
            || saved.state.started_at != before.state.started_at
        {
            return Err(failure("run changed during persistence"));
        }
        Ok(saved)
    }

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
                writing: false,
                boot_targets: 0,
            }
            .verify(cpus)
            .await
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
            self.existing_live_state().await?;
        }
        let _disk = OwnedLockGuard::new_async(self.disk_locker()?).await;
        let lock = self
            .state
            .read()
            .lock_id
            .ok_or_else(|| failure("missing lifecycle lock"))?;
        let _guard = OwnedLockGuard::new_async(self.runtime.lock_manager.retrieve(lock)?).await;
        let forward = Deadline::now() + CPU_TIMEOUT;
        let end = forward + Duration::from_secs(15);
        let saved = self.saved_cpus()?;
        let live = self.existing_live_state_locked().await?;
        let record = live.vm.checked_record()?;
        if record.start_time.is_none()
            || saved.state.pid != Some(record.pid)
            || saved.state.lock_id != Some(lock)
        {
            return Err(failure("stale VM identity"));
        }
        let resources = BoxResources::from_disk(&self.layout.disk_path(), options, &saved.state)?;
        let old = resources
            .cpus
            .ok_or_else(|| failure("unsettled CPU change, stop and restart the box"))?;
        let mut controls = timeout_at(forward, async {
            let mut controls = Controls {
                bx: self,
                vm: &live.vm,
                guest: live.guest_session.guest().await?,
                writing: false,
                boot_targets: 0,
            };
            if !controls.verify(old).await? {
                return Err(failure("container init has not started"));
            }
            Ok(controls)
        })
        .await
        .map_err(|_| failure("preflight timed out"))??;
        if old == target {
            return Ok(resources);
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
        if controls.boot_targets & (1u64 << (target.vcpus() - 1)) == 0 || conflict {
            return Err(BoxliteError::InvalidArgument(
                "cannot boot the requested CPUs with this kernel command line".into(),
            ));
        }
        let id = uuid::Uuid::new_v4().to_string();
        let previous = saved.state.cpu_allocation;
        let marked = self.save_cpus(&saved, Some(&id), previous, forward)?;
        let owns = |row: &Saved| {
            row.state.cpu_pending.as_deref() == Some(id.as_str())
                && row.state.cpu_allocation == previous
        };
        if !owns(&marked) {
            return Err(failure("could not record pending change"));
        }
        let error = match timeout_at(forward, controls.apply(target, forward)).await {
            Ok(Ok(())) if Deadline::now() < forward => {
                let row = self
                    .save_cpus(&marked, None, Some(target), forward)
                    .map_err(|e| {
                        failure(format!("commit uncertain, inspect box before retry: {e}"))
                    })?;
                if row.state.cpu_pending.is_none() && row.state.cpu_allocation == Some(target) {
                    return Ok(BoxResources {
                        cpus: Some(target),
                        ..resources
                    });
                }
                if !owns(&row) {
                    return Err(failure("unexpected CPU commit outcome"));
                }
                failure("CPU allocation was not saved")
            }
            Ok(Err(error)) => error,
            _ => failure("timed out"),
        };
        let uncertain = || {
            failure(format!(
                "{error}, CPU state uncertain, stop and restart the box"
            ))
        };
        if controls.writing {
            return Err(uncertain());
        }
        let row = self.saved_cpus().map_err(|_| uncertain())?;
        if row.state.status != BoxStatus::Running
            || row.state.pid != saved.state.pid
            || !owns(&row)
            || !matches!(timeout_at(end, controls.apply(old, end)).await, Ok(Ok(())))
        {
            return Err(uncertain());
        }
        let restored = self
            .save_cpus(&row, None, previous, end)
            .map_err(|_| uncertain())?;
        if restored.state.cpu_pending.is_some() || restored.state.cpu_allocation != previous {
            return Err(uncertain());
        }
        Err(error)
    }
}
