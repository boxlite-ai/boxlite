use super::*;
use crate::reaper::ExitSlot;
use crate::service::exec::exec_handle::{ExecHandle, ExitStatus};
use crate::service::exec::output::{OutputStreamSummary, OutputTerminalSummary};
use crate::service::exec::state::ExecutionExit;
use boxlite_shared::ExecutionInfo;
use nix::unistd::{pipe, Pid};
use std::os::fd::OwnedFd;

fn metadata(id: &str) -> ExecutionInfo {
    ExecutionInfo {
        execution_id: id.into(),
        argv: vec!["sleep".into(), "3600".into()],
        started_at: 1000,
        tty: true,
        is_main_session: true,
        status: "running".into(),
    }
}

fn state_with_pipes(metadata: ExecutionInfo, exit: ExitSlot) -> (ExecutionState, Vec<OwnedFd>) {
    let (stdin_peer, stdin) = pipe().unwrap();
    let (stdout, stdout_peer) = pipe().unwrap();
    let (stderr, stderr_peer) = pipe().unwrap();
    let handle = ExecHandle::new(Pid::from_raw(25_000), stdin, stdout, Some(stderr)).unwrap();
    (
        ExecutionState::new_for_test(handle, exit).with_metadata(metadata),
        vec![stdin_peer, stdout_peer, stderr_peer],
    )
}

fn completed_state(metadata: ExecutionInfo) -> ExecutionState {
    state_with_pipes(metadata, ExitSlot::settled(ExitStatus::Code(7))).0
}

fn snapshot() -> TerminalSnapshot {
    TerminalSnapshot {
        exit: ExecutionExit {
            exit_code: 7,
            signal: 0,
            error_message: String::new(),
        },
        output: OutputTerminalSummary {
            stdout: OutputStreamSummary {
                enabled: true,
                total_bytes: 0,
            },
            stderr: OutputStreamSummary {
                enabled: true,
                total_bytes: 0,
            },
            reader_failure: None,
        },
    }
}

async fn deadline(registry: &ExecutionRegistry, id: &str) -> Instant {
    match registry.inner.lock().await.entries.get(id).unwrap() {
        ExecutionEntry::Retained { expires_at, .. }
        | ExecutionEntry::Tombstone { expires_at, .. } => *expires_at,
        _ => panic!("expected a retained execution or tombstone"),
    }
}

#[tokio::test]
async fn inventory_observes_reaper_before_eof_without_claiming_reader() {
    for exit_status in [
        ExitStatus::Code(0),
        ExitStatus::Code(137),
        ExitStatus::Signal(Signal::SIGKILL),
    ] {
        let registry = ExecutionRegistry::new();
        let (exit, sender) = ExitSlot::pending_for_test();
        let (state, peers) = state_with_pipes(metadata("pipe-open"), exit);
        assert!(registry.register("pipe-open".into(), state.clone()).await);
        assert_eq!(registry.list_executions().await[0].status, "running");
        assert!(!state.has_active_reader());

        sender.send(Some(exit_status)).unwrap();
        let executions =
            tokio::time::timeout(Duration::from_millis(100), registry.list_executions())
                .await
                .expect("inventory must not wait for pipe EOF");
        assert_eq!(executions[0].status, "completed");
        assert_eq!(executions[0].argv, ["sleep", "3600"]);
        assert!(!state.has_active_reader());
        let reader = state
            .attach("pipe-open")
            .await
            .expect("listing must leave output attachable");
        assert_eq!(registry.list_executions().await[0].status, "completed");
        state.release_resources().await;
        drop((reader, peers));
    }
}

#[tokio::test]
async fn inventory_preserves_shared_metadata_and_releases_resources_on_every_retirement_path() {
    for retirement in ["grace", "capacity", "reader-failure"] {
        let registry = ExecutionRegistry::new();
        let state = completed_state(metadata(retirement));
        let shared = Arc::downgrade(state.metadata().unwrap());
        assert!(registry.register(retirement.into(), state.clone()).await);
        let mut terminal = snapshot();
        if retirement == "reader-failure" {
            terminal.output.reader_failure = Some("reader failed".into());
        }
        let bytes = if retirement == "capacity" {
            MAX_RETAINED_BYTES + 1
        } else {
            0
        };
        assert!(registry.retain(retirement, terminal.clone(), bytes).await);
        if retirement == "grace" {
            let retained = registry.list_executions().await;
            assert_eq!(retained[0].status, "completed");
            assert_eq!(retained[0].argv, ["sleep", "3600"]);
            registry
                .prune_for_test(deadline(&registry, retirement).await)
                .await;
        }
        assert!(state.get_pid().await.is_none());
        {
            let inner = registry.inner.lock().await;
            let ExecutionEntry::Tombstone {
                metadata: Some(retained),
                ..
            } = &inner.entries[retirement]
            else {
                panic!("retirement must preserve spawn metadata in a tombstone");
            };
            assert!(Arc::ptr_eq(retained, &shared.upgrade().unwrap()));
        }
        drop(state);
        let executions = registry.list_executions().await;
        let mut expected = metadata(retirement);
        expected.status = "completed".into();
        assert_eq!(executions, [expected]);
        assert!(
            matches!(registry.lookup(retirement).await, Some(ExecutionLookup::Tombstone(result)) if result == terminal)
        );
        assert_eq!(
            shared.strong_count(),
            1,
            "the tombstone owns only immutable metadata"
        );
    }
}

#[tokio::test]
async fn inventory_keeps_five_plus_fifty_five_minute_boundaries_and_thirty_minute_lookup() {
    let registry = ExecutionRegistry::new();
    let state = completed_state(metadata("normal"));
    assert!(registry.register("normal".into(), state.clone()).await);
    assert!(registry.retain("normal", snapshot(), 0).await);
    let output_deadline = deadline(&registry, "normal").await;
    let completion = output_deadline - Duration::from_secs(5 * 60);
    registry
        .prune_for_test(output_deadline - Duration::from_nanos(1))
        .await;
    assert!(matches!(
        registry.lookup("normal").await,
        Some(ExecutionLookup::Retained { .. })
    ));
    assert!(state.get_pid().await.is_some());
    registry.prune_for_test(output_deadline).await;
    assert!(state.get_pid().await.is_none());
    assert_eq!(
        deadline(&registry, "normal").await,
        completion + Duration::from_secs(60 * 60)
    );

    registry
        .prune_for_test(completion + Duration::from_secs(30 * 60))
        .await;
    assert_eq!(registry.list_executions().await[0].status, "completed");
    assert!(
        matches!(registry.lookup("normal").await, Some(ExecutionLookup::Tombstone(result)) if result.exit.exit_code == 7)
    );
    let metadata_deadline = deadline(&registry, "normal").await;
    registry
        .prune_for_test(metadata_deadline - Duration::from_nanos(1))
        .await;
    assert_eq!(registry.list_executions().await.len(), 1);
    registry.prune_for_test(metadata_deadline).await;
    assert!(registry.list_executions().await.is_empty());
    assert!(registry.lookup("normal").await.is_none());
}

#[tokio::test]
async fn early_tombstones_start_their_own_fifty_five_minute_ttl() {
    for reader_failure in [false, true] {
        let registry = ExecutionRegistry::new();
        assert!(
            registry
                .register("early".into(), completed_state(metadata("early")))
                .await
        );
        let mut terminal = snapshot();
        terminal.output.reader_failure = reader_failure.then(|| "reader failed".into());
        let before = Instant::now();
        assert!(
            registry
                .retain("early", terminal, MAX_RETAINED_BYTES + 1)
                .await
        );
        let after = Instant::now();
        let expires_at = deadline(&registry, "early").await;
        assert!(expires_at >= before + Duration::from_secs(55 * 60));
        assert!(expires_at <= after + Duration::from_secs(55 * 60));
        registry
            .prune_for_test(expires_at - Duration::from_nanos(1))
            .await;
        assert_eq!(registry.list_executions().await[0].status, "completed");
        registry.prune_for_test(expires_at).await;
        assert!(registry.list_executions().await.is_empty());
    }
}

#[tokio::test]
async fn listing_does_not_renew_retained_or_tombstone_deadlines_or_lru() {
    let registry = ExecutionRegistry::new();
    for id in ["retained", "tombstone"] {
        assert!(
            registry
                .register(id.into(), completed_state(metadata(id)))
                .await
        );
        let bytes = if id == "tombstone" {
            MAX_RETAINED_BYTES + 1
        } else {
            0
        };
        assert!(registry.retain(id, snapshot(), bytes).await);
    }
    // The oversized newcomer retires both entries; add a retained entry afterward.
    assert!(
        registry
            .register(
                "retained".repeat(2),
                completed_state(metadata("retainedretained"))
            )
            .await
    );
    assert!(registry.retain("retainedretained", snapshot(), 0).await);
    let before = {
        let inner = registry.inner.lock().await;
        let mut entries: Vec<_> = inner
            .entries
            .iter()
            .map(|(id, entry)| match entry {
                ExecutionEntry::Retained {
                    expires_at,
                    last_access,
                    ..
                }
                | ExecutionEntry::Tombstone {
                    expires_at,
                    last_access,
                    ..
                } => (id.clone(), *expires_at, *last_access),
                _ => panic!("expected terminal entry"),
            })
            .collect();
        entries.sort();
        (inner.next_access, entries)
    };
    for _ in 0..3 {
        assert_eq!(registry.list_executions().await.len(), 3);
    }
    let inner = registry.inner.lock().await;
    assert_eq!(inner.next_access, before.0);
    for (id, expected_deadline, expected_access) in before.1 {
        match &inner.entries[&id] {
            ExecutionEntry::Retained {
                expires_at,
                last_access,
                ..
            }
            | ExecutionEntry::Tombstone {
                expires_at,
                last_access,
                ..
            } => {
                assert_eq!(*expires_at, expected_deadline);
                assert_eq!(*last_access, expected_access);
            }
            _ => panic!("listing must preserve lifecycle state"),
        }
    }
}

#[tokio::test]
async fn inventory_has_stable_tie_order_across_live_retained_and_tombstone_entries() {
    let registry = ExecutionRegistry::new();
    let _reservation = registry.reserve("reserved".into()).await.unwrap();
    let (exit, _sender) = ExitSlot::pending_for_test();
    let (live, peers) = state_with_pipes(metadata("z-live"), exit);
    assert!(registry.register("z-live".into(), live.clone()).await);
    for id in ["b-retained", "a-tombstone", "early"] {
        let mut info = metadata(id);
        if id == "early" {
            info.started_at -= 1;
        }
        assert!(registry.register(id.into(), completed_state(info)).await);
        let mut terminal = snapshot();
        terminal.output.reader_failure = (id == "a-tombstone").then(|| "reader failed".into());
        assert!(registry.retain(id, terminal, 0).await);
    }
    registry
        .store_tombstone("no-spawn-metadata".into(), snapshot())
        .await;
    for _ in 0..3 {
        let executions = registry.list_executions().await;
        assert_eq!(
            executions
                .iter()
                .map(|info| info.execution_id.as_str())
                .collect::<Vec<_>>(),
            ["early", "a-tombstone", "b-retained", "z-live"]
        );
        assert_eq!(
            executions
                .iter()
                .map(|info| info.status.as_str())
                .collect::<Vec<_>>(),
            ["completed", "completed", "completed", "running"]
        );
    }
    live.release_resources().await;
    drop(peers);
}

#[tokio::test]
async fn tombstone_budget_charges_empty_argument_slots_and_spare_vector_capacity() {
    for empty_arguments in [false, true] {
        let registry = ExecutionRegistry::new();
        let mut info = metadata("vector-budget");
        let slots = MAX_TOMBSTONE_METADATA_BYTES / std::mem::size_of::<String>() + 1;
        info.argv = Vec::with_capacity(slots);
        if empty_arguments {
            info.argv.resize_with(slots, String::new);
        }
        let state = completed_state(info);
        assert!(
            registry
                .register("vector-budget".into(), state.clone())
                .await
        );
        assert!(
            registry
                .retain("vector-budget", snapshot(), MAX_RETAINED_BYTES + 1)
                .await
        );
        assert!(registry.lookup("vector-budget").await.is_none());
        assert!(registry.list_executions().await.is_empty());
        assert!(state.get_pid().await.is_none());
    }
}

#[tokio::test]
async fn tombstone_budget_charges_spare_string_capacity_and_separate_map_key() {
    for buffer in ["argument", "metadata-id", "status", "map-key"] {
        let registry = ExecutionRegistry::new();
        let mut info = metadata("string-budget");
        let mut spare = String::with_capacity(MAX_TOMBSTONE_METADATA_BYTES);
        spare.push_str("string-budget");
        let mut id = "string-budget".to_owned();
        match buffer {
            "argument" => info.argv = vec![spare],
            "metadata-id" => info.execution_id = spare,
            "status" => info.status = spare,
            "map-key" => id = spare,
            _ => unreachable!(),
        }
        let state = completed_state(info);
        assert!(registry.register(id, state.clone()).await);
        assert!(
            registry
                .retain("string-budget", snapshot(), MAX_RETAINED_BYTES + 1)
                .await
        );
        assert!(
            registry.lookup("string-budget").await.is_none(),
            "unaccounted buffer: {buffer}"
        );
        assert!(state.get_pid().await.is_none());
    }
}

#[tokio::test]
async fn tombstone_budget_counts_the_shared_spawn_allocation_once() {
    let registry = ExecutionRegistry::new();
    let mut info = metadata("shared");
    let mut argument = String::with_capacity(3 * 1024 * 1024);
    argument.push_str("short argument with a large allocation");
    info.argv = vec![argument];
    let state = completed_state(info);
    assert!(registry.register("shared".into(), state.clone()).await);
    assert!(
        registry
            .retain("shared", snapshot(), MAX_RETAINED_BYTES + 1)
            .await
    );
    assert_eq!(registry.list_executions().await[0].status, "completed");
    assert!(matches!(
        registry.lookup("shared").await,
        Some(ExecutionLookup::Tombstone(_))
    ));
    assert!(state.get_pid().await.is_none());
}

#[tokio::test]
async fn inventory_preserves_reader_protection_until_detachment_then_releases_resources() {
    let registry = ExecutionRegistry::new();
    let (state, peers) =
        state_with_pipes(metadata("reader"), ExitSlot::settled(ExitStatus::Code(7)));
    assert!(registry.register("reader".into(), state.clone()).await);
    let reader = state.attach_retained("reader").await.unwrap();
    assert!(
        registry
            .retain("reader", snapshot(), MAX_RETAINED_BYTES + 1)
            .await
    );
    let expires_at = deadline(&registry, "reader").await;
    registry.prune_for_test(expires_at).await;
    assert!(matches!(
        registry.lookup("reader").await,
        Some(ExecutionLookup::Retained { .. })
    ));
    assert_eq!(registry.list_executions().await[0].status, "completed");
    assert!(state.get_pid().await.is_some());
    assert!(state.has_active_reader());
    drop(reader);
    tokio::time::timeout(Duration::from_secs(1), async {
        while state.has_active_reader() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("dropping the reader must release its lease");
    registry.prune_for_test(expires_at).await;
    assert!(state.get_pid().await.is_none());
    assert!(matches!(
        registry.lookup("reader").await,
        Some(ExecutionLookup::Tombstone(_))
    ));
    assert_eq!(registry.list_executions().await[0].argv, ["sleep", "3600"]);
    drop(peers);
}
