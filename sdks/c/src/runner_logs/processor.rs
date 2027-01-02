//! Host-side per-box runtime log processor for the Runner private CGO bridge.
//!
//! Enforces a single per-box byte token bucket before line assembly, splits
//! lines on `\n` with UTF-8 preservation and 32 KiB truncation, and batches
//! entries to keep CGO handoff low-frequency.

use std::collections::{HashMap, VecDeque};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use boxlite::BoxliteResult;
use boxlite::litebox::logs::{LogEvent, LogOutput, LogRecord};
use serde::{Deserialize, Serialize};

pub(crate) const DEFAULT_BYTES_PER_SEC: f64 = 128.0 * 1024.0;
pub(crate) const DEFAULT_BYTES_BURST: f64 = 512.0 * 1024.0;
pub(crate) const DEFAULT_MAX_LINE_BYTES: usize = 32 * 1024;
pub(crate) const DEFAULT_BATCH_FLUSH_MS: u64 = 200;
const MAX_BATCH_RECORDS: usize = 128;
const MAX_BATCH_BYTES: usize = 64 * 1024;
const MAX_STREAM_STATES: usize = 128;
const TRUNCATED_SUFFIX: &str = "...[truncated]";
const RATE_LIMITED_NOTICE: &str = "[boxlite] logs rate-limited, some output dropped";

/// Runner-supplied configuration for one Box run.
#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct RunnerLogConfig {
    pub enabled: bool,
    pub bytes_per_sec: f64,
    pub bytes_burst: f64,
    pub max_line_bytes: usize,
    pub batch_flush_ms: u64,
}

impl Default for RunnerLogConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            bytes_per_sec: DEFAULT_BYTES_PER_SEC,
            bytes_burst: DEFAULT_BYTES_BURST,
            max_line_bytes: DEFAULT_MAX_LINE_BYTES,
            batch_flush_ms: DEFAULT_BATCH_FLUSH_MS,
        }
    }
}

impl RunnerLogConfig {
    pub fn normalized(mut self) -> Self {
        if !self.bytes_per_sec.is_finite() || self.bytes_per_sec <= 0.0 {
            self.bytes_per_sec = DEFAULT_BYTES_PER_SEC;
        }
        if !self.bytes_burst.is_finite() || self.bytes_burst < 1.0 {
            self.bytes_burst = DEFAULT_BYTES_BURST;
        }
        if self.max_line_bytes == 0 || self.max_line_bytes > DEFAULT_MAX_LINE_BYTES {
            self.max_line_bytes = DEFAULT_MAX_LINE_BYTES;
        }
        if self.batch_flush_ms == 0 {
            self.batch_flush_ms = DEFAULT_BATCH_FLUSH_MS;
        }
        self
    }
}

/// One assembled log line handed across the private CGO bridge.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RunnerLogEntry {
    pub timestamp_ns: i64,
    pub source: String,
    pub stream: String,
    pub execution_id: String,
    pub body: String,
}

impl RunnerLogEntry {
    pub fn approx_bytes(&self) -> usize {
        self.body.len() + self.execution_id.len() + 64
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

#[derive(Debug)]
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

    fn take(&mut self, cost: f64, now: Instant) -> bool {
        if now > self.last_refill {
            let elapsed = now.duration_since(self.last_refill).as_secs_f64();
            self.tokens = (self.tokens + elapsed * self.rate).min(self.burst);
            self.last_refill = now;
        }
        if self.tokens >= cost {
            self.tokens -= cost;
            true
        } else {
            false
        }
    }
}

#[derive(Debug)]
struct StreamState {
    utf8_pending: [u8; 4],
    utf8_len: usize,
    line_buf: String,
    dropping_overlong: bool,
    rate_limited: bool,
    next_offset: Option<u64>,
    last_activity: Instant,
}

impl StreamState {
    fn new(now: Instant) -> Self {
        Self {
            utf8_pending: [0; 4],
            utf8_len: 0,
            line_buf: String::new(),
            dropping_overlong: false,
            rate_limited: false,
            next_offset: None,
            last_activity: now,
        }
    }

    fn clear_partial(&mut self) {
        self.utf8_len = 0;
        self.line_buf.clear();
        self.dropping_overlong = false;
    }
}

#[derive(Debug)]
pub struct LogProcessor {
    cfg: RunnerLogConfig,
    limiter: TokenBucket,
    streams: HashMap<StreamKey, StreamState>,
    out_entries: VecDeque<RunnerLogEntry>,
    out_bytes: usize,
    batch_started: Option<Instant>,
    last_timestamp_ns: i64,
}

impl LogProcessor {
    pub fn new(cfg: RunnerLogConfig, now: Instant) -> Self {
        let cfg = cfg.normalized();
        let limiter = TokenBucket::new(cfg.bytes_per_sec, cfg.bytes_burst, now);
        Self {
            cfg,
            limiter,
            streams: HashMap::new(),
            out_entries: VecDeque::new(),
            out_bytes: 0,
            batch_started: None,
            last_timestamp_ns: 0,
        }
    }

    pub fn batch_flush_interval(&self) -> Duration {
        Duration::from_millis(self.cfg.batch_flush_ms)
    }

    /// Process one item yielded by `RuntimeLogs::recv()`.
    pub fn handle_item(&mut self, item: BoxliteResult<LogEvent>, now: Instant, now_ns: i64) {
        let event = match item {
            Ok(event) => event,
            Err(err) => {
                tracing::warn!(error = %err, "runtime logs recv returned error; dropping item");
                return;
            }
        };
        match event.event {
            Some(LogRecord::Output(output)) => match output.event {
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
                    now_ns,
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
                    now_ns,
                ),
                None => {}
            },
            Some(LogRecord::Exit(_)) => {
                for stream in [StreamKind::Stdout, StreamKind::Stderr] {
                    let key = StreamKey {
                        execution_id: event.execution_id.clone(),
                        main: event.main,
                        stream,
                    };
                    if let Some(mut state) = self.streams.remove(&key) {
                        self.flush_eof(&key, &mut state, now, now_ns);
                    }
                }
            }
            Some(LogRecord::Skipped(_)) | Some(LogRecord::Drained(_)) | None => {}
        }
    }

    fn handle_chunk(
        &mut self,
        key: StreamKey,
        data: &[u8],
        offset: Option<u64>,
        total_bytes: Option<u64>,
        now: Instant,
        now_ns: i64,
    ) {
        let eof = total_bytes.is_some();
        if eof && data.is_empty() && !self.streams.contains_key(&key) {
            return;
        }
        if !self.streams.contains_key(&key)
            && self.streams.len() >= MAX_STREAM_STATES
            && let Some(evict_key) = self
                .streams
                .iter()
                .min_by_key(|(_, st)| st.last_activity)
                .map(|(k, _)| k.clone())
            && let Some(mut evicted) = self.streams.remove(&evict_key)
        {
            self.flush_eof(&evict_key, &mut evicted, now, now_ns);
        }
        let mut state = self
            .streams
            .remove(&key)
            .unwrap_or_else(|| StreamState::new(now));
        state.last_activity = now;

        if !data.is_empty() {
            if let Some(off) = offset {
                if let Some(expected) = state.next_offset
                    && off > expected
                {
                    state.clear_partial();
                }
                state.next_offset = Some(off.saturating_add(data.len() as u64));
            } else if let Some(expected) = state.next_offset {
                state.next_offset = Some(expected.saturating_add(data.len() as u64));
            }
            if !self.limiter.take(data.len() as f64, now) {
                state.clear_partial();
                state.rate_limited = true;
            } else {
                if state.rate_limited {
                    state.rate_limited = false;
                    self.push_line(&key, RATE_LIMITED_NOTICE.into(), now, now_ns);
                }
                self.consume_bytes(&key, &mut state, data, now, now_ns);
            }
        } else if let (Some(expected), Some(final_pos)) =
            (state.next_offset, total_bytes.or(offset))
            && final_pos > expected
        {
            state.clear_partial();
        }

        if eof {
            self.flush_eof(&key, &mut state, now, now_ns);
        } else {
            self.streams.insert(key, state);
        }
    }

    fn consume_bytes(
        &mut self,
        key: &StreamKey,
        state: &mut StreamState,
        data: &[u8],
        now: Instant,
        now_ns: i64,
    ) {
        let mut combined: Vec<u8>;
        let mut remaining: &[u8] = if state.utf8_len > 0 {
            combined = Vec::with_capacity(state.utf8_len + data.len());
            combined.extend_from_slice(&state.utf8_pending[..state.utf8_len]);
            combined.extend_from_slice(data);
            state.utf8_len = 0;
            &combined
        } else {
            data
        };

        while !remaining.is_empty() {
            match std::str::from_utf8(remaining) {
                Ok(valid) => {
                    self.consume_str(key, state, valid, now, now_ns);
                    break;
                }
                Err(err) => {
                    let valid_up_to = err.valid_up_to();
                    if valid_up_to > 0 {
                        // SAFETY: from_utf8 verified [..valid_up_to] is valid UTF-8.
                        let valid =
                            unsafe { std::str::from_utf8_unchecked(&remaining[..valid_up_to]) };
                        self.consume_str(key, state, valid, now, now_ns);
                    }
                    remaining = &remaining[valid_up_to..];
                    match err.error_len() {
                        Some(invalid_len) => {
                            self.consume_str(key, state, "\u{FFFD}", now, now_ns);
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
        now_ns: i64,
    ) {
        let max_line = self.cfg.max_line_bytes;
        for ch in text.chars() {
            if ch == '\n' {
                if state.line_buf.ends_with('\r') {
                    state.line_buf.pop();
                }
                let mut body = std::mem::take(&mut state.line_buf);
                if state.dropping_overlong {
                    body.push_str(TRUNCATED_SUFFIX);
                    state.dropping_overlong = false;
                }
                self.push_line(key, body, now, now_ns);
                continue;
            }
            if state.dropping_overlong {
                continue;
            }
            if state.line_buf.len() + ch.len_utf8() > max_line {
                state.dropping_overlong = true;
                continue;
            }
            state.line_buf.push(ch);
        }
    }

    fn flush_eof(&mut self, key: &StreamKey, state: &mut StreamState, now: Instant, now_ns: i64) {
        if state.rate_limited {
            state.rate_limited = false;
            self.push_line(key, RATE_LIMITED_NOTICE.into(), now, now_ns);
        }
        if state.utf8_len > 0 {
            state.utf8_len = 0;
            if !state.dropping_overlong
                && state.line_buf.len() + '\u{FFFD}'.len_utf8() <= self.cfg.max_line_bytes
            {
                state.line_buf.push('\u{FFFD}');
            }
        }
        if !state.line_buf.is_empty() || state.dropping_overlong {
            if state.line_buf.ends_with('\r') {
                state.line_buf.pop();
            }
            let mut body = std::mem::take(&mut state.line_buf);
            if state.dropping_overlong {
                body.push_str(TRUNCATED_SUFFIX);
                state.dropping_overlong = false;
            }
            self.push_line(key, body, now, now_ns);
        }
    }

    fn push_line(&mut self, key: &StreamKey, body: String, now: Instant, now_ns: i64) {
        let timestamp_ns = now_ns.max(self.last_timestamp_ns.saturating_add(1));
        self.last_timestamp_ns = timestamp_ns;
        let entry = RunnerLogEntry {
            timestamp_ns,
            source: if key.main { "main" } else { "exec" }.into(),
            stream: key.stream.as_str().into(),
            execution_id: key.execution_id.clone(),
            body,
        };
        if self.batch_started.is_none() {
            self.batch_started = Some(now);
        }
        self.out_bytes += entry.approx_bytes();
        self.out_entries.push_back(entry);
    }

    /// Flush all remaining stream buffers at end-of-stream.
    pub fn finish(&mut self, now: Instant, now_ns: i64) {
        let keys: Vec<StreamKey> = self.streams.keys().cloned().collect();
        for key in keys {
            if let Some(mut state) = self.streams.remove(&key) {
                self.flush_eof(&key, &mut state, now, now_ns);
            }
        }
    }

    pub fn should_flush_batch(&self, now: Instant) -> bool {
        if self.out_entries.is_empty() {
            return false;
        }
        if self.out_entries.len() >= MAX_BATCH_RECORDS || self.out_bytes >= MAX_BATCH_BYTES {
            return true;
        }
        self.batch_started
            .is_some_and(|s| now.duration_since(s) >= self.batch_flush_interval())
    }

    pub fn take_batch(&mut self) -> Option<RunnerLogBatch> {
        if self.out_entries.is_empty() {
            return None;
        }
        let mut entries = Vec::with_capacity(self.out_entries.len().min(MAX_BATCH_RECORDS));
        let mut taken_bytes = 0usize;
        while let Some(front) = self.out_entries.front() {
            let cost = front.approx_bytes();
            if !entries.is_empty()
                && (entries.len() >= MAX_BATCH_RECORDS || taken_bytes + cost > MAX_BATCH_BYTES)
            {
                break;
            }
            if let Some(entry) = self.out_entries.pop_front() {
                taken_bytes += cost;
                entries.push(entry);
            }
        }
        self.out_bytes = self.out_bytes.saturating_sub(taken_bytes);
        if self.out_entries.is_empty() {
            self.out_bytes = 0;
            self.batch_started = None;
        }
        Some(RunnerLogBatch { entries })
    }
}

pub fn now_unix_ns() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos().min(i64::MAX as u128) as i64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use boxlite_shared::{ExecOutput, Stdout};

    fn stdout_ev_at(
        exec_id: &str,
        main: bool,
        data: &[u8],
        offset: Option<u64>,
        eof: bool,
    ) -> LogEvent {
        LogEvent {
            execution_id: exec_id.into(),
            main,
            event: Some(LogRecord::Output(ExecOutput {
                event: Some(LogOutput::Stdout(Stdout {
                    data: data.to_vec(),
                    offset,
                    total_bytes: eof.then_some(data.len() as u64),
                })),
            })),
        }
    }

    fn stdout_ev(exec_id: &str, main: bool, data: &[u8], eof: bool) -> LogEvent {
        stdout_ev_at(exec_id, main, data, Some(0), eof)
    }

    #[test]
    fn splits_lines_preserves_utf8_and_flushes_eof() {
        let t0 = Instant::now();
        let mut p = LogProcessor::new(
            RunnerLogConfig {
                enabled: true,
                ..Default::default()
            },
            t0,
        );

        let bytes = "你好\r\n".as_bytes();
        p.handle_item(Ok(stdout_ev("m", true, &bytes[..4], false)), t0, 1000);
        p.handle_item(Ok(stdout_ev("m", true, &bytes[4..], false)), t0, 1001);
        p.handle_item(
            Ok(stdout_ev("m", true, &[0xff, b'o', b'k'], true)),
            t0,
            1002,
        );

        let batch = p.take_batch().unwrap();
        assert_eq!(batch.entries.len(), 2);
        assert_eq!(batch.entries[0].body, "你好");
        assert_eq!(batch.entries[1].body, "\u{FFFD}ok");
    }

    #[test]
    fn truncates_overlong_lines_with_suffix() {
        let t0 = Instant::now();
        let mut p = LogProcessor::new(
            RunnerLogConfig {
                enabled: true,
                max_line_bytes: 8,
                ..Default::default()
            },
            t0,
        );

        p.handle_item(
            Ok(stdout_ev("m", true, b"0123456789abcdef\nok\n", false)),
            t0,
            1000,
        );
        let batch = p.take_batch().unwrap();
        assert_eq!(batch.entries.len(), 2);
        assert_eq!(batch.entries[0].body, "01234567...[truncated]");
        assert_eq!(batch.entries[1].body, "ok");
    }

    #[test]
    fn enforces_byte_rate_limit_and_emits_plain_notice() {
        let t0 = Instant::now();
        let mut p = LogProcessor::new(
            RunnerLogConfig {
                enabled: true,
                bytes_per_sec: 10.0,
                bytes_burst: 10.0,
                ..Default::default()
            },
            t0,
        );

        p.handle_item(Ok(stdout_ev("m", true, b"hello\n", false)), t0, 1000);
        p.handle_item(
            Ok(stdout_ev("m", true, b"dropped-flood\n", false)),
            t0,
            1001,
        );
        let t1 = t0 + Duration::from_secs(2);
        p.handle_item(Ok(stdout_ev("m", true, b"recovered\n", false)), t1, 3000);

        let entries = p.take_batch().unwrap().entries;
        assert_eq!(entries.len(), 3);
        assert_eq!(entries[0].body, "hello");
        assert_eq!(entries[1].body, RATE_LIMITED_NOTICE);
        assert_eq!(entries[1].source, "main");
        assert_eq!(entries[1].stream, "stdout");
        assert_eq!(entries[2].body, "recovered");
    }

    #[test]
    fn take_batch_caps_newline_dense_bursts_to_max_batch_records() {
        let t0 = Instant::now();
        let mut p = LogProcessor::new(
            RunnerLogConfig {
                enabled: true,
                ..Default::default()
            },
            t0,
        );
        let payload = vec![b'\n'; MAX_BATCH_RECORDS * 2 + 5];
        p.handle_item(Ok(stdout_ev("m", true, &payload, false)), t0, 1000);

        let b1 = p.take_batch().unwrap();
        let b2 = p.take_batch().unwrap();
        let b3 = p.take_batch().unwrap();
        assert_eq!(b1.entries.len(), MAX_BATCH_RECORDS);
        assert_eq!(b2.entries.len(), MAX_BATCH_RECORDS);
        assert_eq!(b3.entries.len(), 5);
        assert!(p.take_batch().is_none());
    }

    #[test]
    fn offset_gap_discards_incomplete_line_instead_of_splicing_fragments() {
        let t0 = Instant::now();
        let mut p = LogProcessor::new(
            RunnerLogConfig {
                enabled: true,
                ..Default::default()
            },
            t0,
        );
        // Offset 0..5 retains partial "auth=".
        p.handle_item(
            Ok(stdout_ev_at("m", true, b"auth=", Some(0), false)),
            t0,
            1000,
        );
        // Host queue drops bytes 5..22 ("denied\nunrelated="); next frame starts at 22.
        p.handle_item(
            Ok(stdout_ev_at("m", true, b"ok\n", Some(22), false)),
            t0,
            1001,
        );

        let batch = p.take_batch().unwrap();
        assert_eq!(batch.entries.len(), 1);
        assert_eq!(batch.entries[0].body, "ok");
    }

    #[test]
    fn max_line_bytes_is_clamped_to_collector_limit() {
        let t0 = Instant::now();
        let mut p = LogProcessor::new(
            RunnerLogConfig {
                enabled: true,
                max_line_bytes: 65_536,
                ..Default::default()
            },
            t0,
        );
        let mut payload = vec![b'a'; 40_000];
        payload.push(b'\n');
        p.handle_item(
            Ok(stdout_ev_at("m", true, &payload, Some(0), false)),
            t0,
            1000,
        );

        let batch = p.take_batch().unwrap();
        assert_eq!(batch.entries.len(), 1);
        assert_eq!(
            batch.entries[0].body.len(),
            DEFAULT_MAX_LINE_BYTES + TRUNCATED_SUFFIX.len()
        );
        assert!(batch.entries[0].body.ends_with(TRUNCATED_SUFFIX));
    }

    #[test]
    fn unknown_empty_eof_does_not_evict_active_stream_at_capacity() {
        let t0 = Instant::now();
        let mut p = LogProcessor::new(
            RunnerLogConfig {
                enabled: true,
                ..Default::default()
            },
            t0,
        );
        for i in 0..MAX_STREAM_STATES {
            let ts = t0 + Duration::from_millis(i as u64);
            p.handle_item(
                Ok(stdout_ev_at(
                    &format!("e-{i}"),
                    false,
                    b"prefix",
                    Some(0),
                    false,
                )),
                ts,
                1000 + i as i64,
            );
        }
        // Empty EOF for a previously unseen execution must not evict e-0.
        let t_eof = t0 + Duration::from_millis(500);
        p.handle_item(
            Ok(stdout_ev_at("unseen", false, b"", None, true)),
            t_eof,
            1500,
        );
        assert!(
            p.take_batch().is_none(),
            "no active stream should be flushed"
        );

        p.handle_item(
            Ok(stdout_ev_at("e-0", false, b"-suffix\n", Some(6), false)),
            t_eof + Duration::from_millis(1),
            1501,
        );
        let batch = p.take_batch().unwrap();
        assert_eq!(batch.entries.len(), 1);
        assert_eq!(batch.entries[0].body, "prefix-suffix");
    }

    #[test]
    fn assigns_strictly_monotonic_nanosecond_timestamps_and_clears_partial_on_empty_eof_gap() {
        let t0 = Instant::now();
        let mut p = LogProcessor::new(
            RunnerLogConfig {
                enabled: true,
                ..Default::default()
            },
            t0,
        );
        p.handle_item(
            Ok(stdout_ev("m", true, b"line-1\nline-2\nline-3\n", false)),
            t0,
            1_700_000_000_123_000_000,
        );
        let entries = p.take_batch().unwrap().entries;
        assert_eq!(entries.len(), 3);
        assert_eq!(entries[0].timestamp_ns, 1_700_000_000_123_000_000);
        assert_eq!(entries[1].timestamp_ns, 1_700_000_000_123_000_001);
        assert_eq!(entries[2].timestamp_ns, 1_700_000_000_123_000_002);

        // Partial line followed by an empty EOF frame whose total_bytes reveals dropped tail bytes.
        p.handle_item(
            Ok(stdout_ev_at("e", false, b"auth=", Some(0), false)),
            t0,
            1_700_000_000_124_000_000,
        );
        p.handle_item(
            Ok(LogEvent {
                execution_id: "e".into(),
                main: false,
                event: Some(LogRecord::Output(ExecOutput {
                    event: Some(LogOutput::Stdout(Stdout {
                        data: Vec::new(),
                        offset: None,
                        total_bytes: Some(12),
                    })),
                })),
            }),
            t0,
            1_700_000_000_124_000_000,
        );
        assert!(
            p.take_batch().is_none(),
            "truncated partial line before EOF gap must not be emitted"
        );
    }
}
