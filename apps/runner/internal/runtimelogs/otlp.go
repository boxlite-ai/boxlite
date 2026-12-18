// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

package runtimelogs

import (
	"bytes"
	"encoding/json"
	"strconv"
	"sync"

	"github.com/klauspost/compress/zstd"
)

// OTLP resource and log attribute keys shared with apps/otel-collector.
const (
	AttrBoxID          = "box.id"
	AttrLogEpoch       = "box.log.epoch"
	AttrLogSeq         = "box.log.seq"
	AttrLogSource      = "box.log.source"
	AttrLogStream      = "box.log.stream"
	AttrLogExecutionID = "box.log.execution_id"
	AttrLogIsPartial   = "box.log.is_partial"
	AttrLogIsTruncated = "box.log.is_truncated"
	AttrLogGapReason   = "box.log.gap_reason"
	AttrDroppedRecords = "box.log.dropped_records"
	AttrDroppedBytes   = "box.log.dropped_bytes"

	HeaderBoxID    = "X-BoxLite-Box-Id"
	HeaderLogEpoch = "X-BoxLite-Log-Epoch"
)

type otlpAnyValue struct {
	StringValue *string `json:"stringValue,omitempty"`
	IntValue    *string `json:"intValue,omitempty"`
	BoolValue   *bool   `json:"boolValue,omitempty"`
}

type otlpKeyValue struct {
	Key   string       `json:"key"`
	Value otlpAnyValue `json:"value"`
}

type otlpResource struct {
	Attributes []otlpKeyValue `json:"attributes"`
}

type otlpLogRecord struct {
	TimeUnixNano string         `json:"timeUnixNano"`
	Body         otlpAnyValue   `json:"body"`
	Attributes   []otlpKeyValue `json:"attributes"`
}

type otlpScopeLogs struct {
	LogRecords []otlpLogRecord `json:"logRecords"`
}

type otlpResourceLogs struct {
	Resource  otlpResource    `json:"resource"`
	ScopeLogs []otlpScopeLogs `json:"scopeLogs"`
}

type otlpExportLogsRequest struct {
	ResourceLogs []otlpResourceLogs `json:"resourceLogs"`
}

func kvStr(k, v string) otlpKeyValue {
	return otlpKeyValue{Key: k, Value: otlpAnyValue{StringValue: &v}}
}

func kvUint(k string, v uint64) otlpKeyValue {
	s := strconv.FormatUint(v, 10)
	return otlpKeyValue{Key: k, Value: otlpAnyValue{IntValue: &s}}
}

func kvBool(k string, v bool) otlpKeyValue {
	return otlpKeyValue{Key: k, Value: otlpAnyValue{BoolValue: &v}}
}

var zstdPool = sync.Pool{
	New: func() any {
		enc, _ := zstd.NewWriter(nil, zstd.WithEncoderLevel(zstd.SpeedDefault))
		return enc
	},
}

// EncodeOTLPBatch encodes a sequenced per-box batch as zstd-compressed OTLP/HTTP JSON.
func EncodeOTLPBatch(boxID string, epoch uint32, records []SequencedRecord) ([]byte, error) {
	otlpRecs := make([]otlpLogRecord, 0, len(records))
	for i := range records {
		r := &records[i]
		attrs := make([]otlpKeyValue, 0, 10)
		attrs = append(attrs,
			kvUint(AttrLogSeq, r.Seq),
			kvStr(AttrLogSource, r.Entry.Source),
			kvStr(AttrLogStream, r.Entry.Stream),
			kvStr(AttrLogExecutionID, r.Entry.ExecutionID),
			kvBool(AttrLogIsPartial, r.Entry.IsPartial),
			kvBool(AttrLogIsTruncated, r.Entry.IsTruncated),
		)
		if r.Entry.GapReason != "" {
			attrs = append(attrs, kvStr(AttrLogGapReason, r.Entry.GapReason))
			if r.Entry.DroppedRecords != nil {
				attrs = append(attrs, kvUint(AttrDroppedRecords, *r.Entry.DroppedRecords))
			}
			if r.Entry.DroppedBytes != nil {
				attrs = append(attrs, kvUint(AttrDroppedBytes, *r.Entry.DroppedBytes))
			}
		}
		body := r.Entry.Body
		timeNano := strconv.FormatInt(r.Entry.TimestampMS*1_000_000, 10)
		otlpRecs = append(otlpRecs, otlpLogRecord{
			TimeUnixNano: timeNano,
			Body:         otlpAnyValue{StringValue: &body},
			Attributes:   attrs,
		})
	}

	req := otlpExportLogsRequest{
		ResourceLogs: []otlpResourceLogs{
			{
				Resource: otlpResource{
					Attributes: []otlpKeyValue{
						kvStr(AttrBoxID, boxID),
						kvUint(AttrLogEpoch, uint64(epoch)),
					},
				},
				ScopeLogs: []otlpScopeLogs{
					{LogRecords: otlpRecs},
				},
			},
		},
	}

	raw, err := json.Marshal(req)
	if err != nil {
		return nil, err
	}

	enc := zstdPool.Get().(*zstd.Encoder)
	defer zstdPool.Put(enc)
	var out bytes.Buffer
	enc.Reset(&out)
	if _, err := enc.Write(raw); err != nil {
		return nil, err
	}
	if err := enc.Close(); err != nil {
		return nil, err
	}
	return out.Bytes(), nil
}
