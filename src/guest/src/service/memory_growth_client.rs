//! Guest initiated memory resizing over its host VSOCK connection.

use std::collections::{HashMap, HashSet};
use std::time::Duration;

use boxlite_shared::memory_growth::{
    memory_shrink_target_mib, parse_proc_meminfo, MemoryObservation, MemoryShrinkDecision,
    MemoryShrinkTracker, MIB,
};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufReadExt, AsyncWrite, AsyncWriteExt, BufReader, WriteHalf};
use tokio::time::{Instant, MissedTickBehavior};
use tracing::{debug, info, warn};

const RUNNER_VSOCK_PORT: u32 = 2697;
const IO_TIMEOUT: Duration = Duration::from_secs(5);
const HIGH_PERCENT: u128 = 60;
const DEGRADED_SAMPLE_INTERVAL: Duration = Duration::from_millis(100);
const GROWTH_RECHECK_PERCENT: u128 = 50;
const STOP_PERCENT: u128 = 50;
const MAX_TOTAL_MEMORY_MIB: u64 = 32 * 1024;
const GROWTH_ALIGNMENT_MIB: u64 = 128;
const SAMPLE_INTERVAL: Duration = Duration::from_millis(20);
const LOW_EVENT_RECHECK_PERCENT: u128 = 40;
const SHRINK_STOP_PERCENT: u128 = 40;
const LOW_SAMPLE_INTERVAL: Duration = Duration::from_secs(1);
const SHRINK_SAMPLE_INTERVAL: Duration = Duration::from_millis(5);
const SHRINK_ALIGNMENT_MIB: u64 = 128;

#[derive(Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum GuestRequest<'a> {
    Hello {
        box_id: &'a str,
        token: &'a str,
    },
    Expand {
        box_id: &'a str,
        request_id: u64,
        target_memory_mib: u64,
        base_memory_mib: u64,
    },
    Shrink {
        box_id: &'a str,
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
    shrinking: bool,
    low_monitoring: bool,
    min_memory_mib: u64,
    last_total_mib: Option<u64>,
    retry: GrowthRetry,
}

#[derive(Default)]
struct GrowthRetry {
    blocked_until: Option<Instant>,
    delay: Duration,
    at_capacity: bool,
}

impl GrowthRetry {
    fn failed(&mut self, code: &str) {
        if code == "CAPACITY_REACHED" {
            // Wait for a capacity change or a new pressure cycle.
            self.at_capacity = true;
        } else {
            self.delay = (self.delay * 2).clamp(Duration::from_millis(250), Duration::from_secs(5));
            self.blocked_until = Some(Instant::now() + self.delay);
        }
    }

    fn ready(&self) -> bool {
        !self.at_capacity && self.blocked_until.is_none_or(|time| Instant::now() >= time)
    }
}

#[derive(Clone, Copy)]
struct PendingExpansionTiming {
    target_mib: u64,
    sent_at: Instant,
}

async fn wait_for_wakeup(
    wakeups: &mut Option<super::memory_pressure::Wakeups>,
) -> Option<super::memory_pressure::MemoryPressureEvent> {
    if let Some(wakeups) = wakeups {
        return wakeups.next().await;
    }
    std::future::pending::<Option<super::memory_pressure::MemoryPressureEvent>>().await
}

async fn wait_for_growth_tick(ticker: &mut Option<tokio::time::Interval>) {
    match ticker {
        Some(ticker) => {
            ticker.tick().await;
        }
        None => std::future::pending::<()>().await,
    }
}

enum Wake {
    Bpf(Option<super::memory_pressure::MemoryPressureEvent>),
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
            "/proc/meminfo has no usable MemTotal and MemAvailable",
        )
    })
}

/// Runs for the guest lifetime. The Box identity comes from Runner's
/// BOXLITE_BOX_ID boot environment; the guest never chooses a target Box.
pub(crate) async fn run() -> Result<(), String> {
    let box_id = match std::env::var("BOXLITE_BOX_ID") {
        Ok(box_id) if !box_id.is_empty() => box_id,
        _ => {
            debug!("memory growth client disabled because BOXLITE_BOX_ID is missing");
            return Ok(());
        }
    };
    let token = match std::env::var("BOXLITE_MEMORY_GROWTH_TOKEN") {
        Ok(token) if token.len() == 64 => token,
        _ => {
            warn!(
                box_id,
                "memory resize client disabled because Runner auth token is missing"
            );
            return Ok(());
        }
    };
    let mut demand = ResizeDemand {
        min_memory_mib: std::env::var("BOXLITE_MIN_MEMORY_MIB")
            .ok()
            .and_then(|value| value.parse().ok())
            .unwrap_or(0),
        ..Default::default()
    };
    let mut backoff = Duration::from_secs(1);
    loop {
        let start = Instant::now();
        if let Err(error) = run_session(&box_id, &token, &mut demand).await {
            if start.elapsed() >= Duration::from_secs(60) {
                backoff = Duration::from_secs(1);
            }
            warn!(%error, ?backoff, "reconnecting guest memory resize session");
            tokio::time::sleep(backoff).await;
            backoff = (backoff * 2).min(Duration::from_secs(60));
        }
    }
}

async fn run_session(box_id: &str, token: &str, demand: &mut ResizeDemand) -> Result<(), String> {
    let (mut writer, reader) = tokio::time::timeout(IO_TIMEOUT, connect_runner(box_id, token))
        .await
        .map_err(|_| "Runner VSOCK handshake timed out")??;
    let mut responses = reader.lines();
    let mut request_id = 0_u64;
    let mut wakeups = None;
    let mut next_attach = Instant::now();
    let mut calibrated = false;
    let mut probe = tokio::time::interval(DEGRADED_SAMPLE_INTERVAL);
    probe.set_missed_tick_behavior(MissedTickBehavior::Skip);
    // The growth ticker exists only while the last observed usage is at least
    // 50 percent. A high BPF event starts growth immediately and arms its next
    // periodic check 20 ms later; a sample below 50 percent removes the timer.
    let mut growth_ticker: Option<tokio::time::Interval> = None;
    let mut low_ticker =
        tokio::time::interval_at(Instant::now() + LOW_SAMPLE_INTERVAL, LOW_SAMPLE_INTERVAL);
    low_ticker.set_missed_tick_behavior(MissedTickBehavior::Skip);
    let mut shrink_ticker = tokio::time::interval_at(
        Instant::now() + SHRINK_SAMPLE_INTERVAL,
        SHRINK_SAMPLE_INTERVAL,
    );
    shrink_ticker.set_missed_tick_behavior(MissedTickBehavior::Skip);
    let mut active = false;
    let mut last_log = Instant::now();
    let mut low_usage_tracker = MemoryShrinkTracker::default();
    let mut pending_shrink: Option<u64> = None;
    let mut pending_shrink_requests = HashSet::new();
    let mut pending_expand_targets = HashMap::new();
    let mut pending_expand_timing: HashMap<u64, PendingExpansionTiming> = HashMap::new();

    loop {
        let wake = tokio::select! {
            event = wait_for_wakeup(&mut wakeups) => Wake::Bpf(event),
            _ = wait_for_growth_tick(&mut growth_ticker) => Wake::GrowthTick,
            _ = low_ticker.tick(), if demand.low_monitoring => Wake::LowUsageTick,
            _ = shrink_ticker.tick(), if demand.shrinking => Wake::ShrinkTick,
            // Only growth may start from a sample when eBPF is unavailable.
            _ = probe.tick(), if !calibrated => Wake::Probe,
            line = responses.next_line() => {
                let line = line.map_err(|error| format!("read VSOCK response: {error}"))?
                    .ok_or("Runner closed memory resize session")?;
                Wake::Response(serde_json::from_str(&line)
                    .map_err(|error| format!("decode VSOCK response: {error}"))?)
            }
        };
        let probe_growth = matches!(wake, Wake::Probe);
        let (bpf_event, growth_tick, low_tick, shrink_tick) = match wake {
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
                (None, false, false, false)
            }
            Wake::Bpf(None) => {
                warn!("memory pressure ring closed, restarting tracking");
                next_attach = Instant::now() + Duration::from_secs(1);
                wakeups = None;
                calibrated = false;
                probe.reset_immediately();
                continue;
            }
            Wake::Bpf(event) => (event, false, false, false),
            Wake::GrowthTick => (None, true, false, false),
            Wake::LowUsageTick => (None, false, true, false),
            Wake::ShrinkTick => (None, false, false, true),
            Wake::Response(response) => {
                if let Some(pending) = pending_expand_timing.get(&response.request_id) {
                    info!(
                        request_id = response.request_id,
                        response_type = %response.r#type,
                        guest_send_to_response_ms = pending.sent_at.elapsed()
                            .as_millis() as u64,
                        target_memory_mib = pending.target_mib,
                        "guest received Runner resize response"
                    );
                }
                let mut run_queued_shrink = false;
                if response.r#type == "accepted" {
                    if pending_shrink == Some(response.request_id) {
                        pending_shrink = None;
                        run_queued_shrink = demand.shrinking && demand.shrink_target.is_some();
                    }
                } else if response.r#type == "result"
                    && pending_shrink_requests.remove(&response.request_id)
                {
                    if pending_shrink == Some(response.request_id) {
                        pending_shrink = None;
                        run_queued_shrink = demand.shrinking && demand.shrink_target.is_some();
                    }
                    if !response.ok {
                        demand.shrinking = false;
                        demand.shrink_target = None;
                        low_usage_tracker.reset();
                        demand.low_monitoring = response.error_code != "USAGE_TOO_HIGH";
                        if demand.low_monitoring {
                            low_ticker.reset_at(Instant::now() + LOW_SAMPLE_INTERVAL);
                        }
                    }
                }
                if response.r#type == "result" {
                    if let Some(target_mib) = pending_expand_targets.remove(&response.request_id) {
                        if response.ok {
                            demand.retry = GrowthRetry::default();
                            debug!(
                                request_id = response.request_id,
                                target_mib,
                                confirmed_memory_mib = response.memory_mib,
                                "runner confirmed guest memory growth target"
                            );
                        } else {
                            demand.retry.failed(&response.error_code);
                            pending_expand_timing.remove(&response.request_id);
                            warn!(
                                request_id = response.request_id,
                                target_mib,
                                code = %response.error_code,
                                "guest memory growth failed; retaining accumulated target"
                            );
                        }
                    }
                }
                (None, false, false, run_queued_shrink)
            }
        };
        let sample = match observe_guest().await {
            Ok(sample) => sample,
            Err(error) => {
                warn!(%error, "memory growth client could not read guest memory");
                calibrated = false;
                continue;
            }
        };
        if let Some(wakeups) = wakeups.as_ref() {
            wakeups.calibrate(sample);
            calibrated = true;
        }
        if sample.total_bytes == 0 {
            continue;
        }
        let observed_total_mib = sample.total_bytes.div_ceil(MIB);
        if let Some(previous_total_mib) = demand.last_total_mib {
            if observed_total_mib != previous_total_mib {
                demand.retry = GrowthRetry::default();
            }
            if observed_total_mib < previous_total_mib {
                // A host-initiated shrink also invalidates the old growth baseline.
                demand.growth_target = None;
            }
            if observed_total_mib > previous_total_mib {
                let observed_at = Instant::now();
                let mut matching_requests = pending_expand_timing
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
                        pending_expand_timing.remove(&request_id);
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
        pending_expand_timing.retain(|id, _| pending_expand_targets.contains_key(id));
        demand.last_total_mib = Some(observed_total_mib);
        if demand.min_memory_mib == 0 {
            demand.min_memory_mib = sample.total_bytes.div_ceil(MIB);
            info!(
                min_memory_mib = demand.min_memory_mib,
                "recorded guest boot memory as the shrink floor"
            );
        }

        let usage_percent =
            u128::from(sample.working_set_bytes) * 100 / u128::from(sample.total_bytes);
        let high_event = matches!(
            bpf_event,
            Some(super::memory_pressure::MemoryPressureEvent::High)
        ) || (probe_growth
            && !active
            && (demand.growth_target.is_some() || above_high_threshold(sample)));
        if should_activate_growth_monitoring(high_event, active, sample) {
            active = true;
            let mut ticker =
                tokio::time::interval_at(Instant::now() + SAMPLE_INTERVAL, SAMPLE_INTERVAL);
            ticker.set_missed_tick_behavior(MissedTickBehavior::Skip);
            growth_ticker = Some(ticker);
            info!(
                usage_percent,
                "guest memory growth monitoring activated above 50 percent"
            );
        } else if high_event && !active {
            debug!(
                usage_percent,
                total_memory_mib = observed_total_mib,
                "guest ignored high memory pressure event because fresh usage was not above 50 percent"
            );
        }
        if u128::from(sample.working_set_bytes) * 100
            < u128::from(sample.total_bytes) * STOP_PERCENT
        {
            if active {
                info!(
                    usage_percent,
                    "guest memory growth monitoring stopped below 50 percent"
                );
            }
            active = false;
            growth_ticker = None;
            demand.growth_target = None;
            demand.retry = GrowthRetry::default();
        }

        if should_activate_low_monitoring(
            matches!(
                bpf_event,
                Some(super::memory_pressure::MemoryPressureEvent::Low)
            ),
            sample,
        ) {
            demand.low_monitoring = true;
            low_usage_tracker.reset();
            low_ticker.reset_at(Instant::now() + LOW_SAMPLE_INTERVAL);
            info!(usage_percent, "guest low memory usage monitoring activated");
        }

        if low_tick && demand.low_monitoring {
            match low_usage_tracker.observe(sample) {
                MemoryShrinkDecision::StartShrink => {
                    demand.low_monitoring = false;
                    demand.shrinking = true;
                    shrink_ticker.reset_at(Instant::now() + SHRINK_SAMPLE_INTERVAL);
                    info!(
                        usage_percent,
                        "guest memory usage stayed below 35 percent for ten one-second samples"
                    );
                }
                MemoryShrinkDecision::CancelMonitoring => {
                    demand.low_monitoring = false;
                    info!(
                        usage_percent,
                        "guest low memory usage monitoring stopped after ten one-second samples above 35 percent"
                    );
                }
                MemoryShrinkDecision::Continue => {}
            }
        }

        if shrink_tick && demand.shrinking {
            if u128::from(sample.working_set_bytes) * 100
                > u128::from(sample.total_bytes) * SHRINK_STOP_PERCENT
            {
                demand.shrinking = false;
                demand.low_monitoring = false;
                demand.shrink_target = None;
                info!(
                    usage_percent,
                    "guest memory shrink monitoring stopped above 40 percent"
                );
            } else {
                let current_mib = observed_total_mib;
                let target_mib =
                    memory_shrink_target_mib(sample, demand.min_memory_mib, SHRINK_ALIGNMENT_MIB);
                if pending_shrink.is_some() {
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
                    let target_mib =
                        accumulate_shrink_target(demand.shrink_target.take(), target_mib);
                    if target_mib >= current_mib {
                        demand.shrinking = false;
                        demand.shrink_target = None;
                        info!(
                            current_mib,
                            target_mib, "guest memory reached the calculated shrink target"
                        );
                    } else {
                        request_id += 1;
                        let id = request_id;
                        let message = GuestRequest::Shrink {
                            box_id,
                            request_id: id,
                            target_memory_mib: target_mib,
                            base_memory_mib: current_mib,
                        };
                        if let Err(error) = send_request(&mut writer, &message).await {
                            demand.shrink_target = Some(target_mib);
                            return Err(format!("send memory shrink request {id}: {error}"));
                        }
                        pending_shrink = Some(id);
                        pending_shrink_requests.insert(id);
                        debug!(
                            request_id = id,
                            current_mib,
                            target_memory_mib = target_mib,
                            final_target_mib = target_mib,
                            "sent coalesced guest memory shrink request"
                        );
                    }
                }
            }
        }

        if active && (high_event || growth_tick) && !shrink_tick {
            let delta_mib = calculate_growth_delta_mib(sample);
            if delta_mib > 0 {
                let current_mib = sample.total_bytes.div_ceil(MIB);
                let target_mib =
                    accumulate_growth_target_mib(demand.growth_target, sample, delta_mib);
                demand.growth_target = Some(target_mib);

                // Keep sending the newest accumulated absolute target while
                // older requests remain queued. Avoid duplicate requests when
                // an equal or larger target is already in flight.
                let already_in_flight = pending_expand_targets
                    .values()
                    .any(|pending_target| *pending_target >= target_mib);
                if target_mib > current_mib && !already_in_flight && demand.retry.ready() {
                    request_id += 1;
                    let id = request_id;
                    let message = GuestRequest::Expand {
                        box_id,
                        request_id: id,
                        target_memory_mib: target_mib,
                        base_memory_mib: current_mib,
                    };
                    let send_started_at = Instant::now();
                    send_request(&mut writer, &message)
                        .await
                        .map_err(|error| format!("send memory growth request {id}: {error}"))?;
                    pending_expand_targets.insert(id, target_mib);
                    pending_expand_timing.insert(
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

async fn connect_runner(
    box_id: &str,
    token: &str,
) -> Result<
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
    send_request(&mut write_half, &GuestRequest::Hello { box_id, token })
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
    info!(box_id, "connected guest memory growth client to Runner");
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
    tokio::time::timeout(IO_TIMEOUT, async {
        writer.write_all(&bytes).await?;
        writer.flush().await
    })
    .await?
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

fn should_activate_growth_monitoring(
    high_event: bool,
    active: bool,
    sample: MemoryObservation,
) -> bool {
    high_event
        && !active
        && sample.total_bytes > 0
        && u128::from(sample.working_set_bytes) * 100
            > u128::from(sample.total_bytes) * GROWTH_RECHECK_PERCENT
}

fn should_activate_low_monitoring(low_event: bool, sample: MemoryObservation) -> bool {
    low_event
        && u128::from(sample.working_set_bytes) * 100
            < u128::from(sample.total_bytes) * LOW_EVENT_RECHECK_PERCENT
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

    #[test]
    fn initial_pressure_requires_more_than_sixty_percent_and_cannot_start_shrink() {
        let sample = |working_set_bytes| MemoryObservation {
            total_bytes: 100,
            working_set_bytes,
        };
        assert!(!above_high_threshold(sample(60)));
        assert!(above_high_threshold(sample(61)));
        assert!(!should_activate_low_monitoring(false, sample(20)));
    }

    #[test]
    fn failed_growth_backs_off_and_capacity_stops_retries() {
        let mut retry = GrowthRetry::default();
        assert!(retry.ready());
        retry.failed("RESIZE_FAILED");
        assert!(!retry.ready());
        assert_eq!(retry.delay, Duration::from_millis(250));
        for _ in 0..10 {
            retry.failed("QUEUE_FULL");
        }
        assert_eq!(retry.delay, Duration::from_secs(5));
        retry.blocked_until = Some(Instant::now());
        assert!(retry.ready());
        retry.failed("CAPACITY_REACHED");
        assert!(!retry.ready());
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

    #[test]
    fn bpf_high_event_recheck_accepts_usage_above_fifty_percent() {
        let sample = MemoryObservation {
            working_set_bytes: 59 * MIB,
            total_bytes: 100 * MIB,
        };
        assert!(should_activate_growth_monitoring(true, false, sample));
        assert!(!should_activate_growth_monitoring(false, false, sample));
        assert!(!should_activate_growth_monitoring(true, true, sample));

        let at_fifty = MemoryObservation {
            working_set_bytes: 50 * MIB,
            total_bytes: 100 * MIB,
        };
        assert!(!should_activate_growth_monitoring(true, false, at_fifty));
    }

    #[test]
    fn bpf_low_event_recheck_activates_monitoring_below_forty_percent() {
        let below_forty = MemoryObservation {
            working_set_bytes: 39 * MIB,
            total_bytes: 100 * MIB,
        };
        assert!(should_activate_low_monitoring(true, below_forty));
    }

    #[test]
    fn bpf_low_event_recheck_does_not_activate_without_low_event() {
        let below_forty = MemoryObservation {
            working_set_bytes: 39 * MIB,
            total_bytes: 100 * MIB,
        };
        assert!(!should_activate_low_monitoring(false, below_forty));
    }

    #[test]
    fn bpf_low_event_recheck_rejects_usage_at_forty_percent() {
        let at_forty = MemoryObservation {
            working_set_bytes: 40 * MIB,
            total_bytes: 100 * MIB,
        };
        assert!(!should_activate_low_monitoring(true, at_forty));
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
