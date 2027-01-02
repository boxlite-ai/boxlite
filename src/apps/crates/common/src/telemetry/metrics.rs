use super::{Counters, Error, Kind, SdkShutdown, Service, transport::Transport};
use opentelemetry::{
    KeyValue,
    metrics::{Histogram, Meter, MeterProvider},
};
use opentelemetry_otlp::{MetricExporter, Protocol, WithExportConfig, WithHttpConfig};
use opentelemetry_sdk::{
    Resource,
    metrics::{PeriodicReader, SdkMeterProvider, Temporality},
};
use std::{env, sync::Arc, time::Duration};
use uuid::Uuid;

pub(super) fn interval() -> Result<Duration, Error> {
    match env::var("OTEL_METRIC_EXPORT_INTERVAL") {
        Err(env::VarError::NotPresent) => Ok(Duration::from_secs(5)),
        value => value
            .ok()
            .and_then(|v| v.parse::<u64>().ok())
            .filter(|ms| *ms > 0)
            .map(Duration::from_millis)
            .ok_or_else(|| Error::new(Kind::Permanent, "invalid OTEL_METRIC_EXPORT_INTERVAL")),
    }
}

/// Explicit upper bounds in milliseconds for cross-instance histogram merging.
#[derive(Clone, Copy, Debug)]
pub enum Latency {
    Http,
    Rpc,
    Database,
}

impl Latency {
    pub fn histogram(self, meter: &Meter, name: &'static str) -> Histogram<f64> {
        let bounds = match self {
            Self::Http => vec![
                5., 10., 25., 50., 75., 100., 250., 500., 750., 1000., 2500., 5000., 7500., 10000.,
            ],
            Self::Rpc => vec![
                0.1, 0.25, 0.5, 1., 2.5, 5., 10., 25., 50., 100., 250., 500., 1000., 2500., 5000.,
                10000., 30000., 60000.,
            ],
            Self::Database => vec![
                1., 2.5, 5., 10., 25., 50., 100., 250., 500., 1000., 2500., 5000., 10000.,
            ],
        };
        meter
            .f64_histogram(name)
            .with_unit("ms")
            .with_boundaries(bounds)
            .build()
    }
}

pub(super) fn start(
    service: Service,
    url: reqwest::Url,
    http: reqwest::Client,
    interval: Duration,
    counters: Arc<Counters>,
) -> Result<(Meter, SdkShutdown), Error> {
    let transport = Transport::new(url, http, "metrics", Some(counters));
    let exporter = MetricExporter::builder()
        .with_http()
        .with_protocol(Protocol::HttpJson)
        .with_endpoint(transport.endpoint())
        .with_http_client(transport)
        .with_temporality(Temporality::Cumulative)
        .build()
        .map_err(|_| Error::new(Kind::Permanent, "build OTLP metric exporter"))?;
    SdkShutdown::start(move || {
        let reader = PeriodicReader::builder(exporter)
            .with_interval(interval)
            .build();
        let resource = Resource::builder_empty()
            .with_service_name(format!("cp-{service:?}").to_lowercase())
            .with_attribute(KeyValue::new(
                "service.instance.id",
                Uuid::new_v4().to_string(),
            ))
            .build();
        let provider = SdkMeterProvider::builder()
            .with_resource(resource)
            .with_reader(reader)
            .build();
        // PeriodicReader performs a final collection during shutdown.
        (provider.meter("cp"), move || provider.shutdown().is_ok())
    })
    .map_err(|err| Error::new(Kind::Permanent, "start metrics worker").with_source(err))
}
