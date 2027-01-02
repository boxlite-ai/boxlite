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

const (
	HeaderMarker       = "X-BoxLite-Logs"
	HeaderMarkerValue  = "v1"
	AttrBoxID          = "box.id"
	AttrLogSource      = "box.log.source"
	AttrLogStream      = "box.log.stream"
	AttrLogExecutionID = "box.log.execution_id"
)

// Record is one assembled runtime log line queued for upload.
type Record struct {
	BoxID       string
	TimestampNS int64
	Source      string
	Stream      string
	ExecutionID string
	Body        string
}

func (r Record) approxBytes() int {
	return len(r.BoxID) + len(r.ExecutionID) + len(r.Body) + 64
}

type otlpAnyValue struct {
	StringValue *string `json:"stringValue,omitempty"`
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

var zstdPool = sync.Pool{
	New: func() any {
		enc, _ := zstd.NewWriter(nil, zstd.WithEncoderLevel(zstd.SpeedDefault))
		return enc
	},
}

// EncodeOTLPBatch encodes a multi-box batch as zstd-compressed OTLP/HTTP JSON.
func EncodeOTLPBatch(records []Record) ([]byte, error) {
	byBox := make(map[string][]otlpLogRecord)
	order := make([]string, 0, 8)
	for i := range records {
		r := &records[i]
		if _, ok := byBox[r.BoxID]; !ok {
			order = append(order, r.BoxID)
		}
		body := r.Body
		ts := r.TimestampNS
		if ts < 0 {
			ts = 0
		}
		byBox[r.BoxID] = append(byBox[r.BoxID], otlpLogRecord{
			TimeUnixNano: strconv.FormatInt(ts, 10),
			Body:         otlpAnyValue{StringValue: &body},
			Attributes: []otlpKeyValue{
				kvStr(AttrLogSource, r.Source),
				kvStr(AttrLogStream, r.Stream),
				kvStr(AttrLogExecutionID, r.ExecutionID),
			},
		})
	}

	rls := make([]otlpResourceLogs, 0, len(order))
	for _, boxID := range order {
		rls = append(rls, otlpResourceLogs{
			Resource:  otlpResource{Attributes: []otlpKeyValue{kvStr(AttrBoxID, boxID)}},
			ScopeLogs: []otlpScopeLogs{{LogRecords: byBox[boxID]}},
		})
	}

	raw, err := json.Marshal(otlpExportLogsRequest{ResourceLogs: rls})
	if err != nil {
		return nil, err
	}

	enc := zstdPool.Get().(*zstd.Encoder)
	defer func() {
		enc.Reset(nil)
		zstdPool.Put(enc)
	}()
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
