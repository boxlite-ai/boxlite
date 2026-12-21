use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock, mpsc};
use std::time::{Duration, Instant};

use chrono::Utc;
use futures::future::BoxFuture;
use reqwest::Url;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use super::{
    CHANNEL_SIZE, Input, PROCESS, Sdk, config,
    event::Context,
    http,
    queue::{Batch, Changes, Outcome, Pending, Queue},
};

const REFRESH: Duration = Duration::from_secs(5);

#[derive(Default)]
pub(super) struct Control {
    pub enabled: AtomicBool,
    pub shutdown: CancellationToken,
    pub deadline: Arc<OnceLock<Instant>>,
}

pub(super) struct Worker {
    pub control: Arc<Control>,
    pub source: config::Source,
    pub sdk: Sdk,
    pub installation: Option<Uuid>,
    pub queue: Queue,
    pub input: tokio::sync::mpsc::Receiver<Input>,
    pub storage: mpsc::SyncSender<Changes>,
    pub client: Option<reqwest::Client>,
}

impl Worker {
    pub fn run(self) {
        let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
        else {
            return;
        };
        runtime.block_on(self.drive());
        runtime.shutdown_background();
    }

    fn refresh_home(&self) -> Option<Url> {
        let endpoint = self.source.active_endpoint();
        self.control
            .enabled
            .store(endpoint.is_some(), Ordering::Release);
        endpoint
    }

    fn collect(
        &mut self,
        input: &mut Vec<Input>,
        context: &mut Option<Context>,
        in_flight: usize,
        changes: &mut Changes,
    ) {
        // The operation thread uses a cached preference. Recheck before storing
        // anything, including while a previous batch is waiting for a response.
        let endpoint = self.refresh_home();
        for message in input.drain(..) {
            match message {
                Input::Forget => changes.forget = true,
                Input::Event(event) => {
                    let Some(endpoint) = &endpoint else { continue };
                    let source = context.get_or_insert_with(|| {
                        Context::current(
                            *self.installation.get_or_insert_with(Uuid::new_v4),
                            self.sdk,
                        )
                    });
                    self.queue.push(
                        Pending::new(source.clone(), event, endpoint.as_str()),
                        in_flight,
                        changes,
                    );
                }
            }
        }
    }

    fn persist(&self, changes: &mut Changes) {
        if !changes.forget
            && changes.insert.is_empty()
            && changes.update.is_empty()
            && changes.delete.is_empty()
            && changes.backoff.is_none()
        {
            return;
        }
        if self.storage.try_send(std::mem::take(changes)).is_err() {
            tracing::debug!("Telemetry writer unavailable");
        }
    }

    fn take_ready(&mut self, wake: &mut Instant, changes: &mut Changes) -> Option<(Url, Batch)> {
        if self.queue.ready.is_empty() || !*PROCESS.borrow() {
            return None;
        }
        let now = Utc::now();
        let delay = self
            .queue
            .backoff
            .until_ms
            .saturating_sub(now.timestamp_millis());
        if delay > 0 {
            // The preference timer already wakes us at least once per REFRESH.
            let remaining = Duration::from_millis(delay as u64).min(REFRESH);
            *wake = (*wake).min(Instant::now() + remaining);
            return None;
        }
        let endpoint = self.refresh_home()?;
        self.queue.expire(now, changes);
        let batch = self.queue.take_batch(endpoint.as_str(), changes)?;
        Some((endpoint, batch))
    }

    fn send(&mut self, endpoint: Url, body: Vec<u8>, count: usize) -> BoxFuture<'static, Outcome> {
        if self.client.is_none() {
            self.client = http::client_builder().build().ok();
        }
        match &self.client {
            Some(client) => Box::pin(http::post(client.clone(), endpoint, body, count)),
            None => Box::pin(std::future::ready(Outcome::Retry(None))),
        }
    }

    async fn drive(mut self) {
        let mut process = PROCESS.subscribe();
        let mut next_refresh = Instant::now();
        let mut closing = false;
        let mut input = Vec::with_capacity(CHANNEL_SIZE);
        let mut changes = Changes::default();
        let mut request: Option<BoxFuture<'static, Outcome>> = None;
        let mut in_flight = Vec::new();
        let mut context = None;
        loop {
            let now = Instant::now();
            let deadline = self.control.deadline.get().copied();
            if deadline.is_some_and(|end| now >= end) {
                return;
            }
            if !closing && deadline.is_some() {
                closing = true;
                self.input.close();
                while let Ok(event) = self.input.try_recv() {
                    input.push(event);
                }
            }
            if now >= next_refresh {
                self.refresh_home();
                next_refresh = now + REFRESH;
                context = None;
                self.queue.expire(Utc::now(), &mut changes);
            }
            if !input.is_empty() {
                self.collect(&mut input, &mut context, in_flight.len(), &mut changes);
            }
            let mut wake = next_refresh;
            let batch = if request.is_none() {
                self.take_ready(&mut wake, &mut changes)
            } else {
                None
            };
            // Dispatch disk work before TLS setup. Neither task needs the other's result.
            self.persist(&mut changes);
            if let Some((endpoint, batch)) = batch {
                in_flight = batch.entries;
                request = Some(self.send(endpoint, batch.body, in_flight.len()));
            }
            if closing && request.is_none() {
                return;
            }
            if let Some(end) = deadline {
                wake = wake.min(end);
            }
            tokio::select! {
                biased;
                _ = self.control.shutdown.cancelled(), if !closing => {}
                _ = process.changed() => {
                    if !*process.borrow_and_update() {
                        request = None;
                        for entry in in_flight.drain(..).rev() {
                            self.queue.ready.push_front(entry);
                        }
                    }
                }
                _ = tokio::time::sleep_until(wake.into()) => {}
                result = async { request.as_mut().unwrap().await }, if request.is_some() => {
                    request = None;
                    self.queue.finish(std::mem::take(&mut in_flight), result, Utc::now(), &mut changes);
                    self.persist(&mut changes);
                }
                _ = self.input.recv_many(&mut input, CHANNEL_SIZE), if !closing => {}
            }
        }
    }
}
