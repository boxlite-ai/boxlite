//! The recording entry points. A call resolves its counters, derives the Box
//! references it may link and hands both to the recorder's memory.
use super::{Operation, TelemetryProducer, Usage, counts::Slots};
use crate::{
    BoxID,
    telemetry::{Kind, config, event::Event},
};
use chrono::{DateTime, Utc};
use uuid::Uuid;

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

    /// The event carries this client's own reference. The raw ID stays here,
    /// and a flush replaces the reference with the user's salted one.
    fn event(&self, kind: Kind, id: &BoxID, now: DateTime<Utc>) -> Option<Event> {
        use sha2::{Digest, Sha256};
        let digest = Sha256::new()
            .chain_update(self.namespace.as_bytes())
            .chain_update([0])
            .chain_update(id.as_str().as_bytes())
            .finalize();
        let reference = Uuid::from_slice(&digest[..16]).ok()?;
        // The delete argument may be an alias. Only link an ID this client has seen.
        if kind == Kind::Remove {
            if !self.forget(reference) {
                return None;
            }
        } else {
            self.remember(reference);
        }
        Some(Event::new(kind, reference, now))
    }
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
        // Before any lock: a forked child may have inherited one that is held.
        if !producer.recorder.owned() {
            return;
        }
        if keys.is_empty() || !config::process_allowed() {
            return;
        }
        let Ok(slots) = Slots::resolve(keys) else {
            tracing::debug!("usage not recorded: unregistered key");
            return;
        };
        let now = Utc::now();
        let mut events = Vec::new();
        if let Some(operation) = operation {
            operation.for_each_box(|kind, id| events.extend(producer.event(kind, id, now)));
        }
        producer
            .recorder
            .record(&producer.context, &producer.target, &slots, events, now);
    }

    /// Flush this client's recorder and read what the spool then holds.
    #[cfg(test)]
    pub(super) fn flushed(&self) -> super::spool::Claim {
        let producer = self.0.as_ref().unwrap();
        let recorder = &producer.recorder;
        recorder.drain(std::time::Instant::now() + super::recorder::SHUTDOWN_WAIT);
        super::spool::Spool::new(recorder.root(), crate::telemetry::ENDPOINT).flushed()
    }

    /// The flushed Box events as they would go on the wire.
    #[cfg(test)]
    pub(crate) fn flushed_events(&self) -> Vec<serde_json::Value> {
        let traces = self.flushed().traces;
        traces
            .iter()
            .map(|trace| serde_json::to_value(trace).unwrap())
            .collect()
    }

    #[cfg(test)]
    pub(crate) fn recorded_count(&self, key: &str) -> u64 {
        let backend = self.0.as_ref().unwrap().context.backend;
        self.flushed()
            .counts
            .counts
            .iter()
            .filter(|item| item.backend == backend)
            .filter_map(|item| item.counts.get(key))
            .sum()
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
    use crate::telemetry::Sdk;

    #[test]
    fn unregistered_keys_reject_the_whole_call() {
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
        assert!(sdk.flushed().counts.is_empty());
        assert!(!tmp.path().join("test-state").exists());
        for usage in [&sdk, &cli] {
            usage.count(&["box.list"]);
            usage.count(&["box.list", "cli.run"]);
            usage.count(&["sdk.codebox.run", "box.list"]);
        }
        let flushed = sdk.flushed();
        assert_eq!(flushed.counts.counts.len(), 1);
        assert_eq!(flushed.counts.counts[0].counts.len(), 1);
        assert_eq!(sdk.recorded_count("box.list"), 2);
        // The CLI and the SDK are two clients of one backend on this day.
        assert_eq!(flushed.counts.active.len(), 2);
    }

    #[test]
    fn clients_of_one_process_share_a_recorder_and_every_count() {
        const CLIENTS: usize = 8;
        const CALLS: u64 = 5;
        let tmp = tempfile::tempdir().unwrap();
        let first = Usage::test(tmp.path(), Sdk::Rust);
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
        assert_eq!(first.recorded_count("box.create"), CLIENTS as u64 * CALLS);
        assert_eq!(first.flushed().traces.len(), CLIENTS * CALLS as usize);
    }

    #[test]
    fn telemetry_namespaces_isolate_the_same_id_and_hide_it() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("state");
        let id = crate::BoxIDMint::mint();
        let mut clients = Vec::new();
        for scope in ["/private/one", "/private/two", "/private/one"] {
            let usage = Usage::producer(root.clone(), Sdk::Rust, None, scope.as_bytes());
            usage.operation(Operation::Create(&id, &["box.create"]));
            clients.push(usage);
        }
        let traces = clients[0].flushed().traces;
        let text = serde_json::to_string(&traces).unwrap();
        assert!(!text.contains("/private/"));
        assert!(!text.contains(id.as_str()));
        let refs: Vec<_> = traces.iter().map(|t| t.event.box_ref.unwrap()).collect();
        assert_eq!(refs.len(), 3);
        assert_eq!(refs[0], refs[2]);
        assert_ne!(refs[0], refs[1]);
    }

    #[test]
    fn a_remove_links_only_a_box_this_client_has_seen() {
        let tmp = tempfile::tempdir().unwrap();
        let usage = Usage::test(tmp.path(), Sdk::Rust);
        let id = crate::BoxIDMint::mint();
        let remove = |key: &str| usage.operation(Operation::Remove { key, force: false });
        remove(id.as_str());
        usage.operation(Operation::Create(&id, &["box.create"]));
        remove(id.as_str());
        remove(id.as_str());
        let kinds: Vec<_> = usage
            .flushed()
            .traces
            .iter()
            .map(|t| t.event.event)
            .collect();
        assert_eq!(kinds, [Kind::Create, Kind::Remove]);
        assert_eq!(usage.recorded_count("box.delete"), 3);
    }

    #[test]
    fn the_last_client_to_close_flushes() {
        let tmp = tempfile::tempdir().unwrap();
        let usage = Usage::test(tmp.path(), Sdk::Rust);
        let handle = usage.clone();
        usage.count(&["box.list"]);
        drop(usage);
        let spool = super::super::spool::Spool::new(
            &tmp.path().join("test-state"),
            crate::telemetry::ENDPOINT,
        );
        assert!(spool.flushed().counts.is_empty());
        drop(handle);
        crate::telemetry::usage::flush();
        assert_eq!(spool.flushed().counts.counts[0].counts["box.list"], 1);
    }

    #[test]
    fn a_forked_child_does_not_wait_for_a_client_lock() {
        use crate::telemetry::usage::{counts, recorder::Recorder, spool::Target};
        let tmp = tempfile::tempdir().unwrap();
        let usage = Usage(Some(std::sync::Arc::new(TelemetryProducer {
            recorder: Recorder::inherited(tmp.path()),
            context: counts::Context::new(Sdk::Rust, counts::Backend::Local).unwrap(),
            target: Target::current(),
            namespace: String::new(),
            recent: Default::default(),
        })));
        // A parent thread that does not exist in the child held this at the fork.
        let held = usage.0.as_ref().unwrap().recent.lock().unwrap();
        let (done, returned) = std::sync::mpsc::channel();
        let handle = usage.clone();
        std::thread::spawn(move || {
            let id = crate::BoxIDMint::mint();
            handle.operation(Operation::Create(&id, &["box.create"]));
            done.send(()).ok();
        });
        let waited = returned.recv_timeout(std::time::Duration::from_secs(5));
        drop(held);
        assert!(waited.is_ok(), "the call waited for the inherited lock");
    }
}
