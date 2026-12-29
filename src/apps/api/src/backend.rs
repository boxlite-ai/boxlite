//! Dispatcher for a selected, authenticated local Runner.
//! The caller owns identity, authorization, immutable request context and candidate selection.
pub mod admission;
pub mod alignment;
pub mod lifecycle;
pub mod registration;
use cp_common::telemetry::{Outcome, Stage, Telemetry};

use crate::ApiError;
use cp_contracts::{rpc::*, runner::RunnerInfo};
use cp_database::Database;
use cp_rpc::Pool;
use cp_valkey::Valkey;
use serde_json::Value;
use std::sync::Arc;
use tokio::sync::Mutex;

const UNKNOWN: ApiError = ApiError::new(422, "idempotency_outcome_unknown");
type Result<T> = std::result::Result<T, ApiError>;

#[derive(Clone)]
pub struct Dispatch {
    pub db: Database,
    pub writer: lifecycle::Writer,
    pub telemetry: Option<Telemetry>,
    pub cache: Arc<Valkey>,
    pub pool: Arc<Pool>,
    pub host: RunnerInfo,
    pub capacity: Arc<Mutex<Option<CapacityAck>>>,
}

impl Dispatch {
    async fn measured<T>(
        &self,
        item: &Item,
        stage: Stage,
        work: impl Future<Output = Result<T>>,
    ) -> Result<T> {
        let span = self
            .telemetry
            .as_ref()
            .map(|t| t.start(stage, Some(&item.traceparent)));
        let result = work.await;
        if let Some(span) = span {
            span.finish(if result.is_ok() {
                Outcome::Ok
            } else {
                Outcome::Error
            });
        }
        result
    }

    async fn connection(&self) -> Result<Arc<cp_rpc::Connection>> {
        let addr = self.host.rpc_addr.parse().map_err(|_| UNKNOWN)?;
        self.pool.connection(addr).await.map_err(|_| UNKNOWN)
    }

    pub async fn create(&self, item: &Item, keyed: bool, body: &Value) -> Result<Value> {
        let r = item.reservation.as_ref().ok_or(UNKNOWN)?;
        if self.host.runner_id != r.runner_id
            || self.host.host_epoch != r.host_epoch
            || !self
                .host
                .supported_wire_formats
                .iter()
                .any(|s| s == "prost-v1")
            || !item.supported_by(&self.host.capabilities)
        {
            return Err(ApiError::new(422, "unsupported_runner"));
        }
        if let Some(previous) = self
            .measured(
                item,
                Stage::Reserve,
                admission::reserve(&self.cache, item, keyed),
            )
            .await?
        {
            return Ok(previous);
        }
        let link = self
            .measured(item, Stage::PoolWait, self.connection())
            .await?;
        let ack = self.capacity.lock().await.clone();
        let rpc = self
            .telemetry
            .as_ref()
            .map(|t| t.start(Stage::Rpc, Some(&item.traceparent)));
        let mut outgoing = item.clone();
        if let Some(span) = &rpc {
            outgoing.traceparent = span.traceparent();
        }
        let response = link.create(vec![outgoing], ack).await;
        if let Some(span) = rpc {
            span.finish(if response.is_ok() {
                Outcome::Ok
            } else {
                Outcome::Error
            });
        }
        let Ok(mut results) = response else {
            return self.recover(item, body).await;
        };
        let mut events = results.pop().ok_or(UNKNOWN)?;
        let terminal = events.pop().ok_or(UNKNOWN)?;
        if let Some(batch) = events.first().and_then(|e| e.capacity_batch.as_ref()) {
            // Capacity progress is independently recoverable by report_capacity.
            if let Err(err) = self.account(batch).await {
                tracing::warn!(reason = err.code, "capacity reconciliation pending");
            }
        }
        self.commit(item, &terminal, body).await
    }

    pub async fn account(&self, batch: &CapacityBatch) -> Result<CapacityAck> {
        if batch.runner_id != self.host.runner_id || batch.host_epoch != self.host.host_epoch {
            return Err(UNKNOWN);
        }
        let ack = admission::apply(&self.cache, batch).await?;
        let mut position = self.capacity.lock().await;
        if position.as_ref().is_none_or(|p| {
            p.ledger_epoch != ack.ledger_epoch
                || p.stream_epoch != ack.stream_epoch
                || p.applied_through < ack.applied_through
        }) {
            *position = Some(ack.clone());
        }
        Ok(ack)
    }

    /// Never infer that a missing primary row means no execution occurred.
    pub async fn recover(&self, item: &Item, body: &Value) -> Result<Value> {
        if let Some(saved) = lifecycle::lookup(&self.db, item).await? {
            return self.complete(item, saved).await;
        }
        let result = self
            .measured(
                item,
                Stage::Replay,
                self.call(Method::GetResults, item.clone()),
            )
            .await?;
        self.commit(item, &result, body).await
    }

    async fn call(&self, method: Method, item: Item) -> Result<Event> {
        let link = self.connection().await?;
        match method {
            Method::GetResults => link
                .get_results(vec![item])
                .await
                .map_err(|_| UNKNOWN)?
                .pop()
                .ok_or(UNKNOWN),
            Method::Exec => link.exec(item).await.map_err(|_| UNKNOWN),
            Method::Stop => link.stop(item).await.map_err(|_| UNKNOWN),
            _ => Err(ApiError::new(400, "invalid_method")),
        }
    }
    async fn commit(&self, item: &Item, event: &Event, body: &Value) -> Result<Value> {
        let saved = self
            .measured(item, Stage::Commit, self.writer.persist(item, event, body))
            .await?;
        self.complete(item, saved).await
    }
    async fn complete(&self, item: &Item, saved: Value) -> Result<Value> {
        let started = saved["error"].is_null();
        if started && saved["box_id"] != item.reservation.as_ref().ok_or(UNKNOWN)?.box_id {
            // A competing candidate lost the unique insert. Never settle or destroy it as the owner.
            tracing::warn!("candidate requires ownership reconciliation");
            return Ok(saved);
        }
        if let Err(err) = admission::settle(&self.cache, item, &saved, started).await {
            tracing::warn!(
                reason = err.code,
                "committed operation needs quota reconciliation"
            );
        }
        if started {
            Ok(saved)
        } else {
            Err(ApiError::new(503, "startup_failed"))
        }
    }
    pub async fn operate(
        &self,
        org: &str,
        id: &str,
        method: Method,
        execution_id: Option<String>,
        payload: Vec<u8>,
        traceparent: String,
    ) -> Result<Event> {
        if !matches!(method, Method::Stop | Method::Exec) {
            return Err(ApiError::new(400, "invalid_method"));
        }
        let mut route = lifecycle::route(&self.db, org, id, self.host.host_epoch).await?;
        if route.runner_id != self.host.runner_id {
            return Err(UNKNOWN);
        }
        route.execution_id = execution_id;
        let event = self
            .call(
                method,
                Item {
                    route: Some(route.clone()),
                    payload,
                    traceparent,
                    ..Default::default()
                },
            )
            .await?;
        if event.org_id != org {
            return Err(UNKNOWN);
        }
        match (method, event.status.as_str()) {
            (Method::Stop, "STOPPED") => {
                lifecycle::stopped(&self.db, &route).await?;
                // The prototype admission path always uses the local namespace.
                if let Ok(cache) = crate::store::Cache::new(
                    self.cache.clone(),
                    "local".into(),
                    self.host.region_id.clone(),
                    1,
                ) {
                    cache.invalidate_route(&route.org_id, &route.box_id);
                }
            }
            (Method::Exec, "EXECUTED") => {}
            _ => return Err(UNKNOWN),
        }
        Ok(event)
    }
}
