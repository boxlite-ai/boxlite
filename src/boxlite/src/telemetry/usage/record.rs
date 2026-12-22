use super::{
    Origin, Usage,
    collector::Record,
    counts, launcher,
    schedule::Due,
    state::{self, State},
    upload,
};
use crate::{
    BoxID,
    telemetry::{Execution, Kind, Trigger, event::Event},
};
use chrono::Utc;
use std::{
    io,
    path::PathBuf,
    sync::Arc,
    time::{Duration, Instant},
};
use uuid::Uuid;

pub(super) struct Series {
    root: PathBuf,
    endpoint: String,
    until: chrono::DateTime<Utc>,
    day: chrono::NaiveDate,
    page: counts::Page,
}

impl Origin {
    pub(super) fn root(&self) -> io::Result<PathBuf> {
        #[cfg(test)]
        return Ok(self.root.clone());
        #[cfg(not(test))]
        state::directory()
    }

    pub(super) fn writer(
        home: PathBuf,
        context: counts::Context,
        target: super::schedule::Target,
    ) -> Self {
        Self {
            #[cfg(test)]
            root: home.join("test-state"),
            home,
            context,
            target,
            namespace: String::new(),
            timer: Default::default(),
            series: Default::default(),
        }
    }

    fn submit(&self, record: Record) -> io::Result<Option<u8>> {
        let Some(settings) = upload::allowed(&self.home)? else {
            return Ok(None);
        };
        if cfg!(test) || self.enqueue(&settings, &record).is_err() {
            self.persist(&settings, &record)?;
        }
        Ok(Some(settings.interval_hours))
    }

    fn count(&self, keys: &[&str]) -> io::Result<Option<u8>> {
        self.submit(Record::Count(
            Utc::now(),
            keys.iter().map(|key| key.to_string()).collect(),
        ))
    }

    pub(super) fn persist(
        &self,
        settings: &crate::telemetry::Settings,
        record: &Record,
    ) -> io::Result<()> {
        let (now, keys) = match record {
            Record::Count(now, keys) => (*now, keys.iter().map(String::as_str).collect::<Vec<_>>()),
            Record::Trace(event) => {
                let state = State::producer(&self.root()?)?;
                if super::user_enabled()? == Some(false) {
                    return Ok(());
                }
                state.identity()?;
                let mut event = event.clone();
                if let Some(id) = event.box_ref {
                    event.box_ref = Some(state.reference("client", &id.to_string())?);
                }
                return state.append(settings.endpoint.as_str(), &self.context, event);
            }
        };
        let endpoint = settings.endpoint.as_str();
        let root = self.root()?;
        if !keys.is_empty()
            && let Ok(cache) = self.series.try_lock()
            && let Some(series) = cache.as_ref()
            && series.root == root
            && series.endpoint == endpoint
            && series.day == now.date_naive()
            && now < series.until
            && series.page.cached_increment(&keys)?
        {
            return Ok(());
        }
        let state = State::producer(&root)?;
        if super::user_enabled()? == Some(false) {
            return Ok(());
        }
        let page = if keys.is_empty() {
            None
        } else {
            Some(state.increment(endpoint, now.date_naive(), &self.context, &keys)?)
        };
        let mut schedule = state.schedule(now, settings.interval_hours)?;
        let active = keys.iter().any(|key| counts::active(key));
        if active && !schedule.known(&self.context) {
            // Only one producer registers this pair. Other producers have
            // already recorded their counts and can return immediately.
            let election = state::open_private(
                &state
                    .root
                    .join(format!("{}.lock", self.context.first_lease())),
            )?;
            if election.try_lock().is_err() {
                return Ok(());
            }
            let _guard = state.lock_schedule()?;
            schedule = state.schedule(now, settings.interval_hours)?;
            schedule.register(&state, endpoint, &self.context, &self.target)?;
        }
        if let Some(page) = page
            && schedule.known(&self.context)
            && let Ok(mut cached) = self.series.try_lock()
        {
            *cached = Some(Series {
                page,
                root,
                endpoint: endpoint.into(),
                day: now.date_naive(),
                until: schedule.next.min(now + chrono::Duration::seconds(1)),
            });
        }
        if let Some(task) = schedule.due(now, endpoint)
            && !cfg!(test)
        {
            let name = match task {
                Due::First(_) if schedule.unclaimed(&self.context, endpoint) => {
                    self.context.first_lease()
                }
                Due::First(active) => active.context.first_lease(),
                Due::Periodic => "periodic".into(),
            };
            let lease = state.root.join(&name);
            let guard = state::open_private(&state.root.join(format!("{name}.lock")))?;
            if guard.try_lock().is_ok()
                && state::read::<i64>(&lease)?.is_none_or(|last| {
                    last.div_euclid(86400) != now.timestamp().div_euclid(86400)
                        || now.timestamp() - last >= 10
                })
            {
                state::replace(&lease, &now.timestamp())?;
                drop(state);
                drop(guard);
                launcher::start(&self.home, None)?;
            }
        }
        Ok(())
    }
}

impl Usage {
    /// Reaching a clean EOF is the only success signal for a streamed download.
    pub(crate) fn download(
        self,
        mut stream: boxlite_shared::BoxByteStream,
        keys: Vec<&'static str>,
    ) -> boxlite_shared::BoxByteStream {
        use std::task::Poll;
        let mut clean = true;
        Box::pin(futures::stream::poll_fn(move |cx| {
            let next = stream.as_mut().poll_next(cx);
            match &next {
                Poll::Ready(Some(Err(_))) => clean = false,
                Poll::Ready(None) if clean => {
                    clean = false;
                    self.count(&keys);
                }
                _ => {}
            }
            next
        }))
    }

    pub fn count(&self, keys: &[&str]) {
        let Some(origin) = &self.0 else {
            return;
        };
        match origin.count(keys) {
            Ok(Some(hours)) if hours < 24 && !cfg!(test) => {
                origin.timer.get_or_init(|| {
                    let weak = Arc::downgrade(origin);
                    if std::thread::Builder::new()
                        .name("boxlite-usage-clock".into())
                        .spawn(move || {
                            loop {
                                std::thread::sleep(Duration::from_secs(60));
                                let Some(origin) = weak.upgrade() else {
                                    break;
                                };
                                if origin.count(&[]).is_err() {
                                    tracing::debug!("telemetry timer skipped");
                                }
                            }
                        })
                        .is_err()
                    {
                        tracing::debug!("telemetry timer unavailable");
                    }
                });
            }
            Err(_) => tracing::debug!("usage not recorded"),
            _ => {}
        }
    }

    pub(crate) fn remote(&self) -> bool {
        self.0
            .as_ref()
            .is_some_and(|o| o.context.backend != counts::Backend::Local)
    }

    pub(crate) fn trace(
        &self,
        kind: Kind,
        id: &BoxID,
        success: bool,
        trigger: Option<Trigger>,
    ) -> Option<(Uuid, Uuid)> {
        let origin = self.0.as_ref()?;
        use sha2::{Digest, Sha256};
        let digest = Sha256::new()
            .chain_update(origin.namespace.as_bytes())
            .chain_update([0])
            .chain_update(id.as_str().as_bytes())
            .finalize();
        let reference = Uuid::from_slice(&digest[..16]).ok()?;
        let event = Event::new(kind, success, trigger, Some(reference));
        let event_id = event.event_id;
        origin.submit(Record::Trace(event)).ok()??;
        Some((event_id, reference))
    }

    pub(crate) fn accepted(&self, id: &BoxID) -> Option<Execution> {
        let (parent, box_ref) = self.trace(Kind::Exec, id, true, None)?;
        Some(Execution {
            parent,
            box_ref,
            started: Instant::now(),
            usage: self.clone(),
        })
    }

    pub(crate) fn complete(&self, parent: Uuid, reference: Uuid, elapsed: u64, code: i32) {
        if let Some(origin) = &self.0
            && origin
                .submit(Record::Trace(Event::completed(
                    parent, reference, elapsed, code,
                )))
                .is_err()
        {
            tracing::debug!("completion trace not recorded");
        }
    }

    #[cfg(test)]
    pub(crate) fn test(home: &std::path::Path, sdk: crate::telemetry::Sdk) -> Self {
        Self::origin(home, sdk, None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::telemetry::{ENDPOINT, Sdk};
    use futures::StreamExt;

    #[tokio::test]
    async fn streamed_download_counts_only_clean_eof_once() {
        let tmp = tempfile::tempdir().unwrap();
        let usage = Usage::test(tmp.path(), Sdk::Go);
        let stream = || Box::pin(futures::stream::iter([Ok(vec![1u8])]));
        let mut cancelled = usage.clone().download(stream(), vec!["file.download"]);
        assert!(cancelled.next().await.unwrap().is_ok());
        drop(cancelled);
        let mut failed = usage.clone().download(
            Box::pin(futures::stream::iter([Err(io::Error::other("cancelled"))])),
            vec!["file.download"],
        );
        assert!(failed.next().await.unwrap().is_err());
        assert!(failed.next().await.is_none());
        assert!(!tmp.path().join("test-state").exists());
        let mut valid = usage.download(stream(), vec!["file.download"]);
        assert!(valid.next().await.unwrap().is_ok());
        assert!(valid.next().await.is_none());
        assert!(valid.next().await.is_none());
        let state = State::acquire(&tmp.path().join("test-state")).unwrap();
        let batch = state.pending(ENDPOINT, Utc::now().date_naive()).unwrap();
        assert_eq!(batch.series[0].counts["file.download"], 1);
    }

    #[test]
    fn cached_counter_reopens_after_user_cleanup() {
        let tmp = tempfile::tempdir().unwrap();
        let usage = Usage::test(tmp.path(), Sdk::Rust);
        let root = tmp.path().join("test-state");
        usage.count(&["execution.start"]);
        let state = State::acquire(&root).unwrap();
        let before = state.identity().unwrap();
        {
            let _pause = state.pause_writers().unwrap();
            std::fs::remove_dir_all(root.join("pending")).unwrap();
        }
        usage.count(&["execution.start"]);
        usage.count(&["execution.start"]);
        let batch = state.pending(ENDPOINT, Utc::now().date_naive()).unwrap();
        assert_eq!(batch.series[0].counts["execution.start"], 2);
        assert_eq!(state.identity().unwrap(), before);
    }
}
