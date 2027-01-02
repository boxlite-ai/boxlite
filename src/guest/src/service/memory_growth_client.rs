//! Guest initiated memory resizing over its host VSOCK connection.

use std::collections::HashMap;
use std::time::Duration;

use super::memory_pressure::MemoryPressureEvent;
use boxlite_shared::memory_growth::{
    memory_shrink_target_mib, parse_proc_meminfo, MemoryObservation, MemoryShrinkDecision,
    MemoryShrinkTracker, MIB,
};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufReadExt, AsyncWrite, AsyncWriteExt, BufReader, WriteHalf};
use tokio::time::{Instant, Interval, MissedTickBehavior};
use tracing::{debug, info, warn};

const RUNNER_VSOCK_PORT: u32 = 2697;
const RUNNER_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);
const RUNNER_WRITE_TIMEOUT: Duration = Duration::from_secs(3);
const HIGH_PERCENT: u128 = 60;
const DEGRADED_SAMPLE_INTERVAL: Duration = Duration::from_millis(100);
const GROWTH_RECHECK_PERCENT: u128 = 50;
const STOP_PERCENT: u128 = 50;
const MAX_TOTAL_MEMORY_MIB: u64 = 32 * 1024;
const GROWTH_ALIGNMENT_MIB: u64 = 128;
const SAMPLE_INTERVAL: Duration = Duration::from_millis(20);
const LOW_EVENT_RECHECK_PERCENT: u128 = 35;
const SHRINK_STOP_PERCENT: u128 = 40;
const LOW_SAMPLE_INTERVAL: Duration = Duration::from_secs(1);
const SHRINK_SAMPLE_INTERVAL: Duration = Duration::from_millis(5);
const SHRINK_ALIGNMENT_MIB: u64 = 128;

#[derive(Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum GuestRequest {
    Hello,
    Expand {
        request_id: u64,
        target_memory_mib: u64,
        base_memory_mib: u64,
    },
    Shrink {
        request_id: u64,
        target_memory_mib: u64,
        base_memory_mib: u64,
    },
}

#[derive(Deserialize)]
struct RunnerResponse {
    #[serde(default)]
    r#type: String,
    #[serde(default)]
    ok: bool,
    #[serde(default)]
    error_code: String,
    #[serde(default)]
    error: String,
    #[serde(default)]
    request_id: u64,
    #[serde(default)]
    memory_mib: u64,
}

// Desired sizes outlive a connection. Request IDs and pending responses do not.
#[derive(Default)]
struct ResizeDemand {
    growth_target: Option<u64>,
    shrink_target: Option<u64>,
    timer: ResizeTimer,
    min_memory_mib: u64,
    last_total_mib: Option<u64>,
    retry: ResizeRetry,
}

// Replacing the variant drops the old interval and its low-water streak.
// Recheck owns no timer while waiting for a sample or opposite-direction results.
#[derive(Default)]
enum ResizeTimer {
    #[default]
    Idle,
    Recheck(MemoryPressureEvent),
    Growing(Interval),
    MonitoringLow(Interval, MemoryShrinkTracker),
    Shrinking(Interval),
}

fn resize_interval(period: Duration) -> Interval {
    let mut timer = tokio::time::interval_at(Instant::now() + period, period);
    timer.set_missed_tick_behavior(MissedTickBehavior::Skip);
    timer
}

impl ResizeTimer {
    fn monitor_low() -> Self {
        Self::MonitoringLow(
            resize_interval(LOW_SAMPLE_INTERVAL),
            MemoryShrinkTracker::default(),
        )
    }

    fn monitor_shrink() -> Self {
        Self::Shrinking(resize_interval(SHRINK_SAMPLE_INTERVAL))
    }

    async fn tick(&mut self) -> Wake {
        let (timer, wake) = match self {
            Self::Growing(timer) => (timer, Wake::GrowthTick),
            Self::MonitoringLow(timer, _) => (timer, Wake::LowUsageTick),
            Self::Shrinking(timer) => (timer, Wake::ShrinkTick),
            Self::Idle | Self::Recheck(_) => return std::future::pending().await,
        };
        timer.tick().await;
        wake
    }
}

// IDs belong to one VSOCK session. Superseded requests still count as in
// flight until their results arrive, but cannot restore a cancelled timer.
#[derive(Default)]
struct ResizeRequests {
    last_id: u64,
    superseded_through: u64,
    waiting_for_shrink_ack: Option<u64>,
    shrink_targets: HashMap<u64, u64>,
    shrink_bases: HashMap<u64, u64>,
    growth_targets: HashMap<u64, u64>,
    growth_timing: HashMap<u64, PendingExpansionTiming>,
}

impl ResizeRequests {
    fn next_id(&mut self) -> u64 {
        self.last_id += 1;
        self.last_id
    }

    // A smaller absolute target already covers this request. An accepted
    // shrink stays pending until Runner reports its final result.
    fn shrink_covered(&self, target_mib: u64) -> bool {
        self.shrink_targets
            .values()
            .any(|&pending| pending <= target_mib)
    }

    // An acknowledgement can flush a queued shrink in the same cycle. Only
    // final results release the barrier to resizing in the opposite direction.
    fn handle_response(&mut self, demand: &mut ResizeDemand, response: &RunnerResponse) -> bool {
        let id = response.request_id;
        if let Some(pending) = self.growth_timing.get(&id) {
            info!(
                request_id = id,
                response_type = %response.r#type,
                guest_send_to_response_ms = pending.sent_at.elapsed().as_millis() as u64,
                target_memory_mib = pending.target_mib,
                "guest received Runner resize response"
            );
        }
        if !matches!(response.r#type.as_str(), "accepted" | "result") {
            return false;
        }
        let acknowledged = self.waiting_for_shrink_ack == Some(id);
        if acknowledged {
            self.waiting_for_shrink_ack = None;
        }
        let current = id > self.superseded_through;
        if response.r#type == "result" {
            if let Some(target_mib) = self.shrink_targets.remove(&id) {
                let base_mib = self.shrink_bases.remove(&id).unwrap_or_default();
                if current && matches!(demand.timer, ResizeTimer::Shrinking(_)) {
                    if !response.ok {
                        if is_guest_side_error(&response.error_code) {
                            demand.shrink_target = None;
                            demand.timer = ResizeTimer::Idle;
                        } else {
                            // Keep the latest absolute target. Host-side
                            // failures use the same bounded retry policy as
                            // growth failures. The shrink tick still checks
                            // the usage guard before sending again.
                            demand.shrink_target = Some(accumulate_shrink_target(
                                demand.shrink_target.take(),
                                target_mib,
                            ));
                            demand.retry.failed();
                            warn!(
                                request_id = id,
                                target_mib,
                                code = %response.error_code,
                                "runner memory shrink failed; retaining accumulated target"
                            );
                        }
                    } else if base_mib > 0 && response.memory_mib >= base_mib {
                        // A successful result can still make no progress when
                        // the target is below the next removable hotplug block.
                        // Stop this target instead of sending it again on every
                        // 5 ms tick, unless a deeper target is already in
                        // flight or accumulated for the next request.
                        let deeper_outstanding = self
                            .shrink_targets
                            .values()
                            .any(|pending_target| *pending_target < target_mib);
                        let deeper_accumulated = demand
                            .shrink_target
                            .is_some_and(|pending_target| pending_target < target_mib);
                        if !deeper_outstanding && !deeper_accumulated {
                            demand.shrink_target = None;
                            demand.timer = ResizeTimer::Idle;
                        } else {
                            debug!(
                                request_id = id,
                                target_mib,
                                "preserving deeper outstanding shrink target after no-progress result"
                            );
                        }
                        demand.retry = ResizeRetry::default();
                        warn!(
                            request_id = id,
                            target_mib,
                            base_mib,
                            returned_memory_mib = response.memory_mib,
                            "runner shrink completed without reclaiming memory"
                        );
                    } else if target_mib == demand.min_memory_mib
                        && response.memory_mib > 0
                        && response.memory_mib <= target_mib
                    {
                        // Only the host knows whether the final hotplug block
                        // was present. Do not ask for the floor again.
                        demand.shrink_target = None;
                        demand.timer = ResizeTimer::Idle;
                        demand.retry = ResizeRetry::default();
                    } else {
                        demand.retry = ResizeRetry::default();
                    }
                }
            }
            if let Some(target_mib) = self.growth_targets.remove(&id) {
                if !response.ok {
                    self.growth_timing.remove(&id);
                }
                if !current || !matches!(demand.timer, ResizeTimer::Growing(_)) {
                    return false;
                }
                if response.ok {
                    demand.retry = ResizeRetry::default();
                    debug!(
                        request_id = id,
                        target_mib,
                        confirmed_memory_mib = response.memory_mib,
                        "runner confirmed guest memory growth target"
                    );
                } else {
                    if is_guest_side_error(&response.error_code) {
                        demand.growth_target = None;
                        demand.timer = ResizeTimer::Idle;
                        warn!(
                            request_id = id,
                            target_mib,
                            code = %response.error_code,
                            "guest memory growth rejected; stopping current target"
                        );
                    } else {
                        demand.retry.failed();
                        warn!(
                            request_id = id,
                            target_mib,
                            code = %response.error_code,
                            "runner memory growth failed; retaining accumulated target"
                        );
                    }
                }
            }
        }
        acknowledged
            && current
            && matches!(demand.timer, ResizeTimer::Shrinking(_))
            && demand.shrink_target.is_some()
    }
}

impl ResizeDemand {
    // MemTotal excludes kernel reservations. It can fall below the configured
    // boot floor even with one hotplug block still attached.
    fn needs_shrink(&self, target_mib: u64, usable_mib: u64) -> bool {
        target_mib == self.min_memory_mib || target_mib < usable_mib
    }

    fn begin_recheck(&mut self, event: MemoryPressureEvent, requests: &mut ResizeRequests) {
        self.timer = ResizeTimer::Recheck(event);
        self.shrink_target = None;
        self.growth_target = None;
        self.retry = ResizeRetry::default();
        requests.waiting_for_shrink_ack = None;
        requests.superseded_through = requests.last_id;
    }

    fn observe_low_usage_tick(
        &mut self,
        sample: MemoryObservation,
    ) -> Option<MemoryShrinkDecision> {
        let decision = match &mut self.timer {
            ResizeTimer::MonitoringLow(_, tracker) => Some(tracker.observe(sample)),
            _ => None,
        }?;
        match decision {
            MemoryShrinkDecision::StartShrink => self.timer = ResizeTimer::monitor_shrink(),
            MemoryShrinkDecision::CancelMonitoring => self.timer = ResizeTimer::Idle,
            MemoryShrinkDecision::Continue => {}
        }
        Some(decision)
    }

    // A direction change waits for all opposite results and a fresh sample.
    fn rearm(
        &mut self,
        sample: MemoryObservation,
        requests: &ResizeRequests,
    ) -> Option<MemoryPressureEvent> {
        let ResizeTimer::Recheck(event) = self.timer else {
            return None;
        };
        let used = u128::from(sample.working_set_bytes) * 100;
        let total = u128::from(sample.total_bytes);
        if total == 0 {
            return None;
        }
        // A sample taken while the previous resize is still running may
        // reflect an intermediate capacity. Decide again on the last result.
        match event {
            MemoryPressureEvent::High if !requests.shrink_targets.is_empty() => return None,
            MemoryPressureEvent::Low if !requests.growth_targets.is_empty() => return None,
            MemoryPressureEvent::High if used > total * GROWTH_RECHECK_PERCENT => {
                self.timer = ResizeTimer::Growing(resize_interval(SAMPLE_INTERVAL));
            }
            MemoryPressureEvent::Low if used < total * LOW_EVENT_RECHECK_PERCENT => {
                self.timer = ResizeTimer::monitor_low();
            }
            _ => {
                self.timer = ResizeTimer::Idle;
                return None;
            }
        }
        Some(event)
    }
}

#[derive(Default)]
struct ResizeRetry {
    blocked_until: Option<Instant>,
    delay: Duration,
}

impl ResizeRetry {
    fn failed(&mut self) {
        self.delay = if self.delay == Duration::ZERO {
            Duration::from_millis(250)
        } else {
            (self.delay * 2).min(Duration::from_secs(5))
        };
        self.blocked_until = Some(Instant::now() + self.delay);
    }

    fn ready(&self) -> bool {
        self.blocked_until.is_none_or(|time| Instant::now() >= time)
    }
}

// These errors indicate that the Guest request itself is invalid or already
// known to Runner. Retrying them would create an endless loop for a bad frame.
// Any other failed result is treated as a Host-side execution or admission
// failure and follows the bounded backoff policy.
fn is_guest_side_error(code: &str) -> bool {
    matches!(
        code,
        "INVALID_REQUEST" | "INVALID_TARGET" | "INVALID_BASE" | "DUPLICATE_REQUEST"
    )
}

#[derive(Clone, Copy)]
struct PendingExpansionTiming {
    target_mib: u64,
    sent_at: Instant,
}

async fn wait_for_wakeup(
    wakeups: &mut Option<super::memory_pressure::Wakeups>,
    idle: bool,
) -> Option<MemoryPressureEvent> {
    if let Some(wakeups) = wakeups {
        return wakeups.next(idle).await;
    }
    std::future::pending::<Option<MemoryPressureEvent>>().await
}

enum Wake {
    Bpf(Option<MemoryPressureEvent>),
    GrowthTick,
    LowUsageTick,
    ShrinkTick,
    Response(RunnerResponse),
    Probe,
}

async fn observe_guest() -> std::io::Result<MemoryObservation> {
    let content = tokio::fs::read_to_string("/proc/meminfo").await?;
    parse_proc_meminfo(&content).ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "/proc/meminfo has no usable MemTotal and AnonPages",
        )
    })
}

/// Runner-managed guests receive their boot memory floor from the VMM.
pub(crate) fn start() {
    let Some(min_memory_mib) = std::env::var("BOXLITE_MIN_MEMORY_MIB")
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
        .filter(|&mib| mib > 0)
    else {
        return;
    };
    // Apply the Guest-only policy before the RPC server can launch a workload.
    // Under libkrun this process is not the native Guest init.
    if std::process::id() == 1 {
        if let Err(error) = crate::sysctl::allow_resize_reservations() {
            warn!(%error, "large allocations may fail before auto-resize can start");
        }
    }
    tokio::spawn(run(min_memory_mib));
}

async fn run(min_memory_mib: u64) {
    let mut demand = ResizeDemand {
        min_memory_mib,
        ..Default::default()
    };
    let mut backoff = Duration::from_secs(1);
    loop {
        let start = Instant::now();
        if let Err(error) = run_session(&mut demand).await {
            let (sleep_for, next_backoff) = reconnect_backoff(backoff, start.elapsed());
            warn!(%error, backoff = ?sleep_for, "reconnecting guest memory resize session");
            tokio::time::sleep(sleep_for).await;
            backoff = next_backoff;
        }
    }
}

fn reconnect_backoff(current: Duration, session_elapsed: Duration) -> (Duration, Duration) {
    let sleep_for = if session_elapsed >= Duration::from_secs(60) {
        Duration::from_secs(1)
    } else {
        current
    };
    (sleep_for, (sleep_for * 2).min(Duration::from_secs(60)))
}

async fn run_session(demand: &mut ResizeDemand) -> Result<(), String> {
    let (mut writer, reader) = tokio::time::timeout(RUNNER_HANDSHAKE_TIMEOUT, connect_runner())
        .await
        .map_err(|_| "Runner VSOCK handshake timed out")??;
    let mut responses = reader.lines();
    let mut requests = ResizeRequests::default();
    let mut wakeups = None;
    let mut next_attach = Instant::now();
    let mut retry_sample = false;
    let mut probe = tokio::time::interval(DEGRADED_SAMPLE_INTERVAL);
    probe.set_missed_tick_behavior(MissedTickBehavior::Skip);
    // A disconnected period cannot count towards ten consecutive low samples.
    if matches!(demand.timer, ResizeTimer::MonitoringLow(..)) {
        demand.timer = ResizeTimer::monitor_low();
    }
    let mut last_log = Instant::now();

    loop {
        let idle = matches!(demand.timer, ResizeTimer::Idle);
        let wake = tokio::select! {
            // A queued crossing supersedes a timer even if both are ready.
            biased;
            event = wait_for_wakeup(&mut wakeups, idle) => Wake::Bpf(event),
            line = responses.next_line() => {
                let line = line.map_err(|error| format!("read VSOCK response: {error}"))?
                    .ok_or("Runner closed memory resize session")?;
                Wake::Response(serde_json::from_str(&line)
                    .map_err(|error| format!("decode VSOCK response: {error}"))?)
            }
            // A probe may retry an eBPF recheck, but cannot start low monitoring itself.
            _ = probe.tick(), if wakeups.is_none() || retry_sample => Wake::Probe,
            tick = demand.timer.tick() => tick,
        };
        let mut run_queued_shrink = false;
        match &wake {
            Wake::Probe => {
                if wakeups.is_none() && Instant::now() >= next_attach {
                    match super::memory_pressure::Wakeups::start() {
                        Ok(tracker) => wakeups = Some(tracker),
                        Err(reason) => {
                            warn!(%reason, "eBPF unavailable, sampling for growth only");
                            next_attach = Instant::now() + Duration::from_secs(30);
                        }
                    }
                }
            }
            Wake::Bpf(None) => {
                warn!("memory pressure ring closed, restarting tracking");
                next_attach = Instant::now() + Duration::from_secs(1);
                wakeups = None;
                probe.reset_immediately();
                continue;
            }
            Wake::Bpf(Some(event)) => {
                // Cancel before the asynchronous /proc read, including on read errors.
                demand.begin_recheck(*event, &mut requests);
            }
            Wake::GrowthTick | Wake::LowUsageTick | Wake::ShrinkTick => {}
            Wake::Response(response) => {
                run_queued_shrink = requests.handle_response(demand, response);
            }
        }
        let sample = match observe_guest().await {
            Ok(sample) => sample,
            Err(error) => {
                warn!(%error, "memory growth client could not read guest memory");
                retry_sample = true;
                continue;
            }
        };
        retry_sample = sample.total_bytes == 0;
        if retry_sample {
            continue;
        }
        let observed_total_mib = sample.total_bytes.div_ceil(MIB);
        if let Some(previous_total_mib) = demand.last_total_mib {
            if observed_total_mib != previous_total_mib {
                demand.retry = ResizeRetry::default();
            }
            if observed_total_mib < previous_total_mib {
                // A host-initiated shrink also invalidates the old growth baseline.
                demand.growth_target = None;
            }
            if observed_total_mib > previous_total_mib {
                let observed_at = Instant::now();
                let mut matching_requests = requests
                    .growth_timing
                    .iter()
                    .filter(|(_, pending)| {
                        pending.target_mib > previous_total_mib
                            && pending.target_mib
                                <= observed_total_mib.saturating_add(GROWTH_ALIGNMENT_MIB)
                    })
                    .map(|(id, pending)| (*id, *pending))
                    .collect::<Vec<_>>();
                matching_requests.sort_by_key(|(id, _)| *id);
                let request_ids = matching_requests
                    .iter()
                    .map(|(id, _)| *id)
                    .collect::<Vec<_>>();
                if let (Some((first_id, first)), Some((last_id, last))) =
                    (matching_requests.first(), matching_requests.last())
                {
                    info!(
                        request_ids = ?request_ids,
                        first_request_id = first_id,
                        last_request_id = last_id,
                        previous_memory_mib = previous_total_mib,
                        observed_memory_mib = observed_total_mib,
                        guest_first_send_to_memtotal_ms = observed_at
                            .duration_since(first.sent_at)
                            .as_millis() as u64,
                        guest_last_send_to_memtotal_ms = observed_at
                            .duration_since(last.sent_at)
                            .as_millis() as u64,
                        merged_request_count = matching_requests.len(),
                        "guest observed expanded MemTotal"
                    );
                    for (request_id, _) in matching_requests {
                        requests.growth_timing.remove(&request_id);
                    }
                } else {
                    info!(
                        previous_memory_mib = previous_total_mib,
                        observed_memory_mib = observed_total_mib,
                        "guest observed expanded MemTotal without a matching pending request"
                    );
                }
            }
        }
        requests
            .growth_timing
            .retain(|id, _| requests.growth_targets.contains_key(id));
        demand.last_total_mib = Some(observed_total_mib);

        let usage_percent =
            u128::from(sample.working_set_bytes) * 100 / u128::from(sample.total_bytes);
        if matches!(wake, Wake::Probe)
            && !matches!(
                demand.timer,
                ResizeTimer::Growing(_) | ResizeTimer::Recheck(_)
            )
            && above_high_threshold(sample)
        {
            demand.begin_recheck(MemoryPressureEvent::High, &mut requests);
        }

        let armed = demand.rearm(sample, &requests);
        if let Some(event) = armed {
            info!(
                ?event,
                usage_percent, "guest armed memory resize timer after recheck"
            );
        } else if matches!(demand.timer, ResizeTimer::Growing(_)) && growth_should_stop(sample) {
            demand.timer = ResizeTimer::Idle;
            demand.growth_target = None;
            demand.retry = ResizeRetry::default();
            info!(
                usage_percent,
                "guest memory growth monitoring stopped below 50 percent"
            );
        }

        if matches!(wake, Wake::LowUsageTick) {
            match demand.observe_low_usage_tick(sample) {
                Some(MemoryShrinkDecision::StartShrink) => {
                    info!(
                        usage_percent,
                        "guest memory usage stayed below 35 percent for ten one-second samples"
                    );
                }
                Some(MemoryShrinkDecision::CancelMonitoring) => {
                    info!(
                        usage_percent,
                        "guest low memory usage monitoring stopped after ten one-second samples above 35 percent"
                    );
                }
                Some(MemoryShrinkDecision::Continue) | None => {}
            }
        }

        if (matches!(wake, Wake::ShrinkTick) || run_queued_shrink)
            && matches!(demand.timer, ResizeTimer::Shrinking(_))
        {
            if shrink_should_stop(sample) {
                if demand.shrink_target.is_some() {
                    // A Host-side shrink rejection keeps the absolute target
                    // pending. Do not issue a VMM request while the safety
                    // guard is above 40 percent. Once the bounded retry delay
                    // expires, sample again and either retry or back off.
                    if demand.retry.ready() {
                        demand.retry.failed();
                        debug!(
                            usage_percent,
                            retry_delay_ms = demand.retry.delay.as_millis() as u64,
                            "guest deferred memory shrink retry above 40 percent"
                        );
                    }
                } else {
                    demand.timer = ResizeTimer::Idle;
                    info!(
                        usage_percent,
                        "guest memory shrink monitoring stopped above 40 percent"
                    );
                }
            } else {
                let current_mib = observed_total_mib;
                let target_mib =
                    memory_shrink_target_mib(sample, demand.min_memory_mib, SHRINK_ALIGNMENT_MIB);
                if requests.waiting_for_shrink_ack.is_some() {
                    let accumulated = accumulate_shrink_target(demand.shrink_target, target_mib);
                    if demand.shrink_target != Some(accumulated) {
                        debug!(
                            current_mib,
                            target_memory_mib = accumulated,
                            "accumulated guest memory shrink target while prior resize is pending"
                        );
                    }
                    demand.shrink_target = Some(accumulated);
                } else {
                    // The queued target is absolute, so keep the lowest target
                    // accumulated during the prior request. Runner independently
                    // raises it if its fresh usage sample requires more memory.
                    let target_mib = accumulate_shrink_target(demand.shrink_target, target_mib);
                    if !demand.needs_shrink(target_mib, current_mib) {
                        demand.timer = ResizeTimer::Idle;
                        demand.shrink_target = None;
                        info!(
                            current_mib,
                            target_mib, "guest memory reached the calculated shrink target"
                        );
                    } else if !requests.shrink_covered(target_mib) {
                        if demand.retry.ready() {
                            demand.shrink_target = None;
                            let id = requests.next_id();
                            let message = GuestRequest::Shrink {
                                request_id: id,
                                target_memory_mib: target_mib,
                                base_memory_mib: current_mib,
                            };
                            if let Err(error) = send_request(&mut writer, &message).await {
                                demand.shrink_target = Some(target_mib);
                                return Err(format!("send memory shrink request {id}: {error}"));
                            }
                            requests.waiting_for_shrink_ack = Some(id);
                            requests.shrink_targets.insert(id, target_mib);
                            requests.shrink_bases.insert(id, current_mib);
                            debug!(
                                request_id = id,
                                current_mib,
                                target_memory_mib = target_mib,
                                final_target_mib = target_mib,
                                "sent coalesced guest memory shrink request"
                            );
                        } else {
                            // A backoff tick must not discard the accumulated
                            // absolute target before it has been sent.
                            demand.shrink_target = Some(target_mib);
                        }
                    }
                }
            }
        }

        if matches!(demand.timer, ResizeTimer::Growing(_))
            && (armed == Some(MemoryPressureEvent::High) || matches!(wake, Wake::GrowthTick))
        {
            let delta_mib = calculate_growth_delta_mib(sample);
            if delta_mib > 0 {
                let current_mib = sample.total_bytes.div_ceil(MIB);
                let target_mib =
                    accumulate_growth_target_mib(demand.growth_target, sample, delta_mib);
                demand.growth_target = Some(target_mib);

                // Keep sending the newest accumulated absolute target while
                // older requests remain queued. Avoid duplicate requests when
                // an equal or larger target is already in flight.
                let already_in_flight = requests
                    .growth_targets
                    .values()
                    .any(|pending_target| *pending_target >= target_mib);
                if target_mib > current_mib && !already_in_flight && demand.retry.ready() {
                    let id = requests.next_id();
                    let message = GuestRequest::Expand {
                        request_id: id,
                        target_memory_mib: target_mib,
                        base_memory_mib: current_mib,
                    };
                    let send_started_at = Instant::now();
                    send_request(&mut writer, &message)
                        .await
                        .map_err(|error| format!("send memory growth request {id}: {error}"))?;
                    requests.growth_targets.insert(id, target_mib);
                    requests.growth_timing.insert(
                        id,
                        PendingExpansionTiming {
                            target_mib,
                            sent_at: send_started_at,
                        },
                    );
                    info!(
                        request_id = id,
                        target_memory_mib = target_mib,
                        guest_send_write_ms = send_started_at.elapsed().as_millis() as u64,
                        "guest sent memory expansion request"
                    );
                    if last_log.elapsed() >= Duration::from_secs(1) {
                        debug!(
                            request_id = id,
                            usage_percent,
                            delta_mib,
                            target_mib,
                            "sent accumulated guest memory growth target"
                        );
                        last_log = Instant::now();
                    }
                }
            }
        }
    }
}

async fn connect_runner() -> Result<
    (
        WriteHalf<tokio_vsock::VsockStream>,
        BufReader<tokio::io::ReadHalf<tokio_vsock::VsockStream>>,
    ),
    String,
> {
    use tokio_vsock::{VsockAddr, VsockStream, VMADDR_CID_HOST};

    let stream = VsockStream::connect(VsockAddr::new(VMADDR_CID_HOST, RUNNER_VSOCK_PORT))
        .await
        .map_err(|error| format!("connect Runner VSOCK: {error}"))?;
    let (read_half, mut write_half) = tokio::io::split(stream);
    send_request(&mut write_half, &GuestRequest::Hello)
        .await
        .map_err(|error| format!("send VSOCK hello: {error}"))?;
    let mut reader = BufReader::new(read_half);
    let mut line = String::new();
    reader
        .read_line(&mut line)
        .await
        .map_err(|error| format!("read VSOCK hello response: {error}"))?;
    let response: RunnerResponse = serde_json::from_str(&line)
        .map_err(|error| format!("decode VSOCK hello response: {error}"))?;
    if response.r#type != "hello_ack" || !response.ok {
        return Err(format!(
            "Runner rejected VSOCK session: {} {}",
            response.error_code, response.error
        ));
    }
    info!("connected guest memory growth client to Runner");
    Ok((write_half, reader))
}

async fn send_request<W: AsyncWrite + Unpin, T: Serialize>(
    writer: &mut W,
    request: &T,
) -> std::io::Result<()> {
    let mut bytes = serde_json::to_vec(request)
        .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))?;
    bytes.push(b'\n');
    // One writer frames the stream without waiting for earlier resize results.
    // A partial frame cannot be retried on this connection. The caller drops
    // the stream and reconnects with the accumulated absolute target.
    tokio::time::timeout(RUNNER_WRITE_TIMEOUT, async {
        writer.write_all(&bytes).await?;
        writer.flush().await
    })
    .await
    .map_err(|_| std::io::Error::from(std::io::ErrorKind::TimedOut))?
}

/// Computes ΔM = M * max(0, 2u - 1), rounded up to the VMM's 128 MiB
/// hotplug increment. The Runner and VMM enforce total memory capacity.
pub(crate) fn calculate_growth_delta_mib(sample: MemoryObservation) -> u64 {
    if sample.total_bytes == 0 {
        return 0;
    }
    let usage = (sample.working_set_bytes as f64 / sample.total_bytes as f64).clamp(0.0, 1.0);
    let current_mib = sample.total_bytes / MIB;
    let raw = (current_mib as f64 * (2.0_f64 * usage - 1.0_f64).max(0.0_f64)).ceil() as u64;
    if raw == 0 {
        return 0;
    }
    raw.div_ceil(GROWTH_ALIGNMENT_MIB)
        .saturating_mul(GROWTH_ALIGNMENT_MIB)
}

fn above_high_threshold(sample: MemoryObservation) -> bool {
    u128::from(sample.working_set_bytes) * 100 > u128::from(sample.total_bytes) * HIGH_PERCENT
}

fn growth_should_stop(sample: MemoryObservation) -> bool {
    sample.total_bytes > 0
        && u128::from(sample.working_set_bytes) * 100
            < u128::from(sample.total_bytes) * STOP_PERCENT
}

fn shrink_should_stop(sample: MemoryObservation) -> bool {
    sample.total_bytes > 0
        && u128::from(sample.working_set_bytes) * 100
            > u128::from(sample.total_bytes) * SHRINK_STOP_PERCENT
}

fn accumulate_growth_target_mib(
    previous_target_mib: Option<u64>,
    sample: MemoryObservation,
    delta_mib: u64,
) -> u64 {
    if sample.total_bytes == 0 {
        return previous_target_mib.unwrap_or(0);
    }

    let current_mib = sample.total_bytes.div_ceil(MIB);
    let maximum_target_mib = growth_target_cap_mib(sample).min(MAX_TOTAL_MEMORY_MIB);
    if delta_mib == 0 || maximum_target_mib <= current_mib {
        return current_mib;
    }

    previous_target_mib
        .unwrap_or(current_mib)
        .max(current_mib)
        .saturating_add(delta_mib)
        .min(maximum_target_mib)
}

fn growth_target_cap_mib(sample: MemoryObservation) -> u64 {
    let alignment_bytes = u128::from(GROWTH_ALIGNMENT_MIB) * u128::from(MIB);
    let twice_used_bytes = u128::from(sample.working_set_bytes) * 2;
    let aligned_mib = twice_used_bytes.div_ceil(alignment_bytes) * u128::from(GROWTH_ALIGNMENT_MIB);
    aligned_mib.min(u128::from(u64::MAX)) as u64
}

fn accumulate_shrink_target(pending_target_mib: Option<u64>, requested_target_mib: u64) -> u64 {
    pending_target_mib.map_or(requested_target_mib, |pending| {
        pending.min(requested_target_mib)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn stalled_vsock_writer_times_out() {
        let (mut writer, _reader) = tokio::io::duplex(1);
        let error = tokio::time::timeout(
            Duration::from_secs(5),
            send_request(&mut writer, &GuestRequest::Hello),
        )
        .await
        .expect("blocked write must time out")
        .unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::TimedOut);
    }

    #[test]
    fn initial_pressure_requires_more_than_sixty_percent_and_cannot_start_shrink() {
        let sample = |working_set_bytes| MemoryObservation {
            total_bytes: 100,
            working_set_bytes,
        };
        assert!(!above_high_threshold(sample(60)));
        assert!(above_high_threshold(sample(61)));
        let mut demand = ResizeDemand::default();
        assert_eq!(demand.rearm(sample(20), &ResizeRequests::default()), None);
        assert!(matches!(demand.timer, ResizeTimer::Idle));
    }

    #[tokio::test]
    async fn high_recheck_requires_more_than_fifty_percent_and_arms_twenty_ms_growth() {
        let mut demand = ResizeDemand::default();
        let requests = ResizeRequests::default();

        demand.begin_recheck(MemoryPressureEvent::High, &mut ResizeRequests::default());
        assert_eq!(demand.rearm(usage(50), &requests), None);
        assert!(matches!(demand.timer, ResizeTimer::Idle));

        demand.begin_recheck(MemoryPressureEvent::High, &mut ResizeRequests::default());
        assert_eq!(
            demand.rearm(usage(51), &requests),
            Some(MemoryPressureEvent::High)
        );
        assert!(matches!(
            &demand.timer,
            ResizeTimer::Growing(timer) if timer.period() == SAMPLE_INTERVAL
        ));
    }

    #[tokio::test]
    async fn low_recheck_requires_less_than_thirty_five_percent_and_arms_one_second_monitoring() {
        let mut demand = ResizeDemand::default();
        let requests = ResizeRequests::default();

        demand.begin_recheck(MemoryPressureEvent::Low, &mut ResizeRequests::default());
        assert_eq!(demand.rearm(usage(35), &requests), None);
        assert!(matches!(demand.timer, ResizeTimer::Idle));

        demand.begin_recheck(MemoryPressureEvent::Low, &mut ResizeRequests::default());
        assert_eq!(
            demand.rearm(usage(34), &requests),
            Some(MemoryPressureEvent::Low)
        );
        assert!(matches!(
            &demand.timer,
            ResizeTimer::MonitoringLow(timer, _) if timer.period() == LOW_SAMPLE_INTERVAL
        ));
    }

    #[test]
    fn growth_and_shrink_stop_thresholds_are_strict() {
        assert!(growth_should_stop(usage(49)));
        assert!(!growth_should_stop(usage(50)));
        assert!(!shrink_should_stop(usage(40)));
        assert!(shrink_should_stop(usage(41)));
    }

    #[tokio::test]
    async fn shrink_monitor_uses_a_five_millisecond_timer() {
        assert!(matches!(
            ResizeTimer::monitor_shrink(),
            ResizeTimer::Shrinking(timer) if timer.period() == SHRINK_SAMPLE_INTERVAL
        ));
    }

    #[tokio::test]
    async fn ten_low_samples_transition_to_shrink_timer() {
        let mut demand = ResizeDemand {
            timer: ResizeTimer::monitor_low(),
            ..Default::default()
        };

        for _ in 0..9 {
            assert_eq!(
                demand.observe_low_usage_tick(usage(34)),
                Some(MemoryShrinkDecision::Continue)
            );
            assert!(matches!(demand.timer, ResizeTimer::MonitoringLow(..)));
        }
        assert_eq!(
            demand.observe_low_usage_tick(usage(34)),
            Some(MemoryShrinkDecision::StartShrink)
        );
        assert!(matches!(
            demand.timer,
            ResizeTimer::Shrinking(timer) if timer.period() == SHRINK_SAMPLE_INTERVAL
        ));
    }

    #[tokio::test]
    async fn ten_high_samples_cancel_low_monitoring() {
        let mut demand = ResizeDemand {
            timer: ResizeTimer::monitor_low(),
            ..Default::default()
        };

        for _ in 0..9 {
            assert_eq!(
                demand.observe_low_usage_tick(usage(36)),
                Some(MemoryShrinkDecision::Continue)
            );
            assert!(matches!(demand.timer, ResizeTimer::MonitoringLow(..)));
        }
        assert_eq!(
            demand.observe_low_usage_tick(usage(36)),
            Some(MemoryShrinkDecision::CancelMonitoring)
        );
        assert!(matches!(demand.timer, ResizeTimer::Idle));
    }

    #[tokio::test]
    async fn recheck_replaces_timer_and_clears_stale_resize_targets() {
        let mut demand = ResizeDemand {
            timer: ResizeTimer::monitor_shrink(),
            growth_target: Some(8192),
            shrink_target: Some(4096),
            ..Default::default()
        };
        let mut requests = ResizeRequests::default();
        demand.begin_recheck(MemoryPressureEvent::High, &mut requests);

        assert!(matches!(
            demand.timer,
            ResizeTimer::Recheck(MemoryPressureEvent::High)
        ));
        assert_eq!(demand.growth_target, None);
        assert_eq!(demand.shrink_target, None);
    }

    #[test]
    fn host_failures_use_bounded_backoff_including_capacity_errors() {
        let mut retry = ResizeRetry::default();
        assert!(retry.ready());
        for expected in [250, 500, 1_000, 2_000, 4_000, 5_000, 5_000] {
            retry.failed();
            assert!(!retry.ready());
            assert_eq!(retry.delay, Duration::from_millis(expected));
            retry.blocked_until = Some(Instant::now());
            assert!(retry.ready());
        }
    }

    #[test]
    fn reconnect_backoff_doubles_and_resets_after_a_stable_session() {
        assert_eq!(
            reconnect_backoff(Duration::from_secs(1), Duration::from_secs(5)),
            (Duration::from_secs(1), Duration::from_secs(2))
        );
        assert_eq!(
            reconnect_backoff(Duration::from_secs(60), Duration::from_secs(5)),
            (Duration::from_secs(60), Duration::from_secs(60))
        );
        assert_eq!(
            reconnect_backoff(Duration::from_secs(60), Duration::from_secs(60)),
            (Duration::from_secs(1), Duration::from_secs(2))
        );
    }

    #[test]
    fn guest_validation_errors_are_not_retryable_host_failures() {
        assert!(is_guest_side_error("INVALID_REQUEST"));
        assert!(is_guest_side_error("INVALID_TARGET"));
        assert!(is_guest_side_error("INVALID_BASE"));
        assert!(is_guest_side_error("DUPLICATE_REQUEST"));
        assert!(!is_guest_side_error("RESIZE_FAILED"));
        assert!(!is_guest_side_error("CAPACITY_REACHED"));
        assert!(!is_guest_side_error("USAGE_TOO_HIGH"));
    }

    #[test]
    fn growth_formula_rounds_up_without_a_single_request_cap() {
        let sample = MemoryObservation {
            working_set_bytes: 768 * MIB,
            total_bytes: 1024 * MIB,
        };
        assert_eq!(calculate_growth_delta_mib(sample), 512);

        let saturated = MemoryObservation {
            working_set_bytes: 1844 * MIB,
            total_bytes: 2048 * MIB,
        };
        assert_eq!(calculate_growth_delta_mib(saturated), 1664);
    }

    #[test]
    fn accumulated_growth_target_is_capped_at_twice_current_usage() {
        let initial = MemoryObservation {
            working_set_bytes: 3072 * MIB,
            total_bytes: 4096 * MIB,
        };
        let first_delta = calculate_growth_delta_mib(initial);
        assert_eq!(first_delta, 2048);
        let first_target = accumulate_growth_target_mib(None, initial, first_delta);
        assert_eq!(first_target, 6144);

        // Rechecking the same sample while the first resize is pending must
        // not add the same pressure repeatedly beyond 2x the used memory.
        assert_eq!(
            accumulate_growth_target_mib(Some(first_target), initial, first_delta),
            6144
        );

        let increased_usage = MemoryObservation {
            working_set_bytes: 3200 * MIB,
            total_bytes: 4096 * MIB,
        };
        let next_delta = calculate_growth_delta_mib(increased_usage);
        assert_eq!(
            accumulate_growth_target_mib(Some(first_target), increased_usage, next_delta),
            6400
        );
    }

    fn usage(percent: u64) -> MemoryObservation {
        MemoryObservation {
            total_bytes: 100 * MIB,
            working_set_bytes: percent * MIB,
        }
    }

    fn response(kind: &str, id: u64, ok: bool) -> RunnerResponse {
        response_with_code(kind, id, ok, "RESIZE_FAILED")
    }

    fn response_with_code(kind: &str, id: u64, ok: bool, error_code: &str) -> RunnerResponse {
        RunnerResponse {
            r#type: kind.into(),
            request_id: id,
            ok,
            error_code: if ok { String::new() } else { error_code.into() },
            error: String::new(),
            memory_mib: 0,
        }
    }

    #[tokio::test]
    async fn host_shrink_failure_keeps_target_for_backoff_retry() {
        let mut demand = ResizeDemand {
            timer: ResizeTimer::Shrinking(resize_interval(SHRINK_SAMPLE_INTERVAL)),
            shrink_target: Some(4096),
            ..Default::default()
        };
        let mut requests = ResizeRequests::default();
        let id = requests.next_id();
        requests.shrink_targets.insert(id, 4096);
        requests.waiting_for_shrink_ack = Some(id);

        requests.handle_response(
            &mut demand,
            &response_with_code("result", id, false, "CAPACITY_REACHED"),
        );

        assert_eq!(demand.shrink_target, Some(4096));
        assert!(matches!(demand.timer, ResizeTimer::Shrinking(_)));
        assert!(!demand.retry.ready());
        assert_eq!(demand.retry.delay, Duration::from_millis(250));
    }

    #[tokio::test]
    async fn host_growth_failure_keeps_accumulated_target_for_backoff_retry() {
        let mut demand = ResizeDemand {
            timer: ResizeTimer::Growing(resize_interval(SAMPLE_INTERVAL)),
            growth_target: Some(8192),
            ..Default::default()
        };
        let mut requests = ResizeRequests::default();
        let id = requests.next_id();
        requests.growth_targets.insert(id, 8192);

        requests.handle_response(
            &mut demand,
            &response_with_code("result", id, false, "RESIZE_FAILED"),
        );

        assert_eq!(demand.growth_target, Some(8192));
        assert!(matches!(demand.timer, ResizeTimer::Growing(_)));
        assert!(!demand.retry.ready());
        assert_eq!(demand.retry.delay, Duration::from_millis(250));
    }

    #[tokio::test]
    async fn guest_growth_validation_failure_clears_current_target() {
        let mut demand = ResizeDemand {
            timer: ResizeTimer::Growing(resize_interval(SAMPLE_INTERVAL)),
            growth_target: Some(8192),
            ..Default::default()
        };
        let mut requests = ResizeRequests::default();
        let id = requests.next_id();
        requests.growth_targets.insert(id, 8192);

        requests.handle_response(
            &mut demand,
            &response_with_code("result", id, false, "INVALID_TARGET"),
        );

        assert_eq!(demand.growth_target, None);
        assert!(matches!(demand.timer, ResizeTimer::Idle));
        assert!(demand.retry.ready());
    }

    #[tokio::test]
    async fn watermarks_cancel_the_old_timer_before_rechecking_usage() {
        use MemoryPressureEvent::{High, Low};
        let mut demand = ResizeDemand::default();
        let mut requests = ResizeRequests::default();
        demand.begin_recheck(High, &mut requests);
        assert_eq!(demand.rearm(usage(59), &requests), Some(High));
        assert!(matches!(&demand.timer, ResizeTimer::Growing(t) if t.period() == SAMPLE_INTERVAL));
        assert_eq!(demand.rearm(usage(59), &requests), None);
        demand.growth_target = Some(6144);
        demand.begin_recheck(Low, &mut requests);
        assert!(matches!(demand.timer, ResizeTimer::Recheck(Low)));
        assert_eq!(demand.growth_target, None);
        assert_eq!(demand.rearm(usage(34), &requests), Some(Low));
        assert!(
            matches!(&demand.timer, ResizeTimer::MonitoringLow(t, _) if t.period() == LOW_SAMPLE_INTERVAL)
        );

        for (event, percent) in [(High, 50), (Low, 35), (High, 20), (Low, 75)] {
            demand.begin_recheck(event, &mut requests);
            assert_eq!(demand.rearm(usage(percent), &requests), None);
            assert!(matches!(demand.timer, ResizeTimer::Idle));
        }
    }

    #[tokio::test]
    async fn repeated_low_event_starts_a_new_streak() {
        let mut demand = ResizeDemand::default();
        let mut requests = ResizeRequests::default();
        for _ in 0..2 {
            demand.begin_recheck(MemoryPressureEvent::Low, &mut requests);
            demand.rearm(usage(31), &requests);
            let ResizeTimer::MonitoringLow(_, tracker) = &mut demand.timer else {
                panic!("expected low monitoring");
            };
            for _ in 0..9 {
                assert_eq!(tracker.observe(usage(31)), MemoryShrinkDecision::Continue);
            }
        }
    }

    #[tokio::test]
    async fn shrink_ack_does_not_allow_duplicate_targets_but_allows_deeper_shrinks() {
        let mut demand = ResizeDemand {
            timer: ResizeTimer::Shrinking(resize_interval(SHRINK_SAMPLE_INTERVAL)),
            ..Default::default()
        };
        let mut requests = ResizeRequests::default();
        let id = requests.next_id();
        requests.shrink_targets.insert(id, 6144);
        requests.waiting_for_shrink_ack = Some(id);
        requests.handle_response(&mut demand, &response("accepted", id, true));
        assert!(requests.shrink_covered(6144));
        assert!(requests.shrink_covered(6400));
        assert!(!requests.shrink_covered(4096));
        let next = requests.next_id();
        requests.shrink_targets.insert(next, 4096);
        requests.handle_response(&mut demand, &response("result", id, true));
        assert!(requests.shrink_covered(6144));
        requests.handle_response(&mut demand, &response("result", next, true));
        assert!(!requests.shrink_covered(6144));
    }

    #[tokio::test]
    async fn shrink_floor_waits_for_runner_even_when_memtotal_is_already_smaller() {
        let mut demand = ResizeDemand {
            min_memory_mib: 4096,
            timer: ResizeTimer::Shrinking(resize_interval(SHRINK_SAMPLE_INTERVAL)),
            ..Default::default()
        };
        // 4224 MiB configured minus 154 MiB reserved by the kernel.
        assert!(demand.needs_shrink(4096, 4070));
        assert!(!demand.needs_shrink(4224, 4070));
        let mut requests = ResizeRequests::default();
        let id = requests.next_id();
        requests.shrink_targets.insert(id, 4096);
        requests.handle_response(&mut demand, &response("accepted", id, true));
        assert!(matches!(demand.timer, ResizeTimer::Shrinking(_)));
        assert!(requests.shrink_covered(4096));
        let mut result = response("result", id, true);
        result.memory_mib = 3942;
        requests.handle_response(&mut demand, &result);
        assert!(matches!(demand.timer, ResizeTimer::Idle));
    }

    #[tokio::test]
    async fn successful_shrink_without_capacity_progress_stops_the_timer() {
        let mut demand = ResizeDemand {
            min_memory_mib: 2048,
            timer: ResizeTimer::Shrinking(resize_interval(SHRINK_SAMPLE_INTERVAL)),
            shrink_target: Some(2560),
            ..Default::default()
        };
        let mut requests = ResizeRequests::default();
        let id = requests.next_id();
        requests.shrink_targets.insert(id, 2560);
        requests.shrink_bases.insert(id, 3008);
        requests.waiting_for_shrink_ack = Some(id);
        let mut result = response("result", id, true);
        result.memory_mib = 3008;

        requests.handle_response(&mut demand, &result);

        assert!(matches!(demand.timer, ResizeTimer::Idle));
        assert_eq!(demand.shrink_target, None);
        assert!(requests.shrink_bases.is_empty());
    }

    #[tokio::test]
    async fn successful_shrink_without_progress_preserves_deeper_outstanding_target() {
        let mut demand = ResizeDemand {
            min_memory_mib: 2048,
            timer: ResizeTimer::Shrinking(resize_interval(SHRINK_SAMPLE_INTERVAL)),
            ..Default::default()
        };
        let mut requests = ResizeRequests::default();
        let first = requests.next_id();
        requests.shrink_targets.insert(first, 2560);
        requests.shrink_bases.insert(first, 3008);
        requests.waiting_for_shrink_ack = Some(first);
        let second = requests.next_id();
        requests.shrink_targets.insert(second, 2048);

        let mut result = response("result", first, true);
        result.memory_mib = 3008;
        requests.handle_response(&mut demand, &result);

        assert!(matches!(demand.timer, ResizeTimer::Shrinking(_)));
        assert_eq!(demand.shrink_target, None);
        assert!(requests.shrink_targets.contains_key(&second));

        let failed = response_with_code("result", second, false, "RESIZE_FAILED");
        requests.handle_response(&mut demand, &failed);
        assert_eq!(demand.shrink_target, Some(2048));
        assert!(!demand.retry.ready());
        assert_eq!(demand.retry.delay, Duration::from_millis(250));
    }

    #[tokio::test]
    async fn growth_waits_for_shrink_result_and_ignores_obsolete_failure() {
        use MemoryPressureEvent::High;
        let mut demand = ResizeDemand {
            timer: ResizeTimer::Shrinking(resize_interval(SHRINK_SAMPLE_INTERVAL)),
            shrink_target: Some(4096),
            ..Default::default()
        };
        let mut requests = ResizeRequests::default();
        let id = requests.next_id();
        requests.shrink_targets.insert(id, 4096);
        requests.waiting_for_shrink_ack = Some(id);
        demand.begin_recheck(High, &mut requests);
        assert_eq!(demand.shrink_target, None);
        assert_eq!(demand.rearm(usage(75), &requests), None);
        assert!(!requests.handle_response(&mut demand, &response("accepted", id, true)));
        assert_eq!(demand.rearm(usage(75), &requests), None);
        assert!(matches!(demand.timer, ResizeTimer::Recheck(High)));
        assert!(!requests.handle_response(&mut demand, &response("result", id, false)));
        assert_eq!(demand.rearm(usage(75), &requests), Some(High));
        assert!(matches!(demand.timer, ResizeTimer::Growing(_)));
    }

    #[tokio::test]
    async fn low_monitoring_waits_for_all_growth_results_then_uses_latest_sample() {
        use MemoryPressureEvent::{High, Low};
        let mut demand = ResizeDemand::default();
        let mut requests = ResizeRequests::default();
        let first = requests.next_id();
        requests.growth_targets.insert(first, 6144);
        demand.begin_recheck(High, &mut requests);
        assert_eq!(demand.rearm(usage(75), &requests), Some(High));
        let second = requests.next_id();
        requests.growth_targets.insert(second, 8192);
        demand.begin_recheck(Low, &mut requests);
        assert_eq!(demand.rearm(usage(25), &requests), None);
        requests.handle_response(&mut demand, &response("result", first, true));
        assert_eq!(demand.rearm(usage(25), &requests), None);
        assert!(matches!(demand.timer, ResizeTimer::Recheck(Low)));
        requests.handle_response(&mut demand, &response("result", second, true));
        assert_eq!(demand.rearm(usage(42), &requests), None);
        assert!(matches!(demand.timer, ResizeTimer::Idle));
    }

    #[test]
    fn no_growth_is_requested_at_or_below_half_usage() {
        for used in [0, 500, 512] {
            let sample = MemoryObservation {
                working_set_bytes: used * MIB,
                total_bytes: 1024 * MIB,
            };
            assert_eq!(calculate_growth_delta_mib(sample), 0);
        }
    }

    #[test]
    fn shrink_target_accumulates_without_double_counting_absolute_targets() {
        assert_eq!(accumulate_shrink_target(None, 32_768), 32_768);
        assert_eq!(accumulate_shrink_target(Some(32_768), 16_384), 16_384);
        assert_eq!(accumulate_shrink_target(Some(16_384), 20_480), 16_384);
    }
}
