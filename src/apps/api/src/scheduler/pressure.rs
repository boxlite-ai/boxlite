//! Snapshot scores lag a burst of local binds. Spread only near-ties in
//! the already eligible shortlist. Valkey still admits every reservation.
use super::{Target, replica::Hosts};
use std::{collections::HashMap, sync::Mutex};

#[derive(Default)]
pub(super) struct Pressure(Mutex<HashMap<String, usize>>);

pub(super) struct Binding<'a> {
    pressure: &'a Pressure,
    runner: String,
    active: usize,
}

impl Pressure {
    pub fn prefer(
        &self,
        hosts: &Hosts,
        targets: &mut [Target],
        sample: bool,
    ) -> Option<Binding<'_>> {
        let choices = targets
            .iter()
            .map(|t| (t.runner.as_str(), hosts[&t.runner].score));
        let (index, binding) = self.choose(choices)?;
        if sample {
            let chosen = &hosts[&binding.runner];
            tracing::info!(runner=%binding.runner, index, count=targets.len(), top_score=hosts[&targets[0].runner].score, score=chosen.score, sample_age_ms=crate::now().saturating_sub(chosen.sampled), active=binding.active, "runner selection");
        }
        targets.swap(0, index);
        Some(binding)
    }

    fn choose<'a>(
        &self,
        choices: impl Iterator<Item = (&'a str, u8)>,
    ) -> Option<(usize, Binding<'_>)> {
        let mut counts = self.0.lock().unwrap();
        // A relative surplus of local binds costs at most two score points,
        // independent of concurrency. Preserve the operation hash on ties.
        let choices: Vec<_> = choices.collect();
        let low = choices
            .iter()
            .map(|(id, _)| counts.get(*id).copied().unwrap_or_default())
            .min()?;
        let choices = choices.into_iter();
        let (index, (runner, _)) = choices.enumerate().min_by_key(|(_, (id, score))| {
            let active = counts.get(*id).copied().unwrap_or_default();
            (
                std::cmp::Reverse(i16::from(*score) - (active - low).min(2) as i16),
                active,
            )
        })?;
        let count = counts.entry(runner.into()).or_default();
        let active = *count;
        *count += 1;
        Some((
            index,
            Binding {
                pressure: self,
                active,
                runner: runner.into(),
            },
        ))
    }
}

impl Drop for Binding<'_> {
    fn drop(&mut self) {
        let mut counts = self.pressure.0.lock().unwrap();
        if let Some(count) = counts.get_mut(&self.runner) {
            *count -= 1;
            if *count == 0 {
                counts.remove(&self.runner);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn equal_fits_spread_only_while_binds_overlap() {
        let pressure = Pressure::default();
        let bind = || pressure.choose([("a", 80), ("b", 80)].into_iter()).unwrap();
        let active: Vec<_> = (0..100).map(|_| bind()).collect();
        assert_eq!(active.iter().filter(|(i, _)| *i == 0).count(), 50);
        drop(active);
        assert!(pressure.0.lock().unwrap().is_empty());
        assert_eq!(bind().0, 0);
        let _busy = bind();
        assert_eq!(
            pressure
                .choose([("a", 80), ("b", 77)].into_iter())
                .unwrap()
                .0,
            0
        );
        assert_eq!(bind().0, 1);
    }
}
