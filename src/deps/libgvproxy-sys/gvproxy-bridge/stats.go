package main

// Adapted from gvisor-tap-vsock v0.8.7/pkg/virtualnetwork/stats.go (Apache-2.0).
// The tap updates both byte counters atomically on the packet path.

import (
	"encoding/json"
	"reflect"
	"sync/atomic"

	"gvisor.dev/gvisor/pkg/tcpip"
)

func iterateFields(ret map[string]interface{}, valueOf reflect.Value) {
	for i := 0; i < valueOf.NumField(); i++ {
		field := valueOf.Field(i)
		fieldName := valueOf.Type().Field(i).Name
		if field.Kind() == reflect.Struct {
			m := make(map[string]interface{})
			ret[fieldName] = m
			iterateFields(m, field)
			continue
		}
		if counter, ok := field.Interface().(*tcpip.StatCounter); ok {
			ret[fieldName] = counter.Value()
		}
	}
}

func (v *virtualNetwork) statsJSON() string {
	root := make(map[string]interface{})
	iterateFields(root, reflect.ValueOf(v.stack.Stats()))
	root["BytesSent"] = atomic.LoadUint64(&v.link.Sent)
	root["BytesReceived"] = atomic.LoadUint64(&v.link.Received)
	data, _ := json.Marshal(root)
	return string(data)
}
