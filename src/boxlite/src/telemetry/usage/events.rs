//! Sampled Box events. Selection for upload operates on complete Box groups,
//! never on individual lifecycle events.
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, io};
use uuid::Uuid;

use super::counts::Context;
use crate::telemetry::event::Event;

/// The most trace data one process queues, one user stores and one upload sends.
pub(super) const LIMIT: usize = 4 * 1024 * 1024;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(super) struct Trace {
    #[serde(flatten)]
    pub context: Context,
    #[serde(flatten)]
    pub event: Event,
}

pub(super) fn sample(traces: Vec<Trace>, limit: usize) -> io::Result<Vec<Trace>> {
    let mut groups = BTreeMap::<Uuid, (usize, Vec<Trace>)>::new();
    for trace in traces {
        if !trace.context.valid() {
            continue;
        }
        let Some(id) = trace.event.box_ref else {
            continue;
        };
        let group = groups.entry(id).or_default();
        group.0 += serde_json::to_vec(&trace)?.len() + 1;
        group.1.push(trace);
    }
    // Count a comma after each event. The last comma becomes the closing
    // bracket. Order by the pseudorandom reference for stable replay.
    let mut bytes = 1;
    let mut selected = Vec::new();
    for (size, mut traces) in groups.into_values() {
        if bytes + size <= limit {
            traces.sort_by_key(|t| t.event.timestamp);
            bytes += size;
            selected.extend(traces);
        } else {
            tracing::debug!(skipped = traces.len(), "trace group exceeded upload budget");
        }
    }
    Ok(selected)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::telemetry::{Kind, Sdk, usage::counts::Backend};

    #[test]
    fn sampling_is_grouped_inclusive_and_stable() {
        let ctx = Context::new(Sdk::Python, Backend::Local).unwrap();
        let id = Uuid::new_v4();
        let traces: Vec<_> = [Kind::Start, Kind::Stop]
            .into_iter()
            .map(|kind| Trace {
                context: ctx.clone(),
                event: Event::new(kind, id, chrono::Utc::now()),
            })
            .collect();
        let selected = sample(traces.clone(), LIMIT).unwrap();
        assert_eq!(selected.len(), 2);
        let size = serde_json::to_vec(&selected).unwrap().len();
        assert_eq!(sample(traces.clone(), size).unwrap().len(), 2);
        assert!(sample(traces, size - 1).unwrap().is_empty());
    }

    #[test]
    fn sampling_skips_events_without_a_box_or_a_valid_client() {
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
        let kinds: Vec<_> = sample(traces, LIMIT)
            .unwrap()
            .iter()
            .map(|t| t.event.event)
            .collect();
        assert_eq!(kinds, [Kind::Create]);
    }
}
