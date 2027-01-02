//! Local dispatch and SQLite measurements. Only the Guest and remote peers are simulated.
use super::*;
use serde_json::{Value, json};
use std::time::Instant;
use tokio::runtime::{Builder, Handle};

pub(super) struct Guest {
    cpu_us: u64,
    wait_ms: u64,
}

impl Guest {
    pub(super) async fn simulate(&self) {
        // Model synchronous startup work on the executor before the async Guest wait.
        let start = Instant::now();
        while start.elapsed() < Duration::from_micros(self.cpu_us) {
            std::hint::spin_loop();
        }
        tokio::time::sleep(Duration::from_millis(self.wait_ms)).await;
    }
}

fn process_cpu_ms() -> f64 {
    let mut usage = std::mem::MaybeUninit::<libc::rusage>::uninit();
    // SAFETY: getrusage accepts a writable rusage pointer and initializes it on success.
    let rc = unsafe { libc::getrusage(libc::RUSAGE_SELF, usage.as_mut_ptr()) };
    assert_eq!(rc, 0);
    // SAFETY: The return code above was checked.
    let usage = unsafe { usage.assume_init() };
    let ms = |s: libc::timeval| 1000.0 * s.tv_sec as f64 + s.tv_usec as f64 / 1000.0;
    ms(usage.ru_utime) + ms(usage.ru_stime)
}

fn millis(d: Duration) -> f64 {
    d.as_secs_f64() * 1000.0
}

fn summary(mut times: Vec<f64>) -> Value {
    times.sort_unstable_by(f64::total_cmp);
    let n = times.len();
    let p = |q: usize| times[(q * n).div_ceil(100) - 1];
    json!({"n":n, "mean":times.iter().sum::<f64>() / n as f64,
        "p50":p(50), "p95":p(95), "p99":p(99), "max":p(100)})
}

struct Workload {
    concurrency: usize,
    count: usize,
    threads: usize,
    split: usize,
    cpu_us: u64,
    wait_ms: u64,
    confirm_limit: usize,
}

async fn confirm_chunk(runner: &Runner, session: &Session, rows: &[ExecutionResult]) {
    let mut items: Vec<_> = rows
        .iter()
        .map(|r| ConfirmResultRequest {
            runner_process_id: runner.process_id().into(),
            org_id: r.org_id.clone(),
            operation_id: r.operation_id.clone(),
            attempt_no: r.attempt_no,
            result_version: r.result_version,
        })
        .collect();
    if rows.len() == 1 {
        let A::ConfirmResult(reply) = call(session, Q::ConfirmResult(items.pop().unwrap())).await
        else {
            panic!("missing individual confirmation");
        };
        assert_eq!(reply.outcome(), ConfirmOutcome::Confirmed);
    } else {
        let batch = ConfirmResultsRequest { items };
        assert!(batch.encoded_len() <= MAX_CONFIRM_BYTES);
        let A::ConfirmResults(reply) = call(session, Q::ConfirmResults(batch)).await else {
            panic!("missing batch confirmation");
        };
        assert_eq!(reply.runner_process_id, runner.process_id());
        assert_eq!(
            reply.outcomes,
            vec![ConfirmOutcome::Confirmed as i32; rows.len()]
        );
    }
}

impl Workload {
    fn run(self) {
        assert!((1..=1000).contains(&self.concurrency));
        assert!((self.concurrency..=8000).contains(&self.count));
        assert!(self.split < self.threads);
        assert!((1..=MAX_CONFIRM_ITEMS).contains(&self.confirm_limit));
        let build = |size| {
            Builder::new_multi_thread()
                .worker_threads(size)
                .enable_all()
                .build()
                .unwrap()
        };
        let execution = build(self.threads - self.split);
        let admission = (self.split > 0).then(|| build(self.split));
        execution.block_on(async {
            let handle = admission.as_ref().map(|rt| rt.handle().clone());
            timeout(Duration::from_secs(90), self.measure(handle))
                .await
                .unwrap();
        });
    }

    async fn measure(&self, admission: Option<Handle>) {
        let dir = TempDir::new().unwrap();
        let peer = Arc::new(Peer {
            guest: Some(Guest {
                cpu_us: self.cpu_us,
                wait_ms: self.wait_ms,
            }),
            ..Peer::default()
        });
        let mut settings = cfg(&dir);
        settings.resend = Duration::from_secs(100);
        let runner = open(settings, &peer).await;
        if let Some(admission) = admission {
            runner
                .0
                .scheduler
                .test_pools
                .set((admission, Handle::current()))
                .unwrap();
        }
        let spec = serde_json::to_vec(&boxlite::BoxOptions {
            cpus: Some(0.125),
            memory_mib: Some(128),
            ..Default::default()
        })
        .unwrap();
        let mut work: Vec<_> = (0..self.count)
            .map(|i| {
                let mut item = create(&format!("bench{i}"));
                item.org_id = format!("org{}", i % 10);
                item.reserved = Some(Resources {
                    cpu_milli: 125,
                    mem_mib: 128,
                    disk_bytes: 1 << 30,
                });
                item.payload = Some(Payload::Create(CreateInput {
                    runtime_spec: spec.clone(),
                }));
                item
            })
            .rev()
            .collect();
        let session = runner.session();
        let mut submitted = HashMap::with_capacity(self.count);
        let mut sequences = vec![false; self.count + 1];
        let mut accepted = Vec::with_capacity(self.count);
        let mut completed = Vec::with_capacity(self.count);
        let mut results = Vec::with_capacity(self.count);
        runner.0.db.start_timing();
        let cpu = process_cpu_ms();
        let start = Instant::now();
        while results.len() < self.count {
            while submitted.len() < self.concurrency && !work.is_empty() {
                let n = 16.min(self.concurrency - submitted.len()).min(work.len());
                let items = work.split_off(work.len() - n);
                let at = Instant::now();
                for item in &items {
                    assert!(
                        submitted
                            .insert(item.operation_id.clone(), (at, false))
                            .is_none()
                    );
                }
                submit(&runner, &session, items).await;
            }
            let reply = poll(&runner, &session, 500).await;
            let now = Instant::now();
            for receipt in reply.receipts {
                assert_eq!(receipt.outcome(), AdmissionOutcome::Accepted, "{receipt:?}");
                let (at, seen) = submitted.get_mut(&receipt.operation_id).unwrap();
                assert!(!std::mem::replace(seen, true));
                let seq = receipt.event_seq as usize;
                assert!(seq > 0 && !std::mem::replace(&mut sequences[seq], true));
                accepted.push(millis(now - *at));
            }
            for result in reply.results {
                assert_eq!(result.outcome(), ExecutionOutcome::Succeeded, "{result:?}");
                let (at, seen) = submitted.remove(&result.operation_id).unwrap();
                assert!(seen && peer.store_result(&result));
                completed.push(millis(now - at));
                results.push(result);
            }
        }
        let wall_ms = millis(start.elapsed());
        let create_cpu_ms = process_cpu_ms() - cpu;
        assert_eq!(accepted.len(), self.count);
        assert!(submitted.is_empty() && work.is_empty());
        assert!(sequences[1..].iter().all(|&seen| seen));
        assert_eq!(peer.starts.load(Ordering::SeqCst), self.count);
        let before = runner.progress();
        assert_eq!(before.started, self.count as u64);
        assert_eq!(before.inflight, 0);
        assert_eq!(before.pending_start, Resources::default());
        assert_eq!(before.event_seq, self.count as u64);
        assert_eq!(before.pending_results, self.count as u64);
        // Isolate backlog drain from the create latency. Verify each real journal
        // event against a successful result before advancing the contiguous ACK.
        let drain = Instant::now();
        let matched: HashMap<_, _> = results
            .iter()
            .map(|r| (r.operation_id.as_str(), r))
            .collect();
        while runner.progress().acked_seq < before.event_seq {
            let events = runner.0.attach(true, 0).await.unwrap();
            assert!(!events.is_empty());
            for event in &events {
                assert_eq!(
                    peer.commit_create(event, matched.get(event.operation_id.as_str()).copied()),
                    Some(201)
                );
            }
            runner
                .0
                .update(
                    None,
                    Some(CapacityPosition {
                        ledger_epoch: before.ledger_epoch,
                        stream_epoch: before.stream_epoch,
                        acked_seq: peer.ack.load(Ordering::SeqCst),
                    }),
                )
                .await
                .unwrap();
        }
        let capacity_ms = millis(drain.elapsed());
        // Keep the same 128-result concurrency window at each RPC batch size.
        let confirming = Instant::now();
        let mut calls = 0;
        for chunk in results.chunks(MAX_CONFIRM_ITEMS) {
            let batches = chunk.chunks(self.confirm_limit);
            calls += batches.len();
            futures::future::join_all(batches.map(|b| confirm_chunk(&runner, &session, b))).await;
        }
        let confirmation_ms = millis(confirming.elapsed());
        let drain_ms = millis(drain.elapsed());
        let after = runner.progress();
        assert_eq!(after.pending_results, 0);
        assert_eq!(after.acked_seq, before.event_seq);
        assert_eq!(after.allocated, before.allocated);
        assert!(after.fault.is_none());
        assert!(runner.shutdown().await);
        balanced(&runner);
        println!(
            "JOURNAL_LOAD {}",
            json!({
                "n":self.concurrency, "total":self.count, "threads":self.threads, "split":self.split,
                "cpu_us": self.cpu_us, "wait_ms":self.wait_ms, "wall_ms": wall_ms,
                "items_per_s":1000.0 * self.count as f64 / wall_ms,
                "client_ms":summary(completed),"accepted_ms":summary(accepted),
                "cpu_ms":create_cpu_ms,"drain_ms":drain_ms,"backlog":before.pending_results,
                "capacity_ms":capacity_ms, "confirm_limit": self.confirm_limit,
                "confirm_calls":calls, "confirmation_ms":confirmation_ms,
                "store":runner.0.db.timing_report()
            })
        );
    }
}

#[test]
fn both_schedulers_drain_the_real_journal() {
    for split in [0, 1] {
        Workload {
            concurrency: 17,
            count: 33,
            threads: 2,
            split,
            cpu_us: 0,
            wait_ms: 1,
            confirm_limit: if split == 0 { 1 } else { 32 },
        }
        .run();
    }
}

#[test]
#[ignore = "local SQLite performance comparison; run alone for process CPU measurements"]
fn dispatch_load() {
    let read = |key, default| {
        std::env::var(key)
            .map(|s| s.parse::<usize>().unwrap())
            .unwrap_or(default)
    };
    if let Ok(n) = std::env::var("JOURNAL_SHARED_THREADS") {
        let threads: usize = n.parse().unwrap();
        assert!((1..=128).contains(&threads));
        for (concurrency, count) in [(100, 100), (400, 400), (1000, 1000), (400, 4000)] {
            for cpu_us in [0, 1000] {
                Workload {
                    concurrency,
                    count,
                    threads,
                    split: 0,
                    cpu_us,
                    wait_ms: 15,
                    confirm_limit: 1,
                }
                .run();
            }
        }
        return;
    }
    if let Ok(n) = std::env::var("JOURNAL_CONFIRM_ROUNDS") {
        let rounds: usize = n.parse().unwrap();
        assert!((1..=10).contains(&rounds));
        let mut limits = [1, 32, 64, 128];
        for _ in 0..rounds {
            for confirm_limit in limits {
                Workload {
                    concurrency: 400,
                    count: 4000,
                    threads: 8,
                    split: 0,
                    cpu_us: 0,
                    wait_ms: 15,
                    confirm_limit,
                }
                .run();
            }
            limits.rotate_left(1);
        }
        return;
    }
    if let Ok(n) = std::env::var("JOURNAL_EXTRA_ROUNDS") {
        let rounds: usize = n.parse().unwrap();
        assert!((1..=10).contains(&rounds));
        // Match the total budget as well as the execution budget so that
        // increasing worker count can be distinguished from isolating work.
        let mut layouts = [(32, 0), (36, 0), (36, 4), (40, 0), (40, 8)];
        for _ in 0..rounds {
            for (concurrency, count) in [(100, 100), (400, 400), (1000, 1000), (400, 4000)] {
                for cpu_us in [0, 1000] {
                    for (threads, split) in layouts {
                        Workload {
                            concurrency,
                            count,
                            threads,
                            split,
                            cpu_us,
                            wait_ms: 15,
                            confirm_limit: 1,
                        }
                        .run();
                    }
                }
            }
            layouts.rotate_left(1);
        }
        return;
    }
    if let Ok(n) = std::env::var("JOURNAL_ROUNDS") {
        let rounds: usize = n.parse().unwrap();
        assert!((1..=10).contains(&rounds));
        for round in 0..rounds {
            for (concurrency, count) in [(100, 100), (400, 400), (1000, 1000), (400, 4000)] {
                for cpu_us in [0, 1000] {
                    for split in if round % 2 == 0 { [0, 2] } else { [2, 0] } {
                        Workload {
                            concurrency,
                            count,
                            threads: 8,
                            split,
                            cpu_us,
                            wait_ms: 15,
                            confirm_limit: 1,
                        }
                        .run();
                    }
                }
            }
        }
        return;
    }
    let concurrency = read("JOURNAL_N", 100);
    Workload {
        concurrency,
        count: read("JOURNAL_TOTAL", concurrency),
        threads: read("JOURNAL_THREADS", 8),
        split: read("JOURNAL_SPLIT", 0),
        cpu_us: read("JOURNAL_CPU_US", 0) as u64,
        wait_ms: read("JOURNAL_WAIT_MS", 15) as u64,
        confirm_limit: read("JOURNAL_CONFIRM_LIMIT", 1),
    }
    .run();
}
