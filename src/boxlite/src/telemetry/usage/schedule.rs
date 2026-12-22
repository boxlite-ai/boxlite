//! First use per client and backend, with a shared periodic deadline. The parent
//! registers work. Only the uploader consumes a slot, immediately before HTTP.
use super::{
    counts::{Context, digest},
    state::{self, State},
};
use chrono::{DateTime, Duration, NaiveDate, Utc};
use serde::{Deserialize, Serialize};
use std::io;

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
}

impl Context {
    // CLI has no SDK. Versions and CI labels do not reset daily activity.
    fn first_key(&self) -> (Option<crate::telemetry::Sdk>, super::Backend) {
        (self.sdk, self.backend)
    }

    pub(super) fn first_lease(&self) -> String {
        let (sdk, backend) = self.first_key();
        format!("first-{sdk:?}-{backend:?}")
    }
}

#[derive(Serialize, Deserialize)]
pub(super) struct Schedule {
    day: NaiveDate,
    slots: Vec<Slot>,
    interval: u8,
    pub next: DateTime<Utc>,
}

#[derive(Clone, Debug)]
pub(super) enum Due {
    First(Active),
    Periodic,
}

impl State {
    pub fn lock_schedule(&self) -> io::Result<std::fs::File> {
        let file = state::open_private(&self.root.join("schedule.lock"))?;
        file.lock()?;
        Ok(file)
    }

    pub fn cancel_unclaimed(&self) -> io::Result<()> {
        if let Some(mut schedule) = state::read::<Schedule>(&self.root.join("schedule.json"))? {
            schedule.slots.retain(|slot| slot.attempted);
            schedule.store(self)?;
        }
        Ok(())
    }

    pub fn schedule(&self, now: DateTime<Utc>, hours: u8) -> io::Result<Schedule> {
        let old = state::read::<Schedule>(&self.root.join("schedule.json"))?;
        if let Some(old) = old {
            if old.day > now.date_naive() {
                return Err(io::Error::other("UTC clock moved backwards"));
            }
            if old.day == now.date_naive() {
                return Ok(old);
            }
        }
        Ok(Schedule {
            day: now.date_naive(),
            slots: Vec::new(),
            interval: hours,
            next: now + Duration::hours(hours.into()),
        })
    }
}

impl Schedule {
    pub fn register(
        &mut self,
        state: &State,
        endpoint: &str,
        context: &Context,
        target: &Target,
    ) -> io::Result<()> {
        if self.known(context) {
            return Ok(());
        }
        self.slots.push(Slot {
            context: context.clone(),
            target: Some(target.clone()),
            destination: digest(endpoint.as_bytes()),
            attempted: false,
        });
        self.store(state)
    }

    pub fn known(&self, context: &Context) -> bool {
        self.slots
            .iter()
            .any(|s| s.context.first_key() == context.first_key())
    }

    pub fn unclaimed(&self, context: &Context, endpoint: &str) -> bool {
        let dest = digest(endpoint.as_bytes());
        self.slots.iter().any(|slot| {
            !slot.attempted
                && slot.context.first_key() == context.first_key()
                && slot.destination == dest
        })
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
        (!self.slots.is_empty() && self.next <= now).then_some(Due::Periodic)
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
        match &task {
            Due::First(active) => {
                let slot = self
                    .slots
                    .iter_mut()
                    .find(|s| s.context.first_key() == active.context.first_key())
                    .ok_or_else(|| io::Error::other("unknown first use"))?;
                slot.attempted = true;
            }
            Due::Periodic => self.next = now + Duration::hours(self.interval.into()),
        }
        self.store(state)?;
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
    fn one_first_per_client_and_backend_and_one_shared_timer() {
        let tmp = tempfile::tempdir().unwrap();
        let state = State::acquire(&tmp.path().join("root")).unwrap();
        let now = DateTime::UNIX_EPOCH;
        for sdk in [Sdk::Cli, Sdk::Python, Sdk::Node, Sdk::C, Sdk::Go, Sdk::Rust] {
            let mut schedule = state.schedule(now, 6).unwrap();
            for backend in [Backend::Local, Backend::SelfHosted, Backend::Cloud] {
                let context = Context::new(sdk, backend).unwrap();
                schedule
                    .register(&state, "one", &context, &Target::current())
                    .unwrap();
                assert!(schedule.unclaimed(&context, "one"));
                assert!(schedule.due(now, "two").is_none());
                assert!(matches!(
                    schedule.claim(&state, now, "one").unwrap(),
                    Some(Due::First(active)) if active.context == context
                ));
                schedule
                    .register(&state, "one", &context, &Target::current())
                    .unwrap();
                assert!(!schedule.unclaimed(&context, "one"));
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
        )
        .unwrap();
        assert!(matches!(next.due(tomorrow, "one"), Some(Due::First(_))));
    }
}
