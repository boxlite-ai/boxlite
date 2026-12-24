use super::{
    Origin, Usage, counts, launcher,
    schedule::{Due, Schedule},
    state::{self, State},
};
use crate::{
    BoxID,
    telemetry::{Kind, Trigger, config, event::Event},
};
use chrono::Utc;
use std::{io, path::Path, sync::atomic::Ordering};
use uuid::Uuid;

pub(super) struct Series {
    endpoint: String,
    generation: u64,
    until: chrono::DateTime<Utc>,
    day: chrono::NaiveDate,
    page: counts::Page,
}

enum Record<'a> {
    Count(chrono::DateTime<Utc>, &'a [&'a str]),
    Trace(Event),
}

impl Origin {
    fn submit(&self, record: Record) -> io::Result<()> {
        let Some(settings) = config::allowed(&self.root)? else {
            return Ok(());
        };
        let schedule = {
            let mut cache = self.series.try_lock().ok();
            self.persist(
                &settings,
                &record,
                cache.as_deref_mut().unwrap_or(&mut None),
            )?
        };
        if !cfg!(test)
            && let Some(schedule) = schedule
        {
            dispatch(&self.root, &settings, &schedule, &self.context)?;
        }
        Ok(())
    }

    fn persist(
        &self,
        settings: &config::Settings,
        record: &Record,
        cache: &mut Option<Series>,
    ) -> io::Result<Option<Schedule>> {
        let (now, keys) = match record {
            Record::Count(now, keys) => (*now, *keys),
            Record::Trace(event) => (event.timestamp, [].as_slice()),
        };
        let endpoint = settings.endpoint.as_str();
        // An opt-out invalidates old cached deadlines even after re-enabling.
        let generation = crate::telemetry::GENERATION.load(Ordering::Relaxed);
        if !keys.is_empty()
            && let Some(series) = cache.as_ref()
            && series.generation == generation
            && series.endpoint == endpoint
            && series.day == now.date_naive()
            && now < series.until
            && series.page.cached_increment(keys)?
        {
            return Ok(None);
        }
        let state = State::producer(&self.root)?;
        if !still_allowed(&self.root, settings)? {
            return Ok(None);
        }
        let page = match record {
            Record::Trace(event) => {
                state.identity()?;
                let mut event = event.clone();
                if let Some(id) = event.box_ref {
                    event.box_ref = Some(state.reference("client", &id.to_string())?);
                }
                // A full journal must still let this call start a due uploader.
                if state.append(endpoint, &self.context, event).is_err() {
                    tracing::debug!("trace not appended");
                }
                None
            }
            Record::Count(..) => {
                Some(state.increment(endpoint, now.date_naive(), &self.context, keys)?)
            }
        };
        let active = keys.iter().any(|key| counts::active(key));
        let mut schedule = state.schedule(now, settings.interval_hours)?;
        if schedule.deadline(endpoint).is_none() || (active && !schedule.known(&self.context)) {
            // Only one producer needs to register a given pair and destination.
            let key = if active {
                self.context.first_lease()
            } else {
                "initial".into()
            };
            let path = state.root.join(format!(
                "register-{key}-{}.lock",
                counts::digest(endpoint.as_bytes())
            ));
            let election = state::open_private(&path)?;
            if election.try_lock().is_err() {
                return Ok(Some(schedule));
            }
            let _guard = state.lock_schedule()?;
            schedule = state.schedule(now, settings.interval_hours)?;
            if schedule.deadline(endpoint).is_none() || (active && !schedule.known(&self.context)) {
                schedule.register(&state, endpoint, &self.context, &self.target, now, active)?;
            }
        }
        if let Some(page) = page
            && schedule.known(&self.context)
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
        Ok(Some(schedule))
    }
}

fn still_allowed(root: &Path, settings: &config::Settings) -> io::Result<bool> {
    Ok(config::allowed(root)?.is_some_and(|current| {
        current.endpoint == settings.endpoint && current.interval_hours == settings.interval_hours
    }))
}

// Short processes share a lease for each due upload.
fn dispatch(
    root: &Path,
    settings: &config::Settings,
    schedule: &Schedule,
    context: &counts::Context,
) -> io::Result<()> {
    let endpoint = settings.endpoint.as_str();
    let now = Utc::now();
    let Some(task) = schedule.due(now, endpoint) else {
        return Ok(());
    };
    let name = match task {
        Due::First(_) if schedule.unclaimed(context, endpoint) => context.first_lease(),
        Due::First(active) => active.context.first_lease(),
        Due::Periodic => format!("periodic-{}", counts::digest(endpoint.as_bytes())),
    };
    let lease = root.join(&name);
    let guard = state::open_private(&root.join(format!("{name}.lock")))?;
    if guard.try_lock().is_ok()
        && state::read::<i64>(&lease)?.is_none_or(|last| {
            last.div_euclid(86400) != now.timestamp().div_euclid(86400)
                || now.timestamp() - last >= 10
        })
        && still_allowed(root, settings)?
    {
        state::replace(&lease, &now.timestamp())?;
        launcher::start()?;
    }
    Ok(())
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
        if keys.is_empty() || !config::process_allowed() {
            return;
        }
        let record = Record::Count(Utc::now(), keys);
        if origin.submit(record).is_err() {
            tracing::debug!("usage not recorded");
        }
    }

    pub(crate) fn remote(&self) -> bool {
        self.0
            .as_ref()
            .is_some_and(|o| o.context.backend != counts::Backend::Local)
    }

    pub(crate) fn trace(&self, kind: Kind, id: &BoxID, success: bool, trigger: Option<Trigger>) {
        let Some(origin) = &self.0 else {
            return;
        };
        if !config::process_allowed() {
            return;
        }
        use sha2::{Digest, Sha256};
        let digest = Sha256::new()
            .chain_update(origin.namespace.as_bytes())
            .chain_update([0])
            .chain_update(id.as_str().as_bytes())
            .finalize();
        let Ok(reference) = Uuid::from_slice(&digest[..16]) else {
            return;
        };
        let event = Event::new(kind, success, trigger, Some(reference));
        if origin.submit(Record::Trace(event)).is_err() {
            tracing::debug!("trace not recorded");
        }
    }

    #[cfg(test)]
    pub(crate) fn test(home: &std::path::Path, sdk: crate::telemetry::Sdk) -> Self {
        Self::origin(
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
    use futures::StreamExt;
    #[test]
    fn telemetry_namespaces_isolate_the_same_id_in_one_user_journal() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("state");
        let id = crate::BoxIDMint::mint();
        for scope in ["/private/one", "/private/two", "/private/one"] {
            let usage = Usage::origin(root.clone(), Sdk::Rust, None, scope.as_bytes());
            usage.trace(Kind::Create, &id, true, None);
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
        let settings = config::allowed(&root).unwrap().unwrap();
        let mut cache = None;
        let mut increment = || {
            let record = Record::Count(Utc::now(), &["execution.start"]);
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
