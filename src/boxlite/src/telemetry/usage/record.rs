use super::{
    Origin, Usage, counts, launcher,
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

impl Origin {
    fn root(&self) -> io::Result<PathBuf> {
        #[cfg(test)]
        return Ok(self.root.clone());
        #[cfg(not(test))]
        state::directory()
    }

    fn update<T>(
        &self,
        write: impl FnOnce(&State, &str) -> io::Result<T>,
    ) -> io::Result<Option<T>> {
        let Some(settings) = upload::allowed(&self.home)? else {
            return Ok(None);
        };
        let state = State::acquire(&self.root()?)?;
        if super::user_enabled()? == Some(false) {
            return Ok(None);
        }
        state.identity()?;
        write(&state, settings.endpoint.as_str()).map(Some)
    }

    fn count(&self, keys: &[&str]) -> io::Result<Option<u8>> {
        let Some(settings) = upload::allowed(&self.home)? else {
            return Ok(None);
        };
        let now = Utc::now();
        let endpoint = settings.endpoint.as_str();
        let state = State::acquire(&self.root()?)?;
        if super::user_enabled()? == Some(false) {
            return Ok(None);
        }
        state.identity()?;
        if !keys.is_empty() {
            state.increment(endpoint, now.date_naive(), &self.context, keys)?;
        }
        let mut schedule = state.schedule(now, settings.interval_hours)?;
        if keys.iter().any(|key| counts::active(key)) {
            schedule.register(&state, endpoint, &self.context)?;
        }
        if let Some(task) = schedule.due(now, endpoint)
            && !cfg!(test)
        {
            // Prevent bursts of short processes spawning a child for every
            // call while the first uploader is starting. Expire a failed
            // launch without consuming its POST slot.
            let lease = match task {
                Due::First(_) if schedule.unclaimed(&self.context, endpoint) => {
                    format!("first-{:?}", self.context.sdk)
                }
                Due::First(active) => format!("first-{:?}", active.context.sdk),
                Due::Periodic => "periodic".into(),
            };
            let lease = state.root.join(lease);
            if state::read::<i64>(&lease)?.is_none_or(|last| {
                last.div_euclid(86400) != now.timestamp().div_euclid(86400)
                    || now.timestamp() - last >= 10
            }) {
                state::save(&lease, &now.timestamp())?;
                drop(state);
                launcher::launch(&self.home)?;
            }
        }
        Ok(Some(settings.interval_hours))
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
        origin
            .update(|state, endpoint| {
                let reference = state.reference(&origin.namespace, id.as_str())?;
                let event = Event::new(kind, success, trigger, Some(reference));
                let event_id = event.event_id;
                state.append(endpoint, &origin.context, event)?;
                Ok((event_id, reference))
            })
            .unwrap_or_else(|_| {
                tracing::debug!("trace not recorded");
                None
            })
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
                .update(|state, endpoint| {
                    state.append(
                        endpoint,
                        &origin.context,
                        Event::completed(parent, reference, elapsed, code),
                    )
                })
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
}
