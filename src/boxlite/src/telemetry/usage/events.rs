//! Box events. An upload sends them grouped by Box.
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use uuid::Uuid;

use super::counts::Context;
use crate::telemetry::event::Event;

/// The most event data one process queues between flushes, and the size
/// of the events array one upload sends. The stored file stays below it.
pub(super) const LIMIT: usize = 4 * 1024 * 1024;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(super) struct Trace {
    #[serde(flatten)]
    pub context: Context,
    #[serde(flatten)]
    pub event: Event,
}

/// The valid events, grouped by Box in the stable order of the pseudorandom
/// reference and ordered by time within a Box.
pub(super) fn grouped(traces: Vec<Trace>) -> Vec<Trace> {
    let mut groups = BTreeMap::<Uuid, Vec<Trace>>::new();
    for trace in traces {
        if !trace.context.valid() {
            continue;
        }
        let Some(id) = trace.event.box_ref else {
            continue;
        };
        groups.entry(id).or_default().push(trace);
    }
    let mut selected = Vec::new();
    for mut traces in groups.into_values() {
        traces.sort_by_key(|t| t.event.timestamp);
        selected.extend(traces);
    }
    selected
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::telemetry::{Kind, Sdk, usage::counts::Backend};

    #[test]
    fn events_are_grouped_by_box_and_ordered_by_time() {
        let ctx = Context::new(Sdk::Python, Backend::Local).unwrap();
        let id = Uuid::new_v4();
        let traces: Vec<_> = [Kind::Start, Kind::Stop]
            .into_iter()
            .map(|kind| Trace {
                context: ctx.clone(),
                event: Event::new(kind, id, chrono::Utc::now()),
            })
            .collect();
        let other = Trace {
            context: ctx,
            event: Event::new(Kind::Create, Uuid::new_v4(), chrono::Utc::now()),
        };
        // Interleaved and reversed input comes back as whole groups in time order.
        let mixed = vec![traces[1].clone(), other.clone(), traces[0].clone()];
        let selected = grouped(mixed);
        assert_eq!(selected.len(), 3);
        let own: Vec<_> = selected
            .iter()
            .filter(|t| t.event.box_ref == Some(id))
            .map(|t| t.event.event)
            .collect();
        assert_eq!(own, [Kind::Start, Kind::Stop]);
        let at = |kind| selected.iter().position(|t| t.event.event == kind).unwrap();
        assert_eq!(at(Kind::Start).abs_diff(at(Kind::Stop)), 1);
    }

    #[test]
    fn grouping_skips_events_without_a_box_or_a_valid_client() {
        let mut ctx = Context::new(Sdk::Python, Backend::Local).unwrap();
        let mut orphan = Event::new(Kind::Start, Uuid::new_v4(), chrono::Utc::now());
        orphan.box_ref = None;
        let kept = Event::new(Kind::Create, Uuid::new_v4(), chrono::Utc::now());
        let mut traces = vec![
            Trace {
                context: ctx.clone(),
                event: orphan,
            },
            Trace {
                context: ctx.clone(),
                event: kept,
            },
        ];
        ctx.runtime_version = "local build".into();
        traces.push(Trace {
            context: ctx,
            event: Event::new(Kind::Stop, Uuid::new_v4(), chrono::Utc::now()),
        });
        let kinds: Vec<_> = grouped(traces).iter().map(|t| t.event.event).collect();
        assert_eq!(kinds, [Kind::Create]);
    }
}
