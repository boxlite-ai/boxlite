//go:build boxlite_dev

package boxlite

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"net"
	"net/http"
	"net/http/httptest"
	"os"
	"strings"
	"sync/atomic"
	"testing"
	"time"
)

const conformanceBox = `{"box_id":"named-1","name":"workspace","status":"running",
	"created_at":"2026-01-01T00:00:00Z","updated_at":"2026-01-01T00:00:00Z",
	"image":"alpine","cpus":1,"memory_mib":256}`

func TestAPIConformanceLookupName(t *testing.T) {
	var requests atomic.Int32
	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		requests.Add(1)
		if r.Method != "GET" || (r.URL.Path != "/v1/boxes/named-1" && r.URL.Path != "/v1/boxes/workspace") {
			t.Errorf("unexpected lookup: %s %s", r.Method, r.URL)
			http.NotFound(w, r)
			return
		}
		w.Header().Set("Content-Type", "application/json")
		fmt.Fprint(w, conformanceBox)
	}))
	defer server.Close()
	rt, err := NewRest(BoxliteRestOptions{URL: server.URL})
	if err != nil {
		t.Fatal(err)
	}
	defer rt.Close()
	ctx, cancel := context.WithTimeout(t.Context(), 5*time.Second)
	defer cancel()
	var names []string
	for _, key := range []string{"named-1", "workspace"} {
		before := requests.Load()
		box, err := rt.Get(ctx, key)
		if err != nil {
			t.Fatal(err)
		}
		defer box.Close()
		names = append(names, box.Name())
		if requests.Load()-before != 1 || box.ID() != "named-1" {
			t.Fatalf("Get(%q) returned ID %q in %d requests", key, box.ID(), requests.Load()-before)
		}
		info, err := box.Info(ctx)
		if err != nil || info == nil || info.Name != "workspace" || box.Name() != info.Name {
			t.Fatalf("Get(%q) name after Info: %q, info=%+v, err=%v", key, box.Name(), info, err)
		}
	}
	switch {
	case names[0] == "workspace" && names[1] == "workspace":
		fmt.Println("CONFORMANCE name.go pass")
	case names[0] == "" && names[1] == "":
		fmt.Println("CONFORMANCE name.go empty")
	default:
		t.Fatalf("unexpected names before Info by ID and name: %q", names)
	}
}

func TestAPIConformanceCapacity(t *testing.T) {
	for _, tc := range []struct {
		key, field string
		option     func(int) BoxOption
		valid      int
	}{
		{"memory.go", "memory_mib", WithMemory, 128},
		{"disk.go", "disk_size_gb", WithDiskSize, 1},
	} {
		t.Run(tc.field, func(t *testing.T) {
			server := newSyncExecServer(t, "{}")
			rt, err := NewRest(BoxliteRestOptions{URL: server.URL})
			if err != nil {
				t.Fatal(err)
			}
			defer rt.Close()
			ctx, cancel := context.WithTimeout(t.Context(), 5*time.Second)
			defer cancel()
			create := func(options ...BoxOption) (map[string]any, error) {
				t.Helper()
				server.queueExecReply(http.StatusCreated, conformanceBox)
				before := len(server.received())
				box, err := rt.Create(ctx, "alpine", options...)
				requests := server.received()[before:]
				if err != nil {
					if len(requests) != 0 {
						t.Fatalf("create failed after dispatch: %v", err)
					}
					return nil, err
				}
				box.Close()
				if len(requests) != 1 || requests[0].method != "POST" || requests[0].path != "/v1/boxes" {
					t.Fatalf("unexpected create requests: %+v", requests)
				}
				var body map[string]any
				if err := json.Unmarshal([]byte(requests[0].body), &body); err != nil {
					t.Fatal(err)
				}
				if body["image"] != "alpine" {
					t.Fatalf("unexpected create body: %v", body)
				}
				return body, nil
			}
			defaults, err := create()
			if _, present := defaults[tc.field]; err != nil || present {
				t.Fatalf("omission: body=%v err=%v", defaults, err)
			}
			valid, err := create(tc.option(tc.valid))
			if err != nil || valid[tc.field] != float64(tc.valid) {
				t.Fatalf("valid boundary: body=%v err=%v", valid, err)
			}
			zero, err := create(tc.option(0))
			value, present := zero[tc.field]
			switch {
			case IsInvalidArgument(err), err == nil && value == float64(0):
				fmt.Println("CONFORMANCE", tc.key, "pass")
			case err == nil && !present:
				fmt.Println("CONFORMANCE", tc.key, "omitted")
			default:
				t.Fatalf("explicit zero: body=%v err=%v", zero, err)
			}
		})
	}
}

// The client sends a ping as soon as its WebSocket pump is running. Only a
// silent interval after that frame counts as missing EOF. An early EOF also
// proves readiness. Both are short masked client frames.
func observeStdinEOF(conn net.Conn) (bool, error) {
	if err := conn.SetReadDeadline(time.Now().Add(5 * time.Second)); err != nil {
		return false, err
	}
	for ready := false; ; ready = true {
		var header [2]byte
		n, err := io.ReadFull(conn, header[:])
		if ready && n == 0 && errors.Is(err, os.ErrDeadlineExceeded) {
			return false, nil
		}
		if err != nil {
			return false, err
		}
		if header[1]&0x80 == 0 || header[1]&0x7f >= 126 {
			return false, fmt.Errorf("expected short masked frame, got %x", header)
		}
		var mask [4]byte
		if _, err := io.ReadFull(conn, mask[:]); err != nil {
			return false, err
		}
		data := make([]byte, header[1]&0x7f)
		if _, err := io.ReadFull(conn, data); err != nil {
			return false, err
		}
		for i := range data {
			data[i] ^= mask[i%4]
		}
		switch {
		case header[0] == 0x81 && string(data) == `{"type":"stdin_eof"}`:
			return true, nil
		case header[0] == 0x89 && !ready:
			if err := writeWSFrame(conn, 0x0a, data); err != nil {
				return false, err
			}
			if err := conn.SetReadDeadline(time.Now().Add(time.Second)); err != nil {
				return false, err
			}
		default:
			return false, fmt.Errorf("unexpected client frame %x: %q", header, data)
		}
	}
}

func TestAPIConformanceStdin(t *testing.T) {
	for _, tc := range []struct{ method, key string }{
		{"Cmd.Exec", "stdin.go-cmd-exec"},
		{"Box.Exec", "stdin.go-exec"},
		{"Cmd.Run", "stdin.go-run"},
	} {
		t.Run(tc.method, func(t *testing.T) {
			server := newSyncExecServer(t, "{}")
			server.queueExecReply(http.StatusCreated, `{"execution_id":"one-shot"}`)
			observed := make(chan bool, 1)
			server.mu.Lock()
			server.wsHandler = func(stream io.ReadWriteCloser) {
				conn := stream.(net.Conn)
				eof, err := observeStdinEOF(conn)
				if err != nil {
					t.Errorf("observing stdin: %v", err)
				}
				// Release the call even when it left stdin open.
				if err := writeWSFrame(conn, 0x02, []byte("\x010\n")); err != nil {
					t.Errorf("sending stdout: %v", err)
				}
				if err := writeWSFrame(stream, 0x01, []byte(`{"type":"exit","exit_code":0}`)); err != nil {
					t.Errorf("sending exit: %v", err)
				}
				observed <- eof
				// A ping may still be in flight when stdin closes immediately.
				if conn.SetReadDeadline(time.Now().Add(time.Second)) == nil {
					_, _ = io.Copy(io.Discard, conn)
				}
			}
			server.mu.Unlock()
			box := server.box(t)
			ctx, cancel := context.WithTimeout(t.Context(), 10*time.Second)
			defer cancel()
			var result *ExecResult
			var err error
			switch tc.method {
			case "Cmd.Exec":
				result, err = box.Command("wc", "-c").Exec(ctx)
			case "Box.Exec":
				result, err = box.Exec(ctx, "wc", "-c")
			case "Cmd.Run":
				var stdout strings.Builder
				cmd := box.Command("wc", "-c")
				cmd.Stdout = &stdout
				err = cmd.Run(ctx)
				result = &ExecResult{ExitCode: cmd.ExitCode(), Stdout: stdout.String()}
			}
			if err != nil || result == nil || result.ExitCode != 0 || result.Stdout != "0\n" {
				t.Fatalf("%s result=%+v err=%v", tc.method, result, err)
			}
			requests := server.received()
			if len(requests) != 1 || requests[0].method != "POST" || requests[0].path != "/v1/boxes/"+syncExecRestBoxID+"/exec" {
				t.Fatalf("unexpected execution requests: %+v", requests)
			}
			select {
			case eof := <-observed:
				if eof {
					fmt.Println("CONFORMANCE", tc.key, "pass")
				} else if tc.method == "Cmd.Exec" {
					t.Fatal("Cmd.Exec control did not close stdin")
				} else {
					fmt.Println("CONFORMANCE", tc.key, "no-eof")
				}
			case <-ctx.Done():
				t.Fatal(ctx.Err())
			}
		})
	}
}
