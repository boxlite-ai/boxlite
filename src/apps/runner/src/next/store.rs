//! A single owner serializes reads with both halves of each operation. Job
//! replies and the host snapshot become visible only after the group commits.
mod admission;
mod completion;
mod events;
#[cfg(test)]
mod journal_tests;
mod queries;
mod timing;
use super::*;
pub(super) use admission::fingerprint;
pub(super) use completion::Finish;
use prost::Message;
use protocol::{AdmissionRejectReason as Reject, OperationKind as Kind};
pub(super) use queries::Observed;
use rusqlite::{Connection, OptionalExtension, Result, params};
use std::time::Instant;
pub(super) use timing::KindOfJob;
use timing::{Batch, Timing};
use tokio::sync::{mpsc, oneshot, watch};

pub(super) const INITIAL_OWNER_VERSION: u64 = 1;

#[derive(Clone, Copy, Default, Debug)]
pub struct Stats {
    pub control: ControlState,
    pub stream_epoch: u64,
    pub event_seq: u64,
    pub acked_seq: u64,
    pub attached: u64,
    pub allocated: Resources,
    pub pending_results: u64,
    pub inflight: usize,
    pub started: u64,
    pub fault: Option<&'static str>,
    result_bytes: u64,
    oldest_result: u64,
    event_bytes: u64,
    oldest_event: u64,
    launching: usize,
    pub boot_seq: u64,
    pub ledger_epoch: u64,
    pub pending_start: Resources,
}

impl Stats {
    pub(super) fn has_launch_slot(&self, cfg: &Settings) -> bool {
        self.launching < cfg.admission
    }

    pub fn full(&self, cfg: &Settings) -> bool {
        let over = |n, bytes, oldest, limit: BacklogLimit| {
            n >= limit.items
                || bytes >= limit.bytes
                || (n > 0 && now().saturating_sub(oldest) >= limit.age.as_millis() as u64)
        };
        over(
            self.pending_results,
            self.result_bytes,
            self.oldest_result,
            cfg.results,
        ) || over(
            self.event_seq.saturating_sub(self.acked_seq),
            self.event_bytes,
            self.oldest_event,
            cfg.events,
        )
    }
}

#[derive(Clone)]
pub(super) struct Work {
    pub item: OperationSubmission,
    pub id: String,
    pub epoch: u64,
    pub before: String,
    pub resources: Resources,
    pub idle_ms: u64,
}

// Successful admissions dominate. Move the work into the oneshot inline.
#[allow(clippy::large_enum_variant)]
pub(super) enum Decision {
    Reply(AdmissionReceipt),
    Accepted(Work, AdmissionReceipt),
    Wait,
}

pub(super) struct Tx<'a> {
    conn: &'a Connection,
    stats: &'a mut Stats,
    event_process: Option<String>,
}
trait Exists {
    fn exists(&self, sql: &str, args: impl rusqlite::Params) -> Result<bool>;
}
impl Exists for Connection {
    fn exists(&self, sql: &str, args: impl rusqlite::Params) -> Result<bool> {
        self.prepare_cached(sql)?.exists(args)
    }
}

type Reply = Box<dyn FnOnce(Timing) + Send>;
type Task = Box<dyn FnOnce(&mut Tx<'_>) -> Result<Reply> + Send>;
struct Job {
    kind: KindOfJob,
    queued: Instant,
    slots_used: usize,
    task: Task,
}

pub(super) struct Store {
    #[cfg(test)]
    timings: timing::Samples,
    queue: mpsc::Sender<Job>,
    state: watch::Receiver<Stats>,
    failed: Arc<AtomicBool>,
    progress: Arc<AtomicU64>,
    pub health: Arc<Notify>,
}

impl Store {
    pub async fn closed(&self) {
        self.queue.closed().await;
    }

    pub fn stats(&self) -> Stats {
        *self.state.borrow()
    }
    pub fn writable(&self) -> bool {
        !self.failed.load(Ordering::Acquire) && !self.queue.is_closed() && !self.stalled()
    }
    pub fn stalled(&self) -> bool {
        self.queue.capacity() == 0
            && now().saturating_sub(self.progress.load(Ordering::Acquire)) >= 5000
    }
    /// Submit never waits for a full writer queue. The receiver is resolved
    /// only after the whole transaction and its resource ledger have committed.
    pub fn try_batch<T: Send + 'static>(
        &self,
        kind: KindOfJob,
        work: impl FnOnce(&mut Tx<'_>) -> Result<T> + Send + 'static,
    ) -> io::Result<oneshot::Receiver<(T, Timing)>> {
        let slot = self
            .queue
            .try_reserve()
            .map_err(|_| io::Error::from(io::ErrorKind::WouldBlock))?;
        Ok(self.enqueue(slot, kind, work))
    }

    fn enqueue<T: Send + 'static>(
        &self,
        slot: mpsc::Permit<'_, Job>,
        kind: KindOfJob,
        work: impl FnOnce(&mut Tx<'_>) -> Result<T> + Send + 'static,
    ) -> oneshot::Receiver<(T, Timing)> {
        let (tx, rx) = oneshot::channel();
        slot.send(Job {
            kind,
            slots_used: self.queue.max_capacity() - self.queue.capacity(),
            queued: Instant::now(),
            task: Box::new(move |db| {
                let value = work(db)?;
                Ok(Box::new(move |timing| {
                    let _ = tx.send((value, timing));
                }))
            }),
        });
        rx
    }

    pub async fn open(cfg: &Settings, fresh: bool) -> io::Result<Self> {
        let path = cfg.journal.clone();
        let host = cfg.registration.runner_id.clone();
        let (queue, mut rx) = mpsc::channel::<Job>(cfg.queue);
        let (send, state) = watch::channel(Stats::default());
        let (init, ready) = oneshot::channel();
        let failed = Arc::new(AtomicBool::new(false));
        let fault = failed.clone();
        let progress = Arc::new(AtomicU64::new(now()));
        let last = progress.clone();
        let health = Arc::new(Notify::new());
        let health_change = health.clone();
        let writer = move || {
            let (mut conn, mut stats) = match open(path, &host, fresh) {
                Ok(pair) => pair,
                Err(e) => {
                    let _ = init.send(Err(io::Error::other(e)));
                    return;
                }
            };
            send.send_replace(stats);
            let _ = init.send(Ok(()));
            const BATCH_SIZE: usize = 128;
            let mut jobs = Vec::with_capacity(BATCH_SIZE);
            while let Some(job) = rx.blocking_recv() {
                last.store(now(), Ordering::Release);
                // An RPC may already contain a batch. Stop draining after
                // 128 logical items without splitting one submission or
                // delaying an idle writer to fill a transaction.
                let mut items = job.kind.items();
                jobs.push(job);
                while jobs.len() < BATCH_SIZE && items < BATCH_SIZE {
                    let Ok(job) = rx.try_recv() else { break };
                    items += job.kind.items();
                    jobs.push(job);
                }
                // Prioritize completions without changing the relative order
                // of closes and admissions already in the queue.
                jobs.sort_by_key(|j| j.kind != KindOfJob::Complete);
                let mut next = stats;
                match commit(&mut conn, &mut next, &mut jobs) {
                    Ok(replies) => {
                        if fault.swap(false, Ordering::AcqRel) {
                            health_change.notify_one();
                        }
                        if next.control != stats.control || next.fault != stats.fault {
                            tracing::info!("runner control or health changed");
                        }
                        stats = next;
                        send.send_replace(stats);
                        replies.publish();
                    }
                    Err(e) => {
                        if !fault.swap(true, Ordering::AcqRel) {
                            health_change.notify_one();
                        }
                        tracing::error!(code = ?e.sqlite_error_code(), "runner journal batch rolled back");
                    }
                }
            }
        };
        std::thread::Builder::new()
            .name("runner-store".into())
            .spawn(writer)?;
        ready.await.map_err(io::Error::other)??;
        Ok(Self {
            #[cfg(test)]
            timings: Default::default(),
            queue,
            state,
            failed,
            progress,
            health,
        })
    }

    pub async fn run<T: Send + 'static>(
        &self,
        complete: bool,
        work: impl FnOnce(&mut Tx<'_>) -> Result<T> + Send + 'static,
    ) -> io::Result<T> {
        self.run_kind(
            if complete {
                KindOfJob::Complete
            } else {
                KindOfJob::Other
            },
            work,
        )
        .await
    }

    pub async fn run_kind<T: Send + 'static>(
        &self,
        kind: KindOfJob,
        work: impl FnOnce(&mut Tx<'_>) -> Result<T> + Send + 'static,
    ) -> io::Result<T> {
        let requested = Instant::now();
        let slot = self
            .queue
            .reserve()
            .await
            .map_err(|_| invalid("writer stopped"))?;
        let rx = self.enqueue(slot, kind, work);
        let (value, timing) = rx
            .await
            .map_err(|_| invalid("journal transaction failed"))?;
        let span = if matches!(kind, KindOfJob::Accept | KindOfJob::Complete) {
            tracing::Span::current()
        } else {
            tracing::Span::none()
        };
        timing.record(requested, std::slice::from_ref(&span), self);
        Ok(value)
    }
}

struct Executed {
    reply: Reply,
    kind: KindOfJob,
    slots_used: usize,
    queued: Instant,
    started: Instant,
    finished: Instant,
}

struct Committed {
    batch: Batch,
    replies: Vec<Executed>,
}
impl Committed {
    fn publish(self) {
        for Executed {
            reply,
            kind,
            slots_used,
            queued,
            started,
            finished,
        } in self.replies
        {
            reply(Timing {
                kind,
                slots_used,
                queued,
                started,
                finished,
                batch: self.batch,
                sent: Instant::now(),
            });
        }
    }
}

fn commit(conn: &mut Connection, stats: &mut Stats, jobs: &mut Vec<Job>) -> Result<Committed> {
    let txn = conn.transaction()?;
    let previous = *stats;
    let mut tx = Tx {
        conn: &txn,
        stats,
        event_process: None,
    };
    let items = jobs.iter().map(|j| j.kind.items()).sum();
    let replies = jobs
        .drain(..)
        .map(|j| {
            let started = Instant::now();
            let reply = (j.task)(&mut tx)?;
            Ok(Executed {
                reply,
                kind: j.kind,
                slots_used: j.slots_used,
                queued: j.queued,
                started,
                finished: Instant::now(),
            })
        })
        .collect::<Result<Vec<_>>>()?;
    tx.persist_totals(&previous)?;
    let committing = Instant::now();
    txn.commit()?;
    let batch = Batch {
        jobs: replies.len(),
        items,
        committing,
        committed: Instant::now(),
    };
    Ok(Committed { batch, replies })
}

fn resources(r: &rusqlite::Row<'_>, i: usize) -> Result<Resources> {
    Ok(Resources {
        cpu_milli: r.get(i)?,
        mem_mib: r.get(i + 1)?,
        disk_bytes: r.get(i + 2)?,
    })
}
fn decode<T: Message + Default>(bytes: Vec<u8>) -> Result<T> {
    T::decode(bytes.as_slice()).map_err(|_| rusqlite::Error::InvalidQuery)
}

fn open(
    path: PathBuf,
    host: &str,
    fresh: bool,
) -> std::result::Result<(Connection, Stats), Box<dyn std::error::Error + Send + Sync>> {
    use rusqlite::OpenFlags;
    let mut flags = OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    if fresh {
        flags |= OpenFlags::SQLITE_OPEN_CREATE;
    }
    let mut db = Connection::open_with_flags(path, flags)?;
    db.set_prepared_statement_cache_capacity(64);
    let count: i64 = db.query_row(
        "SELECT count(*) FROM sqlite_schema WHERE type='table'",
        [],
        |r| r.get(0),
    )?;
    if (count == 0) != fresh {
        return Err(invalid("journal does not match initialized Runner disk").into());
    }
    if !fresh {
        let version: u32 = db.query_row(
            "SELECT schema_version FROM host_meta WHERE id=1 AND runner_id=?",
            [host],
            |row| row.get(0),
        )?;
        if version != 3 {
            return Err(invalid("unsupported Runner journal schema; expected v3").into());
        }
    }
    db.execute_batch("PRAGMA journal_mode=WAL; PRAGMA synchronous=FULL;")?;
    let wal: String = db.query_row("PRAGMA journal_mode", [], |r| r.get(0))?;
    let sync: i32 = db.query_row("PRAGMA synchronous", [], |r| r.get(0))?;
    if wal != "wal" || sync != 2 {
        return Err(invalid("Runner journal requires WAL and synchronous=FULL").into());
    }
    if count == 0 {
        let tx = db.transaction()?;
        tx.execute_batch(include_str!("store/schema.sql"))?;
        let epoch = (uuid::Uuid::new_v4().as_u128() % ((1 << 53) - 1) + 1) as u64;
        tx.execute("INSERT INTO host_meta(id,schema_version,runner_id,stream_epoch,created_at_ms) VALUES(1,3,?,?,?)",params![host,epoch,now()])?;
        tx.commit()?;
    }
    let mut s=db.query_row("SELECT stream_epoch,event_seq,acked_seq,control_version,draining,retiring,
        allocated_cpu_milli,allocated_mem_mib,allocated_disk_bytes FROM host_meta WHERE id=1 AND runner_id=? AND schema_version=3",[host],|r|Ok(Stats{
        stream_epoch:r.get(0)?,event_seq:r.get(1)?,acked_seq:r.get(2)?,attached:r.get(2)?,
        control:ControlState{control_version:r.get(3)?,draining:r.get(4)?,retiring:r.get(5)?},
        allocated:resources(r,6)?,..Default::default()
    }))?;
    let totals=db.query_row("SELECT coalesce(sum(c),0),coalesce(sum(m),0),coalesce(sum(d),0) FROM (
        SELECT allocated_cpu_milli c,allocated_mem_mib m,allocated_disk_bytes d FROM instance
        UNION ALL SELECT reserved_cpu_milli,reserved_mem_mib,reserved_disk_bytes FROM operation WHERE kind='CREATE' AND accepted_attempt_no IS NOT NULL AND outcome IS NULL
        UNION ALL SELECT residual_cpu_milli,residual_mem_mib,residual_disk_bytes FROM cleanup_intent WHERE state!='DONE')",[],|r|resources(r,0))?;
    if totals != s.allocated {
        s.fault = Some("allocation_mismatch");
    }
    let (lo, hi, n): (u64, u64, u64) = db.query_row(
        "SELECT coalesce(min(seq),0),coalesce(max(seq),0),count(*) FROM capacity_event",
        [],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    )?;
    if s.acked_seq.checked_add(n) != Some(s.event_seq)
        || (n > 0 && (lo != s.acked_seq + 1 || hi != s.event_seq))
    {
        s.fault = Some("event_log_gap");
    }
    (s.pending_results,s.result_bytes,s.oldest_result)=db.query_row("SELECT count(*),coalesce(sum(length(result_bytes)),0),coalesce(min(result_at_ms),0) FROM operation WHERE result_bytes IS NOT NULL",[],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?)))?;
    // Admission records the instance specification for Start in the same
    // columns as the Create reservation. Only unfinished launches contribute.
    (s.inflight, s.launching, s.pending_start) = db.query_row(
        "SELECT count(*), count(*) FILTER(WHERE kind IN ('CREATE','START')),
          coalesce(sum(reserved_cpu_milli) FILTER(WHERE kind IN ('CREATE','START')),0),
          coalesce(sum(reserved_mem_mib) FILTER(WHERE kind IN ('CREATE','START')),0), 0
         FROM operation WHERE accepted_attempt_no IS NOT NULL AND outcome IS NULL",
        [],
        |r| Ok((r.get(0)?, r.get(1)?, resources(r, 2)?)),
    )?;
    s.started = db.query_row(
        "SELECT count(*) FROM instance WHERE state='STARTED'",
        [],
        |r| r.get(0),
    )?;
    let mut tx = Tx {
        conn: &db,
        stats: &mut s,
        event_process: None,
    };
    tx.refresh_events()?;
    s.boot_seq = db.query_row(
        "UPDATE host_meta SET boot_seq=boot_seq+1 WHERE id=1 AND boot_seq<? RETURNING boot_seq",
        [cp_contracts::types::MAX_LUA],
        |r| r.get(0),
    )?;
    Ok((db, s))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn rollback_first_128_jobs_without_publishing_and_commit_129th() {
        let dir = tempfile::TempDir::new().unwrap();
        let mut cfg = crate::next::tests::cfg(&dir);
        cfg.queue = 129;
        let db = Store::open(&cfg, true).await.unwrap();
        let (entered, waiting) = oneshot::channel();
        let (resume, gate) = std::sync::mpsc::channel();
        db.queue
            .try_send(Job {
                kind: KindOfJob::Other,
                queued: Instant::now(),
                slots_used: 0,
                task: Box::new(move |_| {
                    entered.send(()).unwrap();
                    gate.recv().unwrap();
                    Ok(Box::new(|_| {}))
                }),
            })
            .unwrap();
        waiting.await.unwrap();
        let mut replies = Vec::new();
        for n in 1..=129 {
            let (tx, rx) = oneshot::channel();
            db.queue
                .try_send(Job {
                    kind: KindOfJob::Other,
                    queued: Instant::now(),
                    slots_used: 0,
                    task: Box::new(move |db| {
                        if n == 128 {
                            db.conn
                                .execute("UPDATE host_meta SET allocated_cpu_milli=-1", [])?;
                        }
                        if n == 129 {
                            assert_eq!(db.stats.control.control_version, 0);
                        }
                        db.control(ControlState {
                            control_version: n,
                            ..Default::default()
                        })?;
                        Ok(Box::new(move |_| {
                            let _ = tx.send(n);
                        }))
                    }),
                })
                .unwrap();
            replies.push(rx);
        }
        assert!(
            db.try_batch(KindOfJob::Lookup(1), |tx| tx
                .lookup(&crate::next::tests::create("x")))
                .is_err()
        );
        resume.send(()).unwrap();
        let last = replies.pop().unwrap();
        for reply in replies {
            assert!(reply.await.is_err());
        }
        assert_eq!(last.await.unwrap(), 129);
        assert_eq!(db.stats().control.control_version, 129);
        assert_eq!(db.stats().inflight, 0);
    }
}
