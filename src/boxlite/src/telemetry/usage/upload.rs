//! The standalone uploader owns the network request. Its separate sender
//! lock excludes competing uploads but never blocks a client-side increment.
use super::{
    counts::Context,
    events::{self, Trace},
    rotation::{Batch, Pending},
    schedule::{Active, Due},
    state::{self, State},
};
use crate::telemetry::{USAGE_VERSION, config, http};
use chrono::Utc;
use serde::Serialize;
use std::{io, path::Path};
use uuid::Uuid;

#[derive(Serialize)]
struct Marker<'a> {
    #[serde(flatten)]
    activity: &'a Active,
    #[serde(skip_serializing_if = "Option::is_none")]
    timezone: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    wsl2: Option<bool>,
}

fn valid_zone(zone: &str) -> bool {
    zone.len() <= 128
        && zone.split('/').all(|part| {
            !part.is_empty()
                && !part.starts_with('.')
                && part
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"_+-.".contains(&b))
        })
}

impl<'a> Marker<'a> {
    fn valid(&self) -> bool {
        self.activity.context.valid()
            && self.activity.target.as_ref().is_none_or(|target| {
                matches!(
                    target.os.as_str(),
                    "linux" | "macos" | "windows" | "unknown"
                ) && matches!(target.arch.as_str(), "x86_64" | "aarch64" | "unknown")
            })
    }

    fn new(activity: &'a Active) -> Self {
        let Some(target) = &activity.target else {
            return Self {
                activity,
                timezone: None,
                wsl2: None,
            };
        };
        let timezone = iana_time_zone::get_timezone()
            .ok()
            .filter(|zone| valid_zone(zone));
        let wsl2 = target.os == "linux"
            && std::fs::read_to_string("/proc/sys/kernel/osrelease")
                .is_ok_and(|release| release.to_ascii_lowercase().contains("wsl2"));
        Self {
            activity,
            timezone,
            wsl2: wsl2.then_some(true),
        }
    }
}

#[derive(Serialize)]
struct CountReport<'a> {
    day: chrono::NaiveDate,
    batch_id: Uuid,
    has_activity: bool,
    #[serde(flatten)]
    context: &'a Context,
    counts: &'a std::collections::BTreeMap<String, u64>,
}

impl<'a> TryFrom<&'a Batch> for CountReport<'a> {
    type Error = io::Error;
    fn try_from(batch: &'a Batch) -> io::Result<Self> {
        Ok(Self {
            has_activity: batch.end.context.classify(&batch.counts)?,
            day: batch.end.day,
            batch_id: batch.batch_id,
            context: &batch.end.context,
            counts: &batch.counts,
        })
    }
}

#[derive(Serialize)]
#[serde(rename_all = "snake_case")]
enum Payload<'a> {
    ActiveToday(Marker<'a>),
    PendingDays(Vec<CountReport<'a>>),
    Events(&'a [Trace]),
}

#[derive(Serialize)]
struct Request<'a> {
    v: u8,
    installation_id: Uuid,
    #[serde(flatten)]
    payload: Payload<'a>,
}

pub(crate) fn allowed(home: &Path) -> io::Result<Option<config::Settings>> {
    if config::disabled_by_environment().is_some() || !*crate::telemetry::PROCESS.borrow() {
        return Ok(None);
    }
    let settings = config::settings(home)?;
    if settings.enabled == Some(false) {
        return Ok(None);
    }
    Ok(Some(settings))
}

async fn sender_lock(path: &Path) -> io::Result<std::fs::File> {
    let sender = state::open_private(path)?;
    let start = std::time::Instant::now();
    loop {
        match sender.try_lock() {
            Ok(()) => return Ok(sender),
            Err(std::fs::TryLockError::WouldBlock) if start.elapsed().as_secs() < 5 => {
                tokio::time::sleep(std::time::Duration::from_millis(20)).await
            }
            Err(e) => return Err(e.into()),
        }
    }
}

struct Sender<'a> {
    home: &'a Path,
    root: &'a Path,
    endpoint: &'a str,
    id: Uuid,
    client: reqwest::Client,
}

impl Sender<'_> {
    fn checked_state(&self) -> io::Result<State> {
        let state = State::acquire(self.root)?;
        if allowed(self.home)?.is_none_or(|s| s.endpoint.as_str() != self.endpoint)
            || state.identity()? != self.id
        {
            return Err(io::Error::other("telemetry settings changed"));
        }
        Ok(state)
    }

    async fn post(&self, payload: Payload<'_>) -> io::Result<()> {
        let body = serde_json::to_vec(&Request {
            v: USAGE_VERSION,
            installation_id: self.id,
            payload,
        })?;
        drop(self.checked_state()?);
        let response = self
            .client
            .post(self.endpoint)
            .header("Content-Type", "application/json")
            .body(body)
            .send()
            .await
            .map_err(|_| io::Error::other("usage upload failed"))?;
        if response.status() != reqwest::StatusCode::NO_CONTENT {
            return Err(io::Error::other("usage was not acknowledged"));
        }
        Ok(())
    }

    async fn counts(&self, mut pending: Pending) -> io::Result<()> {
        // Allow one follow-up for increments made after a failed historical batch froze.
        for _ in 0..2 {
            if pending.series.is_empty() {
                break;
            }
            self.post(Payload::PendingDays(
                pending
                    .series
                    .iter()
                    .map(CountReport::try_from)
                    .collect::<io::Result<_>>()?,
            ))
            .await?;
            pending.series =
                self.checked_state()?
                    .confirm(self.endpoint, &pending, Utc::now().date_naive())?;
        }
        Ok(())
    }

    async fn traces(&self, pending: &Pending) -> io::Result<()> {
        if pending.journals.is_empty() {
            return Ok(());
        }
        let traces = events::sample(&pending.journals, events::LIMIT)?;
        if !traces.is_empty() {
            self.post(Payload::Events(&traces)).await?;
        }
        // A sealed segment with no eligible samples can be discarded locally.
        self.checked_state()?
            .confirm(self.endpoint, pending, Utc::now().date_naive())?;
        Ok(())
    }

    async fn flush(&self, through: chrono::NaiveDate) -> io::Result<()> {
        let _lock = sender_lock(&self.root.join("sender.lock")).await?;
        let mut counts = self.checked_state()?.pending(self.endpoint, through)?;
        let traces = Pending {
            series: vec![],
            journals: std::mem::take(&mut counts.journals),
        };
        // A failure in either request must leave only its own data pending.
        let count_result = self.counts(counts).await;
        let trace_result = self.traces(&traces).await;
        count_result.and(trace_result)
    }
}

pub async fn send(home: &Path) -> io::Result<()> {
    let Some(settings) = allowed(home)? else {
        return Ok(());
    };
    let root = state::directory()?;
    if !root.is_dir() {
        return Ok(());
    }
    let endpoint = settings.endpoint.as_str();
    let client = http::client_builder().build().map_err(io::Error::other)?;
    // Markers can proceed while another uploader is sending a large journal.
    let marker_lock = sender_lock(&root.join("marker.lock")).await?;
    let (id, due, day) = {
        let state = State::acquire(&root)?;
        if allowed(home)?.is_none_or(|s| s.endpoint != settings.endpoint) {
            return Ok(());
        }
        let guard = state.lock_schedule()?;
        let now = Utc::now();
        let mut schedule = state.schedule(now, settings.interval_hours)?;
        let Some(due) = schedule.claim(&state, now, endpoint)? else {
            return Ok(());
        };
        drop(guard);
        std::fs::File::open(root.join("schedule.json"))?.sync_all()?;
        std::fs::File::open(&root)?.sync_all()?;
        (state.identity()?, due, now.date_naive())
    };
    let sender = Sender {
        home,
        root: &root,
        endpoint,
        id,
        client,
    };
    let (marker, through) = match due {
        Due::First(active) => {
            let marker = Marker::new(&active);
            let result = if marker.valid() {
                sender.post(Payload::ActiveToday(marker)).await
            } else {
                Err(io::Error::other("invalid telemetry marker"))
            };
            (result, day - chrono::Duration::days(1))
        }
        Due::Periodic => (Ok(()), day),
    };
    drop(marker_lock);
    let history = sender.flush(through).await;
    marker.and(history)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::telemetry::{
        Sdk,
        usage::counts::{Backend, Context},
    };

    #[test]
    fn activity_uses_only_this_delta_and_validates_all_keys() {
        let mut batch = Batch {
            end: super::super::counts::Snapshot {
                day: Utc::now().date_naive(),
                series_id: Uuid::new_v4(),
                context: Context::new(Sdk::Python, Backend::Cloud).unwrap(),
                counts: [("execution.start".into(), 10)].into(),
            },
            batch_id: Uuid::new_v4(),
            counts: [("execution.wait".into(), 1), ("opt.exec.async".into(), 1)].into(),
        };
        assert!(!CountReport::try_from(&batch).unwrap().has_activity);
        batch.counts.insert("execution.start".into(), 1);
        assert!(CountReport::try_from(&batch).unwrap().has_activity);
        for (key, n) in [
            ("unknown", 1),
            ("cli.exec", 1),
            ("file.upload", 0),
            ("file.upload", u64::MAX),
        ] {
            batch.counts.insert(key.into(), n);
            assert!(CountReport::try_from(&batch).is_err());
            batch.counts.remove(key);
        }
        batch.end.context = Context::new(Sdk::Cli, Backend::SelfHosted).unwrap();
        batch.counts.insert("sdk.simplebox.exec".into(), 1);
        assert!(CountReport::try_from(&batch).is_err());
    }

    #[test]
    fn timezone_rejects_paths_and_unbounded_labels() {
        for name in ["Etc/UTC", "Asia/Shanghai", "Etc/GMT+8", &"A".repeat(128)] {
            assert!(valid_zone(name));
        }
        for name in [
            "",
            "/etc/localtime",
            "../a",
            "A//B",
            "Bad Zone",
            &"A".repeat(129),
        ] {
            assert!(!valid_zone(name));
        }
    }

    #[test]
    fn marker_rechecks_persisted_context_and_host_labels() {
        use crate::telemetry::usage::schedule::Target;
        let mut active = Active {
            day: Utc::now().date_naive(),
            context: Context::new(Sdk::Python, Backend::Cloud).unwrap(),
            target: Some(Target::current()),
        };
        assert!(Marker::new(&active).valid());
        active.target.as_mut().unwrap().os = "host".into();
        assert!(!Marker::new(&active).valid());
        active.target = None;
        active.context.runtime_version = "local build".into();
        assert!(!Marker::new(&active).valid());
    }

    #[test]
    fn existing_daily_slots_without_target_still_emit_pure_markers() {
        let id = Uuid::new_v4();
        let active = Active {
            day: Utc::now().date_naive(),
            context: Context::new(Sdk::Cli, Backend::Cloud).unwrap(),
            target: None,
        };
        let json = serde_json::to_value(Request {
            v: USAGE_VERSION,
            installation_id: id,
            payload: Payload::ActiveToday(Marker::new(&active)),
        })
        .unwrap();
        assert_eq!(json["installation_id"], id.to_string());
        assert_eq!(json["active_today"]["source"], "cli");
        assert_eq!(json["active_today"]["backend"], "cloud");
        for key in ["os", "arch", "timezone", "wsl2", "sdk"] {
            assert!(json["active_today"].get(key).is_none());
        }
        assert_eq!(json.as_object().unwrap().len(), 3);
    }
}
