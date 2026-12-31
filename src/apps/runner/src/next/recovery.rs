use super::*;
use store::Store;
use tokio::{
    io::AsyncWriteExt,
    time::{sleep, timeout},
};

async fn disk(cfg: &Settings) -> io::Result<bool> {
    let root = cfg
        .journal
        .parent()
        .ok_or(invalid("missing data directory"))?;
    let marker = root.join("runner.disk");
    let disk = &cfg.registration.disk_identity;
    if disk.is_empty() || !cfg.journal.is_absolute() || marker == cfg.journal {
        return Err(invalid("invalid journal or disk identity"));
    }
    match tokio::fs::read_to_string(&marker).await {
        Ok(saved) if saved == *disk => Ok(false),
        Ok(_) => Err(invalid("wrong runner disk")),
        Err(e)
            if e.kind() == io::ErrorKind::NotFound
                && !tokio::fs::try_exists(&cfg.journal).await? =>
        {
            let mut file = tokio::fs::File::create_new(marker).await?;
            file.write_all(disk.as_bytes()).await?;
            file.sync_all().await?;
            Ok(true)
        }
        Err(e) => Err(e),
    }
}

impl Runner {
    /// Register after acquiring the local Runtime lock. The factory is called
    /// only after validating the data volume and its journal.
    pub async fn register<F: Future<Output = io::Result<Arc<dyn InstanceRuntime>>>>(
        cfg: Settings,
        open_runtime: F,
        api: Arc<dyn ControlPlane>,
        heartbeat: Arc<dyn HeartbeatSink>,
        sample: Arc<dyn SampleSource>,
    ) -> io::Result<Self> {
        Self::register_with_telemetry(cfg, open_runtime, api, heartbeat, sample, None).await
    }

    /// Use the service meter for the entire journal lifetime, including recovery.
    pub async fn register_with_telemetry<
        F: Future<Output = io::Result<Arc<dyn InstanceRuntime>>>,
    >(
        mut cfg: Settings,
        open_runtime: F,
        api: Arc<dyn ControlPlane>,
        heartbeat: Arc<dyn HeartbeatSink>,
        sample: Arc<dyn SampleSource>,
        telemetry: Option<&cp_common::telemetry::Telemetry>,
    ) -> io::Result<Self> {
        if !rpc::identifier(&cfg.registration.runner_id)
            || !rpc::identifier(&cfg.environment)
            || !cp_contracts::runner::valid_binary_digest(&cfg.registration.image_digest)
            || cfg.registration.physical.is_none()
            || [
                cfg.queue,
                cfg.rpc.pending_items,
                cfg.starts,
                cfg.admission,
                cfg.processing,
                cfg.waiters,
            ]
            .iter()
            .any(|&n| n == 0 || n > Semaphore::MAX_PERMITS)
            || cfg.report_interval.is_zero()
            || cfg.heartbeat_interval.is_zero()
            || cfg.rpc.frame_bytes < 65536
        {
            return Err(invalid("invalid runner settings"));
        }
        let fresh = disk(&cfg).await?;
        let db = Store::open(&cfg, fresh).await?;
        let stats = db.stats();
        let r = &mut cfg.registration;
        let process_id = uuid::Uuid::new_v4();
        r.runner_process_id = process_id.to_string();
        r.boot_seq = stats.boot_seq;
        r.binary_digest =
            tokio::task::spawn_blocking(crate::registration::executable_digest).await??;
        r.supported_wire_formats = vec!["prost-v1".into()];
        r.recovered = false;
        r.event_seq = stats.event_seq;
        r.acked_seq = stats.acked_seq;
        r.stream_epoch = stats.stream_epoch;
        let runtime = open_runtime.await?;
        // Registration establishes the ledger epoch on each boot. The journal
        // retains the stream and ACK, so a stale API and matching old ledger
        // could agree on a lower epoch after restart.
        // TODO(recovery): persist the highest observed ledger epoch and reject
        // lower registration epochs before applying any confirmation.
        let mut delay = Duration::from_millis(500);
        let response = loop {
            if let Ok(Ok(reply)) = timeout(cfg.rpc.timeout, api.register(r.clone())).await
                && reply.runner_id == r.runner_id
                && reply.runner_process_id == r.runner_process_id
                && !reply.region_id.is_empty()
                && (1..=cp_contracts::types::MAX_LUA).contains(&reply.ledger_epoch)
                && reply.position.is_none_or(|p| {
                    p.ledger_epoch == reply.ledger_epoch
                        && p.stream_epoch == r.stream_epoch
                        && (r.acked_seq..=r.event_seq).contains(&p.acked_seq)
                })
            {
                break reply;
            }
            tracing::warn!("runner registration failed; retrying");
            sleep(delay).await;
            delay = (delay * 2).min(Duration::from_secs(10));
        };
        let (process, region) = (r.runner_process_id.clone(), response.region_id.clone());
        db.run(false, move |tx| {
            if let Some(c) = response.control {
                tx.control(c)?;
            }
            tx.position(response.ledger_epoch, response.position)?;
            tx.register(&process, &region)
        })
        .await?;
        let state = Arc::new(State {
            metrics: telemetry.map(metrics::Metrics::new),
            db,
            runtime,
            api,
            heartbeat,
            sample,
            measurements: Default::default(),
            region: response.region_id,
            scheduler: scheduler::Scheduler::new(&cfg),
            activity: Activity::default(),
            session_budget: sessions::Budget::new(),
            executions: Semaphore::new(64),
            output: Semaphore::new(512 << 20),
            capacity: Default::default(),
            ready: false.into(),
            recovering: false.into(),
            draining: false.into(),
            healthy: true.into(),
            beat: Notify::new(),
            changed: Notify::new(),
            stop: CancellationToken::new(),
            abort: CancellationToken::new(),
            tasks: TaskTracker::new(),
            workers: TaskTracker::new(),
            routes: Mutex::default(),
            cfg,
        });
        let ready = state.refresh_load().await;
        let first = !ready || state.publish(1, true).await.is_err();
        let s = state.clone();
        state.tasks.spawn(async move {
            s.sample_load().await;
        });
        let s = state.clone();
        state.tasks.spawn(async move {
            s.heartbeats(first).await;
        });
        if !response.curated_image_refs.is_empty() {
            // Only the accepted registration can start a pass. Spread fleet restarts
            // using the random process ID already minted for this boot.
            let delay = Duration::from_millis((process_id.as_u128() % 45_000) as u64);
            let s = state.clone();
            state.tasks.spawn(async move {
                s.prewarm(response.curated_image_refs, delay).await;
            });
        }
        Ok(Self(state))
    }
    /// The caller can expose sessions between register and recover. Durable
    /// in-flight rows exclude competing mutations even before the scan.
    pub async fn recover(&self) -> io::Result<()> {
        let s = &self.0;
        if s.recovering.swap(true, Ordering::AcqRel) {
            return Err(invalid("recovery already started"));
        }
        s.resume().await?;
        let mut protect = s.observe(true, true).await?;
        s.observe(false, true).await?;
        protect.extend(s.db.run(false, |tx| tx.protect()).await?);
        if s.timed(s.runtime.sweep(protect)).await.is_err() {
            tracing::warn!("deferred orphan sweep failed");
        }
        let state = s.clone();
        let stats = s.db.stats();
        let replay = stats.event_seq > stats.acked_seq;
        s.tasks.spawn(async move {
            tokio::select! {_=state.stop.cancelled()=>{},_=state.reports(replay)=>{}}
        });
        for job in [
            Maintenance::Verify,
            Maintenance::Cleanup,
            Maintenance::Digest,
        ] {
            let state = s.clone();
            s.tasks.spawn(async move {
                tokio::select! {_=state.stop.cancelled()=>{},_=state.maintain(job)=>{}}
            });
        }
        s.ready.store(stats.fault.is_none(), Ordering::Release);
        s.beat.notify_one();
        Ok(())
    }
    /// Install the signal handler before registering so a pending SIGTERM
    /// also interrupts recovery. The listener stays open through the drain.
    pub async fn run_until_termination(
        &self,
        mut term: tokio::signal::unix::Signal,
    ) -> io::Result<bool> {
        tokio::select! {
            biased;
            _ = self.0.db.closed() => {
                // A dead writer cannot commit even a draining worker's result.
                self.0.abort.cancel();
                self.0.stop.cancel();
                Err(io::Error::other("runner journal writer exited"))
            }
            result = self.serve(&mut term) => result,
        }
    }

    async fn serve(&self, term: &mut tokio::signal::unix::Signal) -> io::Result<bool> {
        let result = tokio::select! {
            recovered = self.recover() => {
                if recovered.is_ok() {
                    term.recv().await;
                }
                recovered
            },
            _ = term.recv() => Ok(()),
        };
        let drained = self.shutdown().await;
        result.map(|_| drained)
    }
    pub async fn shutdown(&self) -> bool {
        let s = &self.0;
        s.draining.store(true, Ordering::Release);
        s.changed.notify_waiters();
        s.beat.notify_one();
        s.workers.close();
        let done = timeout(s.cfg.drain_wait, s.workers.wait()).await.is_ok();
        s.abort.cancel();
        s.stop.cancel();
        s.tasks.close();
        s.tasks.wait().await;
        s.workers.wait().await;
        if !done {
            tracing::warn!("runner drain expired; unfinished work remains in the journal");
        }
        done
    }
}

enum Maintenance {
    Verify,
    Cleanup,
    Digest,
}
impl State {
    pub(super) async fn prewarm(&self, images: Vec<String>, delay: Duration) {
        tokio::select! {
            _ = self.stop.cancelled() => return,
            _ = sleep(delay) => {}
        }
        let total = images.len();
        let mut pulled = 0;
        for (index, image) in images.into_iter().enumerate() {
            tokio::select! {
                biased;
                _ = self.stop.cancelled() => return,
                result = timeout(Duration::from_secs(600), self.runtime.pull_image(image)) => {
                    match result {
                        Ok(Ok(())) => pulled += 1,
                        Ok(Err(error)) => tracing::warn!(index, ?error, "startup image pull failed"),
                        Err(_) => tracing::warn!(index, "startup image pull timed out"),
                    }
                }
            }
        }
        tracing::info!(pulled, total, "startup image prewarm finished");
    }

    async fn heartbeats(&self, mut first: bool) {
        let mut n = 1;
        let mut stalled = false;
        let mut due = tokio::time::Instant::now() + self.cfg.heartbeat_interval;
        let mut check = tokio::time::interval(Duration::from_secs(1));
        loop {
            tokio::select! {
                _=self.stop.cancelled()=>{},
                _=self.beat.notified()=>{},
                _=self.db.health.notified()=>{},
                _=tokio::time::sleep_until(due)=>{},
                _=check.tick()=>{
                    if stalled==self.db.stalled(){continue}
                    stalled = !stalled;
                }
            }
            due = tokio::time::Instant::now() + self.cfg.heartbeat_interval;
            let last = self.stop.is_cancelled();
            n += 1;
            match self.publish(n, first).await {
                Ok(()) => first = false,
                Err(_) => tracing::warn!("runner heartbeat failed"),
            }
            if last {
                return;
            }
        }
    }
    async fn maintain(self: &Arc<Self>, job: Maintenance) {
        let interval = Duration::from_secs(if matches!(job, Maintenance::Verify) {
            60
        } else {
            30
        });
        loop {
            sleep(interval).await;
            let result = match job {
                Maintenance::Verify => match self.resume().await {
                    Ok(()) => self.observe(false, false).await.map(drop),
                    Err(e) => Err(e),
                },
                Maintenance::Cleanup => self.observe(true, false).await.map(drop),
                Maintenance::Digest => self.digests().await,
            };
            if let Err(e) = result {
                tracing::warn!(error=%e,"runner maintenance failed");
            }
        }
    }
    async fn resume(self: &Arc<Self>) -> io::Result<()> {
        let mut healthy = true;
        for work in self.db.run(false, |tx| tx.inflight()).await? {
            let owner = self.scheduler.owner(&work.item.box_id);
            let Some(guard) = owner.claim() else {
                continue;
            };
            // A live executor may have committed since the scan.
            let i = work.item.clone();
            let status = self
                .db
                .run(false, move |tx| {
                    tx.progress(&i.org_id, &i.operation_id, i.attempt_no)
                })
                .await?;
            if status.state() == OperationProgressState::Accepted {
                healthy &= self.perform(work, true, Weak::new()).await;
            }
            drop(guard);
            owner.reconciled.notify_waiters();
        }
        if self.healthy.swap(healthy, Ordering::AcqRel) != healthy {
            self.beat.notify_one();
        }
        Ok(())
    }
    pub(super) async fn observe(&self, cleanup: bool, startup: bool) -> io::Result<Vec<String>> {
        let mut protect = Vec::new();
        for o in self
            .db
            .run(false, move |tx| tx.observations(cleanup))
            .await?
        {
            let w = &o.work;
            // The global sweep cannot verify exit. Keep cleanup targets under
            // journal control even when their instance row is already gone.
            if startup && cleanup && w.before != "PENDING_VERIFY" {
                protect.push(w.id.clone());
            }
            if !startup && !cleanup && !matches!(w.before.as_str(), "STARTED" | "PENDING_VERIFY") {
                continue;
            }
            let owner = self.scheduler.owner(&w.item.box_id);
            let Some(guard) = owner.claim() else {
                continue;
            };
            let o = if cleanup {
                let Some(current) = self.db.run(false, move |tx| tx.claim_cleanup(o)).await? else {
                    continue;
                };
                current
            } else {
                o
            };
            let w = &o.work;
            let id = w.id.clone();
            let epoch = w.epoch;
            let box_id = w.item.box_id.clone();
            let finish = if cleanup {
                let _slot = self.scheduler.processing.acquire().await;
                if o.reason == "START_FAILED" {
                    match self.timed(self.runtime.get(id, false)).await {
                        Ok(bx) => {
                            let launch = self
                                .timed(bx.launch_info(epoch))
                                .await
                                .unwrap_or(Launch::Unknown);
                            self.settle_failed_start(&*bx, launch, Finish::Stopped)
                                .await
                        }
                        Err(_) => Finish::Uncertain("START_FAILED"),
                    }
                } else if w.before == "RESIDUAL"
                    && w.resources.cpu_milli == 0
                    && w.resources.mem_mib == 0
                {
                    // Only a disk-only cleanup intent can authorize a targeted
                    // orphan removal. Runtime checks exact database absence.
                    match self.timed(self.runtime.evidence(id.clone())).await {
                        Ok(proof) if proof.empty => {
                            if self.timed(self.runtime.remove_orphan(id)).await.is_ok() {
                                Finish::Removed
                            } else {
                                Finish::Uncertain("REMOVE_FAILED")
                            }
                        }
                        _ => Finish::Uncertain("REMOVE_FAILED"),
                    }
                } else {
                    self.destroy(&id).await
                }
            } else {
                let observation = match self.timed(self.runtime.get(id, false)).await {
                    Ok(bx) => self.timed(bx.info()).await,
                    Err(e) => Err(e),
                };
                match observation {
                    Ok(Observation::Running(_)) if w.before == "STARTED" => {
                        if startup {
                            self.activity.running(w);
                            self.activity.require_probe(&w.item.box_id, w.epoch);
                        }
                        continue;
                    }
                    Ok(Observation::Running(d))
                        if w.before == "PENDING_VERIFY" && w.resources.cpu_milli > 0 =>
                    {
                        Finish::Running(d)
                    }
                    Ok(Observation::Stopped | Observation::Configured)
                        if matches!(w.before.as_str(), "EXITED" | "STOPPED") =>
                    {
                        continue;
                    }
                    Ok(Observation::Stopped | Observation::Configured) => Finish::Stopped,
                    // A failed Runtime init remains Failed even after the
                    // cleanup transaction verified exit and released compute.
                    Ok(Observation::Failed) if w.before == "STOPPED" => continue,
                    _ if w.before == "PENDING_VERIFY" => continue,
                    _ => Finish::Uncertain("PENDING_VERIFY"),
                }
            };
            let running = matches!(finish, Finish::Running(_)).then(|| w.clone());
            let pending = matches!(finish, Finish::Uncertain(_));
            if self
                .db
                .run(true, move |tx| tx.reconcile(&o, finish))
                .await?
            {
                if let Some(work) = running {
                    self.activity.running(&work);
                    // Reconciliation can discover a live VM after startup,
                    // when this process has never owned its guest commands.
                    self.activity.require_probe(&box_id, epoch);
                } else if pending {
                    self.activity.suspend(&box_id, epoch);
                } else {
                    self.activity.end(&box_id, epoch);
                }
                self.trigger();
            }
            drop(guard);
            owner.reconciled.notify_waiters();
        }
        Ok(protect)
    }
    pub(super) async fn digests(&self) -> io::Result<()> {
        for mut d in self.db.run(false, |tx| tx.digests()).await? {
            let Ok(bx) = self
                .timed(self.runtime.get(d.instance_id.clone(), false))
                .await
            else {
                continue;
            };
            let Ok(Observation::Running(digest)) = self.timed(bx.info()).await else {
                continue;
            };
            if digest.is_empty() {
                continue;
            }
            d.image_digest = digest;
            let target = d.clone();
            if !self.db.run(false, move |tx| tx.current(&target)).await? {
                continue;
            }
            if let Ok(Ok(reply)) = timeout(self.cfg.rpc.timeout, self.api.digest(d.clone())).await
                && reply.ok
                && reply.runner_id == d.runner_id
                && reply.runner_process_id == d.runner_process_id
            {
                self.db.run(false, move |tx| tx.digest(d)).await?;
            }
        }
        Ok(())
    }
}
