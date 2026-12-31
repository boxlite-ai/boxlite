//! Inspect the final cumulative export from an unsampled service.
use super::recorder;
use cp_common::telemetry::{Exporter, Service, Telemetry};
use serde_json::Value;
use std::time::Duration;

pub struct Capture(recorder::Server, Exporter);

impl Capture {
    pub async fn start(service: Service) -> (Telemetry, Self) {
        let server = recorder::Server::start(|_| recorder::reply(200, "{}")).await;
        let (t, export) =
            Telemetry::init_with_interval(service, &server.url, 0, 8, Duration::from_secs(600))
                .unwrap();
        (t, Self(server, export))
    }

    pub async fn finish(mut self) -> Points {
        self.1.shutdown(Duration::from_secs(3)).await.unwrap();
        let (_, req) = self.0.next().await;
        assert_eq!(req.uri().path(), "/v1/metrics");
        let body: Value = serde_json::from_slice(req.body()).unwrap();
        assert!(!body.to_string().contains("private-"));
        Points(body["resourceMetrics"][0]["scopeMetrics"][0]["metrics"].clone())
    }
}

pub struct Points(Value);

impl Points {
    pub fn point(&self, name: &str, labels: &[(&str, &str)]) -> &Value {
        let metric = self
            .0
            .as_array()
            .unwrap()
            .iter()
            .find(|m| m["name"] == name)
            .unwrap_or_else(|| panic!("missing {name}"));
        let data = metric.get("sum").unwrap_or(&metric["histogram"]);
        let points: Vec<_> = data["dataPoints"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|point| {
                let attrs = point["attributes"]
                    .as_array()
                    .map(Vec::as_slice)
                    .unwrap_or_default();
                attrs.len() == labels.len()
                    && labels.iter().all(|&(key, value)| {
                        attrs
                            .iter()
                            .any(|a| a["key"] == key && a["value"]["stringValue"] == value)
                    })
            })
            .collect();
        assert_eq!(points.len(), 1, "{name} {labels:?}: {data}");
        points[0]
    }

    pub fn count(&self, name: &str, labels: &[(&str, &str)]) -> u64 {
        let point = self.point(name, labels);
        let value = point.get("asInt").unwrap_or(&point["count"]);
        value
            .as_u64()
            .unwrap_or_else(|| value.as_str().unwrap().parse().unwrap())
    }
}
