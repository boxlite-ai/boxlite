//! The standalone uploader owns the network request. Its separate sender
//! lock excludes competing uploads but never blocks a client-side increment.
use super::{
    counts,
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
    backend: counts::Backend,
    counts: &'a std::collections::BTreeMap<String, u64>,
}

impl<'a> TryFrom<&'a Batch> for CountReport<'a> {
    type Error = io::Error;
    fn try_from(batch: &'a Batch) -> io::Result<Self> {
        Ok(Self {
            has_activity: counts::classify(&batch.counts)?,
            day: batch.end.day,
            batch_id: batch.batch_id,
            backend: batch.end.backend,
            counts: &batch.counts,
        })
    }
}

#[derive(Serialize)]
#[serde(rename_all = "snake_case")]
enum Payload<'a> {
    ActiveToday(Marker<'a>),
    UsageCounts(Vec<CountReport<'a>>),
    Events(&'a [Trace]),
}

#[derive(Serialize)]
struct Request<'a> {
    v: u8,
    installation_id: Uuid,
    #[serde(flatten)]
    payload: Payload<'a>,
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
    root: &'a Path,
    endpoint: &'a str,
    id: Uuid,
    client: reqwest::Client,
}

impl Sender<'_> {
    fn checked_state(&self) -> io::Result<State> {
        let state = State::acquire(self.root)?;
        if config::allowed(self.root)?.is_none_or(|s| s.endpoint.as_str() != self.endpoint)
            || state.identity()? != self.id
        {
            return Err(io::Error::other("telemetry settings changed"));
        }
        Ok(state)
    }

    // Fails before anything leaves the client, so the data stays pending.
    fn request(&self, payload: Payload<'_>) -> io::Result<Vec<u8>> {
        let body = serde_json::to_vec(&Request {
            v: USAGE_VERSION,
            installation_id: self.id,
            payload,
        })?;
        drop(self.checked_state()?);
        Ok(body)
    }

    async fn deliver(&self, body: Vec<u8>) -> io::Result<()> {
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

    async fn post(&self, payload: Payload<'_>) -> io::Result<()> {
        let body = self.request(payload)?;
        self.deliver(body).await
    }

    // One attempt settles a batch, delivered or not: a refused batch would be
    // refused again and hold back every later one.
    async fn counts(&self, mut pending: Pending) -> io::Result<()> {
        // Allow one follow-up for increments made after a historical batch froze.
        for _ in 0..2 {
            if pending.series.is_empty() {
                break;
            }
            // A batch that fails validation is settled unsent.
            let reports: Vec<_> = pending
                .series
                .iter()
                .filter_map(|batch| CountReport::try_from(batch).ok())
                .collect();
            let delivered = if reports.is_empty() {
                Ok(())
            } else {
                let body = self.request(Payload::UsageCounts(reports))?;
                self.deliver(body).await
            };
            pending.series =
                self.checked_state()?
                    .settle(self.endpoint, &pending, Utc::now().date_naive())?;
            delivered?;
        }
        Ok(())
    }

    async fn traces(&self, pending: &Pending) -> io::Result<()> {
        if pending.journals.is_empty() {
            return Ok(());
        }
        let traces = events::sample(&pending.journals, events::LIMIT)?;
        // A sealed segment with no eligible samples is settled unsent.
        let delivered = if traces.is_empty() {
            Ok(())
        } else {
            let body = self.request(Payload::Events(&traces))?;
            self.deliver(body).await
        };
        self.checked_state()?
            .settle(self.endpoint, pending, Utc::now().date_naive())?;
        delivered
    }

    async fn flush(&self, through: chrono::NaiveDate) -> io::Result<()> {
        let _lock = sender_lock(&self.root.join("sender.lock")).await?;
        let mut counts = self.checked_state()?.pending(self.endpoint, through)?;
        let traces = Pending {
            series: vec![],
            journals: std::mem::take(&mut counts.journals),
        };
        // Each request settles only its own data, so one failure cannot discard the other's.
        let count_result = self.counts(counts).await;
        let trace_result = self.traces(&traces).await;
        count_result.and(trace_result)
    }
}

pub async fn send() -> io::Result<()> {
    let root = state::directory()?;
    let Some(settings) = config::allowed(&root)? else {
        return Ok(());
    };
    if !root.is_dir() {
        return Ok(());
    }
    let endpoint = settings.endpoint.as_str();
    let client = http::client_builder().build().map_err(io::Error::other)?;
    // Markers can proceed while another uploader is sending a large journal.
    let marker_lock = sender_lock(&root.join("marker.lock")).await?;
    let (id, due, through) = {
        let state = State::acquire(&root)?;
        if config::allowed(&root)?.is_none_or(|s| s.endpoint != settings.endpoint) {
            return Ok(());
        }
        let guard = state.lock_schedule()?;
        let now = Utc::now();
        let mut schedule = state.schedule(now, settings.interval_hours)?;
        let today = now.date_naive();
        let through = if schedule.deadline(endpoint).is_some_and(|next| next <= now) {
            today
        } else {
            today - chrono::Duration::days(1)
        };
        let Some(due) = schedule.claim(&state, now, endpoint)? else {
            return Ok(());
        };
        drop(guard);
        std::fs::File::open(root.join("schedule.json"))?.sync_all()?;
        std::fs::File::open(&root)?.sync_all()?;
        (state.identity()?, due, through)
    };
    let sender = Sender {
        root: &root,
        endpoint,
        id,
        client,
    };
    let marker = match due {
        Due::First(active) => {
            let marker = Marker::new(&active);
            if marker.valid() {
                sender.post(Payload::ActiveToday(marker)).await
            } else {
                Err(io::Error::other("invalid telemetry marker"))
            }
        }
        Due::Periodic => Ok(()),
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
                backend: Backend::Cloud,
                counts: [("execution.start".into(), 10)].into(),
            },
            batch_id: Uuid::new_v4(),
            counts: [("opt.exec.async".into(), 1)].into(),
        };
        assert!(!CountReport::try_from(&batch).unwrap().has_activity);
        batch.counts.insert("execution.wait".into(), 1);
        assert!(CountReport::try_from(&batch).unwrap().has_activity);
        batch.counts.remove("execution.wait");
        batch.counts.insert("execution.start".into(), 1);
        assert!(CountReport::try_from(&batch).unwrap().has_activity);
        for (key, n) in [
            ("unknown", 1),
            ("cli.exec", 1),
            ("sdk.simplebox.exec", 1),
            ("opt.orchestration.task", 1),
            ("file.upload", 0),
            ("file.upload", u64::MAX),
        ] {
            batch.counts.insert(key.into(), n);
            assert!(CountReport::try_from(&batch).is_err());
            batch.counts.remove(key);
        }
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
