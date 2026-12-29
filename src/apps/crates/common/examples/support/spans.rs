use serde_json::{Value, json};
use std::io::{self, Write};

fn attribute<'a>(record: &'a Value, key: &str) -> Option<&'a str> {
    record["attributes"]
        .as_array()?
        .iter()
        .find(|a| a["key"] == key)?["value"]["stringValue"]
        .as_str()
}

fn nanos(value: &Value) -> Option<u64> {
    value
        .as_str()
        .and_then(|s| s.parse().ok())
        .or_else(|| value.as_u64())
}

/// Only keep timings, correlation fields and categorical outcomes. The same
/// endpoint receives request audits, diagnostics and metrics. Discard those.
pub fn write(mut file: impl Write, batch: &Value) -> io::Result<()> {
    for resource in batch["resourceSpans"].as_array().into_iter().flatten() {
        let Some(service @ ("cp-api" | "cp-runner")) =
            attribute(&resource["resource"], "service.name")
        else {
            continue;
        };
        for scope in resource["scopeSpans"].as_array().into_iter().flatten() {
            for span in scope["spans"].as_array().into_iter().flatten() {
                let Some(start) = nanos(&span["startTimeUnixNano"]) else {
                    continue;
                };
                let Some(end) = nanos(&span["endTimeUnixNano"]) else {
                    continue;
                };
                let row = json!({
                    "service": service, "traceId": span["traceId"], "spanId": span["spanId"],
                    "parentSpanId": span["parentSpanId"], "name": span["name"],
                    "startTimeUnixNano": start.to_string(),
                    "durationMs": end.saturating_sub(start) as f64 / 1e6,
                    "outcome": attribute(span, "outcome"),
                });
                writeln!(file, "{row}")?;
            }
        }
    }
    Ok(())
}
