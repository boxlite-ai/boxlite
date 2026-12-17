// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

package runtimelogs

import (
	"bytes"
	"compress/gzip"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"net/http"
	"strconv"
	"strings"
	"time"

	"github.com/klauspost/compress/zstd"
	"go.uber.org/zap"
)

const (
	DefaultMaxCompressedBodyBytes   = 2 * 1024 * 1024 // 2 MiB
	DefaultMaxDecompressedBodyBytes = 8 * 1024 * 1024 // 8 MiB
	DefaultMaxRecordsPerRequest     = 1024
	DefaultMainTTLHours             = 7 * 24 // 7 days (configurable)
	DefaultExecTTLHours             = 7 * 24 // unified 7 days by default (configurable per source)
	clockSkewPastGrace              = 5 * time.Minute
	clockSkewFutureGrace            = 1 * time.Minute
)

// HandlerConfig configures request limits and TTL calculation for runtime logs ingestion.
type HandlerConfig struct {
	MaxCompressedBodyBytes   int64
	MaxDecompressedBodyBytes int64
	MaxRecordsPerRequest     int
	MainTTLHours             int
	ExecTTLHours             int
	Now                      func() time.Time
}

func (c HandlerConfig) withDefaults() HandlerConfig {
	if c.MaxCompressedBodyBytes <= 0 {
		c.MaxCompressedBodyBytes = DefaultMaxCompressedBodyBytes
	}
	if c.MaxDecompressedBodyBytes <= 0 {
		c.MaxDecompressedBodyBytes = DefaultMaxDecompressedBodyBytes
	}
	if c.MaxRecordsPerRequest <= 0 {
		c.MaxRecordsPerRequest = DefaultMaxRecordsPerRequest
	}
	if c.MainTTLHours <= 0 {
		c.MainTTLHours = DefaultMainTTLHours
	}
	if c.ExecTTLHours <= 0 {
		c.ExecTTLHours = DefaultExecTTLHours
	}
	if c.Now == nil {
		c.Now = time.Now
	}
	return c
}

// IngestHandler serves POST /v1/logs for authenticated Runner runtime-log batches.
type IngestHandler struct {
	cfg       HandlerConfig
	auth      Authorizer
	writer    *ClickHouseWriter
	forwarder *CustomerOTLPForwarder
	logger    *zap.Logger
}

func NewIngestHandler(
	cfg HandlerConfig,
	auth Authorizer,
	writer *ClickHouseWriter,
	forwarder *CustomerOTLPForwarder,
	logger *zap.Logger,
) *IngestHandler {
	if logger == nil {
		logger = zap.NewNop()
	}
	return &IngestHandler{
		cfg:       cfg.withDefaults(),
		auth:      auth,
		writer:    writer,
		forwarder: forwarder,
		logger:    logger,
	}
}

type otlpAnyValue struct {
	StringValue *string `json:"stringValue,omitempty"`
	IntValue    *string `json:"intValue,omitempty"`
	BoolValue   *bool   `json:"boolValue,omitempty"`
}

type otlpKV struct {
	Key   string       `json:"key"`
	Value otlpAnyValue `json:"value"`
}

type otlpLogRecord struct {
	TimeUnixNano string       `json:"timeUnixNano"`
	Body         otlpAnyValue `json:"body"`
	Attributes   []otlpKV     `json:"attributes"`
}

type otlpRequest struct {
	ResourceLogs []struct {
		Resource struct {
			Attributes []otlpKV `json:"attributes"`
		} `json:"resource"`
		ScopeLogs []struct {
			LogRecords []otlpLogRecord `json:"logRecords"`
		} `json:"scopeLogs"`
	} `json:"resourceLogs"`
}

func (h *IngestHandler) ServeHTTP(w http.ResponseWriter, r *http.Request) {
	if r.Method != http.MethodPost {
		http.Error(w, "method not allowed", http.StatusMethodNotAllowed)
		return
	}

	token := extractBearer(r.Header.Get("Authorization"))
	if token == "" {
		http.Error(w, "missing runner bearer token", http.StatusUnauthorized)
		return
	}

	// Enforce compressed body ceiling before reading.
	limitedBody := io.LimitReader(r.Body, h.cfg.MaxCompressedBodyBytes+1)
	rawCompressed, err := io.ReadAll(limitedBody)
	if err != nil {
		http.Error(w, "failed to read request body", http.StatusBadRequest)
		return
	}
	if int64(len(rawCompressed)) > h.cfg.MaxCompressedBodyBytes {
		http.Error(w, "compressed request body exceeds limit", http.StatusRequestEntityTooLarge)
		return
	}

	raw, err := decompressBounded(rawCompressed, r.Header.Get("Content-Encoding"), h.cfg.MaxDecompressedBodyBytes)
	if err != nil {
		if errors.Is(err, errDecompressedTooLarge) {
			http.Error(w, "decompressed body exceeds limit", http.StatusRequestEntityTooLarge)
			return
		}
		http.Error(w, "invalid compressed payload", http.StatusBadRequest)
		return
	}

	var doc otlpRequest
	if err := json.Unmarshal(raw, &doc); err != nil {
		http.Error(w, "invalid OTLP JSON payload", http.StatusBadRequest)
		return
	}
	if len(doc.ResourceLogs) != 1 {
		http.Error(w, "batch must contain exactly one resourceLogs entry per box", http.StatusBadRequest)
		return
	}

	rl := doc.ResourceLogs[0]
	boxID := attrString(rl.Resource.Attributes, "box.id")
	epochU64, hasEpoch := attrUint(rl.Resource.Attributes, "box.log.epoch")
	if boxID == "" || !hasEpoch || epochU64 == 0 || epochU64 > 0xffffffff {
		http.Error(w, "missing or invalid box.id / box.log.epoch", http.StatusBadRequest)
		return
	}
	if hdrBox := r.Header.Get("X-BoxLite-Box-Id"); hdrBox != "" && hdrBox != boxID {
		http.Error(w, "box id header mismatch", http.StatusBadRequest)
		return
	}
	if hdrEpoch := r.Header.Get("X-BoxLite-Log-Epoch"); hdrEpoch != "" {
		if parsed, err := strconv.ParseUint(hdrEpoch, 10, 32); err != nil || parsed != epochU64 {
			http.Error(w, "epoch header mismatch", http.StatusBadRequest)
			return
		}
	}
	epoch := uint32(epochU64)

	authRes, err := h.auth.Authorize(r.Context(), token, boxID, epoch)
	if err != nil {
		var authErr *AuthError
		if errors.As(err, &authErr) {
			http.Error(w, authErr.Message, authErr.StatusCode)
			return
		}
		http.Error(w, "authorization unavailable", http.StatusServiceUnavailable)
		return
	}

	totalRecords := 0
	for _, sl := range rl.ScopeLogs {
		totalRecords += len(sl.LogRecords)
	}
	if totalRecords == 0 {
		w.WriteHeader(http.StatusOK)
		return
	}
	if totalRecords > h.cfg.MaxRecordsPerRequest {
		http.Error(w, "record count exceeds batch limit", http.StatusRequestEntityTooLarge)
		return
	}

	nowUTC := h.cfg.Now().UTC()
	rows := make([]BoxLogRow, 0, totalRecords)
	var firstSeq, lastSeq uint64
	approxBytes := 0

	for _, sl := range rl.ScopeLogs {
		for _, rec := range sl.LogRecords {
			seq, hasSeq := attrUint(rec.Attributes, "box.log.seq")
			if !hasSeq || seq == 0 {
				http.Error(w, "missing or invalid box.log.seq", http.StatusBadRequest)
				return
			}
			source := attrString(rec.Attributes, "box.log.source")
			stream := attrString(rec.Attributes, "box.log.stream")
			execID := attrString(rec.Attributes, "box.log.execution_id")
			isPartial := attrBool(rec.Attributes, "box.log.is_partial")
			isTruncated := attrBool(rec.Attributes, "box.log.is_truncated")
			gapReason := attrString(rec.Attributes, "box.log.gap_reason")
			droppedRecs := attrOptionalUint(rec.Attributes, "box.log.dropped_records")
			droppedBytes := attrOptionalUint(rec.Attributes, "box.log.dropped_bytes")

			// Enforce authoritative source allowlist on every record.
			if err := validateSource(source, gapReason, authRes); err != nil {
				http.Error(w, err.Error(), http.StatusForbidden)
				return
			}

			ts := parseAndClampTimestamp(rec.TimeUnixNano, nowUTC)
			ttlHours := h.cfg.MainTTLHours
			if source == "exec" {
				ttlHours = h.cfg.ExecTTLHours
			}
			expiresAt := ts.Add(time.Duration(ttlHours) * time.Hour)

			body := ""
			if rec.Body.StringValue != nil {
				body = *rec.Body.StringValue
			}
			if len(rows) == 0 {
				firstSeq = seq
			}
			lastSeq = seq
			approxBytes += len(body) + len(execID) + 96

			rows = append(rows, BoxLogRow{
				OrganizationID: authRes.OrganizationID,
				BoxID:          authRes.BoxID,
				Epoch:          epoch,
				Seq:            seq,
				Timestamp:      ts.Format("2006-01-02 15:04:05.000"),
				ExpiresAt:      expiresAt.Format("2006-01-02 15:04:05"),
				Source:         source,
				Stream:         stream,
				ExecutionID:    execID,
				IsPartial:      isPartial,
				IsTruncated:    isTruncated,
				GapReason:      gapReason,
				DroppedRecords: droppedRecs,
				DroppedBytes:   droppedBytes,
				Body:           body,
			})
		}
	}

	dedupKey := fmt.Sprintf("%s:%d:%d:%d", authRes.BoxID, epoch, firstSeq, lastSeq)
	if err := h.writer.Write(r.Context(), dedupKey, rows, approxBytes); err != nil {
		if errors.Is(err, ErrReplicaRateLimited) {
			w.Header().Set("Retry-After", "1")
			http.Error(w, "rate limit exceeded", http.StatusTooManyRequests)
			return
		}
		h.logger.Warn("clickhouse write failed for runtime logs batch",
			zap.String("organization_id", authRes.OrganizationID),
			zap.String("box_id", authRes.BoxID),
			zap.Uint32("epoch", epoch),
			zap.Int("rows", len(rows)),
			zap.Error(err))
		http.Error(w, "storage temporarily unavailable", http.StatusServiceUnavailable)
		return
	}

	// Non-blocking customer OTLP forwarding after ClickHouse confirmation.
	if h.forwarder != nil {
		h.forwarder.Enqueue(authRes, rows)
	}

	w.WriteHeader(http.StatusOK)
}

func validateSource(source, gapReason string, auth *AuthResult) error {
	switch source {
	case "main":
		if !auth.MainLogsEnabled {
			return fmt.Errorf("main logs are not authorized for this organization")
		}
		return nil
	case "exec":
		if !auth.ExecLogsEnabled {
			return fmt.Errorf("exec logs are not authorized for this organization")
		}
		return nil
	case "":
		// Box-level gap records have empty source.
		if gapReason != "" {
			return nil
		}
		return fmt.Errorf("missing log source")
	default:
		return fmt.Errorf("unsupported log source")
	}
}

func parseAndClampTimestamp(unixNanoStr string, nowUTC time.Time) time.Time {
	ns, err := strconv.ParseInt(unixNanoStr, 10, 64)
	if err != nil || ns <= 0 {
		return nowUTC
	}
	ts := time.Unix(0, ns).UTC()
	if ts.Before(nowUTC.Add(-clockSkewPastGrace)) {
		return nowUTC.Add(-clockSkewPastGrace)
	}
	if ts.After(nowUTC.Add(clockSkewFutureGrace)) {
		return nowUTC.Add(clockSkewFutureGrace)
	}
	return ts
}

var errDecompressedTooLarge = errors.New("decompressed payload exceeds limit")

func decompressBounded(raw []byte, encoding string, maxBytes int64) ([]byte, error) {
	enc := strings.ToLower(strings.TrimSpace(encoding))
	switch enc {
	case "", "identity":
		if int64(len(raw)) > maxBytes {
			return nil, errDecompressedTooLarge
		}
		return raw, nil
	case "zstd":
		dec, err := zstd.NewReader(bytes.NewReader(raw))
		if err != nil {
			return nil, err
		}
		defer dec.Close()
		out, err := io.ReadAll(io.LimitReader(dec, maxBytes+1))
		if err != nil {
			return nil, err
		}
		if int64(len(out)) > maxBytes {
			return nil, errDecompressedTooLarge
		}
		return out, nil
	case "gzip":
		gr, err := gzip.NewReader(bytes.NewReader(raw))
		if err != nil {
			return nil, err
		}
		defer gr.Close()
		out, err := io.ReadAll(io.LimitReader(gr, maxBytes+1))
		if err != nil {
			return nil, err
		}
		if int64(len(out)) > maxBytes {
			return nil, errDecompressedTooLarge
		}
		return out, nil
	default:
		return nil, fmt.Errorf("unsupported content-encoding: %s", enc)
	}
}

func extractBearer(hdr string) string {
	const prefix = "Bearer "
	if len(hdr) <= len(prefix) || !strings.EqualFold(hdr[:len(prefix)], prefix) {
		return ""
	}
	return strings.TrimSpace(hdr[len(prefix):])
}

func attrString(attrs []otlpKV, key string) string {
	for _, kv := range attrs {
		if kv.Key == key && kv.Value.StringValue != nil {
			return *kv.Value.StringValue
		}
	}
	return ""
}

func attrUint(attrs []otlpKV, key string) (uint64, bool) {
	for _, kv := range attrs {
		if kv.Key == key && kv.Value.IntValue != nil {
			v, err := strconv.ParseUint(*kv.Value.IntValue, 10, 64)
			if err == nil {
				return v, true
			}
		}
	}
	return 0, false
}

func attrOptionalUint(attrs []otlpKV, key string) *uint64 {
	v, ok := attrUint(attrs, key)
	if !ok {
		return nil
	}
	return &v
}

func attrBool(attrs []otlpKV, key string) bool {
	for _, kv := range attrs {
		if kv.Key == key && kv.Value.BoolValue != nil {
			return *kv.Value.BoolValue
		}
	}
	return false
}
