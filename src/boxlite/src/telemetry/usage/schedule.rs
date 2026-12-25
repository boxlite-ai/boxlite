//! First use per client and backend, with a shared periodic deadline. The parent
//! registers work. Only the uploader consumes a slot, immediately before HTTP.
use super::{
    counts::{Context, digest},
    state::{self, State},
};
use chrono::{DateTime, Duration, NaiveDate, Utc};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, io};

// A different executable may upload this slot later in the day.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub(super) struct Target {
    pub os: String,
    pub arch: String,
}

impl Target {
    pub fn current() -> Self {
        let os = match std::env::consts::OS {
            os @ ("linux" | "macos" | "windows") => os,
            _ => "unknown",
        };
        let arch = match std::env::consts::ARCH {
            arch @ ("aarch64" | "x86_64") => arch,
            _ => "unknown",
        };
        Self {
            os: os.into(),
            arch: arch.into(),
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(super) struct Active {
    pub day: NaiveDate,
    #[serde(flatten)]
    pub context: Context,
    #[serde(flatten)]
    pub target: Option<Target>,
}

#[derive(Serialize, Deserialize)]
struct Slot {
    context: Context,
    target: Option<Target>,
    destination: String,
    attempted: bool,
    launched_at: Option<DateTime<Utc>>,
}

impl Context {
    // CLI has no SDK. Versions and CI labels do not reset daily activity.
    fn first_key(&self) -> (Option<crate::telemetry::Sdk>, super::Backend) {
        (self.sdk, self.backend)
    }
}

#[derive(Serialize, Deserialize)]
pub(super) struct Schedule {
    day: NaiveDate,
    slots: Vec<Slot>,
    periods: BTreeMap<String, Period>,
    #[serde(skip)]
    interval: u8,
}

#[derive(Serialize, Deserialize)]
struct Period {
    next: DateTime<Utc>,
    interval: u8,
    launched_at: Option<DateTime<Utc>>,
}

#[derive(Clone, Debug)]
pub(super) enum Due {
    First(Active),
    Periodic,
}

impl State {
    fn schedule_file(&self) -> io::Result<std::fs::File> {
        state::open_private(&self.root.join("schedule.lock"))
    }

    pub fn lock_schedule(&self) -> io::Result<std::fs::File> {
        let file = self.schedule_file()?;
        file.lock()?;
        Ok(file)
    }

    // An interrupted write can leave a damaged file. Treat it as absent so the
    // next store replaces it.
    fn saved_schedule(&self) -> io::Result<Option<Schedule>> {
        match state::read(&self.root.join("schedule.json")) {
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::InvalidData | io::ErrorKind::UnexpectedEof
                ) =>
            {
                tracing::debug!("rebuilding damaged telemetry schedule");
                Ok(None)
            }
            saved => saved,
        }
    }

    pub fn cancel_unclaimed(&self) -> io::Result<()> {
        if let Some(mut schedule) = self.saved_schedule()? {
            schedule.slots.retain(|slot| slot.attempted);
            schedule.periods.clear();
            schedule.store(self)?;
        }
        Ok(())
    }

    pub fn schedule(&self, now: DateTime<Utc>, hours: u8) -> io::Result<Schedule> {
        let mut schedule = self.saved_schedule()?.unwrap_or_else(|| Schedule {
            day: now.date_naive(),
            slots: Vec::new(),
            periods: BTreeMap::new(),
            interval: hours,
        });
        if schedule.day > now.date_naive() {
            return Err(io::Error::other("UTC clock moved backwards"));
        }
        if schedule.day < now.date_naive() {
            schedule.day = now.date_naive();
            schedule.slots.clear();
        }
        schedule.interval = hours;
        Ok(schedule)
    }
}

impl Schedule {
    pub fn deadline(&self, endpoint: &str) -> Option<DateTime<Utc>> {
        let period = self.periods.get(&digest(endpoint.as_bytes()))?;
        // Rebase an interval override on the last claim, never on a new client.
        Some(period.next + Duration::hours(i64::from(self.interval) - i64::from(period.interval)))
    }

    fn advance(&mut self, now: DateTime<Utc>, endpoint: &str) {
        self.periods.insert(
            digest(endpoint.as_bytes()),
            Period {
                next: now + Duration::hours(self.interval.into()),
                interval: self.interval,
                launched_at: None,
            },
        );
    }

    // A lease suppresses duplicate launches, but only the uploader claims a task.
    // Each client/backend and each receiver deadline gets an independent lease.
    fn available_lease(
        &mut self,
        now: DateTime<Utc>,
        endpoint: &str,
    ) -> Option<&mut Option<DateTime<Utc>>> {
        let available = |last: Option<DateTime<Utc>>| {
            last.is_none_or(|time| {
                time.date_naive() != now.date_naive() || now - time >= Duration::seconds(10)
            })
        };
        let dest = digest(endpoint.as_bytes());
        let periodic = self.deadline(endpoint).is_some_and(|next| next <= now);
        let mut waiting = false;
        for slot in &mut self.slots {
            if !slot.attempted && slot.destination == dest {
                waiting = true;
                if available(slot.launched_at) {
                    return Some(&mut slot.launched_at);
                }
            }
        }
        if waiting || !periodic {
            return None;
        }
        let period = self.periods.get_mut(&dest)?;
        available(period.launched_at).then_some(&mut period.launched_at)
    }

    pub fn register(
        &mut self,
        state: &State,
        endpoint: &str,
        context: &Context,
        target: &Target,
        now: DateTime<Utc>,
        active: bool,
    ) -> io::Result<bool> {
        // Only a new slot, deadline or launch needs to change shared state.
        let needs_update = |schedule: &mut Self| {
            schedule.deadline(endpoint).is_none()
                || (active && !schedule.known(context))
                || schedule.available_lease(now, endpoint).is_some()
        };
        if !needs_update(self) {
            return Ok(false);
        }
        let guard = state.schedule_file()?;
        if guard.try_lock().is_err() {
            // Concurrent first calls can all observe the winner's lease together.
            state.lock_shared(&guard, state::Wait::Registration)?;
            *self = state.schedule(now, self.interval)?;
            if !needs_update(self) {
                return Ok(false);
            }
            guard.unlock()?;
            state.lock(&guard, state::Wait::Registration)?;
        }
        *self = state.schedule(now, self.interval)?;
        let new_period = self.deadline(endpoint).is_none();
        if new_period {
            self.advance(now, endpoint);
        }
        if active && !self.known(context) {
            self.slots.push(Slot {
                context: context.clone(),
                target: Some(target.clone()),
                destination: digest(endpoint.as_bytes()),
                attempted: false,
                launched_at: Some(now),
            });
        } else if let Some(lease) = self.available_lease(now, endpoint) {
            *lease = Some(now);
        } else {
            if new_period {
                self.store(state)?;
            }
            return Ok(false);
        }
        self.store(state)?;
        Ok(true)
    }

    pub fn known(&self, context: &Context) -> bool {
        self.slots
            .iter()
            .any(|s| s.context.first_key() == context.first_key())
    }

    pub fn due(&self, now: DateTime<Utc>, endpoint: &str) -> Option<Due> {
        if self.day != now.date_naive() {
            return None;
        }
        let dest = digest(endpoint.as_bytes());
        if let Some(slot) = self
            .slots
            .iter()
            .find(|s| !s.attempted && s.destination == dest)
        {
            return Some(Due::First(Active {
                day: self.day,
                context: slot.context.clone(),
                target: slot.target.clone(),
            }));
        }
        self.deadline(endpoint)
            .filter(|next| *next <= now)
            .map(|_| Due::Periodic)
    }

    pub fn claim(
        &mut self,
        state: &State,
        now: DateTime<Utc>,
        endpoint: &str,
    ) -> io::Result<Option<Due>> {
        let Some(task) = self.due(now, endpoint) else {
            return Ok(None);
        };
        if let Due::First(active) = &task {
            let slot = self
                .slots
                .iter_mut()
                .find(|s| s.context.first_key() == active.context.first_key())
                .ok_or_else(|| io::Error::other("unknown first use"))?;
            slot.attempted = true;
        }
        let budget = if self.deadline(endpoint).is_some_and(|next| next <= now) {
            self.advance(now, endpoint);
            state.existing_trace_budget(endpoint)
        } else {
            None
        };
        self.store(state)?;
        // A failed reset can only reduce trace capacity. Keep counts and DAU independent.
        if let Some(budget) = budget
            && budget.set_len(0).is_err()
        {
            tracing::debug!("trace budget reset failed");
        }
        Ok(Some(task))
    }

    fn store(&self, state: &State) -> io::Result<()> {
        state::replace(&state.root.join("schedule.json"), self)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::telemetry::{Sdk, usage::counts::Backend};

    #[test]
    fn persisted_leases_expire_without_consuming_first_use_or_periodic_work() {
        let tmp = tempfile::tempdir().unwrap();
        let state = State::acquire(&tmp.path().join("root")).unwrap();
        let pair = Context::new(Sdk::Python, Backend::Cloud).unwrap();
        let start = DateTime::UNIX_EPOCH;
        let register = |seconds| {
            let now = start + Duration::seconds(seconds);
            state
                .schedule(now, 1)
                .unwrap()
                .register(&state, "one", &pair, &Target::current(), now, true)
                .unwrap()
        };
        assert!(register(0));
        assert!(!register(9));
        assert!(register(10));
        let now = start + Duration::seconds(11);
        assert!(matches!(
            state
                .schedule(now, 1)
                .unwrap()
                .claim(&state, now, "one")
                .unwrap(),
            Some(Due::First(_))
        ));
        assert!(!register(20));
        assert!(register(3600));
        assert!(!register(3609));
        assert!(register(3610));
        let now = start + Duration::seconds(3611);
        assert!(matches!(
            state
                .schedule(now, 1)
                .unwrap()
                .claim(&state, now, "one")
                .unwrap(),
            Some(Due::Periodic)
        ));
        assert!(!register(3621));
    }

    #[test]
    fn a_damaged_schedule_is_rebuilt_by_the_next_registration() {
        let tmp = tempfile::tempdir().unwrap();
        let state = State::acquire(&tmp.path().join("root")).unwrap();
        let path = state.root.join("schedule.json");
        let pair = Context::new(Sdk::Python, Backend::Local).unwrap();
        let now = DateTime::UNIX_EPOCH;
        // An interrupted write leaves an empty or truncated file.
        for damage in ["", "{\"day\":"] {
            std::fs::write(&path, damage).unwrap();
            state.cancel_unclaimed().unwrap();
            let mut schedule = state.schedule(now, 24).unwrap();
            assert!(!schedule.known(&pair));
            assert!(
                schedule
                    .register(&state, "one", &pair, &Target::current(), now, true)
                    .unwrap()
            );
            let saved: Schedule = state::read(&path).unwrap().unwrap();
            assert!(saved.known(&pair));
        }
    }

    #[test]
    fn one_first_per_client_and_backend_and_one_shared_deadline() {
        let tmp = tempfile::tempdir().unwrap();
        let state = State::acquire(&tmp.path().join("root")).unwrap();
        let now = DateTime::UNIX_EPOCH;
        for sdk in [Sdk::Cli, Sdk::Python, Sdk::Node, Sdk::C, Sdk::Go, Sdk::Rust] {
            let mut schedule = state.schedule(now, 6).unwrap();
            for backend in [Backend::Local, Backend::SelfHosted, Backend::Cloud] {
                let context = Context::new(sdk, backend).unwrap();
                schedule
                    .register(&state, "one", &context, &Target::current(), now, true)
                    .unwrap();
                assert!(matches!(schedule.due(now, "one"), Some(Due::First(_))));
                assert!(schedule.due(now, "two").is_none());
                assert!(matches!(
                    schedule.claim(&state, now, "one").unwrap(),
                    Some(Due::First(active)) if active.context == context
                ));
                schedule
                    .register(&state, "one", &context, &Target::current(), now, true)
                    .unwrap();
                assert!(schedule.due(now, "one").is_none());
            }
            assert!(state.schedule(now, 6).unwrap().due(now, "one").is_none());
        }
        let later = now + Duration::hours(6);
        let mut s = state.schedule(later, 6).unwrap();
        assert!(matches!(
            s.claim(&state, later, "one").unwrap(),
            Some(Due::Periodic)
        ));
        assert!(s.due(later, "one").is_none());
        let tomorrow = now + Duration::days(1);
        assert!(s.due(tomorrow, "one").is_none());
        let mut next = state.schedule(tomorrow, 24).unwrap();
        next.register(
            &state,
            "one",
            &Context::new(Sdk::Python, Backend::Cloud).unwrap(),
            &Target::current(),
            tomorrow,
            true,
        )
        .unwrap();
        assert!(matches!(next.due(tomorrow, "one"), Some(Due::First(_))));
    }

    #[test]
    fn midnight_only_resets_daily_activity_and_endpoints_do_not_consume_each_other() {
        let tmp = tempfile::tempdir().unwrap();
        let state = State::acquire(&tmp.path().join("root")).unwrap();
        let now = DateTime::UNIX_EPOCH + Duration::hours(23);
        let pair = Context::new(Sdk::Go, Backend::Local).unwrap();
        let mut schedule = state.schedule(now, 24).unwrap();
        for name in ["one", "two"] {
            schedule
                .register(&state, name, &pair, &Target::current(), now, true)
                .unwrap();
        }
        assert!(matches!(
            schedule.claim(&state, now, "one").unwrap(),
            Some(Due::First(_))
        ));
        assert!(schedule.due(now, "two").is_none());
        let midnight = now + Duration::hours(1);
        let next = state.schedule(midnight, 24).unwrap();
        assert!(!next.known(&pair));
        assert!(next.due(midnight, "one").is_none());
        let later = now + Duration::hours(24);
        let mut next = state.schedule(later, 24).unwrap();
        assert!(matches!(
            next.claim(&state, later, "one").unwrap(),
            Some(Due::Periodic)
        ));
        let next = state.schedule(later, 24).unwrap();
        assert!(next.due(later, "one").is_none());
        assert!(matches!(next.due(later, "two"), Some(Due::Periodic)));
        assert!(!next.known(&pair));
    }
}
