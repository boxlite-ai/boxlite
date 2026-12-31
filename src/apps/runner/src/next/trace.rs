//! Per-operation traces for native dispatch. A batch has no single parent.
use super::OperationSubmission;
use opentelemetry::{
    Context,
    propagation::{Extractor, TextMapPropagator},
    trace::TracerProvider,
};
use opentelemetry_http::{Bytes, HttpClient, HttpError, Request, Response};
use opentelemetry_otlp::{WithExportConfig, WithHttpConfig};
use opentelemetry_sdk::{
    Resource,
    propagation::TraceContextPropagator,
    trace::{BatchConfigBuilder, BatchSpanProcessor, Sampler, SdkTracerProvider},
};
use std::{io, time::Duration};
use tracing::{Span, Subscriber};
use tracing_opentelemetry::OpenTelemetrySpanExt;
use tracing_subscriber::{
    Layer,
    filter::{FilterExt, dynamic_filter_fn, filter_fn},
    registry::LookupSpan,
};

pub struct Traces(SdkTracerProvider);

// The SDK batches on a dedicated thread. Keep the control plane's TLS,
// timeout, no-proxy and no-redirect policy on the existing Tokio runtime.
#[derive(Debug)]
struct Transport(tokio::runtime::Handle, reqwest::Client, reqwest::Url);

#[async_trait::async_trait]
impl HttpClient for Transport {
    async fn send_bytes(&self, request: Request<Bytes>) -> Result<Response<Bytes>, HttpError> {
        let client = self.1.clone();
        let url = self.2.clone();
        self.0
            .spawn(async move {
                let response = client
                    .post(url)
                    .header("content-type", "application/json")
                    .body(request.into_body())
                    .send()
                    .await?
                    .error_for_status()?;
                Ok(Response::builder()
                    .status(response.status())
                    .body(response.bytes().await?)?)
            })
            .await?
    }
}

impl Traces {
    pub fn start(endpoint: &str) -> io::Result<Self> {
        let (mut url, client) =
            cp_common::telemetry::otlp_client(endpoint).map_err(io::Error::other)?;
        url.path_segments_mut()
            .expect("validated OTLP URL")
            .pop_if_empty()
            .extend(["v1", "traces"]);
        let exporter = opentelemetry_otlp::SpanExporter::builder()
            .with_http()
            .with_protocol(opentelemetry_otlp::Protocol::HttpJson)
            .with_endpoint(url.as_str().to_owned())
            .with_http_client(Transport(tokio::runtime::Handle::current(), client, url))
            .build()
            .map_err(io::Error::other)?;
        let batch = BatchConfigBuilder::default()
            .with_max_queue_size(1024)
            .with_max_export_batch_size(128)
            .with_scheduled_delay(Duration::from_secs(1))
            .build();
        let processor = BatchSpanProcessor::builder(exporter)
            .with_batch_config(batch)
            .build();
        Ok(Self(
            SdkTracerProvider::builder()
                .with_resource(
                    Resource::builder_empty()
                        .with_service_name("cp-runner")
                        .build(),
                )
                .with_sampler(Sampler::ParentBased(Box::new(Sampler::TraceIdRatioBased(
                    0.01,
                ))))
                .with_span_processor(processor)
                .build(),
        ))
    }

    pub fn layer<S>(&self) -> impl Layer<S> + use<S>
    where
        S: Subscriber + for<'a> LookupSpan<'a>,
    {
        // Reject unrelated callsites statically. Background image work shares
        // Runtime code with Create and must not start independent traces.
        let targets =
            filter_fn(|m| m.is_span() && matches!(m.target(), "cp.operation" | "boxlite.boot"));
        let active = dynamic_filter_fn(|m, ctx| {
            m.target() == "cp.operation"
                || ctx.lookup_current().is_some_and(|parent| {
                    matches!(parent.metadata().target(), "cp.operation" | "boxlite.boot")
                })
        });
        tracing_opentelemetry::layer()
            .with_tracer(self.0.tracer("cp.runner"))
            .with_location(false)
            .with_threads(false)
            .with_target(false)
            .with_tracked_inactivity(false)
            .with_filter(targets.and(active))
    }

    pub async fn shutdown(self) {
        let result = tokio::task::spawn_blocking(move || {
            self.0.shutdown_with_timeout(Duration::from_secs(3))
        })
        .await;
        if !matches!(result, Ok(Ok(()))) {
            eprintln!("Runner trace export incomplete");
        }
    }
}

struct Parent<'a>(&'a str);
impl Extractor for Parent<'_> {
    fn get(&self, key: &str) -> Option<&str> {
        (key == "traceparent").then_some(self.0)
    }
    fn keys(&self) -> Vec<&str> {
        vec!["traceparent"]
    }
}

pub(super) fn operation(item: &OperationSubmission, stage: &'static str) -> Span {
    let span = tracing::info_span!(target: "cp.operation", parent: None, "runner.operation",
        otel.name = stage, operation = ?item.kind(), attempt = item.attempt_no,
        operation_id = tracing::field::Empty, event_seq = tracing::field::Empty, outcome = tracing::field::Empty);
    if !span.is_disabled() {
        let parent = TraceContextPropagator::new()
            .extract_with_context(&Context::new(), &Parent(&item.traceparent));
        let _ = span.set_parent(parent);
        let id = &item.operation_id;
        if (id.len() == 64 && id.bytes().all(|b| b.is_ascii_hexdigit()))
            || (id.len() == 36 && uuid::Uuid::parse_str(id).is_ok())
        {
            span.record("operation_id", id);
        }
    }
    span
}
