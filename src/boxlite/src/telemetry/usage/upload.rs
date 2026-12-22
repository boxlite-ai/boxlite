//! The standalone uploader owns the network request. Its separate sender
//! lock excludes competing uploads but never blocks a client-side increment.
use super::{
    counts::Snapshot,
    events::{self, Trace},
    rotation::Pending,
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
struct Batch<'a> {
    v: u8,
    installation_id: Uuid,
    #[serde(skip_serializing_if = "Option::is_none")]
    active_today: Option<Marker<'a>>,
    pending_days: &'a [Snapshot],
    events: &'a [Trace],
}

fn batch(id: Uuid, due: &Due, pending: &Pending) -> io::Result<Option<Vec<u8>>> {
    let active_today = match due {
        Due::First(marker) => Some(Marker::new(marker)),
        Due::Periodic => None,
    };
    let traces = events::sample(&pending.journals, events::LIMIT)?;
    if active_today.is_none() && pending.series.is_empty() && traces.is_empty() {
        return Ok(None);
    }
    Ok(Some(serde_json::to_vec(&Batch {
        v: USAGE_VERSION,
        installation_id: id,
        active_today,
        pending_days: &pending.series,
        events: &traces,
    })?))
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

pub async fn send(home: &Path) -> io::Result<()> {
    let Some(settings) = allowed(home)? else {
        return Ok(());
    };
    let root = state::directory()?;
    if !root.is_dir() {
        return Ok(());
    }
    let endpoint = settings.endpoint.as_str();
    let sender = state::open_private(&root.join("sender.lock"))?;
    let start = std::time::Instant::now();
    loop {
        match sender.try_lock() {
            Ok(()) => break,
            Err(std::fs::TryLockError::WouldBlock) if start.elapsed().as_secs() < 5 => {
                tokio::time::sleep(std::time::Duration::from_millis(20)).await
            }
            Err(e) => return Err(e.into()),
        }
    }
    let now = Utc::now();
    let (id, due, pending) = {
        let state = State::acquire(&root)?;
        let schedule = state.schedule(now, settings.interval_hours)?;
        let Some(due) = schedule.due(now, endpoint) else {
            return Ok(());
        };
        let through = match due {
            Due::First(_) => now.date_naive() - chrono::Duration::days(1),
            Due::Periodic => now.date_naive(),
        };
        (state.identity()?, due, state.pending(endpoint, through)?)
    };
    let body = batch(id, &due, &pending)?;
    let client = http::client_builder().build().map_err(io::Error::other)?;
    {
        let state = State::acquire(&root)?;
        let now2 = Utc::now();
        if now2.date_naive() != now.date_naive()
            || allowed(home)?.is_none_or(|s| s.endpoint != settings.endpoint)
            || state.identity()? != id
        {
            return Ok(());
        }
        let guard = state.lock_schedule()?;
        let mut schedule = state.schedule(now2, settings.interval_hours)?;
        if !matches!(
            (&due, schedule.due(now2, endpoint)),
            (Due::First(_), Some(Due::First(_))) | (Due::Periodic, Some(Due::Periodic))
        ) {
            return Ok(());
        }
        schedule.claim(&state, now2, endpoint)?;
        drop(guard);
        // Keep durability work off the registration path.
        std::fs::File::open(root.join("schedule.json"))?.sync_all()?;
        std::fs::File::open(&root)?.sync_all()?;
        if body.is_none() {
            // No uploadable groups survived sampling. This is a local discard.
            return state.confirm(endpoint, &pending, now2.date_naive());
        }
    }
    let Some(body) = body else {
        return Ok(());
    };
    let response = client
        .post(settings.endpoint.clone())
        .header("Content-Type", "application/json")
        .body(body)
        .send()
        .await
        .map_err(|_| io::Error::other("usage upload failed"))?;
    if response.status() != reqwest::StatusCode::NO_CONTENT {
        return Err(io::Error::other("usage was not acknowledged"));
    }
    let state = State::acquire(&root)?;
    if state.identity()? == id {
        state.confirm(endpoint, &pending, Utc::now().date_naive())?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::telemetry::{
        Sdk,
        usage::counts::{Backend, Context},
    };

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
    fn empty_period_is_silent_and_first_has_no_credentials() {
        let id = Uuid::new_v4();
        let pending = Pending {
            series: vec![],
            journals: vec![],
        };
        assert!(batch(id, &Due::Periodic, &pending).unwrap().is_none());
        let due = Due::First(Active {
            day: Utc::now().date_naive(),
            context: Context::new(Sdk::Cli, Backend::Cloud).unwrap(),
            target: None,
        });
        let json: serde_json::Value =
            serde_json::from_slice(&batch(id, &due, &pending).unwrap().unwrap()).unwrap();
        assert_eq!(json["installation_id"], id.to_string());
        assert_eq!(json["active_today"]["source"], "cli");
        assert_eq!(json["active_today"]["backend"], "cloud");
        for key in ["os", "arch", "timezone", "wsl2"] {
            assert!(json["active_today"].get(key).is_none());
        }
        assert!(json["active_today"].get("sdk").is_none());
        assert_eq!(json.as_object().unwrap().len(), 5);
    }
}
