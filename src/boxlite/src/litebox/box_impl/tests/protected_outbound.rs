//! Exact managed route updates against real SQLite and the gvproxy control socket.

use super::*;
use crate::litebox::protected_boot::{
    BootRecoveryGate, ProtectedBootAttempt, ProtectedBootKey, ProtectedBootState,
};
use crate::litebox::protected_outbound::{
    ProtectedRouteMaterial, ProtectedRouteOperation, ProtectedRouteReceipt, ProtectedRouteRequest,
    ProtectedRouteSnapshot, ProtectedRouteUpdate,
};
use crate::net::gvproxy::{GvproxyInstance, ManagedProxyIdentity, ManagedProxyUdpPhase};
use crate::net::{
    ManagedOutboundPolicy, ManagedOutboundSnapshot, OutboundReplacement, OutboundRevision,
    OutboundSnapshot,
};
use crate::runtime::backend::BoxNetworkBackend;
use crate::runtime::options::{OutboundNetworkConfig, OutboundUdpMode};
use crate::util::{PidRecord, process_start_time};

struct ManagedFixture {
    start: StartFixture,
    _bridge: GvproxyInstance,
    _child: ChildGuard,
    runner: OutboundRevision,
    baseline: ProtectedRouteSnapshot,
}

fn material(binding: ManagedProxyIdentity) -> ProtectedRouteMaterial {
    ProtectedRouteMaterial {
        binding,
        scheme: "https".into(),
        host: "8.8.8.8".into(),
        port: 443,
        credential: None,
    }
}

async fn managed_fixture() -> ManagedFixture {
    managed_fixture_with_udp(None).await
}

async fn managed_fixture_with_udp(udp: Option<OutboundUdpMode>) -> ManagedFixture {
    fixture_with_gate(true, udp).await
}

async fn fixture_with_gate(explicit: bool, udp: Option<OutboundUdpMode>) -> ManagedFixture {
    let runner = OutboundRevision::fresh();
    let key = ProtectedBootKey {
        runner_id: runner.clone(),
        attempt_id: OutboundRevision::fresh(),
        registration_id: Some(OutboundRevision::fresh()),
        registration_revision: Some(OutboundRevision::parse("7").unwrap()),
        policy: ManagedOutboundSnapshot {
            revision: OutboundRevision::fresh(),
            policy: ManagedOutboundPolicy::new(OutboundNetworkConfig::default(), udp),
        },
    };
    let child = ChildGuard(
        std::process::Command::new("sleep")
            .arg("120")
            .spawn()
            .unwrap(),
    );
    let pid = child.0.id();
    let boot = ProtectedBootAttempt {
        key,
        epoch: OutboundRevision::fresh(),
        confirmed: true,
        owner: Some(PidRecord {
            pid,
            start_time: Some(process_start_time(pid).unwrap()),
        }),
        spawning: true,
        recovery_gate: explicit.then(|| BootRecoveryGate {
            generation: OutboundRevision::fresh(),
            seal_requested: false,
            seal_confirmed: false,
            released: true,
            evidence: None,
        }),
    };
    let binding = boot.binding().unwrap();
    let gate = boot.gate_id();
    let baseline = ProtectedRouteSnapshot {
        snapshot: boot.key.policy.clone(),
        binding: Some(binding.clone()),
    };
    let route = material(binding).route(
        "https://resolver.example.com/dns-query".into(),
        "1.1.1.1:443".parse().unwrap(),
    );
    let mut bridge = None;
    let start = running_box_for_start_test_with_live(Arc::new(StartGate::default()), |bx, live| {
        let backend = bx.protected_bridge();
        let spec = backend.spec();
        std::fs::create_dir_all(spec.socket_path.parent().unwrap()).unwrap();
        let (instance, _) = GvproxyInstance::from_protected_network(
            &spec,
            &baseline.snapshot,
            Some(&route),
            gate.as_ref(),
        )
        .unwrap();
        live.network = Some(Arc::new(backend));
        bridge = Some(instance);
    })
    .await;
    let bx = &start.box_impl;
    let mut state = bx.state.read().clone();
    state.set_pid(Some(pid));
    bx.runtime.box_manager.save_box(bx.id(), &state).unwrap();
    *bx.state.write() = state;
    bx.runtime
        .box_manager
        .save_protected_boot(
            bx.id(),
            &ProtectedBootState {
                active: Some(boot),
                ..Default::default()
            },
        )
        .unwrap();
    if let Some(gate) = gate {
        bx.protected_bridge()
            .change_recovery_gate(
                &gate,
                &baseline.snapshot.revision,
                baseline.binding.as_ref(),
                crate::net::gvproxy::RecoveryGateAction::Release,
            )
            .await
            .unwrap();
    }

    ManagedFixture {
        start,
        _bridge: bridge.unwrap(),
        _child: child,
        runner,
        baseline,
    }
}

#[tokio::test]
async fn protected_outbound_sealed_udp_allows_verified_stop_reattachment_only() {
    use crate::litebox::protected_boot::ProtectedGateRequest;
    use crate::net::gvproxy::RecoveryGateAction;
    let fixture = managed_fixture_with_udp(Some(OutboundUdpMode::Proxy)).await;
    let bx = &fixture.start.box_impl;
    let load = || {
        bx.runtime
            .box_manager
            .protected_boot(bx.id())
            .unwrap()
            .unwrap()
            .active
            .unwrap()
    };
    let before = load();
    let gate = before.gate_id().unwrap();
    let status = fixture
        .request(ProtectedRouteOperation::Inspect)
        .await
        .unwrap();
    let generation = status.proxy_udp.unwrap().generation;
    let release = || ProtectedRouteOperation::ReleaseUdp {
        expected: fixture.baseline.clone(),
        generation: generation.clone(),
    };
    fixture.request(release()).await.unwrap();
    let sealed = bx
        .change_protected_gate(
            ProtectedGateRequest {
                key: before.key.clone(),
                epoch: gate.epoch,
                generation: gate.generation,
                outbound: None,
            },
            RecoveryGateAction::Seal,
        )
        .await
        .unwrap();
    assert!(sealed.sealed && sealed.closed);
    assert!(
        bx.protected_bridge()
            .managed_proxy_status()
            .await
            .unwrap()
            .proxy_udp
            .is_none()
    );
    assert!(
        bx.verify_protected_boot(&before, &fixture.baseline)
            .await
            .is_err()
    );
    assert!(fixture.request(release()).await.is_err());
    bx.verify_protected_boot(&load(), &fixture.baseline)
        .await
        .unwrap();
}

#[tokio::test]
async fn protected_outbound_udp_rollback_requires_restored_durability_and_new_generation() {
    for reject_restoration in [false, true] {
        let fixture = managed_fixture_with_udp(Some(OutboundUdpMode::Proxy)).await;
        let baseline = fixture
            .request(ProtectedRouteOperation::Inspect)
            .await
            .unwrap();
        let initial_udp = baseline.proxy_udp.unwrap();
        assert_eq!(initial_udp.phase, ManagedProxyUdpPhase::InstalledClosed);
        let open = fixture
            .request(ProtectedRouteOperation::ReleaseUdp {
                expected: fixture.baseline.clone(),
                generation: initial_udp.generation.clone(),
            })
            .await
            .unwrap();
        assert_eq!(open.proxy_udp.unwrap().phase, ManagedProxyUdpPhase::Open);

        let mut candidate = fixture.baseline.clone();
        candidate.snapshot.revision = OutboundRevision::fresh();
        let update = ProtectedRouteUpdate {
            reserved_at_ms: 42,
            attempt_id: OutboundRevision::fresh(),
            predecessor: fixture.baseline.clone(),
            candidate,
        };
        let bx = &fixture.start.box_impl;
        let db = rusqlite::Connection::open(bx.runtime.layout.db_dir().join("boxlite.db")).unwrap();
        db.execute_batch(&format!(
            "CREATE TRIGGER fail_candidate BEFORE UPDATE ON box_state
             WHEN json_extract(NEW.json, '$.outbound_control.revision') = '{}'
             BEGIN SELECT RAISE(ABORT, 'UDP candidate persistence failed'); END;",
            update.candidate.snapshot.revision,
        ))
        .unwrap();
        if reject_restoration {
            db.execute_batch(
                "CREATE TRIGGER fail_restore BEFORE UPDATE ON box_state
                 WHEN json_extract(NEW.json, '$.protected_boot.outbound.rollback') IS NOT NULL
                 BEGIN SELECT RAISE(ABORT, 'UDP restoration persistence failed'); END;",
            )
            .unwrap();
        }

        fixture
            .request(ProtectedRouteOperation::Prepare {
                update: update.clone(),
            })
            .await
            .unwrap();
        assert!(matches!(
            fixture
                .request(ProtectedRouteOperation::Apply {
                    attempt_id: update.attempt_id.clone(),
                    route: update.candidate.binding.clone().map(material),
                    predecessor_route: fixture.baseline.binding.clone().map(material),
                })
                .await,
            Err(BoxliteError::Database(_))
        ));
        let readback = fixture
            .request(ProtectedRouteOperation::Inspect)
            .await
            .unwrap();
        let restored = readback.installed.unwrap();
        let restored_udp = readback.proxy_udp.unwrap();
        assert_eq!(restored_udp.epoch, initial_udp.epoch);
        assert_eq!(restored_udp.phase, ManagedProxyUdpPhase::InstalledClosed);
        assert_ne!(restored_udp.generation, initial_udp.generation);
        assert_ne!(
            restored.snapshot.revision,
            fixture.baseline.snapshot.revision
        );
        assert_ne!(
            restored.snapshot.revision,
            update.candidate.snapshot.revision
        );

        let rejected = fixture
            .request(ProtectedRouteOperation::ReleaseUdp {
                expected: restored.clone(),
                generation: initial_udp.generation,
            })
            .await;
        assert!(rejected.is_err());
        let release = ProtectedRouteOperation::ReleaseUdp {
            expected: restored.clone(),
            generation: restored_udp.generation,
        };
        if reject_restoration {
            assert_eq!(readback.pending_attempt, Some(update.attempt_id));
            assert_eq!(readback.durable, fixture.baseline);
            assert!(fixture.request(release).await.is_err());
            let still_closed = fixture
                .request(ProtectedRouteOperation::Inspect)
                .await
                .unwrap();
            assert_eq!(
                still_closed.proxy_udp.unwrap().phase,
                ManagedProxyUdpPhase::InstalledClosed
            );
        } else {
            assert_eq!(readback.durable, restored);
            assert_eq!(readback.rollback.unwrap().failed, update);
            assert!(readback.pending_attempt.is_none());
            let opened = fixture.request(release).await.unwrap();
            assert_eq!(opened.proxy_udp.unwrap().phase, ManagedProxyUdpPhase::Open);
        }
    }
}

#[tokio::test]
async fn protected_boot_confirms_bridge_assigned_generation_for_its_epoch_only() {
    let fixture = fixture_with_gate(false, None).await;
    let bx = &fixture.start.box_impl;
    let mut boot = bx
        .runtime
        .box_manager
        .protected_boot(bx.id())
        .unwrap()
        .unwrap()
        .active
        .unwrap();
    bx.verify_protected_boot(&boot, &fixture.baseline)
        .await
        .unwrap();
    bx.protected_boot_receipt(&boot.key).await.unwrap();
    boot.confirmed = false;
    assert!(
        bx.verify_protected_boot(&boot, &fixture.baseline)
            .await
            .is_err(),
        "open bridge cannot confirm an uncommitted boot"
    );
    boot.confirmed = true;
    boot.epoch = OutboundRevision::fresh();
    assert!(
        bx.verify_protected_boot(&boot, &fixture.baseline)
            .await
            .is_err()
    );
}

impl ManagedFixture {
    async fn unbind_pending(&self) -> bool {
        self.start
            .box_impl
            .protected_bridge()
            .managed_proxy_status()
            .await
            .unwrap()
            .recovery_gate
            .unwrap()
            .unbind_pending
    }

    async fn request(
        &self,
        command: ProtectedRouteOperation,
    ) -> BoxliteResult<ProtectedRouteReceipt> {
        self.start
            .box_impl
            .protected_outbound(ProtectedRouteRequest {
                runner_id: self.runner.clone(),
                epoch: Some(self.baseline.binding.as_ref().unwrap().epoch.clone()),
                command,
                doh_url: "https://resolver.example.com/dns-query".into(),
                doh_address: "1.1.1.1:443".parse().unwrap(),
            })
            .await
    }

    fn unbind(&self, predecessor: ProtectedRouteSnapshot) -> ProtectedRouteUpdate {
        ProtectedRouteUpdate {
            reserved_at_ms: 42,
            attempt_id: OutboundRevision::fresh(),
            predecessor,
            candidate: ProtectedRouteSnapshot {
                snapshot: ManagedOutboundSnapshot {
                    policy: ManagedOutboundPolicy::new(OutboundNetworkConfig::default(), None),
                    revision: OutboundRevision::fresh(),
                },
                binding: None,
            },
        }
    }

    async fn apply_unbind(
        &self,
        update: &ProtectedRouteUpdate,
    ) -> BoxliteResult<ProtectedRouteReceipt> {
        self.request(ProtectedRouteOperation::Apply {
            attempt_id: update.attempt_id.clone(),
            route: None,
            predecessor_route: update.predecessor.binding.clone().map(material),
        })
        .await
    }
}

#[tokio::test]
async fn protected_outbound_unbind_fences_both_writes_until_exact_settlement() {
    let fixture = managed_fixture().await;
    let bx = &fixture.start.box_impl;
    let update = fixture.unbind(fixture.baseline.clone());
    fixture
        .request(ProtectedRouteOperation::Prepare {
            update: update.clone(),
        })
        .await
        .unwrap();
    // Drop the applying caller's receipt and settle using independent readback.
    drop(fixture.apply_unbind(&update).await.unwrap());
    let status = fixture
        .request(ProtectedRouteOperation::Inspect)
        .await
        .unwrap();
    assert_eq!(status.durable, update.candidate);
    assert!(!status.ordinary_pending);
    assert_eq!(status.last_applied.as_ref(), Some(&update));
    assert_eq!(status.installed.as_ref(), Some(&status.durable));
    assert_eq!(status.unbind_settlement.as_ref(), Some(&update.attempt_id));
    assert!(bx.has_protected_boot().await.unwrap());
    assert!(!status.settled_direct);
    assert!(fixture.unbind_pending().await);
    assert!(status.pending_attempt.is_none());

    let policy = OutboundNetworkConfig::default();
    let plain = OutboundReplacement::new(
        status.durable.snapshot.revision.clone(),
        OutboundSnapshot {
            policy: policy.clone(),
            revision: OutboundRevision::fresh(),
        },
    )
    .unwrap();
    assert!(
        bx.update_outbound(policy.clone())
            .await
            .unwrap_err()
            .to_string()
            .contains("complete authorized route")
    );
    assert!(
        bx.replace_outbound_snapshot(plain.clone())
            .await
            .unwrap_err()
            .to_string()
            .contains("complete authorized route")
    );
    assert!(
        fixture
            .request(ProtectedRouteOperation::SettleUnbind {
                attempt_id: update.attempt_id.clone(),
                revision: OutboundRevision::fresh(),
            })
            .await
            .is_err()
    );
    assert!(
        fixture
            .request(ProtectedRouteOperation::SettleUnbind {
                attempt_id: OutboundRevision::fresh(),
                revision: update.candidate.snapshot.revision.clone(),
            })
            .await
            .is_err()
    );
    assert!(fixture.unbind_pending().await);
    let settled = fixture
        .request(ProtectedRouteOperation::SettleUnbind {
            attempt_id: update.attempt_id.clone(),
            revision: update.candidate.snapshot.revision.clone(),
        })
        .await
        .unwrap();
    assert!(settled.unbind_settlement.is_none());
    assert!(settled.settled_direct);
    assert!(
        !bx.has_protected_boot().await.unwrap(),
        "settled direct Box still blocks ordinary lifecycle"
    );
    assert_eq!(settled.drained_attempt.as_ref(), Some(&update.attempt_id));
    assert!(
        !fixture.unbind_pending().await,
        "settlement left the bridge closed"
    );
    fixture
        .request(ProtectedRouteOperation::SettleUnbind {
            attempt_id: update.attempt_id.clone(),
            revision: update.candidate.snapshot.revision.clone(),
        })
        .await
        .unwrap();
    assert!(fixture.apply_unbind(&update).await.is_err());
    assert!(
        bx.replace_outbound_snapshot(plain).await.is_err(),
        "an unstamped command survived a managed bind and unbind"
    );
    assert!(
        bx.update_ordinary_outbound(policy.clone(), Some(41))
            .await
            .is_err()
    );
    let direct = OutboundNetworkConfig {
        allow_net: vec!["after-unbind.example".into()],
        ..policy
    };
    bx.update_ordinary_outbound(direct.clone(), Some(42))
        .await
        .unwrap();
    let next = fixture
        .request(ProtectedRouteOperation::Inspect)
        .await
        .unwrap();
    assert!(next.settled_direct);
    assert_eq!(next.durable.snapshot.policy.ordinary(), direct);
    assert_eq!(next.installed.as_ref(), Some(&next.durable));
}

#[tokio::test]
async fn protected_outbound_restoration_checks_lineage_before_replacing_unbind() {
    restore_pending_unbind(false).await;
}

#[tokio::test]
async fn protected_outbound_failed_restore_keeps_unsettled_direct_route_closed() {
    restore_pending_unbind(true).await;
}

async fn restore_pending_unbind(fail_write: bool) {
    let fixture = managed_fixture().await;
    let failed = fixture.unbind(fixture.baseline.clone());
    fixture
        .request(ProtectedRouteOperation::Prepare {
            update: failed.clone(),
        })
        .await
        .unwrap();
    fixture.apply_unbind(&failed).await.unwrap();
    let mut restored = fixture.baseline.clone();
    restored.snapshot.revision = OutboundRevision::fresh();
    let update = ProtectedRouteUpdate {
        reserved_at_ms: failed.reserved_at_ms,
        attempt_id: OutboundRevision::fresh(),
        predecessor: failed.candidate.clone(),
        candidate: restored.clone(),
    };
    let mut forged = failed.clone();
    forged.attempt_id = OutboundRevision::fresh();
    assert!(
        fixture
            .request(ProtectedRouteOperation::PrepareRestore {
                update: update.clone(),
                failed: forged
            })
            .await
            .is_err()
    );
    assert!(
        fixture
            .request(ProtectedRouteOperation::Prepare {
                update: update.clone()
            })
            .await
            .is_err()
    );
    let prepared = fixture
        .request(ProtectedRouteOperation::PrepareRestore {
            update: update.clone(),
            failed: failed.clone(),
        })
        .await
        .unwrap();
    assert_eq!(prepared.pending_attempt, Some(update.attempt_id.clone()));
    assert_eq!(prepared.unbind_settlement, Some(failed.attempt_id.clone()));
    assert!(
        fixture
            .request(ProtectedRouteOperation::SettleUnbind {
                attempt_id: failed.attempt_id.clone(),
                revision: failed.candidate.snapshot.revision.clone(),
            })
            .await
            .is_err()
    );
    if fail_write {
        reject_candidate_write(&fixture, &update);
    }
    let result = fixture
        .request(ProtectedRouteOperation::Apply {
            attempt_id: update.attempt_id,
            route: restored.binding.clone().map(material),
            predecessor_route: None,
        })
        .await;
    if fail_write {
        assert!(matches!(result, Err(BoxliteError::Database(_))));
        let status = fixture
            .request(ProtectedRouteOperation::Inspect)
            .await
            .unwrap();
        assert_eq!(status.unbind_settlement.as_ref(), Some(&failed.attempt_id));
        assert_eq!(status.installed.as_ref(), Some(&status.durable));
        assert!(status.durable.binding.is_none());
        assert!(
            fixture.unbind_pending().await,
            "failed restoration reopened direct traffic"
        );
        return;
    }
    let receipt = result.unwrap();
    assert_eq!(receipt.durable, restored);
    assert_eq!(receipt.installed, Some(restored));
    assert!(receipt.pending_attempt.is_none());
    assert!(receipt.unbind_settlement.is_none());
    assert!(fixture.apply_unbind(&failed).await.is_err());
}

fn reject_candidate_write(fixture: &ManagedFixture, update: &ProtectedRouteUpdate) {
    let bx = &fixture.start.box_impl;
    let db = rusqlite::Connection::open(bx.runtime.layout.db_dir().join("boxlite.db")).unwrap();
    db.execute_batch(&format!(
        "CREATE TRIGGER fail_candidate BEFORE UPDATE ON box_state
             WHEN json_extract(NEW.json, '$.outbound_control.revision') = '{}'
             BEGIN SELECT RAISE(ABORT, 'candidate persistence failed'); END;",
        update.candidate.snapshot.revision,
    ))
    .unwrap();
}

#[tokio::test]
async fn protected_outbound_rollback_requires_durable_same_epoch_proof() {
    for reject_restoration in [false, true] {
        let fixture = managed_fixture().await;
        let bx = &fixture.start.box_impl;
        let update = fixture.unbind(fixture.baseline.clone());
        reject_candidate_write(&fixture, &update);
        if reject_restoration {
            let db =
                rusqlite::Connection::open(bx.runtime.layout.db_dir().join("boxlite.db")).unwrap();
            db.execute_batch(
                "CREATE TRIGGER fail_restore BEFORE UPDATE ON box_state
                 WHEN json_extract(NEW.json, '$.protected_boot.outbound.rollback') IS NOT NULL
                 BEGIN SELECT RAISE(ABORT, 'restored persistence failed'); END;",
            )
            .unwrap();
        }
        fixture
            .request(ProtectedRouteOperation::Prepare {
                update: update.clone(),
            })
            .await
            .unwrap();
        assert!(matches!(
            fixture.apply_unbind(&update).await,
            Err(BoxliteError::Database(_))
        ));
        let readback = fixture
            .request(ProtectedRouteOperation::Inspect)
            .await
            .unwrap();
        if reject_restoration {
            assert_eq!(readback.pending_attempt.as_ref(), Some(&update.attempt_id));
            assert!(readback.rollback.is_none());
            assert_ne!(readback.installed.as_ref(), Some(&readback.durable));
            assert!(
                fixture
                    .request(ProtectedRouteOperation::Prepare {
                        update: fixture.unbind(readback.durable),
                    })
                    .await
                    .is_err()
            );
            continue;
        }
        let proof = readback.rollback.unwrap();
        assert_eq!(
            readback.epoch,
            fixture.baseline.binding.as_ref().unwrap().epoch
        );
        assert_eq!(proof.failed, update);
        assert_eq!(proof.restored, readback.durable);
        assert_eq!(readback.installed, Some(proof.restored.clone()));
        assert_eq!(proof.restored.binding, fixture.baseline.binding);
        assert_eq!(
            proof.restored.snapshot.policy,
            fixture.baseline.snapshot.policy
        );
        assert_ne!(
            proof.restored.snapshot.revision,
            fixture.baseline.snapshot.revision
        );
        assert!(readback.pending_attempt.is_none());
        assert!(
            fixture
                .request(ProtectedRouteOperation::Prepare {
                    update: update.clone()
                })
                .await
                .is_err()
        );
        assert!(fixture.apply_unbind(&update).await.is_err());

        let mut next = fixture.unbind(proof.restored);
        assert!(
            fixture
                .request(ProtectedRouteOperation::Prepare {
                    update: next.clone(),
                })
                .await
                .is_err()
        );
        next.reserved_at_ms += 1;
        fixture
            .request(ProtectedRouteOperation::Prepare {
                update: next.clone(),
            })
            .await
            .unwrap();
        assert_eq!(
            fixture.apply_unbind(&next).await.unwrap().durable,
            next.candidate
        );
    }
}
