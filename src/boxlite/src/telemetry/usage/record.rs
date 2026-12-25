use super::{Operation, TelemetryProducer, Usage, counts, launcher, state::State};
use crate::{
    BoxID,
    telemetry::{Kind, config, event::Event},
};
use chrono::Utc;
use std::{
    io,
    path::Path,
    sync::atomic::Ordering,
    time::{Duration, Instant},
};
use uuid::Uuid;

/// Registration runs a few times a day and its loss delays a daily marker, so it
/// may outwait the per-call lock deadline. A holder that outlasts even this is
/// stalled, and later calls stop waiting for it for a while.
const REGISTRATION_WAIT: Duration = Duration::from_millis(250);
const REGISTRATION_BACKOFF: Duration = Duration::from_secs(30);

pub(super) struct Series {
    endpoint: String,
    generation: u64,
    until: chrono::DateTime<Utc>,
    day: chrono::NaiveDate,
    page: counts::Page,
}

struct Record<'a> {
    keys: &'a [&'a str],
    operation: Option<&'a Operation<'a>>,
    now: chrono::DateTime<Utc>,
    started: Instant,
}

impl TelemetryProducer {
    // Consume a known digest on removal so reusing a name cannot revive it.
    fn forget(&self, id: Uuid) -> bool {
        let Ok(mut ids) = self.recent.lock() else {
            return false;
        };
        let Some(pos) = ids.iter().position(|item| *item == id) else {
            return false;
        };
        ids.remove(pos);
        true
    }

    fn remember(&self, id: Uuid) {
        if let Ok(mut ids) = self.recent.lock() {
            if let Some(pos) = ids.iter().position(|item| *item == id) {
                ids.remove(pos);
            }
            if ids.len() == 256 {
                ids.pop_front();
            }
            ids.push_back(id);
        }
    }

    fn append(
        &self,
        state: &State,
        endpoint: &str,
        kind: Kind,
        id: &BoxID,
        now: chrono::DateTime<Utc>,
    ) -> io::Result<()> {
        use sha2::{Digest, Sha256};
        let digest = Sha256::new()
            .chain_update(self.namespace.as_bytes())
            .chain_update([0])
            .chain_update(id.as_str().as_bytes())
            .finalize();
        let reference = Uuid::from_slice(&digest[..16]).map_err(io::Error::other)?;
        // The delete argument may be an alias. Only link an ID this client has seen.
        if kind == Kind::Remove && !self.forget(reference) {
            return Ok(());
        }
        let box_ref = state.reference("client", &reference.to_string())?;
        let event = Event::new(kind, box_ref, now);
        state.append(endpoint, &self.context, event)?;
        if kind != Kind::Remove {
            self.remember(reference);
        }
        Ok(())
    }

    fn registration_deadline(&self, started: Instant) -> Instant {
        let backing_off = self
            .registration_retry
            .lock()
            .is_ok_and(|retry| retry.is_some_and(|at| started < at));
        if backing_off {
            started
        } else {
            started + REGISTRATION_WAIT
        }
    }

    fn submit(&self, record: Record) -> io::Result<()> {
        let Some(settings) = config::allowed(&self.root)? else {
            return Ok(());
        };
        let launch = {
            let mut cache = self.series.try_lock().ok();
            self.persist(
                &settings,
                &record,
                cache.as_deref_mut().unwrap_or(&mut None),
            )?
        };
        if launch && !cfg!(test) && still_allowed(&self.root, &settings)? {
            launcher::start()?;
        }
        Ok(())
    }

    fn persist(
        &self,
        settings: &config::Settings,
        record: &Record,
        cache: &mut Option<Series>,
    ) -> io::Result<bool> {
        let slots = counts::Slots::resolve(record.keys)?;
        let now = record.now;
        let endpoint = settings.endpoint.as_str();
        // An opt-out invalidates old cached deadlines even after re-enabling.
        let generation = crate::telemetry::GENERATION.load(Ordering::Relaxed);
        if record.operation.is_none()
            && let Some(series) = cache.as_ref()
            && series.generation == generation
            && series.endpoint == endpoint
            && series.day == now.date_naive()
            && now < series.until
            && series.page.cached_increment(&slots)?
        {
            return Ok(false);
        }
        let state = State::producer(
            &self.root,
            record.started,
            self.registration_deadline(record.started),
        )?;
        if !still_allowed(&self.root, settings)? {
            return Ok(false);
        }
        let page = state.increment(endpoint, now.date_naive(), &self.context, &slots)?;
        if let Some(operation) = record.operation {
            operation.for_each_box(|kind, id| {
                if let Err(err) = self.append(&state, endpoint, kind, id, now) {
                    tracing::debug!(kind = ?err.kind(), "trace not appended");
                }
            });
        }
        let active = slots.active();
        let mut schedule = state.schedule(now, settings.interval_hours)?;
        let launch = schedule
            .register(&state, endpoint, &self.context, &self.target, now, active)
            .inspect_err(|err| {
                if err.kind() == io::ErrorKind::TimedOut
                    && let Ok(mut retry) = self.registration_retry.lock()
                {
                    *retry = Some(record.started + REGISTRATION_BACKOFF);
                }
            })?;
        if schedule.known(&self.context)
            && let Some(next) = schedule.deadline(endpoint)
        {
            *cache = Some(Series {
                page,
                generation,
                endpoint: endpoint.into(),
                day: now.date_naive(),
                until: next.min(now + chrono::Duration::seconds(1)),
            });
        }
        Ok(launch)
    }
}

fn still_allowed(root: &Path, settings: &config::Settings) -> io::Result<bool> {
    Ok(config::allowed(root)?.is_some_and(|current| {
        current.endpoint == settings.endpoint && current.interval_hours == settings.interval_hours
    }))
}

impl Usage {
    pub fn count(&self, keys: &[&str]) {
        self.record(keys, None);
    }

    pub(crate) fn operation(&self, operation: Operation<'_>) {
        self.record(operation.keys(), Some(&operation));
    }

    fn record(&self, keys: &[&str], operation: Option<&Operation<'_>>) {
        let Some(producer) = &self.0 else {
            return;
        };
        if keys.is_empty() || !config::process_allowed() {
            return;
        }
        let record = Record {
            keys,
            operation,
            now: Utc::now(),
            started: Instant::now(),
        };
        if let Err(err) = producer.submit(record) {
            tracing::debug!(kind = ?err.kind(), "usage not recorded");
        }
    }

    #[cfg(test)]
    pub(crate) fn recorded_count(&self, key: &str) -> u64 {
        let producer = self.0.as_ref().unwrap();
        let state = State::acquire(&producer.root).unwrap();
        let day = Utc::now().date_naive();
        let dir = state.day_dir(crate::telemetry::ENDPOINT, day);
        let snapshot = state.snapshot(day, &dir, producer.context.backend).unwrap();
        snapshot.counts.get(key).copied().unwrap_or_default()
    }

    #[cfg(test)]
    pub(crate) fn test(home: &std::path::Path, sdk: crate::telemetry::Sdk) -> Self {
        Self::producer(
            home.join("test-state"),
            sdk,
            None,
            home.as_os_str().as_encoded_bytes(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::telemetry::{ENDPOINT, Sdk};

    #[test]
    fn producer_rejects_unregistered_keys_before_storage_and_on_a_cache_hit() {
        let tmp = tempfile::tempdir().unwrap();
        let sdk = Usage::test(tmp.path(), Sdk::Python);
        let cli = Usage::test(tmp.path(), Sdk::Cli);
        for usage in [&sdk, &cli] {
            for key in [
                "cli.run",
                "sdk.codebox.run",
                "opt.orchestration.task",
                "unknown",
            ] {
                usage.count(&["box.list", key]);
            }
        }
        assert!(!tmp.path().join("test-state").exists());
        for usage in [&sdk, &cli] {
            usage.count(&["box.list"]);
            usage.count(&["box.list", "cli.run"]);
            usage.count(&["sdk.codebox.run", "box.list"]);
        }
        let state = State::acquire(&tmp.path().join("test-state")).unwrap();
        let pending = state.pending(ENDPOINT, Utc::now().date_naive()).unwrap();
        assert_eq!(pending.series.len(), 1);
        assert_eq!(pending.series[0].counts.len(), 1);
        assert_eq!(pending.series[0].counts["box.list"], 2);
    }

    #[test]
    fn broken_journal_keeps_the_operation_count_and_daily_activity() {
        let tmp = tempfile::tempdir().unwrap();
        let usage = Usage::test(tmp.path(), Sdk::Rust);
        let producer = usage.0.as_ref().unwrap();
        let state = State::acquire(&producer.root).unwrap();
        std::fs::write(producer.root.join("salt.json"), b"corrupt").unwrap();
        drop(state);

        usage.operation(Operation::Start(&crate::BoxIDMint::mint()));
        assert_eq!(usage.recorded_count("box.start"), 1);
        let now = Utc::now();
        let state = State::acquire(&producer.root).unwrap();
        assert!(state.schedule(now, 24).unwrap().known(&producer.context));
        assert!(
            !state
                .day_dir(ENDPOINT, now.date_naive())
                .join("active.jsonl")
                .exists()
        );
    }

    #[test]
    fn a_stalled_lock_holder_cannot_hang_a_public_call() {
        let mut hung = Vec::new();
        for name in ["init.lock", "schedule.lock", "active.jsonl", "trace.bytes"] {
            let tmp = tempfile::tempdir().unwrap();
            let usage = Usage::test(tmp.path(), Sdk::Rust);
            let root = tmp.path().join("test-state");
            usage.operation(Operation::Create(
                &crate::BoxIDMint::mint(),
                &["box.create"],
            ));
            let state = State::acquire(&root).unwrap();
            let destination = state.destination(ENDPOINT);
            let held = match name {
                // Without these files the next call must initialize or register again.
                "init.lock" => {
                    std::fs::remove_file(root.join("salt.json")).unwrap();
                    root.join(name)
                }
                "schedule.lock" => {
                    std::fs::remove_file(root.join("schedule.json")).unwrap();
                    root.join(name)
                }
                "active.jsonl" => state.day_dir(ENDPOINT, Utc::now().date_naive()).join(name),
                _ => destination.join(name),
            };
            drop(state);
            let holder = std::fs::File::options()
                .read(true)
                .write(true)
                .open(&held)
                .unwrap();
            holder.lock().unwrap();

            let (done, returned) = std::sync::mpsc::channel();
            let client = usage.clone();
            let call = std::thread::spawn(move || {
                client.operation(Operation::Create(
                    &crate::BoxIDMint::mint(),
                    &["box.create"],
                ));
                done.send(()).unwrap();
            });
            let finished = returned
                .recv_timeout(std::time::Duration::from_secs(2))
                .is_ok();
            if finished && name == "schedule.lock" {
                // The stalled registration is not waited for again.
                let again = Instant::now();
                usage.operation(Operation::Create(
                    &crate::BoxIDMint::mint(),
                    &["box.create"],
                ));
                assert!(again.elapsed() < REGISTRATION_WAIT);
                assert_eq!(usage.recorded_count("box.create"), 3);
                holder.unlock().unwrap();
                call.join().unwrap();
                continue;
            }
            // Release before asserting so a hung call can still be joined.
            holder.unlock().unwrap();
            call.join().unwrap();
            if !finished {
                hung.push(name);
            }
            assert_eq!(usage.recorded_count("box.create"), 2, "{name}");
        }
        assert!(hung.is_empty(), "calls waited for the holders of {hung:?}");
    }

    #[test]
    fn concurrent_clients_keep_every_count_under_the_lock_deadline() {
        const CLIENTS: usize = 8;
        const CALLS: u64 = 5;
        let tmp = tempfile::tempdir().unwrap();
        let first = Usage::test(tmp.path(), Sdk::Rust);
        first.operation(Operation::Create(
            &crate::BoxIDMint::mint(),
            &["box.create"],
        ));
        std::thread::scope(|scope| {
            for _ in 0..CLIENTS {
                scope.spawn(|| {
                    let usage = Usage::test(tmp.path(), Sdk::Rust);
                    for _ in 0..CALLS {
                        usage.operation(Operation::Create(
                            &crate::BoxIDMint::mint(),
                            &["box.create"],
                        ));
                    }
                });
            }
        });
        assert_eq!(
            first.recorded_count("box.create"),
            CLIENTS as u64 * CALLS + 1
        );
    }

    #[test]
    fn telemetry_namespaces_isolate_the_same_id_in_one_user_journal() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("state");
        let id = crate::BoxIDMint::mint();
        for scope in ["/private/one", "/private/two", "/private/one"] {
            let usage = Usage::producer(root.clone(), Sdk::Rust, None, scope.as_bytes());
            usage.operation(Operation::Create(&id, &["box.create"]));
        }
        let state = State::acquire(&root).unwrap();
        let journal = state
            .day_dir(ENDPOINT, Utc::now().date_naive())
            .join("active.jsonl");
        let data = std::fs::read_to_string(journal).unwrap();
        assert!(!data.contains("/private/"));
        assert!(!data.contains(id.as_str()));
        let refs: Vec<_> = data
            .lines()
            .map(|line| {
                serde_json::from_str::<serde_json::Value>(line).unwrap()["box_ref"]
                    .as_str()
                    .unwrap()
                    .to_string()
            })
            .collect();
        assert_eq!(refs.len(), 3);
        assert_eq!(refs[0], refs[2]);
        assert_ne!(refs[0], refs[1]);
    }

    #[test]
    fn cached_counter_reopens_after_user_cleanup() {
        let tmp = tempfile::tempdir().unwrap();
        let usage = Usage::test(tmp.path(), Sdk::Rust);
        let root = tmp.path().join("test-state");
        let settings = config::allowed(&root).unwrap().unwrap();
        let mut cache = None;
        let mut increment = || {
            let record = Record {
                now: Utc::now(),
                started: Instant::now(),
                keys: &["execution.start"],
                operation: None,
            };
            usage
                .0
                .as_ref()
                .unwrap()
                .persist(&settings, &record, &mut cache)
                .unwrap();
            assert!(cache.is_some());
        };
        increment();
        let state = State::acquire(&root).unwrap();
        let before = state.identity().unwrap();
        {
            let _pause = state.pause_writers().unwrap();
            std::fs::remove_dir_all(root.join("pending")).unwrap();
        }
        increment();
        increment();
        let batch = state.pending(ENDPOINT, Utc::now().date_naive()).unwrap();
        assert_eq!(batch.series[0].counts["execution.start"], 2);
        assert_eq!(state.identity().unwrap(), before);
    }
}
