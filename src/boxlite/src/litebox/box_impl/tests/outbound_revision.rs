//! Controlled backend outcomes with the real Runtime lock and SQLite store.
use super::*;
use crate::litebox::box_impl::outbound::{OutboundControl, OutboundWrite};
use crate::litebox::outbound_control::{
    ReadMode, Readback, read, read_snapshot, read_status, replace,
};
use crate::net::{
    OutboundApplicationState, OutboundReplaceOutcome, OutboundReplacement, OutboundRevision,
    OutboundSnapshot, OutboundSnapshotStatus,
};
use crate::runtime::backend::BoxNetworkBackend;
use crate::runtime::options::{NetworkMode, OutboundNetworkConfig};
use std::sync::Mutex;

#[derive(Clone, Copy, Debug)]
enum Reply {
    Ack,
    LostAck,
    BeforeApply,
    Pending,
    Delayed,
    DelayedRestoration,
    NicFailure,
    Held,
    HeldStatus,
    HeldReadError,
    AppliedThenHeld,
    Unsupported,
    ReadError,
    NoStatus,
}

#[derive(Clone, Debug)]
struct RevisionBackend {
    observed: Arc<Mutex<OutboundSnapshotStatus>>,
    reply: Arc<Mutex<Reply>>,
    calls: Arc<Mutex<Vec<OutboundReplacement>>>,
    probe: Arc<Mutex<Option<(std::path::PathBuf, String)>>>,
    release: Arc<Semaphore>,
    late: Arc<Mutex<Option<JoinHandle<bool>>>>,
    advance_after_ack: Arc<AtomicBool>,
    bounded_retry: Arc<AtomicBool>,
    entered: Arc<Notify>,
    legacy_calls: Arc<AtomicUsize>,
}

struct RevisionBackendFactory(RevisionBackend);

impl NetworkBackendFactory for RevisionBackendFactory {
    fn create(&self, _: &NetworkBackendConfig) -> Option<Box<dyn NetworkBackend>> {
        Some(Box::new(self.0.clone()))
    }
}

fn snapshot(revision: &str, mode: NetworkMode) -> OutboundSnapshot {
    OutboundSnapshot {
        policy: OutboundNetworkConfig {
            mode,
            ..Default::default()
        },
        revision: OutboundRevision::parse(revision).unwrap(),
    }
}

fn replacement(expected: &str, candidate: OutboundSnapshot) -> OutboundReplacement {
    OutboundReplacement::new(OutboundRevision::parse(expected).unwrap(), candidate).unwrap()
}

#[async_trait::async_trait]
impl NetworkBackend for RevisionBackend {
    async fn outbound_recovery_status(&self) -> BoxliteResult<(OutboundSnapshotStatus, bool)> {
        let observed = self.outbound_snapshot().await?;
        Ok((observed, self.bounded_retry.load(Ordering::SeqCst)))
    }

    async fn outbound_snapshot(&self) -> BoxliteResult<OutboundSnapshotStatus> {
        let reply = *self.reply.lock().unwrap();
        match reply {
            Reply::Unsupported => return Err(BoxliteError::Unsupported("old backend".into())),
            Reply::ReadError => return Err(BoxliteError::Network("backend unavailable".into())),
            Reply::NoStatus => {
                self.entered.notify_one();
                return std::future::pending().await;
            }
            Reply::HeldStatus | Reply::HeldReadError => {
                self.entered.notify_one();
                self.release.acquire().await.unwrap().forget();
                if matches!(reply, Reply::HeldReadError) {
                    return Err(BoxliteError::Network("backend unavailable".into()));
                }
            }
            _ => {}
        }
        Ok(self.observed.lock().unwrap().clone())
    }

    async fn outbound(&self) -> BoxliteResult<OutboundNetworkConfig> {
        Ok(self.observed.lock().unwrap().snapshot.policy.clone())
    }

    async fn set_outbound(&self, policy: &OutboundNetworkConfig) -> BoxliteResult<()> {
        self.legacy_calls.fetch_add(1, Ordering::SeqCst);
        self.observed.lock().unwrap().snapshot.policy = policy.clone();
        Ok(())
    }

    async fn replace_outbound_snapshot(
        &self,
        replacement: &OutboundReplacement,
    ) -> BoxliteResult<OutboundReplaceOutcome> {
        let first = self.calls.lock().unwrap().is_empty();
        self.calls.lock().unwrap().push(replacement.clone());
        if serde_json::to_vec(&replacement.candidate().policy)
            .unwrap()
            .len()
            > 64 * 1024
        {
            return Err(BoxliteError::Network(
                "replacement exceeds gvproxy's request limit".into(),
            ));
        }
        if first {
            let (path, id) = self.probe.lock().unwrap().clone().unwrap();
            let database = rusqlite::Connection::open(path).unwrap();
            let pending: String = database.query_row("SELECT json_extract(json, '$.outbound_control.pending.candidate.revision') FROM box_state WHERE id = ?1", [&id], |row| row.get(0)).unwrap();
            assert_eq!(
                pending,
                replacement.candidate().revision.as_str(),
                "application started without its durable marker"
            );
        }
        let reply = *self.reply.lock().unwrap();
        if matches!(reply, Reply::Held) {
            self.entered.notify_one();
            self.release.acquire().await.unwrap().forget();
        }
        if matches!(reply, Reply::BeforeApply) {
            return Err(BoxliteError::Network(
                "timeout before known completion".into(),
            ));
        }
        if matches!(reply, Reply::Delayed) || !first && matches!(reply, Reply::DelayedRestoration) {
            let observed = self.observed.clone();
            let release = self.release.clone();
            let replacement = replacement.clone();
            *self.late.lock().unwrap() = Some(tokio::spawn(async move {
                release.acquire().await.unwrap().forget();
                let mut current = observed.lock().unwrap();
                if current.snapshot.revision != *replacement.expected() {
                    return false;
                }
                current.snapshot = replacement.candidate().clone();
                current.application_state = OutboundApplicationState::Confirmed;
                true
            }));
            return Err(BoxliteError::Network(
                "timeout while remote work remains queued".into(),
            ));
        }
        {
            let mut observed = self.observed.lock().unwrap();
            if observed.snapshot.revision != *replacement.expected() {
                return Ok(OutboundReplaceOutcome::PreconditionFailed);
            }
            if matches!(reply, Reply::NicFailure) {
                // A failed enable keeps the disabled predecessor, while a failed
                // disable publishes its candidate before the driver operation.
                if replacement.candidate().policy.mode == NetworkMode::Disabled {
                    observed.snapshot = replacement.candidate().clone();
                    *self.reply.lock().unwrap() = Reply::Ack;
                }
                observed.application_state = OutboundApplicationState::Uncertain;
                return Err(BoxliteError::Network("NIC transition failed".into()));
            }
            observed.snapshot = replacement.candidate().clone();
            observed.application_state = if matches!(reply, Reply::Pending) {
                OutboundApplicationState::Pending
            } else {
                OutboundApplicationState::Confirmed
            };
            if self.advance_after_ack.swap(false, Ordering::SeqCst) {
                observed.snapshot = snapshot("newer-live", NetworkMode::Enabled);
            }
        }
        if matches!(reply, Reply::AppliedThenHeld) {
            self.entered.notify_one();
            self.release.acquire().await.unwrap().forget();
        }
        match reply {
            Reply::LostAck | Reply::Pending => {
                Err(BoxliteError::Network("acknowledgement lost".into()))
            }
            _ => Ok(OutboundReplaceOutcome::Applied),
        }
    }

    fn name(&self) -> &'static str {
        "revision-test"
    }
    fn spec(&self) -> crate::net::NetworkBackendSpec {
        panic!("fixture is already booted")
    }
}

async fn fixture(reply: Reply) -> (StartFixture, RevisionBackend) {
    let backend = RevisionBackend {
        observed: Arc::new(Mutex::new(OutboundSnapshotStatus {
            snapshot: snapshot("initial", NetworkMode::Enabled),
            application_state: OutboundApplicationState::Confirmed,
        })),
        reply: Arc::new(Mutex::new(reply)),
        calls: Default::default(),
        probe: Default::default(),
        release: Arc::new(Semaphore::new(0)),
        late: Default::default(),
        advance_after_ack: Default::default(),
        bounded_retry: Default::default(),
        entered: Default::default(),
        legacy_calls: Default::default(),
    };
    let fixture = running_box_for_start_test_with_runtime(
        Arc::new(StartGate::default()),
        |runtime| runtime.network_factory = Arc::new(RevisionBackendFactory(backend.clone())),
        |live| live.network = Some(Arc::new(backend.clone())),
    )
    .await;
    *backend.probe.lock().unwrap() = Some((
        fixture.box_impl.runtime.layout.db_dir().join("boxlite.db"),
        fixture.box_impl.id().to_string(),
    ));
    (fixture, backend)
}

async fn read_recovery(
    handle: &crate::litebox::NetworkHandle,
) -> crate::net::OutboundRecoveryStatus {
    let Readback::Recovery(status) = read(handle, ReadMode::Recovery).await.unwrap() else {
        panic!("expected recovery status");
    };
    status
}

fn control(bx: &BoxImpl) -> Option<OutboundControl> {
    bx.runtime.box_manager.outbound_control(bx.id()).unwrap()
}

fn database(bx: &BoxImpl) -> rusqlite::Connection {
    rusqlite::Connection::open(bx.runtime.layout.db_dir().join("boxlite.db")).unwrap()
}

fn reject_rev_b_confirmation(db: &rusqlite::Connection) {
    db.execute_batch(
        "CREATE TRIGGER reject_candidate BEFORE UPDATE ON box_state
         WHEN json_extract(NEW.json, '$.outbound_control.revision') = 'rev-b'
         BEGIN SELECT RAISE(ABORT, 'candidate commit rejected'); END;",
    )
    .unwrap();
}

fn set_fixture_boot(bx: &BoxImpl, started_at: chrono::DateTime<chrono::Utc>) {
    let mut state = bx.state.write();
    state.set_pid(Some(2_000_000_000));
    state.started_at = Some(started_at);
    bx.runtime.box_manager.save_box(bx.id(), &state).unwrap();
}

#[tokio::test]
async fn outbound_recovery_refuses_an_earlier_boot_with_the_same_revision() {
    let (fixture, backend) = fixture(Reply::Ack).await;
    let bx = &fixture.box_impl;
    let bridge = crate::litebox::NetworkHandle::new(bx.clone());
    let started_at = chrono::Utc::now();
    set_fixture_boot(bx, started_at);
    let earlier_boot = read_recovery(&bridge).await.boot_id.unwrap();
    let mut current = bx.runtime.box_manager.update_box(bx.id()).unwrap();
    current.started_at = Some(started_at + chrono::Duration::seconds(1));
    bx.runtime.box_manager.save_box(bx.id(), &current).unwrap();
    let stale = replacement("initial", snapshot("rev-other-boot", NetworkMode::Disabled))
        .with_boot(OutboundRevision::parse(&earlier_boot).unwrap());
    assert!(matches!(
        replace(&bridge, stale.clone()).await,
        Err(BoxliteError::Stopped(_))
    ));
    assert!(backend.calls.lock().unwrap().is_empty());

    let restarted = Arc::new(BoxImpl::new(
        bx.config.clone(),
        current,
        bx.runtime.clone(),
        bx.runtime.shutdown_token.child_token(),
    ));
    let bridge = crate::litebox::NetworkHandle::new(restarted.clone());
    assert_eq!(
        restarted
            .outbound_snapshot()
            .await
            .unwrap()
            .revision
            .as_str(),
        "initial"
    );

    let result = replace(&bridge, stale).await.unwrap();

    assert_eq!(result, OutboundReplaceOutcome::PreconditionFailed);
    assert!(backend.calls.lock().unwrap().is_empty());
    let current_boot = read_recovery(&bridge).await.boot_id.unwrap();
    assert_ne!(current_boot, earlier_boot);
    assert_eq!(
        replace(
            &bridge,
            replacement(
                "initial",
                snapshot("rev-current-boot", NetworkMode::Disabled)
            )
            .with_boot(OutboundRevision::parse(current_boot).unwrap()),
        )
        .await
        .unwrap(),
        OutboundReplaceOutcome::Applied
    );
}

#[tokio::test]
async fn outbound_restart_preserves_revision_only_and_unconditional_writes() {
    for conditional in [true, false] {
        let (fixture, backend) = fixture(Reply::Ack).await;
        let bx = &fixture.box_impl;
        let network = crate::litebox::NetworkHandle::new(bx.clone());
        let started = chrono::Utc::now();
        set_fixture_boot(bx, started);
        let before = read_recovery(&network).await;
        set_fixture_boot(bx, started + chrono::Duration::seconds(1));
        let after = read_recovery(&network).await;
        assert_ne!(before.boot_id, after.boot_id);
        assert_eq!(before.status.persisted, after.status.persisted);

        let candidate = snapshot("rev-after-restart", NetworkMode::Disabled);
        if conditional {
            let request = OutboundReplacement::new(
                before.status.persisted.revision.clone(),
                candidate.clone(),
            )
            .unwrap();
            assert_eq!(
                replace(&network, request).await.unwrap(),
                OutboundReplaceOutcome::Applied
            );
        } else {
            network
                .update_outbound(candidate.policy.clone())
                .await
                .unwrap();
        }
        let saved = read_snapshot(&network).await.unwrap();
        assert_eq!(saved.policy, candidate.policy);
        assert_ne!(saved.revision, before.status.persisted.revision);
        if conditional {
            assert_eq!(saved.revision, candidate.revision);
        }
        assert_eq!(backend.calls.lock().unwrap().len(), 1);
        assert_eq!(backend.observed.lock().unwrap().snapshot, saved);
    }
}

#[tokio::test]
async fn outbound_runner_bridge_reuses_only_the_exact_retained_attempt() {
    let (fixture, backend) = fixture(Reply::BeforeApply).await;
    let bx = &fixture.box_impl;
    let bridge = crate::litebox::NetworkHandle::new(bx.clone());
    set_fixture_boot(bx, chrono::Utc::now());
    backend.bounded_retry.store(true, Ordering::SeqCst);
    let status = read_status(&bridge).await.unwrap();
    let ordinary = serde_json::to_value(&status).unwrap();
    assert!(ordinary.get("boot_id").is_none());
    let decoded: crate::net::OutboundStatus = serde_json::from_value(ordinary.clone()).unwrap();
    assert_eq!(
        status, decoded,
        "ordinary status must round-trip without a boot identity"
    );
    let runner = read(&bridge, ReadMode::Recovery).await.unwrap();
    let mut wire = serde_json::to_value(runner).unwrap();
    let boot = wire.as_object_mut().unwrap().remove("boot_id").unwrap();
    assert_eq!(wire, ordinary);
    let boot = OutboundRevision::parse(boot.as_str().unwrap()).unwrap();

    let candidate = snapshot("rev-pending", NetworkMode::Disabled);
    let request = replacement("initial", candidate.clone()).with_boot(boot.clone());
    assert!(replace(&bridge, request.clone()).await.is_err());
    let reserved = control(bx).unwrap().pending.unwrap();
    assert_eq!(reserved.candidate, candidate);
    assert!(replace(&bridge, request.clone()).await.is_err());
    let retained = control(bx).unwrap();
    assert_eq!(retained.attempts().count(), 1);
    assert_eq!(retained.pending.unwrap(), reserved);
    {
        let calls = backend.calls.lock().unwrap();
        assert_eq!(calls.len(), 2);
        for call in calls.iter() {
            assert_eq!(call.expected(), request.expected());
            assert_eq!(call.candidate(), request.candidate());
        }
    }

    let changed = snapshot("rev-other", NetworkMode::Disabled);
    assert_eq!(
        replace(
            &bridge,
            replacement("rev-other-predecessor", changed.clone()).with_boot(boot.clone()),
        )
        .await
        .unwrap(),
        OutboundReplaceOutcome::PreconditionFailed
    );
    assert_eq!(backend.calls.lock().unwrap().len(), 2);
    let changed_request = replacement("initial", changed.clone()).with_boot(boot);
    assert!(replace(&bridge, changed_request.clone()).await.is_err());
    let retained = control(bx).unwrap();
    assert_eq!(retained.attempts().count(), 2);
    assert_eq!(retained.pending.unwrap().candidate, changed);
    let calls = backend.calls.lock().unwrap();
    assert_eq!(calls.len(), 3);
    assert_eq!(calls[2].candidate(), changed_request.candidate());
}

#[tokio::test]
async fn outbound_recovery_confirms_a_reserved_candidate_already_live() {
    let (fixture, backend) = fixture(Reply::BeforeApply).await;
    let bx = &fixture.box_impl;
    set_fixture_boot(bx, chrono::Utc::now());
    let candidate = snapshot("rev-live", NetworkMode::Disabled);
    let request = replacement("initial", candidate.clone());
    assert!(bx.replace_outbound_snapshot(request.clone()).await.is_err());
    backend.observed.lock().unwrap().snapshot = candidate.clone();

    let handle = crate::litebox::NetworkHandle::new(bx.clone());
    let boot = read_recovery(&handle).await.boot_id.unwrap();
    let recovery = request
        .clone()
        .with_boot(OutboundRevision::parse(boot).unwrap());
    let result = replace(&handle, recovery.clone()).await.unwrap();

    assert_eq!(result, OutboundReplaceOutcome::Applied);
    assert!(control(bx).unwrap().pending.is_none());
    assert_eq!(
        replace(&handle, recovery).await.unwrap(),
        OutboundReplaceOutcome::Applied
    );
    assert_eq!(
        replace(&handle, request).await.unwrap(),
        OutboundReplaceOutcome::PreconditionFailed
    );
    assert_eq!(bx.outbound_snapshot().await.unwrap(), candidate);
    assert_eq!(backend.observed.lock().unwrap().snapshot, candidate);
    assert_eq!(backend.calls.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn outbound_revision_persists_matching_candidate_and_rejects_stale_writer() {
    let (fixture, backend) = fixture(Reply::Ack).await;
    let bx = &fixture.box_impl;
    let stale_state = bx.state.read().clone();
    let candidate = snapshot("rev-b", NetworkMode::Disabled);
    assert_eq!(
        bx.replace_outbound_snapshot(replacement("initial", candidate.clone()))
            .await
            .unwrap(),
        OutboundReplaceOutcome::Applied
    );
    assert_eq!(bx.outbound_snapshot().await.unwrap(), candidate);
    assert!(control(bx).unwrap().pending.is_none());
    bx.runtime
        .box_manager
        .save_box(bx.id(), &stale_state)
        .unwrap();
    assert_eq!(
        bx.outbound_snapshot().await.unwrap(),
        candidate,
        "stale lifecycle state overwrote control metadata"
    );
    assert_eq!(
        bx.replace_outbound_snapshot(replacement(
            "initial",
            snapshot("rev-c", NetworkMode::Enabled)
        ))
        .await
        .unwrap(),
        OutboundReplaceOutcome::PreconditionFailed
    );
    assert_eq!(backend.calls.lock().unwrap().len(), 1);
    assert_eq!(
        backend.outbound_snapshot().await.unwrap().snapshot,
        candidate
    );
}

#[tokio::test]
async fn outbound_revision_resolves_lost_ack_only_from_confirmed_matching_candidate() {
    for reply in [Reply::LostAck, Reply::BeforeApply, Reply::Pending] {
        let (fixture, backend) = fixture(reply).await;
        let bx = &fixture.box_impl;
        let candidate = snapshot("rev-b", NetworkMode::Disabled);
        let result = bx
            .replace_outbound_snapshot(replacement("initial", candidate.clone()))
            .await;
        if matches!(reply, Reply::LostAck) {
            assert_eq!(result.unwrap(), OutboundReplaceOutcome::Applied);
            assert_eq!(bx.outbound_snapshot().await.unwrap(), candidate);
            assert!(control(bx).unwrap().pending.is_none());
        } else {
            assert!(result.unwrap_err().to_string().contains("uncertain"));
            assert_eq!(
                bx.outbound_snapshot().await.unwrap().revision.as_str(),
                "initial"
            );
            assert_eq!(control(bx).unwrap().pending.unwrap().candidate, candidate);
            *backend.reply.lock().unwrap() = Reply::Ack;
            assert!(
                bx.replace_outbound_snapshot(replacement(
                    "initial",
                    snapshot("rev-c", NetworkMode::Enabled)
                ))
                .await
                .unwrap_err()
                .to_string()
                .contains("uncertain")
            );
            assert_eq!(
                backend.calls.lock().unwrap().len(),
                1,
                "unresolved attempt was replayed or compensated"
            );
        }
    }
}

#[tokio::test]
async fn outbound_revision_new_complete_intent_fences_a_late_old_request() {
    let (fixture, backend) = fixture(Reply::Delayed).await;
    let bx = &fixture.box_impl;
    assert!(
        bx.replace_outbound_snapshot(replacement(
            "initial",
            snapshot("rev-b", NetworkMode::Disabled)
        ))
        .await
        .is_err()
    );
    assert!(control(bx).unwrap().pending.is_some());
    *backend.reply.lock().unwrap() = Reply::Ack;
    bx.update_outbound(OutboundNetworkConfig::default())
        .await
        .unwrap();
    let current = bx.outbound_snapshot().await.unwrap();
    backend.release.add_permits(1);
    let late = backend.late.lock().unwrap().take().unwrap();
    assert!(
        !tokio::time::timeout(Duration::from_secs(2), late)
            .await
            .unwrap()
            .unwrap(),
        "old queued request applied after the new intent"
    );
    assert_eq!(backend.outbound_snapshot().await.unwrap().snapshot, current);
    assert!(control(bx).unwrap().pending.is_none());
}

#[tokio::test]
async fn outbound_revision_does_not_apply_when_pending_marker_cannot_be_written() {
    let (fixture, backend) = fixture(Reply::Ack).await;
    let bx = &fixture.box_impl;
    let previous = bx.outbound_snapshot().await.unwrap();
    let db = database(bx);
    db.execute_batch("CREATE TRIGGER reject_pending BEFORE UPDATE ON box_state WHEN json_extract(NEW.json, '$.outbound_control.pending') IS NOT NULL BEGIN SELECT RAISE(ABORT, 'pending write rejected'); END;").unwrap();
    assert!(
        bx.replace_outbound_snapshot(replacement(
            "initial",
            snapshot("rev-b", NetworkMode::Disabled)
        ))
        .await
        .is_err()
    );
    db.execute_batch("DROP TRIGGER reject_pending").unwrap();
    assert!(backend.calls.lock().unwrap().is_empty());
    assert!(control(bx).is_none());
    assert_eq!(bx.outbound_snapshot().await.unwrap(), previous);
    assert_eq!(
        backend
            .outbound_snapshot()
            .await
            .unwrap()
            .snapshot
            .revision
            .as_str(),
        "initial"
    );
}

#[tokio::test]
async fn outbound_revision_preserves_cloud_intent_after_persistence_failure() {
    let (fixture, backend) = fixture(Reply::Ack).await;
    let bx = &fixture.box_impl;
    let db = database(bx);
    reject_rev_b_confirmation(&db);
    let candidate = snapshot("rev-b", NetworkMode::Disabled);
    let result = bx
        .replace_outbound_snapshot(replacement("initial", candidate.clone()))
        .await;

    assert!(result.is_err());
    assert_eq!(backend.calls.lock().unwrap().len(), 1);
    assert_eq!(
        backend.outbound_snapshot().await.unwrap().snapshot,
        candidate
    );
    assert_eq!(
        bx.persisted_outbound().await.unwrap().revision.as_str(),
        "initial"
    );
    assert_eq!(control(bx).unwrap().pending.unwrap().candidate, candidate);
}

#[tokio::test]
async fn outbound_recovery_keeps_live_candidate_pending_if_confirmation_fails() {
    let (fixture, backend) = fixture(Reply::Ack).await;
    let bx = &fixture.box_impl;
    let handle = crate::litebox::NetworkHandle::new(bx.clone());
    set_fixture_boot(bx, chrono::Utc::now());
    let before = read_recovery(&handle).await;
    let boot = OutboundRevision::parse(before.boot_id.unwrap()).unwrap();
    let candidate = snapshot("rev-b", NetworkMode::Disabled);
    let request = replacement("initial", candidate.clone()).with_boot(boot);
    reject_rev_b_confirmation(&database(bx));

    assert!(matches!(
        replace(&handle, request).await,
        Err(BoxliteError::InvalidState(_))
    ));
    assert_eq!(
        read_snapshot(&handle).await.unwrap(),
        before.status.persisted
    );
    assert_eq!(control(bx).unwrap().pending.unwrap().candidate, candidate);
    assert_eq!(backend.observed.lock().unwrap().snapshot, candidate);
    assert_eq!(backend.calls.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn outbound_revision_preserves_live_policy_when_local_predecessor_differs() {
    let (fixture, backend) = fixture(Reply::Ack).await;
    let bx = &fixture.box_impl;
    backend.observed.lock().unwrap().snapshot = snapshot("other-live", NetworkMode::Disabled);
    let db = database(bx);
    reject_rev_b_confirmation(&db);
    let mut candidate = snapshot("rev-b", NetworkMode::Enabled);
    candidate.policy.allow_net = vec!["api.example.com".to_string()];
    let result = bx
        .replace_outbound_control(candidate.clone(), OutboundWrite::Complete)
        .await;

    assert!(result.is_err());
    assert_eq!(backend.calls.lock().unwrap().len(), 1);
    assert_eq!(
        backend.outbound_snapshot().await.unwrap().snapshot,
        candidate
    );
    assert_eq!(control(bx).unwrap().pending.unwrap().candidate, candidate);
}

#[tokio::test]
async fn outbound_revision_persistence_failure_restores_with_fresh_identity() {
    let (fixture, backend) = fixture(Reply::Ack).await;
    let bx = &fixture.box_impl;
    let db = database(bx);
    reject_rev_b_confirmation(&db);
    let result = bx
        .replace_outbound_control(
            snapshot("rev-b", NetworkMode::Disabled),
            OutboundWrite::Complete,
        )
        .await;
    db.execute_batch("DROP TRIGGER reject_candidate").unwrap();
    assert!(matches!(result, Err(BoxliteError::Database(_))));
    let restored = bx.outbound_snapshot().await.unwrap();
    assert_eq!(restored.policy, OutboundNetworkConfig::default());
    assert_ne!(restored.revision.as_str(), "initial");
    assert_ne!(restored.revision.as_str(), "rev-b");
    assert_eq!(
        backend.outbound_snapshot().await.unwrap().snapshot,
        restored
    );
    {
        let calls = backend.calls.lock().unwrap();
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[1].expected().as_str(), "rev-b");
        assert_eq!(calls[1].candidate(), &restored);
    }
    assert_eq!(
        bx.replace_outbound_snapshot(replacement(
            "initial",
            snapshot("rev-late", NetworkMode::Disabled)
        ))
        .await
        .unwrap(),
        OutboundReplaceOutcome::PreconditionFailed
    );
}

#[tokio::test]
async fn outbound_revision_cannot_restore_unrepresentable_predecessor() {
    let (fixture, backend) = fixture(Reply::Ack).await;
    let bx = &fixture.box_impl;
    let mut previous = snapshot("initial", NetworkMode::Enabled);
    previous.policy.allow_net = vec!["*.".to_string()];
    bx.runtime
        .box_manager
        .save_outbound(bx.id(), &previous.policy)
        .unwrap();
    backend.observed.lock().unwrap().snapshot = previous.clone();

    let db = database(bx);
    reject_rev_b_confirmation(&db);
    let candidate = snapshot("rev-b", NetworkMode::Disabled);
    let error = bx
        .replace_outbound_control(candidate.clone(), OutboundWrite::Complete)
        .await
        .unwrap_err();

    assert!(matches!(error, BoxliteError::InvalidState(_)));
    assert!(error.to_string().contains("application is uncertain"));
    assert_eq!(backend.calls.lock().unwrap().len(), 1);
    assert_eq!(
        backend.outbound_snapshot().await.unwrap().snapshot,
        candidate
    );
    assert_eq!(bx.persisted_outbound().await.unwrap(), previous);
    assert_eq!(control(bx).unwrap().pending.unwrap().candidate, candidate);
}

#[tokio::test]
async fn outbound_revision_stale_restoration_preserves_uncertainty() {
    let (fixture, backend) = fixture(Reply::Ack).await;
    let bx = &fixture.box_impl;
    backend.advance_after_ack.store(true, Ordering::SeqCst);
    let db = database(bx);
    reject_rev_b_confirmation(&db);
    let result = bx
        .replace_outbound_control(
            snapshot("rev-b", NetworkMode::Disabled),
            OutboundWrite::Complete,
        )
        .await;
    db.execute_batch("DROP TRIGGER reject_candidate").unwrap();
    assert!(result.unwrap_err().to_string().contains("uncertain"));
    assert_eq!(
        backend
            .outbound_snapshot()
            .await
            .unwrap()
            .snapshot
            .revision
            .as_str(),
        "newer-live"
    );
    assert_eq!(
        bx.outbound_snapshot().await.unwrap().revision.as_str(),
        "initial"
    );
    assert_eq!(
        control(bx)
            .unwrap()
            .pending
            .unwrap()
            .candidate
            .revision
            .as_str(),
        "rev-b"
    );
    assert_eq!(
        backend.calls.lock().unwrap().len(),
        2,
        "conditional restoration fell back to an unchecked update"
    );
}

#[tokio::test]
async fn outbound_revision_recovers_completed_pending_attempt_before_next_precondition() {
    let (fixture, backend) = fixture(Reply::Pending).await;
    let bx = &fixture.box_impl;
    let candidate = snapshot("rev-b", NetworkMode::Disabled);
    assert!(
        bx.replace_outbound_snapshot(replacement("initial", candidate.clone()))
            .await
            .is_err()
    );
    backend.observed.lock().unwrap().application_state = OutboundApplicationState::Confirmed;
    assert_eq!(
        bx.replace_outbound_snapshot(replacement(
            "initial",
            snapshot("rev-c", NetworkMode::Enabled)
        ))
        .await
        .unwrap(),
        OutboundReplaceOutcome::PreconditionFailed
    );
    assert_eq!(bx.outbound_snapshot().await.unwrap(), candidate);
    assert!(control(bx).unwrap().pending.is_none());
    assert_eq!(backend.calls.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn outbound_revision_recovers_earlier_candidate_after_uncertain_successor() {
    let (fixture, backend) = fixture(Reply::Delayed).await;
    let bx = &fixture.box_impl;
    let earlier = snapshot("rev-b", NetworkMode::Disabled);
    assert!(
        bx.replace_outbound_snapshot(replacement("initial", earlier.clone()))
            .await
            .is_err()
    );

    *backend.reply.lock().unwrap() = Reply::BeforeApply;
    assert!(
        bx.update_outbound(OutboundNetworkConfig::default())
            .await
            .is_err()
    );
    let late = backend.late.lock().unwrap().take().unwrap();
    backend.release.add_permits(1);
    assert!(
        late.await.unwrap(),
        "the earlier CAS must win on the backend"
    );
    assert_eq!(backend.outbound_snapshot().await.unwrap().snapshot, earlier);

    let next = bx
        .replace_outbound_snapshot(replacement(
            "initial",
            snapshot("rev-d", NetworkMode::Enabled),
        ))
        .await;
    assert_eq!(
        bx.outbound_snapshot().await.unwrap(),
        earlier,
        "the earlier backend winner must become the durable snapshot"
    );
    assert_eq!(next.unwrap(), OutboundReplaceOutcome::PreconditionFailed);
    assert_eq!(backend.calls.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn outbound_revision_does_not_reserve_an_oversized_update() {
    let (fixture, backend) = fixture(Reply::Ack).await;
    let bx = &fixture.box_impl;
    let oversized = OutboundNetworkConfig {
        allow_net: vec!["api.example.com".to_string(); 5_000],
        ..Default::default()
    };

    let error = bx.update_outbound(oversized).await.unwrap_err();
    assert!(backend.calls.lock().unwrap().is_empty());
    assert!(control(bx).is_none());
    assert!(matches!(error, BoxliteError::InvalidArgument(_)));
}

#[tokio::test]
async fn outbound_revision_keeps_applied_identity_if_restoration_exceeds_wire_limit() {
    let (fixture, backend) = fixture(Reply::Ack).await;
    let bx = &fixture.box_impl;
    let mut predecessor = snapshot("initial", NetworkMode::Enabled);
    predecessor.policy.allow_net = vec!["api.example.com".to_string(); 5_000];
    bx.runtime
        .box_manager
        .save_outbound(bx.id(), &predecessor.policy)
        .unwrap();
    backend.observed.lock().unwrap().snapshot = predecessor;

    let db = database(bx);
    reject_rev_b_confirmation(&db);
    let candidate = snapshot("rev-b", NetworkMode::Disabled);
    let result = bx
        .replace_outbound_control(candidate.clone(), OutboundWrite::Complete)
        .await;
    db.execute_batch("DROP TRIGGER reject_candidate").unwrap();
    assert_eq!(
        backend.calls.lock().unwrap().len(),
        1,
        "an unsendable restoration must never be dispatched"
    );
    let error = result.unwrap_err();
    assert!(matches!(error, BoxliteError::InvalidState(_)));
    assert!(error.to_string().contains("application is uncertain"));
    assert_eq!(control(bx).unwrap().pending.unwrap().candidate, candidate);

    let next = replacement("initial", snapshot("rev-next", NetworkMode::Enabled));
    assert_eq!(
        bx.replace_outbound_snapshot(next).await.unwrap(),
        OutboundReplaceOutcome::PreconditionFailed
    );
    assert_eq!(bx.persisted_outbound().await.unwrap(), candidate);
    assert!(control(bx).unwrap().pending.is_none());
}

#[tokio::test]
async fn outbound_revision_can_advance_when_failed_enables_fill_history() {
    let (fixture, backend) = fixture(Reply::Ack).await;
    let bx = &fixture.box_impl;
    let disabled = snapshot("disabled-a", NetworkMode::Disabled);
    assert_eq!(
        bx.replace_outbound_snapshot(replacement("initial", disabled.clone()))
            .await
            .unwrap(),
        OutboundReplaceOutcome::Applied
    );

    *backend.reply.lock().unwrap() = Reply::NicFailure;
    for _ in 0..16 {
        assert!(
            bx.update_outbound(OutboundNetworkConfig::default())
                .await
                .is_err()
        );
    }
    bx.update_outbound(disabled.policy.clone()).await.unwrap();

    let persisted = bx.persisted_outbound().await.unwrap();
    let calls = backend.calls.lock().unwrap();
    assert_eq!(
        calls.len(),
        19,
        "the update must dispatch a fence before the requested policy"
    );
    assert_eq!(calls[17].expected(), &disabled.revision);
    assert_eq!(calls[17].candidate().policy, disabled.policy);
    assert_eq!(calls[18].expected(), &calls[17].candidate().revision);
    assert_eq!(persisted, *calls[18].candidate());
}

#[tokio::test]
async fn outbound_revision_at_capacity_can_replace_an_oversized_installed_policy() {
    let rules = vec!["api.example.com".to_string(); 5_000];
    assert!(serde_json::to_vec(&rules).unwrap().len() > 64 * 1024);
    replace_installed_policy_at_capacity(rules).await;
}

#[tokio::test]
async fn outbound_revision_at_capacity_can_replace_an_unrepresentable_installed_policy() {
    replace_installed_policy_at_capacity(vec!["*.".to_string()]).await;
}

async fn replace_installed_policy_at_capacity(rules: Vec<String>) {
    let (fixture, backend) = fixture(Reply::BeforeApply).await;
    let bx = &fixture.box_impl;
    let mut installed = snapshot("initial", NetworkMode::Enabled);
    installed.policy.allow_net = rules;
    backend.observed.lock().unwrap().snapshot = installed;

    for _ in 0..16 {
        assert!(
            bx.update_outbound(OutboundNetworkConfig::default())
                .await
                .is_err()
        );
    }
    *backend.reply.lock().unwrap() = Reply::Ack;
    let replacement = snapshot("unused", NetworkMode::Disabled).policy;
    bx.update_outbound(replacement.clone()).await.unwrap();

    let persisted = bx.persisted_outbound().await.unwrap();
    let calls = backend.calls.lock().unwrap();
    assert_eq!(calls.len(), 18);
    assert_eq!(calls[16].expected().as_str(), "initial");
    assert_eq!(calls[16].candidate().policy, replacement);
    assert_eq!(calls[17].expected(), &calls[16].candidate().revision);
    assert_eq!(persisted, *calls[17].candidate());
}

#[tokio::test]
async fn outbound_revision_does_not_replay_a_different_saved_capacity_policy() {
    let (fixture, backend) = fixture(Reply::BeforeApply).await;
    let bx = &fixture.box_impl;
    let mut observed = snapshot("initial", NetworkMode::Enabled);
    observed.policy.allow_net = vec!["api.example.com".to_string(); 5_000];
    backend.observed.lock().unwrap().snapshot = observed.clone();

    for _ in 0..16 {
        assert!(
            bx.update_outbound(OutboundNetworkConfig::default())
                .await
                .is_err()
        );
    }
    let earlier = snapshot("unused", NetworkMode::Disabled).policy;
    assert!(bx.update_outbound(earlier.clone()).await.is_err());
    let saved = control(bx).unwrap().pending.unwrap();
    assert!(saved.fence);
    assert_eq!(saved.candidate.policy, earlier);
    assert_eq!(backend.calls.lock().unwrap().len(), 17);

    backend.bounded_retry.store(true, Ordering::SeqCst);
    *backend.reply.lock().unwrap() = Reply::Ack;
    let result = bx.update_outbound(OutboundNetworkConfig::default()).await;

    assert!(matches!(result, Err(BoxliteError::InvalidState(_))));
    assert_eq!(backend.calls.lock().unwrap().len(), 17);
    assert_eq!(
        backend.outbound_snapshot().await.unwrap().snapshot,
        observed
    );
    assert_eq!(control(bx).unwrap().pending.unwrap(), saved);
}

#[tokio::test]
async fn outbound_revision_reuses_the_reserved_identity_for_a_bounded_retry() {
    let (fixture, backend) = fixture(Reply::BeforeApply).await;
    let bx = &fixture.box_impl;
    backend.bounded_retry.store(true, Ordering::SeqCst);
    let proposed = snapshot("unused", NetworkMode::Disabled).policy;
    for _ in 0..16 {
        assert!(bx.update_outbound(proposed.clone()).await.is_err());
    }
    let reserved = backend.calls.lock().unwrap().last().unwrap().clone();
    assert!(bx.update_outbound(proposed.clone()).await.is_err());
    assert_eq!(
        control(bx).unwrap().pending.unwrap().candidate,
        *reserved.candidate(),
        "a failed bounded retry must keep the original reserved identity"
    );

    *backend.reply.lock().unwrap() = Reply::Ack;
    bx.update_outbound(proposed).await.unwrap();
    let persisted = bx.persisted_outbound().await.unwrap();
    let calls = backend.calls.lock().unwrap();
    assert_eq!(calls.len(), 18);
    for retry in &calls[16..] {
        assert_eq!(retry.expected(), reserved.expected());
        assert_eq!(retry.candidate(), reserved.candidate());
    }
    assert_eq!(persisted, *reserved.candidate());
    assert!(control(bx).unwrap().pending.is_none());
}

#[tokio::test]
async fn outbound_revision_restart_at_capacity_requires_verified_process_identity() {
    for tagged in [true, false] {
        let (fixture, backend) = fixture(Reply::Pending).await;
        let bx = &fixture.box_impl;
        let mut state = bx.runtime.box_manager.update_box(bx.id()).unwrap();
        if tagged {
            state.pid = Some(4111);
            bx.runtime.box_manager.save_box(bx.id(), &state).unwrap();
            *bx.state.write() = state.clone();
        }
        let disabled = snapshot("rev-b", NetworkMode::Disabled);
        assert!(
            bx.replace_outbound_snapshot(replacement("initial", disabled.clone()))
                .await
                .is_err()
        );
        *backend.reply.lock().unwrap() = Reply::BeforeApply;
        for _ in 0..16 {
            assert!(
                bx.update_outbound(OutboundNetworkConfig::default())
                    .await
                    .is_err()
            );
        }

        state.pid = Some(4111);
        state.started_at = state
            .started_at
            .map(|time| time + chrono::Duration::seconds(1));
        bx.runtime.box_manager.save_box(bx.id(), &state).unwrap();
        let rebooted = BoxImpl::new(
            bx.config.clone(),
            state,
            bx.runtime.clone(),
            bx.runtime.shutdown_token.child_token(),
        );
        let original = bx.live.get().unwrap();
        assert!(
            rebooted
                .live
                .set(LiveState::new(
                    std::sync::Arc::new(std::sync::Mutex::new(Box::new(InfoTestHandler(0)))),
                    original.guest_session.clone(),
                    Some(Box::new(backend.clone())),
                    None,
                    BoxMetricsStorage::new(),
                    Disk::new(
                        rebooted.layout.disks_dir().join("rebooted.qcow2"),
                        DiskFormat::Qcow2,
                        true
                    ),
                    None,
                    #[cfg(target_os = "linux")]
                    None,
                ))
                .is_ok()
        );
        *backend.observed.lock().unwrap() = OutboundSnapshotStatus {
            snapshot: snapshot("initial", NetworkMode::Enabled),
            application_state: OutboundApplicationState::Confirmed,
        };

        *backend.reply.lock().unwrap() = Reply::Delayed;
        assert!(
            rebooted
                .update_outbound(disabled.policy.clone())
                .await
                .is_err()
        );
        let call = backend.calls.lock().unwrap().last().unwrap().clone();
        assert_eq!(call.expected().as_str(), "initial");
        assert_eq!(
            call.candidate().policy.mode,
            if tagged {
                NetworkMode::Disabled
            } else {
                NetworkMode::Enabled
            },
            "untagged history requires a same-mode fence even when the VM restarted",
        );
        let retains_original_candidate: bool = database(bx)
            .query_row(
                "SELECT EXISTS (SELECT 1 FROM json_tree(json_extract(box_state.json, '$.outbound_control')) \
                 WHERE key = 'revision' AND value = 'rev-b') FROM box_state WHERE id = ?1",
                [bx.id().as_str()],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(retains_original_candidate, !tagged, "{:?}", control(bx));

        if !tagged {
            let calls = backend.calls.lock().unwrap().len();
            assert!(
                rebooted
                    .update_outbound(disabled.policy.clone())
                    .await
                    .is_err()
            );
            assert_eq!(
                backend.calls.lock().unwrap().len(),
                calls,
                "old backends cannot repeat an unanswered fence"
            );
        }
        let late = backend.late.lock().unwrap().take().unwrap();
        backend.release.add_permits(1);
        assert!(late.await.unwrap());
        *backend.reply.lock().unwrap() = Reply::Ack;
        rebooted
            .update_outbound(disabled.policy.clone())
            .await
            .unwrap();
        assert_eq!(
            rebooted.persisted_outbound().await.unwrap().policy,
            disabled.policy
        );
    }
}

#[tokio::test]
async fn outbound_revision_waits_for_an_eligible_restoration() {
    let (fixture, backend) = fixture(Reply::DelayedRestoration).await;
    let bx = &fixture.box_impl;
    let db = database(bx);
    reject_rev_b_confirmation(&db);
    let candidate = snapshot("rev-b", NetworkMode::Disabled);
    assert!(
        bx.replace_outbound_control(candidate.clone(), OutboundWrite::Complete)
            .await
            .is_err()
    );
    db.execute_batch("DROP TRIGGER reject_candidate").unwrap();
    assert_eq!(
        backend.outbound_snapshot().await.unwrap().snapshot,
        candidate
    );
    assert_eq!(backend.calls.lock().unwrap().len(), 2);

    let next = replacement("initial", snapshot("rev-c", NetworkMode::Enabled));
    assert!(
        matches!(
            bx.replace_outbound_snapshot(next.clone()).await,
            Err(BoxliteError::InvalidState(_))
        ),
        "exact readback of B cannot settle it while a queued restoration expects B",
    );
    assert_eq!(
        bx.persisted_outbound().await.unwrap().revision.as_str(),
        "initial"
    );
    let late = backend.late.lock().unwrap().take().unwrap();
    backend.release.add_permits(1);
    assert!(late.await.unwrap());
    let restored = backend.outbound_snapshot().await.unwrap().snapshot;
    assert_eq!(
        bx.replace_outbound_snapshot(next).await.unwrap(),
        OutboundReplaceOutcome::PreconditionFailed,
    );
    assert_eq!(bx.persisted_outbound().await.unwrap(), restored);
    assert_eq!(backend.calls.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn outbound_revision_serializes_competing_writers_under_the_existing_lock() {
    let (fixture, backend) = fixture(Reply::Held).await;
    let bx = &fixture.box_impl;
    let first = bx.replace_outbound_snapshot(replacement(
        "initial",
        snapshot("rev-b", NetworkMode::Disabled),
    ));
    tokio::pin!(first);
    tokio::select! {
        entered = tokio::time::timeout(Duration::from_secs(2), backend.entered.notified()) => {
            entered.expect("first writer did not reach backend");
        }
        result = &mut first => panic!("first writer finished before its reply was released: {result:?}"),
    }
    let second = bx.replace_outbound_snapshot(replacement(
        "initial",
        snapshot("rev-c", NetworkMode::Enabled),
    ));
    tokio::pin!(second);
    assert!(
        futures::poll!(&mut second).is_pending(),
        "second writer bypassed Runtime ownership"
    );
    backend.release.add_permits(1);
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(2), &mut first)
            .await
            .unwrap()
            .unwrap(),
        OutboundReplaceOutcome::Applied
    );
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(2), &mut second)
            .await
            .unwrap()
            .unwrap(),
        OutboundReplaceOutcome::PreconditionFailed
    );
    assert_eq!(backend.calls.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn outbound_revision_restoration_persistence_failure_retains_pending_evidence() {
    let (fixture, backend) = fixture(Reply::Ack).await;
    let bx = &fixture.box_impl;
    let db = database(bx);
    db.execute_batch("CREATE TRIGGER reject_confirmation BEFORE UPDATE ON box_state WHEN json_extract(NEW.json, '$.outbound_control.pending') IS NULL BEGIN SELECT RAISE(ABORT, 'confirmation rejected'); END;").unwrap();
    let error = bx
        .replace_outbound_control(
            snapshot("rev-b", NetworkMode::Disabled),
            OutboundWrite::Complete,
        )
        .await
        .unwrap_err();
    db.execute_batch("DROP TRIGGER reject_confirmation")
        .unwrap();
    assert!(error.to_string().contains("restoration persistence failed"));
    assert!(error.to_string().contains("uncertain"));
    let observed = backend.outbound_snapshot().await.unwrap();
    assert_eq!(
        control(bx).unwrap().pending.unwrap().candidate,
        observed.snapshot,
        "the acknowledged restoration needs its own durable identity"
    );
    assert_eq!(observed.snapshot.policy, OutboundNetworkConfig::default());
    assert_ne!(observed.snapshot.revision.as_str(), "initial");
    assert_eq!(
        bx.outbound_snapshot().await.unwrap().revision.as_str(),
        "initial"
    );
    bx.update_outbound(OutboundNetworkConfig::default())
        .await
        .unwrap();
    assert_eq!(
        bx.outbound_snapshot().await.unwrap(),
        backend.outbound_snapshot().await.unwrap().snapshot
    );
    assert!(control(bx).unwrap().pending.is_none());
}

#[tokio::test]
async fn outbound_revision_old_backend_compatibility_cannot_downgrade_versioned_state() {
    let (fixture, backend) = fixture(Reply::Unsupported).await;
    let bx = &fixture.box_impl;
    assert!(matches!(
        bx.replace_outbound_snapshot(replacement(
            "initial",
            snapshot("rev-b", NetworkMode::Disabled)
        ))
        .await,
        Err(BoxliteError::Unsupported(_))
    ));
    assert_eq!(backend.legacy_calls.load(Ordering::SeqCst), 0);
    bx.update_outbound(OutboundNetworkConfig {
        mode: NetworkMode::Disabled,
        ..Default::default()
    })
    .await
    .unwrap();
    assert_eq!(backend.legacy_calls.load(Ordering::SeqCst), 1);
    assert!(control(bx).is_none());
    bx.runtime
        .box_manager
        .save_outbound_control(
            bx.id(),
            Some(&OutboundControl::settled(OutboundRevision::initial())),
            None,
        )
        .await
        .unwrap();
    assert!(matches!(
        bx.update_outbound(OutboundNetworkConfig::default()).await,
        Err(BoxliteError::Unsupported(_))
    ));
    assert_eq!(backend.legacy_calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn outbound_status_does_not_wait_for_a_pending_writer() {
    let (fixture, backend) = fixture(Reply::Held).await;
    let bx = &fixture.box_impl;
    let facade = crate::litebox::NetworkHandle::new(bx.clone());
    let first = replace(
        &facade,
        replacement("initial", snapshot("rev-b", NetworkMode::Disabled)),
    );
    tokio::pin!(first);
    tokio::select! {
        entered = tokio::time::timeout(Duration::from_secs(2), backend.entered.notified()) => {
            entered.expect("first writer did not reach backend");
        }
        result = &mut first => panic!("first writer finished before its reply was released: {result:?}"),
    }
    let status = tokio::time::timeout(Duration::from_secs(1), read_status(&facade)).await;
    let persisted = tokio::time::timeout(Duration::from_secs(1), read_snapshot(&facade)).await;
    backend.release.add_permits(1);
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(2), &mut first)
            .await
            .unwrap()
            .unwrap(),
        OutboundReplaceOutcome::Applied
    );
    let status = status.expect("status waited for the update lock").unwrap();
    assert_eq!(
        status.application_state,
        OutboundApplicationState::Uncertain
    );
    assert_eq!(status.pending_revision.unwrap().as_str(), "rev-b");
    assert_eq!(status.persisted.revision.as_str(), "initial");
    assert_eq!(
        persisted
            .expect("persisted read waited for the update lock")
            .unwrap()
            .revision
            .as_str(),
        "initial"
    );
    assert_eq!(
        read_status(&facade).await.unwrap().application_state,
        OutboundApplicationState::Confirmed
    );
}

#[tokio::test]
async fn outbound_status_reports_confirmed_candidate_as_uncertain_until_persisted() {
    let (fixture, backend) = fixture(Reply::Pending).await;
    let bx = &fixture.box_impl;
    assert!(
        bx.replace_outbound_snapshot(replacement(
            "initial",
            snapshot("rev-b", NetworkMode::Disabled)
        ))
        .await
        .is_err()
    );
    let status = bx.outbound_status().await.unwrap().status;
    assert_eq!(status.application_state, OutboundApplicationState::Pending);
    backend.observed.lock().unwrap().application_state = OutboundApplicationState::Confirmed;
    let db = database(bx);
    db.execute_batch("CREATE TRIGGER reject_status_writes BEFORE UPDATE ON box_state BEGIN SELECT RAISE(ABORT, 'GET changed state'); END;").unwrap();
    let status = bx.outbound_status().await.unwrap().status;
    let persisted = bx.outbound_snapshot().await.unwrap();
    db.execute_batch("DROP TRIGGER reject_status_writes")
        .unwrap();
    assert_eq!(
        status.application_state,
        OutboundApplicationState::Uncertain
    );
    assert_eq!(status.persisted.revision.as_str(), "initial");
    assert_eq!(status.observed.unwrap().snapshot.revision.as_str(), "rev-b");
    assert_eq!(persisted.revision.as_str(), "initial");
    assert!(
        control(bx).unwrap().pending.is_some(),
        "GET reconciled a pending attempt"
    );
}

#[tokio::test]
async fn outbound_status_preserves_failures_and_does_not_confirm_stored_configuration_alone() {
    let (fixture, backend) = fixture(Reply::ReadError).await;
    let bx = &fixture.box_impl;
    let status = bx.outbound_status().await.unwrap().status;
    assert_eq!(
        status.application_state,
        OutboundApplicationState::Uncertain
    );
    assert!(status.observed.is_none());
    assert!(
        status
            .observation_error
            .unwrap()
            .contains("backend unavailable")
    );
    *backend.reply.lock().unwrap() = Reply::Unsupported;
    assert!(matches!(
        bx.outbound_status().await,
        Err(BoxliteError::Unsupported(_))
    ));
    *backend.reply.lock().unwrap() = Reply::Ack;
    backend.observed.lock().unwrap().snapshot = snapshot("divergent", NetworkMode::Disabled);
    assert_eq!(
        bx.outbound_status().await.unwrap().status.application_state,
        OutboundApplicationState::Uncertain
    );
}

#[tokio::test]
async fn outbound_status_does_not_boot_a_stopped_handle_or_use_an_older_live_epoch() {
    let (fixture, backend) = fixture(Reply::Unsupported).await;
    let bx = &fixture.box_impl;
    let mut state = bx.runtime.box_manager.update_box(bx.id()).unwrap();
    state.started_at = state
        .started_at
        .map(|value| value + chrono::Duration::seconds(1));
    bx.runtime.box_manager.save_box(bx.id(), &state).unwrap();
    let status = bx.outbound_status().await.unwrap().status;
    assert!(status.observed.is_none());
    assert!(status.observation_error.unwrap().contains("earlier VM"));
    state.force_status(BoxStatus::Stopped);
    bx.runtime.box_manager.save_box(bx.id(), &state).unwrap();
    let recovered = BoxImpl::new(
        bx.config.clone(),
        state,
        bx.runtime.clone(),
        bx.runtime.shutdown_token.child_token(),
    );
    assert!(!recovered.live.initialized());
    let recovery = recovered.outbound_status().await.unwrap();
    assert!(recovery.boot_id.is_none());
    assert!(
        serde_json::to_value(&recovery)
            .unwrap()
            .get("boot_id")
            .is_none()
    );
    let status = recovery.status;
    assert_eq!(
        status.application_state,
        OutboundApplicationState::Uncertain
    );
    assert!(status.observation_error.unwrap().contains("not running"));
    assert!(!recovered.live.initialized());
    assert!(backend.calls.lock().unwrap().is_empty());
}

#[tokio::test]
async fn outbound_status_discards_a_reply_after_the_vm_run_changes() {
    let (fixture, backend) = fixture(Reply::HeldStatus).await;
    let bx = &fixture.box_impl;
    let read = bx.outbound_status();
    tokio::pin!(read);
    tokio::select! {
        _ = backend.entered.notified() => {}
        result = &mut read => panic!("status finished before the backend reply was released: {result:?}"),
    }

    let mut state = bx.runtime.box_manager.update_box(bx.id()).unwrap();
    state.started_at = state
        .started_at
        .map(|time| time + chrono::Duration::seconds(1));
    bx.runtime.box_manager.save_box(bx.id(), &state).unwrap();
    backend.release.add_permits(1);

    let recovery = read.await.unwrap();
    assert!(recovery.boot_id.is_none());
    let status = recovery.status;
    assert_eq!(
        status.application_state,
        OutboundApplicationState::Uncertain
    );
    assert!(status.observed.is_none());
}

#[tokio::test]
async fn outbound_status_discards_observation_when_same_boot_gains_pending_write() {
    let (fixture, backend) = fixture(Reply::HeldStatus).await;
    let bx = &fixture.box_impl;
    set_fixture_boot(bx, chrono::Utc::now());
    let network = crate::litebox::NetworkHandle::new(bx.clone());
    let read = read_recovery(&network);
    tokio::pin!(read);
    tokio::select! {
        _ = backend.entered.notified() => {}
        result = &mut read => panic!("expected an in-flight read: {result:?}"),
    }

    *backend.reply.lock().unwrap() = Reply::BeforeApply;
    let candidate = snapshot("rev-b", NetworkMode::Disabled);
    let request = replacement("initial", candidate.clone());
    assert!(replace(&network, request).await.is_err());
    assert_eq!(control(bx).unwrap().pending.unwrap().candidate, candidate);
    backend.release.add_permits(1);

    let recovery = read.await;
    assert!(recovery.boot_id.is_none());
    let status = recovery.status;
    assert!(status.observed.is_none());
    assert_eq!(
        status.application_state,
        OutboundApplicationState::Uncertain
    );
    assert_eq!(status.persisted.revision.as_str(), "initial");
    assert_eq!(status.pending_revision, Some(candidate.revision));
}

#[tokio::test]
async fn outbound_failed_observation_across_restart_cannot_confirm_the_new_boot() {
    tokio::time::pause();
    for reply in [Reply::HeldReadError, Reply::NoStatus] {
        let (fixture, backend) = fixture(Reply::Ack).await;
        let bx = &fixture.box_impl;
        let network = crate::litebox::NetworkHandle::new(bx.clone());
        let started = chrono::Utc::now();
        set_fixture_boot(bx, started);
        let original = read_recovery(&network).await.boot_id.unwrap();
        *backend.reply.lock().unwrap() = reply;
        let pending = read_recovery(&network);
        tokio::pin!(pending);
        tokio::select! {
            _ = backend.entered.notified() => {}
            result = &mut pending => panic!("expected an in-flight read: {result:?}"),
        }
        set_fixture_boot(bx, started + chrono::Duration::seconds(1));
        backend.release.add_permits(1);
        let recovery = pending.await;
        let status = recovery.status;
        assert_eq!(
            status.application_state,
            OutboundApplicationState::Uncertain
        );
        assert!(status.observed.is_none());
        assert_eq!(recovery.boot_id.as_deref(), Some(original.as_str()));
        let cause = if matches!(reply, Reply::NoStatus) {
            "timed out"
        } else {
            "backend unavailable"
        };
        assert!(status.observation_error.unwrap().contains(cause));
        *backend.reply.lock().unwrap() = Reply::Ack;
        let current = read_recovery(&network).await.boot_id.unwrap();
        assert_ne!(current, original);
        assert!(backend.calls.lock().unwrap().is_empty());
    }
}

#[tokio::test]
async fn outbound_status_omits_observation_when_exit_is_seen_before_the_stop_commit() {
    let (fixture, backend) = fixture(Reply::HeldStatus).await;
    let bx = &fixture.box_impl;
    let mut child = ChildGuard(
        std::process::Command::new("sleep")
            .arg("60")
            .spawn()
            .unwrap(),
    );
    let pid = child.0.id();
    let run = {
        let mut state = bx.state.write();
        state.pid = Some(pid);
        bx.runtime.box_manager.save_box(bx.id(), &state).unwrap();
        BoxRun::from_state(&state).unwrap()
    };
    *bx.live.get().unwrap().handler.lock().unwrap() = Box::new(InfoTestHandler(pid));
    bx.watch_running_box().unwrap();

    let locker = bx.runtime.box_locker(bx.id()).unwrap().unwrap();
    let admission = LockGuard::new_async(locker.as_ref()).await;
    let read = bx.outbound_status();
    tokio::pin!(read);
    tokio::select! {
        _ = backend.entered.notified() => {}
        result = &mut read => panic!("status finished before the backend reply was released: {result:?}"),
    }
    child.0.kill().unwrap();
    tokio::time::timeout(Duration::from_secs(2), async {
        while !bx.runtime.watchers.exit_observed(bx.id(), run) {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("watcher did not observe the exit");
    assert_eq!(
        bx.runtime.box_manager.update_box(bx.id()).unwrap().status,
        BoxStatus::Running
    );

    backend.release.add_permits(1);
    let recovery = read.await.unwrap();
    assert!(recovery.boot_id.is_none());
    let status = recovery.status;
    drop(admission);
    assert_eq!(
        status.application_state,
        OutboundApplicationState::Uncertain
    );
    assert!(status.observed.is_none());
}

#[tokio::test]
async fn outbound_status_reads_while_the_shared_connection_is_held() {
    let (fixture, _) = fixture(Reply::Ack).await;
    let bx = &fixture.box_impl;
    let db = bx.runtime.box_manager.db();
    let (held, acquired) = tokio::sync::oneshot::channel();
    let (release, released) = std::sync::mpsc::channel();
    let holder = std::thread::spawn(move || {
        let _connection = db.conn();
        held.send(()).unwrap();
        released.recv_timeout(Duration::from_secs(3)).is_ok()
    });
    acquired.await.unwrap();

    let network = crate::litebox::NetworkHandle::new(bx.clone());
    let status = read_status(&network).await;
    let persisted = read_snapshot(&network).await;
    let updated = replace(
        &network,
        replacement("initial", snapshot("rev-b", NetworkMode::Disabled)),
    )
    .await;
    let _ = release.send(());
    assert!(
        holder.join().unwrap(),
        "outbound operations waited for SQLite's shared connection"
    );
    assert_eq!(
        status.unwrap().application_state,
        OutboundApplicationState::Confirmed
    );
    assert_eq!(persisted.unwrap().revision.as_str(), "initial");
    assert_eq!(updated.unwrap(), OutboundReplaceOutcome::Applied);
}

#[tokio::test]
async fn outbound_revision_on_an_adopted_handle_avoids_guest_attachment_and_shared_sqlite() {
    let (fixture, backend) = fixture(Reply::Ack).await;
    let bx = &fixture.box_impl;
    let state = bx.runtime.box_manager.update_box(bx.id()).unwrap();
    let adopted = BoxImpl::new(
        bx.config.clone(),
        state,
        bx.runtime.clone(),
        bx.runtime.shutdown_token.child_token(),
    );
    let db = bx.runtime.box_manager.db();
    let (held, acquired) = tokio::sync::oneshot::channel();
    let (release, released) = std::sync::mpsc::channel();
    let holder = std::thread::spawn(move || {
        let _connection = db.conn();
        held.send(()).unwrap();
        released.recv_timeout(Duration::from_secs(3)).is_ok()
    });
    acquired.await.unwrap();

    let candidate = snapshot("rev-b", NetworkMode::Disabled);
    let result = adopted
        .replace_outbound_snapshot(replacement("initial", candidate.clone()))
        .await;
    let _ = release.send(());
    assert!(
        holder.join().unwrap(),
        "outbound admission waited for SQLite's shared connection"
    );
    assert_eq!(result.unwrap(), OutboundReplaceOutcome::Applied);
    assert!(!adopted.live.initialized());
    assert_eq!(adopted.outbound_snapshot().await.unwrap(), candidate);
    assert_eq!(backend.calls.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn outbound_revision_retries_busy_reservation_without_blocking_readback() {
    let (fixture, backend) = fixture(Reply::HeldStatus).await;
    let bx = &fixture.box_impl;
    let db = database(bx);
    db.execute_batch("BEGIN IMMEDIATE").unwrap();
    tokio::time::pause();

    let candidate = snapshot("rev-b", NetworkMode::Disabled);
    let update = bx.replace_outbound_snapshot(replacement("initial", candidate.clone()));
    tokio::pin!(update);
    tokio::select! {
        _ = backend.entered.notified() => {}
        result = &mut update => panic!("update finished before reading backend state: {result:?}"),
    }
    *backend.reply.lock().unwrap() = Reply::Ack;
    backend.release.add_permits(1);
    let before_release = futures::poll!(&mut update);
    assert!(
        before_release.is_pending(),
        "busy reservation: {before_release:?}"
    );
    assert!(backend.calls.lock().unwrap().is_empty());
    assert_eq!(
        bx.outbound_status()
            .await
            .unwrap()
            .status
            .persisted
            .revision
            .as_str(),
        "initial"
    );

    db.execute_batch("ROLLBACK").unwrap();
    tokio::time::advance(Duration::from_millis(10)).await;
    assert_eq!(update.await.unwrap(), OutboundReplaceOutcome::Applied);
    assert_eq!(bx.persisted_outbound().await.unwrap(), candidate);
    assert_eq!(backend.calls.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn outbound_revision_retries_busy_confirmation_without_redispatch() {
    let (fixture, backend) = fixture(Reply::AppliedThenHeld).await;
    let bx = &fixture.box_impl;
    let candidate = snapshot("rev-b", NetworkMode::Disabled);
    let update = bx.replace_outbound_snapshot(replacement("initial", candidate.clone()));
    tokio::pin!(update);
    tokio::select! {
        _ = backend.entered.notified() => {}
        result = &mut update => panic!("update finished before acknowledgement: {result:?}"),
    }
    tokio::time::pause();
    let db = database(bx);
    db.execute_batch("BEGIN IMMEDIATE").unwrap();
    backend.release.add_permits(1);

    let before_release = futures::poll!(&mut update);
    assert!(
        before_release.is_pending(),
        "busy confirmation: {before_release:?}"
    );
    assert_eq!(
        bx.persisted_outbound().await.unwrap().revision.as_str(),
        "initial"
    );
    assert_eq!(control(bx).unwrap().pending.unwrap().candidate, candidate);

    db.execute_batch("ROLLBACK").unwrap();
    tokio::time::advance(Duration::from_millis(10)).await;
    assert_eq!(update.await.unwrap(), OutboundReplaceOutcome::Applied);
    assert_eq!(bx.persisted_outbound().await.unwrap(), candidate);
    assert_eq!(backend.calls.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn outbound_revision_cancels_busy_write_without_late_persistence() {
    for acknowledged in [false, true] {
        let (fixture, backend) = fixture(if acknowledged {
            Reply::AppliedThenHeld
        } else {
            Reply::HeldStatus
        })
        .await;
        let bx = &fixture.box_impl;
        let db = database(bx);
        let candidate = snapshot("rev-b", NetworkMode::Disabled);
        tokio::time::pause();
        {
            let update = bx.replace_outbound_snapshot(replacement("initial", candidate.clone()));
            tokio::pin!(update);
            tokio::select! {
                _ = backend.entered.notified() => {}
                result = &mut update => panic!("update finished before reaching the busy write: {result:?}"),
            }
            if !acknowledged {
                *backend.reply.lock().unwrap() = Reply::Ack;
            }
            db.execute_batch("BEGIN IMMEDIATE").unwrap();
            backend.release.add_permits(1);
            assert!(futures::poll!(&mut update).is_pending());
        }
        db.execute_batch("ROLLBACK").unwrap();
        tokio::time::advance(Duration::from_millis(200)).await;
        assert_eq!(
            bx.persisted_outbound().await.unwrap().revision.as_str(),
            "initial"
        );
        let pending = control(bx).and_then(|control| control.pending);
        assert_eq!(
            pending.map(|attempt| attempt.candidate),
            acknowledged.then_some(candidate)
        );
        assert_eq!(
            backend.calls.lock().unwrap().len(),
            usize::from(acknowledged)
        );
        tokio::time::resume();
    }
}

#[tokio::test]
async fn outbound_revision_leaves_legacy_busy_write_synchronous() {
    let (fixture, backend) = fixture(Reply::Unsupported).await;
    let bx = &fixture.box_impl;
    let db = database(bx);
    db.execute_batch("BEGIN IMMEDIATE").unwrap();
    tokio::time::pause();

    let start = tokio::time::Instant::now();
    let result = bx
        .update_outbound(snapshot("unused", NetworkMode::Disabled).policy)
        .await;
    assert!(matches!(result, Err(BoxliteError::Database(_))));
    assert_eq!(tokio::time::Instant::now(), start);
    assert_eq!(backend.legacy_calls.load(Ordering::SeqCst), 2);
    db.execute_batch("ROLLBACK").unwrap();
    assert!(control(bx).is_none());
}

#[tokio::test]
async fn outbound_status_returns_committed_policy_while_sqlite_rejects_a_busy_update() {
    let (fixture, backend) = fixture(Reply::Ack).await;
    let bx = &fixture.box_impl;
    let db = database(bx);
    db.execute_batch("BEGIN IMMEDIATE").unwrap();
    let (release, released) = std::sync::mpsc::channel();
    let writer = std::thread::spawn(move || {
        let released_by_test = released.recv_timeout(Duration::from_secs(3)).is_ok();
        db.execute_batch("ROLLBACK").unwrap();
        released_by_test
    });

    let candidate = snapshot("rev-b", NetworkMode::Disabled);
    let (observed, update) = tokio::join!(
        tokio::time::timeout(Duration::from_secs(1), bx.outbound_status()),
        bx.replace_outbound_snapshot(replacement("initial", candidate)),
    );
    let _ = release.send(());
    assert!(
        writer.join().unwrap(),
        "outbound mutation waited for a busy SQLite writer"
    );
    let observed = observed
        .expect("committed read should complete within one second")
        .unwrap()
        .status;
    assert_eq!(
        observed.application_state,
        OutboundApplicationState::Confirmed
    );
    assert_eq!(
        observed.persisted,
        snapshot("initial", NetworkMode::Enabled)
    );
    assert!(matches!(update, Err(BoxliteError::Database(_))));
    assert!(backend.calls.lock().unwrap().is_empty());
}

#[tokio::test]
async fn outbound_revision_preserves_pending_intent_when_sqlite_is_busy_after_ack() {
    let (fixture, backend) = fixture(Reply::AppliedThenHeld).await;
    let bx = &fixture.box_impl;
    let candidate = snapshot("rev-b", NetworkMode::Disabled);
    let update = bx.replace_outbound_control(candidate.clone(), OutboundWrite::Complete);
    tokio::pin!(update);
    tokio::select! {
        _ = backend.entered.notified() => {}
        result = &mut update => panic!("update finished before acknowledgement was released: {result:?}"),
    }

    let db = database(bx);
    db.execute_batch("BEGIN IMMEDIATE").unwrap();
    let (release, released) = std::sync::mpsc::channel();
    let writer = std::thread::spawn(move || {
        let released_by_test = released.recv_timeout(Duration::from_secs(3)).is_ok();
        db.execute_batch("ROLLBACK").unwrap();
        released_by_test
    });
    backend.release.add_permits(1);
    let result = update.await;
    let _ = release.send(());
    assert!(
        writer.join().unwrap(),
        "outbound persistence waited for SQLite's busy writer"
    );
    assert!(
        matches!(result, Err(BoxliteError::InvalidState(message)) if message.contains("application is uncertain")),
        "an acknowledged change must report uncertainty when neither the policy nor its restoration intent can be written"
    );
    assert_eq!(
        bx.persisted_outbound().await.unwrap().revision.as_str(),
        "initial"
    );
    assert_eq!(control(bx).unwrap().pending.unwrap().candidate, candidate);
    assert_eq!(
        backend.outbound_snapshot().await.unwrap().snapshot,
        candidate
    );
    assert_eq!(backend.calls.lock().unwrap().len(), 1);

    *backend.reply.lock().unwrap() = Reply::Ack;
    let next = snapshot("rev-c", NetworkMode::Enabled);
    assert_eq!(
        bx.replace_outbound_snapshot(replacement("rev-b", next.clone()))
            .await
            .unwrap(),
        OutboundReplaceOutcome::Applied
    );
    assert_eq!(bx.persisted_outbound().await.unwrap(), next);
    let calls = backend.calls.lock().unwrap();
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[1].candidate().revision.as_str(), "rev-c");
}

#[tokio::test]
async fn outbound_status_bounds_a_backend_that_never_returns() {
    let (fixture, backend) = fixture(Reply::NoStatus).await;
    tokio::time::pause();
    let status = fixture.box_impl.outbound_status();
    tokio::pin!(status);
    tokio::select! {
        biased;
        _ = backend.entered.notified() => {}
        result = &mut status => panic!("expected the backend read to remain in progress: {result:?}"),
    }
    tokio::time::advance(Duration::from_secs(9)).await;
    assert!(futures::poll!(&mut status).is_pending());
    tokio::time::advance(Duration::from_secs(1)).await;
    let status = status.await.unwrap().status;
    assert_eq!(
        status.application_state,
        OutboundApplicationState::Uncertain
    );
    assert!(status.observed.is_none());
    assert!(
        status
            .observation_error
            .unwrap()
            .contains("timed out after 10s")
    );
}
