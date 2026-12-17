//! Host-side runtime log processor for the Runner private bridge.
//!
//! Consumes raw PR1 `RuntimeLogs` frames, enforces per-box monotonic dual-bucket
//! rate limiting before line assembly, performs streaming UTF-8 / CRLF / `\r` /
//! 32 KiB line truncation / 1-2s partial flush, and converts PR1 loss signals
//! into structured inline gap entries.

use std::collections::HashMap;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use boxlite::litebox::logs::{LogEvent, LogOutput, LogRecord, RuntimeLogSources};
use boxlite::{BoxliteError, BoxliteResult};
use serde::{Deserialize, Serialize};

pub(crate) const DEFAULT_RECORDS_PER_SEC: f64 = 100.0;
pub(crate) const DEFAULT_RECORDS_BURST: f64 = 500.0;
pub(crate) const DEFAULT_BYTES_PER_SEC: f64 = 128.0 * 1024.0;
pub(crate) const DEFAULT_BYTES_BURST: f64 = 512.0 * 1024.0;
pub(crate) const DEFAULT_MAX_LINE_BYTES: usize = 32 * 1024;
pub(crate) const DEFAULT_PARTIAL_FLUSH_MS: u64 = 1500;
pub(crate) const DEFAULT_BATCH_FLUSH_MS: u64 = 200;
pub(crate) const DEFAULT_MAX_BATCH_RECORDS: usize = 128;
pub(crate) const DEFAULT_MAX_BATCH_BYTES: usize = 64 * 1024;
pub(crate) const DEFAULT_MAIN_RESERVE_RATIO: f64 = 0.25;
pub(crate) const DEFAULT_MAX_STREAM_STATES: usize = 128;

/// Runner-supplied configuration for one Box run.
#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct RunnerLogConfig {
    pub main_enabled: bool,
    pub exec_enabled: bool,
    pub records_per_sec: f64,
    pub records_burst: f64,
    pub bytes_per_sec: f64,
    pub bytes_burst: f64,
    pub max_line_bytes: usize,
    pub partial_flush_ms: u64,
    pub batch_flush_ms: u64,
    pub max_batch_records: usize,
    pub max_batch_bytes: usize,
    pub main_reserve_ratio: f64,
    pub max_stream_states: usize,
}

impl Default for RunnerLogConfig {
    fn default() -> Self {
        Self {
            main_enabled: false,
            exec_enabled: false,
            records_per_sec: DEFAULT_RECORDS_PER_SEC,
            records_burst: DEFAULT_RECORDS_BURST,
            bytes_per_sec: DEFAULT_BYTES_PER_SEC,
            bytes_burst: DEFAULT_BYTES_BURST,
            max_line_bytes: DEFAULT_MAX_LINE_BYTES,
            partial_flush_ms: DEFAULT_PARTIAL_FLUSH_MS,
            batch_flush_ms: DEFAULT_BATCH_FLUSH_MS,
            max_batch_records: DEFAULT_MAX_BATCH_RECORDS,
            max_batch_bytes: DEFAULT_MAX_BATCH_BYTES,
            main_reserve_ratio: DEFAULT_MAIN_RESERVE_RATIO,
            max_stream_states: DEFAULT_MAX_STREAM_STATES,
        }
    }
}

impl RunnerLogConfig {
    pub fn sources(&self) -> RuntimeLogSources {
        RuntimeLogSources {
            main: self.main_enabled,
            exec: self.exec_enabled,
        }
    }

    pub fn normalized(mut self) -> Self {
        if !self.records_per_sec.is_finite() || self.records_per_sec <= 0.0 {
            self.records_per_sec = DEFAULT_RECORDS_PER_SEC;
        }
        if !self.records_burst.is_finite() || self.records_burst < 1.0 {
            self.records_burst = DEFAULT_RECORDS_BURST;
        }
        if !self.bytes_per_sec.is_finite() || self.bytes_per_sec <= 0.0 {
            self.bytes_per_sec = DEFAULT_BYTES_PER_SEC;
        }
        if !self.bytes_burst.is_finite() || self.bytes_burst < 1.0 {
            self.bytes_burst = DEFAULT_BYTES_BURST;
        }
        if self.max_line_bytes == 0 {
            self.max_line_bytes = DEFAULT_MAX_LINE_BYTES;
        }
        if self.partial_flush_ms == 0 {
            self.partial_flush_ms = DEFAULT_PARTIAL_FLUSH_MS;
        }
        if self.batch_flush_ms == 0 {
            self.batch_flush_ms = DEFAULT_BATCH_FLUSH_MS;
        }
        if self.max_batch_records == 0 {
            self.max_batch_records = DEFAULT_MAX_BATCH_RECORDS;
        }
        if self.max_batch_bytes == 0 {
            self.max_batch_bytes = DEFAULT_MAX_BATCH_BYTES;
        }
        if !self.main_reserve_ratio.is_finite() || !(0.0..=0.9).contains(&self.main_reserve_ratio) {
            self.main_reserve_ratio = DEFAULT_MAIN_RESERVE_RATIO;
        }
        if self.max_stream_states == 0 {
            self.max_stream_states = DEFAULT_MAX_STREAM_STATES;
        }
        self
    }
}

/// One assembled log line or structured inline gap record handed across the private bridge.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RunnerLogEntry {
    pub timestamp_ms: i64,
    pub source: String,
    pub stream: String,
    pub execution_id: String,
    pub body: String,
    pub is_partial: bool,
    pub is_truncated: bool,
    pub gap_reason: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dropped_records: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dropped_bytes: Option<u64>,
}

impl RunnerLogEntry {
    pub fn approx_bytes(&self) -> usize {
        self.body.len() + self.execution_id.len() + self.gap_reason.len() + 64
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RunnerLogBatch {
    pub entries: Vec<RunnerLogEntry>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum StreamKind {
    Stdout,
    Stderr,
}

impl StreamKind {
    fn as_str(self) -> &'static str {
        match self {
            Self::Stdout => "stdout",
            Self::Stderr => "stderr",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct StreamKey {
    execution_id: String,
    main: bool,
    stream: StreamKind,
}

struct TokenBucket {
    rate: f64,
    burst: f64,
    tokens: f64,
    last_refill: Instant,
}

impl TokenBucket {
    fn new(rate: f64, burst: f64, now: Instant) -> Self {
        Self {
            rate,
            burst,
            tokens: burst,
            last_refill: now,
        }
    }

    fn refill(&mut self, now: Instant) {
        if now > self.last_refill {
            let elapsed = now.duration_since(self.last_refill).as_secs_f64();
            self.tokens = (self.tokens + elapsed * self.rate).min(self.burst);
            self.last_refill = now;
        }
    }

    fn take(&mut self, cost: f64, reserve: f64, now: Instant) -> bool {
        self.refill(now);
        if self.tokens >= cost + reserve {
            self.tokens -= cost;
            true
        } else {
            false
        }
    }
}

struct DualTokenBucket {
    bytes: TokenBucket,
    records: TokenBucket,
    main_reserve_ratio: f64,
}

impl DualTokenBucket {
    fn new(cfg: &RunnerLogConfig, now: Instant) -> Self {
        Self {
            bytes: TokenBucket::new(cfg.bytes_per_sec, cfg.bytes_burst, now),
            records: TokenBucket::new(cfg.records_per_sec, cfg.records_burst, now),
            main_reserve_ratio: cfg.main_reserve_ratio,
        }
    }

    fn take_bytes(&mut self, bytes: usize, main: bool, now: Instant) -> bool {
        let reserve = if main {
            0.0
        } else {
            self.bytes.burst * self.main_reserve_ratio
        };
        self.bytes.take(bytes as f64, reserve, now)
    }

    fn take_record(&mut self, main: bool, now: Instant) -> bool {
        let reserve = if main {
            0.0
        } else {
            self.records.burst * self.main_reserve_ratio
        };
        self.records.take(1.0, reserve, now)
    }
}

struct StreamState {
    expected_offset: u64,
    utf8_pending: [u8; 4],
    utf8_len: usize,
    line_buf: String,
    pending_cr: bool,
    dropping_overlong: bool,
    emitted_truncated: bool,
    dirty_since: Option<Instant>,
    last_activity: Instant,
}

impl StreamState {
    fn new(now: Instant) -> Self {
        Self {
            expected_offset: 0,
            utf8_pending: [0; 4],
            utf8_len: 0,
            line_buf: String::new(),
            pending_cr: false,
            dropping_overlong: false,
            emitted_truncated: false,
            dirty_since: None,
            last_activity: now,
        }
    }

    fn clear_partial(&mut self) {
        self.utf8_len = 0;
        self.line_buf.clear();
        self.pending_cr = false;
        self.dropping_overlong = false;
        self.emitted_truncated = false;
        self.dirty_since = None;
    }
}

#[derive(Debug, Clone)]
struct PendingGap {
    timestamp_ms: i64,
    source: String,
    stream: String,
    execution_id: String,
    gap_reason: String,
    dropped_records: Option<u64>,
    dropped_bytes: Option<u64>,
}

impl PendingGap {
    fn matches(&self, other: &Self) -> bool {
        self.source == other.source
            && self.stream == other.stream
            && self.execution_id == other.execution_id
            && self.gap_reason == other.gap_reason
    }

    fn merge(&mut self, other: Self) {
        self.timestamp_ms = other.timestamp_ms;
        self.dropped_records = match (self.dropped_records, other.dropped_records) {
            (Some(a), Some(b)) => Some(a.saturating_add(b)),
            _ => None,
        };
        self.dropped_bytes = match (self.dropped_bytes, other.dropped_bytes) {
            (Some(a), Some(b)) => Some(a.saturating_add(b)),
            _ => None,
        };
    }

    fn into_entry(self) -> RunnerLogEntry {
        RunnerLogEntry {
            timestamp_ms: self.timestamp_ms,
            source: self.source,
            stream: self.stream,
            execution_id: self.execution_id,
            body: String::new(),
            is_partial: false,
            is_truncated: false,
            gap_reason: self.gap_reason,
            dropped_records: self.dropped_records,
            dropped_bytes: self.dropped_bytes,
        }
    }
}

pub struct LogProcessor {
    cfg: RunnerLogConfig,
    limiter: DualTokenBucket,
    streams: HashMap<StreamKey, StreamState>,
    pending_gap: Option<PendingGap>,
    out_entries: Vec<RunnerLogEntry>,
    out_bytes: usize,
    batch_started: Option<Instant>,
}

impl LogProcessor {
    pub fn new(cfg: RunnerLogConfig, now: Instant) -> Self {
        let cfg = cfg.normalized();
        let limiter = DualTokenBucket::new(&cfg, now);
        Self {
            cfg,
            limiter,
            streams: HashMap::new(),
            pending_gap: None,
            out_entries: Vec::new(),
            out_bytes: 0,
            batch_started: None,
        }
    }

    pub fn batch_flush_interval(&self) -> Duration {
        Duration::from_millis(self.cfg.batch_flush_ms)
    }

    pub fn partial_flush_interval(&self) -> Duration {
        Duration::from_millis(self.cfg.partial_flush_ms)
    }

    /// Process one item yielded by `RuntimeLogs::recv()`.
    pub fn handle_item(&mut self, item: BoxliteResult<LogEvent>, now: Instant, now_ms: i64) {
        match item {
            Ok(event) => self.handle_event(event, now, now_ms),
            Err(err) => self.handle_error(err, now, now_ms),
        }
    }

    fn handle_error(&mut self, err: BoxliteError, now: Instant, now_ms: i64) {
        let msg = err.to_string();
        if let Some(count) = parse_control_drop_count(&msg) {
            // Host control-frame overflow pops ahead of queued frames; keep active stream buffers intact.
            self.record_gap(
                PendingGap {
                    timestamp_ms: now_ms,
                    source: String::new(),
                    stream: String::new(),
                    execution_id: String::new(),
                    gap_reason: "host_control_overflow".into(),
                    dropped_records: Some(count),
                    dropped_bytes: None,
                },
                now,
            );
        } else {
            self.record_gap(
                PendingGap {
                    timestamp_ms: now_ms,
                    source: String::new(),
                    stream: String::new(),
                    execution_id: String::new(),
                    gap_reason: "stream_interrupted".into(),
                    dropped_records: None,
                    dropped_bytes: None,
                },
                now,
            );
        }
    }

    fn handle_event(&mut self, event: LogEvent, now: Instant, now_ms: i64) {
        let sources = self.cfg.sources();
        match event.event {
            Some(LogRecord::Output(output)) => {
                if !sources.admits(event.main) {
                    return;
                }
                match output.event {
                    Some(LogOutput::Stdout(chunk)) => self.handle_chunk(
                        StreamKey {
                            execution_id: event.execution_id,
                            main: event.main,
                            stream: StreamKind::Stdout,
                        },
                        &chunk.data,
                        chunk.offset,
                        chunk.total_bytes,
                        now,
                        now_ms,
                    ),
                    Some(LogOutput::Stderr(chunk)) => self.handle_chunk(
                        StreamKey {
                            execution_id: event.execution_id,
                            main: event.main,
                            stream: StreamKind::Stderr,
                        },
                        &chunk.data,
                        chunk.offset,
                        chunk.total_bytes,
                        now,
                        now_ms,
                    ),
                    None => {}
                }
            }
            Some(LogRecord::Exit(exit)) => {
                if !sources.admits(event.main) {
                    return;
                }
                for stream in [StreamKind::Stdout, StreamKind::Stderr] {
                    let key = StreamKey {
                        execution_id: event.execution_id.clone(),
                        main: event.main,
                        stream,
                    };
                    if let Some(mut state) = self.streams.remove(&key) {
                        self.flush_stream_eof(&key, &mut state, now, now_ms);
                    }
                }
                if exit.output_failed {
                    self.record_gap(
                        PendingGap {
                            timestamp_ms: now_ms,
                            source: source_name(event.main).into(),
                            stream: String::new(),
                            execution_id: event.execution_id,
                            gap_reason: "output_failed".into(),
                            dropped_records: None,
                            dropped_bytes: None,
                        },
                        now,
                    );
                }
            }
            Some(LogRecord::Skipped(count)) => {
                if count > 0 {
                    // Guest Skipped can preempt normal frames; do not clear active stream buffers.
                    self.record_gap(
                        PendingGap {
                            timestamp_ms: now_ms,
                            source: "exec".into(),
                            stream: String::new(),
                            execution_id: String::new(),
                            gap_reason: "executions_skipped".into(),
                            dropped_records: Some(count),
                            dropped_bytes: None,
                        },
                        now,
                    );
                }
            }
            Some(LogRecord::Drained(_)) | None => {}
        }
    }

    fn ensure_stream_capacity(&mut self, key: &StreamKey, now: Instant, now_ms: i64) {
        if self.streams.contains_key(key) || self.streams.len() < self.cfg.max_stream_states {
            return;
        }
        if let Some(evict_key) = self
            .streams
            .iter()
            .min_by_key(|(_, st)| st.last_activity)
            .map(|(k, _)| k.clone())
        {
            if let Some(mut evicted) = self.streams.remove(&evict_key) {
                self.flush_stream_partial(&evict_key, &mut evicted, now, now_ms);
            }
        }
    }

    fn handle_chunk(
        &mut self,
        key: StreamKey,
        data: &[u8],
        offset: Option<u64>,
        total_bytes: Option<u64>,
        now: Instant,
        now_ms: i64,
    ) {
        self.ensure_stream_capacity(&key, now, now_ms);
        let mut state = self
            .streams
            .remove(&key)
            .unwrap_or_else(|| StreamState::new(now));
        state.last_activity = now;

        // 1. Advance stream byte cursor BEFORE rate limiting so guest/host ring drops
        // are counted exactly once and never conflated with local rate limiting.
        if let Some(total) = total_bytes {
            // Stream-end marker: PR1 sets offset == Some(total), so check total once.
            if total > state.expected_offset {
                let missing = total - state.expected_offset;
                state.clear_partial();
                state.expected_offset = total;
                self.record_gap(
                    PendingGap {
                        timestamp_ms: now_ms,
                        source: source_name(key.main).into(),
                        stream: key.stream.as_str().into(),
                        execution_id: key.execution_id.clone(),
                        gap_reason: "guest_or_host_overflow".into(),
                        dropped_records: None,
                        dropped_bytes: Some(missing),
                    },
                    now,
                );
            }
            if !data.is_empty() {
                self.process_bytes(&key, &mut state, data, now, now_ms);
            }
            self.flush_stream_eof(&key, &mut state, now, now_ms);
            return;
        }

        if let Some(off) = offset {
            if off > state.expected_offset {
                let missing = off - state.expected_offset;
                state.clear_partial();
                self.record_gap(
                    PendingGap {
                        timestamp_ms: now_ms,
                        source: source_name(key.main).into(),
                        stream: key.stream.as_str().into(),
                        execution_id: key.execution_id.clone(),
                        gap_reason: "guest_or_host_overflow".into(),
                        dropped_records: None,
                        dropped_bytes: Some(missing),
                    },
                    now,
                );
            }
            state.expected_offset = off.saturating_add(data.len() as u64);
        } else {
            state.expected_offset = state.expected_offset.saturating_add(data.len() as u64);
        }

        if !data.is_empty() {
            self.process_bytes(&key, &mut state, data, now, now_ms);
        }

        self.streams.insert(key, state);
    }

    fn process_bytes(
        &mut self,
        key: &StreamKey,
        state: &mut StreamState,
        data: &[u8],
        now: Instant,
        now_ms: i64,
    ) {
        // Deduct raw bytes BEFORE UTF-8 decoding or line assembly.
        if !self.limiter.take_bytes(data.len(), key.main, now) {
            state.clear_partial();
            self.record_gap(
                PendingGap {
                    timestamp_ms: now_ms,
                    source: source_name(key.main).into(),
                    stream: key.stream.as_str().into(),
                    execution_id: key.execution_id.clone(),
                    gap_reason: "rate_limited".into(),
                    dropped_records: None,
                    dropped_bytes: Some(data.len() as u64),
                },
                now,
            );
            return;
        }

        let mut buf: Vec<u8>;
        let slice: &[u8] = if state.utf8_len > 0 {
            buf = Vec::with_capacity(state.utf8_len + data.len());
            buf.extend_from_slice(&state.utf8_pending[..state.utf8_len]);
            buf.extend_from_slice(data);
            state.utf8_len = 0;
            &buf
        } else {
            data
        };

        let mut remaining = slice;
        while !remaining.is_empty() {
            match std::str::from_utf8(remaining) {
                Ok(valid) => {
                    self.consume_str(key, state, valid, now, now_ms);
                    break;
                }
                Err(err) => {
                    let valid_up_to = err.valid_up_to();
                    if valid_up_to > 0 {
                        // SAFETY: std::str::from_utf8 verified [..valid_up_to] is valid UTF-8.
                        let valid =
                            unsafe { std::str::from_utf8_unchecked(&remaining[..valid_up_to]) };
                        self.consume_str(key, state, valid, now, now_ms);
                    }
                    remaining = &remaining[valid_up_to..];
                    match err.error_len() {
                        Some(invalid_len) => {
                            self.consume_str(key, state, "\u{FFFD}", now, now_ms);
                            remaining = &remaining[invalid_len..];
                        }
                        None => {
                            let len = remaining.len().min(4);
                            state.utf8_pending[..len].copy_from_slice(&remaining[..len]);
                            state.utf8_len = len;
                            break;
                        }
                    }
                }
            }
        }
    }

    fn consume_str(
        &mut self,
        key: &StreamKey,
        state: &mut StreamState,
        text: &str,
        now: Instant,
        now_ms: i64,
    ) {
        let max_line = self.cfg.max_line_bytes;
        for ch in text.chars() {
            if state.pending_cr {
                state.pending_cr = false;
                if ch == '\n' {
                    self.emit_complete_line(key, state, now, now_ms);
                    continue;
                }
                // Standalone CR followed by new content overwrites the current line (progress bar).
                state.line_buf.clear();
                state.dropping_overlong = false;
                state.emitted_truncated = false;
                state.dirty_since = None;
            }

            if ch == '\r' {
                state.pending_cr = true;
                continue;
            }
            if ch == '\n' {
                self.emit_complete_line(key, state, now, now_ms);
                continue;
            }

            if state.dropping_overlong {
                continue;
            }
            if state.line_buf.len() + ch.len_utf8() > max_line {
                state.dropping_overlong = true;
                if !state.emitted_truncated {
                    let body = std::mem::take(&mut state.line_buf);
                    state.emitted_truncated = true;
                    state.dirty_since = None;
                    self.emit_log_entry(key, body, true, true, now, now_ms);
                }
                continue;
            }
            if state.dirty_since.is_none() {
                state.dirty_since = Some(now);
            }
            state.line_buf.push(ch);
        }
    }

    fn emit_complete_line(
        &mut self,
        key: &StreamKey,
        state: &mut StreamState,
        now: Instant,
        now_ms: i64,
    ) {
        if state.emitted_truncated {
            state.line_buf.clear();
            state.dropping_overlong = false;
            state.emitted_truncated = false;
            state.dirty_since = None;
            return;
        }
        let body = std::mem::take(&mut state.line_buf);
        let truncated = state.dropping_overlong;
        state.dropping_overlong = false;
        state.dirty_since = None;
        self.emit_log_entry(key, body, false, truncated, now, now_ms);
    }

    fn flush_stream_partial(
        &mut self,
        key: &StreamKey,
        state: &mut StreamState,
        now: Instant,
        now_ms: i64,
    ) {
        if state.line_buf.is_empty() {
            state.dirty_since = None;
            return;
        }
        let body = std::mem::take(&mut state.line_buf);
        let truncated = state.dropping_overlong;
        state.dirty_since = None;
        self.emit_log_entry(key, body, true, truncated, now, now_ms);
    }

    fn flush_stream_eof(
        &mut self,
        key: &StreamKey,
        state: &mut StreamState,
        now: Instant,
        now_ms: i64,
    ) {
        if state.utf8_len > 0 {
            state.utf8_len = 0;
            if !state.dropping_overlong
                && state.line_buf.len() + '\u{FFFD}'.len_utf8() <= self.cfg.max_line_bytes
            {
                state.line_buf.push('\u{FFFD}');
            }
        }
        state.pending_cr = false;
        if !state.line_buf.is_empty() {
            let body = std::mem::take(&mut state.line_buf);
            let truncated = state.dropping_overlong;
            state.dropping_overlong = false;
            state.emitted_truncated = false;
            state.dirty_since = None;
            self.emit_log_entry(key, body, false, truncated, now, now_ms);
        } else {
            state.clear_partial();
        }
    }

    fn emit_log_entry(
        &mut self,
        key: &StreamKey,
        body: String,
        is_partial: bool,
        is_truncated: bool,
        now: Instant,
        now_ms: i64,
    ) {
        if !self.limiter.take_record(key.main, now) {
            self.record_gap(
                PendingGap {
                    timestamp_ms: now_ms,
                    source: source_name(key.main).into(),
                    stream: key.stream.as_str().into(),
                    execution_id: key.execution_id.clone(),
                    gap_reason: "rate_limited".into(),
                    dropped_records: Some(1),
                    dropped_bytes: Some(body.len() as u64),
                },
                now,
            );
            return;
        }
        self.flush_pending_gap(now);
        self.push_entry(
            RunnerLogEntry {
                timestamp_ms: now_ms,
                source: source_name(key.main).into(),
                stream: key.stream.as_str().into(),
                execution_id: key.execution_id.clone(),
                body,
                is_partial,
                is_truncated,
                gap_reason: String::new(),
                dropped_records: None,
                dropped_bytes: None,
            },
            now,
        );
    }

    fn record_gap(&mut self, gap: PendingGap, now: Instant) {
        if let Some(existing) = self.pending_gap.as_mut() {
            if existing.matches(&gap) {
                existing.merge(gap);
                return;
            }
        }
        if let Some(prev) = self.pending_gap.replace(gap) {
            self.push_entry(prev.into_entry(), now);
        }
    }

    fn flush_pending_gap(&mut self, now: Instant) {
        if let Some(gap) = self.pending_gap.take() {
            self.push_entry(gap.into_entry(), now);
        }
    }

    fn push_entry(&mut self, entry: RunnerLogEntry, now: Instant) {
        if self.batch_started.is_none() {
            self.batch_started = Some(now);
        }
        self.out_bytes += entry.approx_bytes();
        self.out_entries.push(entry);
    }

    /// Periodic tick: flush stale partial lines (1-2s) and pending gaps.
    pub fn tick(&mut self, now: Instant, now_ms: i64) {
        let partial_limit = self.partial_flush_interval();
        let due_keys: Vec<StreamKey> = self
            .streams
            .iter()
            .filter_map(|(k, st)| {
                let dirty = st.dirty_since?;
                if now.duration_since(dirty) >= partial_limit {
                    Some(k.clone())
                } else {
                    None
                }
            })
            .collect();
        for key in due_keys {
            if let Some(mut state) = self.streams.remove(&key) {
                self.flush_stream_partial(&key, &mut state, now, now_ms);
                self.streams.insert(key, state);
            }
        }
        if let Some(started) = self.batch_started {
            if now.duration_since(started) >= self.batch_flush_interval() {
                self.flush_pending_gap(now);
            }
        } else if self.pending_gap.is_some() {
            self.flush_pending_gap(now);
        }
    }

    /// Flush all remaining stream buffers and pending gaps at end-of-stream.
    pub fn finish(&mut self, now: Instant, now_ms: i64) {
        let mut keys: Vec<StreamKey> = self.streams.keys().cloned().collect();
        keys.sort_by(|a, b| {
            a.execution_id
                .cmp(&b.execution_id)
                .then_with(|| b.main.cmp(&a.main))
                .then_with(|| a.stream.as_str().cmp(b.stream.as_str()))
        });
        for key in keys {
            if let Some(mut state) = self.streams.remove(&key) {
                self.flush_stream_eof(&key, &mut state, now, now_ms);
            }
        }
        self.flush_pending_gap(now);
    }

    pub fn should_flush_batch(&self, now: Instant) -> bool {
        if self.out_entries.is_empty() {
            return false;
        }
        if self.out_entries.len() >= self.cfg.max_batch_records
            || self.out_bytes >= self.cfg.max_batch_bytes
        {
            return true;
        }
        self.batch_started
            .is_some_and(|s| now.duration_since(s) >= self.batch_flush_interval())
    }

    pub fn take_batch(&mut self) -> Option<RunnerLogBatch> {
        if self.out_entries.is_empty() {
            return None;
        }
        self.out_bytes = 0;
        self.batch_started = None;
        Some(RunnerLogBatch {
            entries: std::mem::take(&mut self.out_entries),
        })
    }
}

pub fn now_unix_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn source_name(main: bool) -> &'static str {
    if main { "main" } else { "exec" }
}

fn parse_control_drop_count(msg: &str) -> Option<u64> {
    let rest = msg.split("dropped ").nth(1)?;
    let num = rest.split_whitespace().next()?;
    num.parse::<u64>().ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use boxlite_shared::{ExecOutput, LogExit, Stderr, Stdout};

    fn stdout_ev(exec_id: &str, main: bool, data: &[u8], offset: u64) -> LogEvent {
        LogEvent {
            execution_id: exec_id.into(),
            main,
            event: Some(LogRecord::Output(ExecOutput {
                event: Some(LogOutput::Stdout(Stdout {
                    data: data.to_vec(),
                    offset: Some(offset),
                    total_bytes: None,
                })),
            })),
        }
    }

    fn stdout_eof(exec_id: &str, main: bool, total: u64) -> LogEvent {
        LogEvent {
            execution_id: exec_id.into(),
            main,
            event: Some(LogRecord::Output(ExecOutput {
                event: Some(LogOutput::Stdout(Stdout {
                    data: Vec::new(),
                    offset: Some(total),
                    total_bytes: Some(total),
                })),
            })),
        }
    }

    fn stderr_ev(exec_id: &str, main: bool, data: &[u8], offset: u64) -> LogEvent {
        LogEvent {
            execution_id: exec_id.into(),
            main,
            event: Some(LogRecord::Output(ExecOutput {
                event: Some(LogOutput::Stderr(Stderr {
                    data: data.to_vec(),
                    offset: Some(offset),
                    total_bytes: None,
                })),
            })),
        }
    }

    fn default_cfg() -> RunnerLogConfig {
        RunnerLogConfig {
            main_enabled: true,
            exec_enabled: true,
            ..Default::default()
        }
    }

    #[test]
    fn handles_cross_chunk_utf8_crlf_progress_binary_and_eof() {
        let t0 = Instant::now();
        let mut p = LogProcessor::new(default_cfg(), t0);

        // "你好\r\n" split across chunks in the middle of a 3-byte UTF-8 char.
        let bytes = "你好\r\n".as_bytes();
        p.handle_item(Ok(stdout_ev("m", true, &bytes[..4], 0)), t0, 1000);
        p.handle_item(Ok(stdout_ev("m", true, &bytes[4..], 4)), t0, 1001);

        // Progress bar: "10%\r50%\r100%\n" -> collapses to "100%".
        let prog = b"10%\r50%\r100%\n";
        p.handle_item(Ok(stdout_ev("m", true, prog, bytes.len() as u64)), t0, 1002);

        // Invalid binary bytes + no-newline tail flushed on EOF.
        let off = (bytes.len() + prog.len()) as u64;
        let bin = &[0xffu8, b'o', b'k'];
        p.handle_item(Ok(stdout_ev("m", true, bin, off)), t0, 1003);
        p.handle_item(Ok(stdout_eof("m", true, off + bin.len() as u64)), t0, 1004);

        let batch = p.take_batch().unwrap();
        assert_eq!(batch.entries.len(), 3);
        assert_eq!(batch.entries[0].body, "你好");
        assert!(!batch.entries[0].is_partial);
        assert_eq!(batch.entries[1].body, "100%");
        assert_eq!(batch.entries[2].body, "\u{FFFD}ok");
        assert!(!batch.entries[2].is_partial);
    }

    #[test]
    fn truncates_overlong_line_at_32kib_and_flushes_partial_after_interval() {
        let t0 = Instant::now();
        let mut cfg = default_cfg();
        cfg.max_line_bytes = 16;
        cfg.partial_flush_ms = 1000;
        let mut p = LogProcessor::new(cfg, t0);

        p.handle_item(
            Ok(stdout_ev("m", true, b"0123456789abcdefXYZ\nshort", 0)),
            t0,
            1000,
        );
        // "short" stays buffered until 1s partial flush.
        let b1 = p.take_batch().unwrap();
        assert_eq!(b1.entries.len(), 1);
        assert_eq!(b1.entries[0].body, "0123456789abcdef");
        assert!(b1.entries[0].is_truncated);
        assert!(b1.entries[0].is_partial);

        let t1 = t0 + Duration::from_millis(1200);
        p.tick(t1, 2200);
        let b2 = p.take_batch().unwrap();
        assert_eq!(b2.entries.len(), 1);
        assert_eq!(b2.entries[0].body, "short");
        assert!(b2.entries[0].is_partial);
        assert!(!b2.entries[0].is_truncated);
    }

    #[test]
    fn gap_clears_partial_buffer_and_eof_does_not_double_count_offset() {
        let t0 = Instant::now();
        let mut p = LogProcessor::new(default_cfg(), t0);

        // Emit partial "abc" at offset 0..3, then jump to offset 13 ("def\n") -> 10 missing bytes.
        p.handle_item(Ok(stdout_ev("e1", false, b"abc", 0)), t0, 1000);
        p.handle_item(Ok(stdout_ev("e1", false, b"def\n", 13)), t0, 1001);
        // EOF total_bytes = 27 (another 10 missing bytes after 17).
        p.handle_item(Ok(stdout_eof("e1", false, 27)), t0, 1002);
        p.finish(t0, 1003);

        let batch = p.take_batch().unwrap();
        assert_eq!(batch.entries.len(), 3);
        // Entry 0: gap of 10 bytes ("abc" was cleared, NOT glued to "def").
        assert_eq!(batch.entries[0].gap_reason, "guest_or_host_overflow");
        assert_eq!(batch.entries[0].dropped_bytes, Some(10));
        assert_eq!(batch.entries[0].dropped_records, None);
        // Entry 1: "def" cleanly separated.
        assert_eq!(batch.entries[1].body, "def");
        // Entry 2: EOF gap of 10 bytes (counted once even though offset == total_bytes == 27).
        assert_eq!(batch.entries[2].gap_reason, "guest_or_host_overflow");
        assert_eq!(batch.entries[2].dropped_bytes, Some(10));
    }

    #[test]
    fn rate_limit_protects_main_over_exec_and_shares_stdout_stderr_budget() {
        let t0 = Instant::now();
        let mut cfg = default_cfg();
        cfg.bytes_per_sec = 100.0;
        cfg.bytes_burst = 100.0;
        cfg.main_reserve_ratio = 0.30; // exec rejected once remaining < 30 bytes
        let mut p = LogProcessor::new(cfg, t0);

        // Consume 80 bytes on main stdout -> 20 bytes left.
        let payload = vec![b'a'; 79];
        let mut line = payload.clone();
        line.push(b'\n');
        p.handle_item(Ok(stdout_ev("m", true, &line, 0)), t0, 1000);

        // Exec needs 10 bytes -> 20 < 10 + 30 reserve -> rejected!
        p.handle_item(Ok(stderr_ev("e1", false, b"exec-drop\n", 0)), t0, 1001);

        // Main stderr needs 15 bytes -> 20 >= 15 (no reserve for main) -> accepted!
        p.handle_item(Ok(stderr_ev("m", true, b"main-stderr-ok\n", 0)), t0, 1002);

        // Main stdout needs another 10 bytes -> only 5 left (shared with stderr) -> rejected!
        p.handle_item(Ok(stdout_ev("m", true, b"too-much!!\n", 80)), t0, 1003);

        p.finish(t0, 1004);
        let entries = p.take_batch().unwrap().entries;
        assert!(
            entries
                .iter()
                .any(|e| e.body == "main-stderr-ok" && e.stream == "stderr")
        );
        assert!(!entries.iter().any(|e| e.body == "exec-drop"));
        assert!(entries.iter().any(|e| e.gap_reason == "rate_limited"
            && e.source == "exec"
            && e.dropped_bytes == Some(10)));
        assert!(entries.iter().any(|e| e.gap_reason == "rate_limited"
            && e.source == "main"
            && e.dropped_bytes == Some(11)));
    }

    #[test]
    fn preemptive_skipped_and_control_overflow_do_not_clear_unrelated_partial_lines() {
        let t0 = Instant::now();
        let mut p = LogProcessor::new(default_cfg(), t0);

        p.handle_item(Ok(stdout_ev("m", true, b"hello ", 0)), t0, 1000);
        p.handle_item(
            Err(BoxliteError::Internal(
                "runtime log host queue dropped 3 control frames".into(),
            )),
            t0,
            1001,
        );
        p.handle_item(
            Ok(LogEvent {
                execution_id: String::new(),
                main: false,
                event: Some(LogRecord::Skipped(2)),
            }),
            t0,
            1002,
        );
        p.handle_item(Ok(stdout_ev("m", true, b"world\n", 6)), t0, 1003);
        p.handle_item(
            Ok(LogEvent {
                execution_id: "e1".into(),
                main: false,
                event: Some(LogRecord::Exit(LogExit {
                    exit_code: 1,
                    duration_ms: 10,
                    output_failed: true,
                })),
            }),
            t0,
            1004,
        );
        p.finish(t0, 1005);

        let entries = p.take_batch().unwrap().entries;
        assert_eq!(entries[0].gap_reason, "host_control_overflow");
        assert_eq!(entries[0].dropped_records, Some(3));
        assert_eq!(entries[1].gap_reason, "executions_skipped");
        assert_eq!(entries[1].dropped_records, Some(2));
        assert_eq!(entries[2].body, "hello world");
        assert_eq!(entries[3].gap_reason, "output_failed");
        assert_eq!(entries[3].dropped_records, None);
    }
}
