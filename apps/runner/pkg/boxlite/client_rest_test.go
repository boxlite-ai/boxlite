//go:build boxlite_dev

// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

package boxlite

import (
	"archive/tar"
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"net/http"
	"os"
	"os/user"
	"path/filepath"
	"slices"
	"strings"
	"sync"
	"sync/atomic"
	"testing"
	"time"

	sdk "github.com/boxlite-ai/boxlite/sdks/go"
	"github.com/boxlite-ai/runner/pkg/api/dto"
	"github.com/boxlite-ai/runner/pkg/models/enums"
	"github.com/containerd/errdefs"
	"github.com/gorilla/websocket"
	"go.opentelemetry.io/otel/propagation"
)

func writeClientBox(w http.ResponseWriter, state string) {
	fmt.Fprintf(w, `{"box_id":"native","name":"public","status":%q,"created_at":"2026-07-14T00:00:00Z","updated_at":"2026-07-14T00:00:00Z","image":"alpine","cpus":1,"memory_mib":256}`, state)
}

func runningClientMux(t *testing.T) *http.ServeMux {
	t.Helper()
	mux := http.NewServeMux()
	for _, id := range []string{"public", "native"} {
		mux.HandleFunc("GET /v1/boxes/"+id, func(w http.ResponseWriter, r *http.Request) {
			writeClientBox(w, "running")
		})
	}
	mux.HandleFunc("/", func(w http.ResponseWriter, r *http.Request) {
		t.Errorf("unexpected request: %s %s", r.Method, r.URL)
		http.NotFound(w, r)
	})
	return mux
}

func TestRunnerClientMissingBox(t *testing.T) {
	c := checkpointRESTClient(t, func(w http.ResponseWriter, r *http.Request) {
		if r.Method != http.MethodGet || r.URL.Path != "/v1/boxes/missing" {
			t.Errorf("unexpected request: %s %s", r.Method, r.URL)
		}
		http.NotFound(w, r)
	})
	ctx := t.Context()
	info, err := c.GetBoxInfo(ctx, "missing")
	if err != nil || info.BoxState != enums.BoxStateUnknown || info.ExitCode != nil {
		t.Fatalf("missing box info = %+v, %v", info, err)
	}
	if result, err := c.Exec(ctx, "missing", "ls"); result != nil || !sdk.IsNotFound(err) {
		t.Errorf("Exec = %+v, %v", result, err)
	}
	if execution, err := c.StartExecution(ctx, "missing", "ls", nil, io.Discard, io.Discard, false); execution != nil || !sdk.IsNotFound(err) {
		t.Errorf("StartExecution = %v, %v", execution, err)
	}
	if metrics, err := c.BoxMetrics(ctx, "missing"); metrics != nil || !sdk.IsNotFound(err) {
		t.Errorf("BoxMetrics = %+v, %v", metrics, err)
	}
	if err := c.CopyInto(ctx, "missing", t.TempDir(), "/dst"); !sdk.IsNotFound(err) {
		t.Errorf("CopyInto = %v", err)
	}
	if err := c.CopyOut(ctx, "missing", "/src", t.TempDir()); !sdk.IsNotFound(err) {
		t.Errorf("CopyOut = %v", err)
	}
	if err := c.CopyInStream(ctx, "missing", "/dst", strings.NewReader("")); !sdk.IsNotFound(err) {
		t.Errorf("CopyInStream = %v", err)
	}
	if err := c.CopyOutStream(ctx, "missing", "/src", io.Discard); !sdk.IsNotFound(err) {
		t.Errorf("CopyOutStream = %v", err)
	}
	if status, err := c.SSHStatus(ctx, "missing"); status != nil || !sdk.IsNotFound(err) {
		t.Errorf("SSHStatus = %+v, %v", status, err)
	}
	if conn, err := c.DialGuestPort(ctx, "missing", 80); conn != nil || !sdk.IsNotFound(err) {
		t.Errorf("DialGuestPort = %v, %v", conn, err)
	}
	if err := c.SetOutboundNetwork(ctx, "missing", sdk.OutboundNetworkSpec{Mode: sdk.NetworkModeDisabled}); !sdk.IsNotFound(err) {
		t.Errorf("SetOutboundNetwork = %v", err)
	}
	if len(c.boxes) != 0 {
		t.Fatal("missing handle cached")
	}
}

func TestRunnerClientExec(t *testing.T) {
	mux := runningClientMux(t)
	mux.HandleFunc("POST /v1/boxes/native/exec", func(w http.ResponseWriter, r *http.Request) {
		var cmd struct {
			Command string
			Args    []string
			TTY     bool
		}
		if err := json.NewDecoder(r.Body).Decode(&cmd); err != nil {
			t.Error(err)
		}
		switch cmd.Command {
		case "report":
			if !slices.Equal(cmd.Args, []string{"one two", "three"}) {
				t.Errorf("args = %q", cmd.Args)
			}
			fmt.Fprint(w, `{"execution_id":"job"}`)
		case "reject", "interactive":
			if cmd.TTY != (cmd.Command == "interactive") {
				t.Errorf("TTY=%t for %s", cmd.TTY, cmd.Command)
			}
			http.NotFound(w, r)
		default:
			t.Errorf("command = %q", cmd.Command)
		}
	})
	mux.HandleFunc("GET /v1/boxes/native/executions/job/attach", func(w http.ResponseWriter, r *http.Request) {
		upgrader := websocket.Upgrader{}
		conn, err := upgrader.Upgrade(w, r, nil)
		if err != nil {
			t.Error(err)
			return
		}
		defer conn.Close()
		for _, frame := range []string{"\x01result\n", "\x02warning\n"} {
			if err := conn.WriteMessage(websocket.BinaryMessage, []byte(frame)); err != nil {
				t.Error(err)
				return
			}
		}
		if err := conn.WriteJSON(map[string]any{"type": "exit", "exit_code": 7}); err != nil {
			t.Error(err)
		}
	})
	c := checkpointRESTClient(t, mux.ServeHTTP)
	ctx, cancel := context.WithTimeout(t.Context(), 10*time.Second)
	defer cancel()
	result, err := c.Exec(ctx, "public", "report", "one two", "three")
	want := ExecResult{StdOut: "result\n", StdErr: "warning\n", ExitCode: 7}
	if err != nil || result == nil || *result != want {
		t.Fatalf("Exec = %+v, %v; want %+v", result, err, want)
	}
	if result, err := c.Exec(ctx, "public", "reject"); result != nil || !sdk.IsNotFound(err) {
		t.Errorf("rejected Exec = %+v, %v", result, err)
	}
	if execution, err := c.StartExecution(ctx, "public", "interactive", nil, io.Discard, io.Discard, true); execution != nil || !sdk.IsNotFound(err) {
		t.Errorf("rejected StartExecution = %v, %v", execution, err)
	}
}

func TestRunnerClientCopy(t *testing.T) {
	mux := runningClientMux(t)
	mux.HandleFunc("GET /v1/config", func(w http.ResponseWriter, r *http.Request) {
		w.Header().Set("Content-Type", "application/json")
		fmt.Fprint(w, `{"capabilities":{"file_upload_chunks_enabled":false}}`)
	})
	mux.HandleFunc("PUT /v1/boxes/native/files", func(w http.ResponseWriter, r *http.Request) {
		archive := tar.NewReader(r.Body)
		header, err := archive.Next()
		if err != nil || filepath.Base(header.Name) != "input" || r.URL.Query().Get("path") != "/data" {
			t.Errorf("upload to %s: header=%v err=%v", r.URL, header, err)
			return
		}
		if data, err := io.ReadAll(archive); err != nil || string(data) != "payload" {
			t.Errorf("uploaded %q, %v", data, err)
		}
		fmt.Fprint(w, `{}`)
	})
	mux.HandleFunc("GET /v1/boxes/native/files", func(w http.ResponseWriter, r *http.Request) {
		if r.URL.Query().Get("path") != "/data/output" {
			t.Errorf("download from %s", r.URL)
		}
		tw := tar.NewWriter(w)
		if err := tw.WriteHeader(&tar.Header{Name: "output", Mode: 0600, Size: 4}); err != nil {
			t.Error(err)
		}
		if _, err := tw.Write([]byte("done")); err != nil {
			t.Error(err)
		}
		if err := tw.Close(); err != nil {
			t.Error(err)
		}
	})
	c := checkpointRESTClient(t, mux.ServeHTTP)
	dir := t.TempDir()
	src := filepath.Join(dir, "input")
	if err := os.WriteFile(src, []byte("payload"), 0600); err != nil {
		t.Fatal(err)
	}
	if err := c.CopyInto(t.Context(), "public", src, "/data"); err != nil {
		t.Fatal(err)
	}
	if err := c.CopyOut(t.Context(), "public", "/data/output", dir); err != nil {
		t.Fatal(err)
	}
	if got, err := os.ReadFile(filepath.Join(dir, "output")); err != nil || string(got) != "done" {
		t.Fatalf("downloaded %q, %v", got, err)
	}
}

func TestAdoptUsesCreateAllowEntries(t *testing.T) {
	var starts atomic.Int32
	c := checkpointRESTClient(t, func(w http.ResponseWriter, r *http.Request) {
		w.Header().Set("Content-Type", "application/json")
		switch r.Method + " " + r.URL.Path {
		case "GET /v1/boxes/public", "GET /v1/boxes/native":
		case "POST /v1/boxes/native/start":
			starts.Add(1)
		default:
			t.Errorf("unexpected %s %s", r.Method, r.URL)
			http.NotFound(w, r)
			return
		}
		io.WriteString(w, `{"box_id":"native","name":"public","privileged":false,"network":{"outbound":{"mode":"enabled","allow_net":["ok.test"],"deny_net":["example.org:443"]}},"status":"stopped","created_at":"2026-01-01T00:00:00Z","updated_at":"2026-01-01T00:00:00Z","image":"alpine","cpus":1,"memory_mib":256}`)
	})
	enabled := true
	request := dto.CreateBoxDTO{
		Id: "public", Image: "alpine", RequireExisting: true, OutboundEnabled: &enabled,
		OutboundAllowNet: []string{" ok.test ", " "}, OutboundDenyNet: []string{"example.org:443"},
	}
	_, _, err := c.Create(t.Context(), request)
	if err != nil || starts.Load() != 1 {
		t.Fatalf("starts=%d err=%v", starts.Load(), err)
	}
}

func TestStartupReadAdoptedBox(t *testing.T) {
	for _, changed := range []bool{false, true} {
		t.Run(fmt.Sprint(changed), func(t *testing.T) {
			var reads, starts atomic.Int32
			c := checkpointRESTClient(t, func(w http.ResponseWriter, r *http.Request) {
				w.Header().Set("Content-Type", "application/json")
				id := "native"
				switch {
				case r.Method == http.MethodGet && r.URL.Path == "/v1/boxes/public":
					switch reads.Add(1) {
					case 2:
						w.WriteHeader(http.StatusInternalServerError)
						io.WriteString(w, `{"error":{"code":"database_error","message":"state unreadable"}}`)
						return
					case 3:
						if changed {
							id = "replacement"
						}
					}
				case r.Method == http.MethodPost && r.URL.Path == "/v1/boxes/native/start":
					starts.Add(1)
				case r.Method == http.MethodGet && r.URL.Path == "/v1/boxes/native":
				default:
					t.Errorf("unexpected %s %s", r.Method, r.URL)
					http.NotFound(w, r)
					return
				}
				fmt.Fprintf(w, `{"box_id":%q,"name":"public","privileged":false,"network":{"outbound":{"mode":"enabled","deny_net":["example.org:443"]}},"status":"stopped","created_at":"2026-01-01T00:00:00Z","updated_at":"2026-01-01T00:00:00Z","image":"alpine","cpus":1,"memory_mib":256}`, id)
			})
			enabled := true
			_, _, err := c.Create(t.Context(), dto.CreateBoxDTO{Id: "public", Image: "alpine", RequireExisting: true, OutboundEnabled: &enabled, OutboundDenyNet: []string{"example.org:443"}})
			want := int32(1)
			if changed {
				want = 0
			}
			if reads.Load() != 3 || starts.Load() != want || (err != nil) != changed {
				t.Fatalf("reads=%d starts=%d err=%v", reads.Load(), starts.Load(), err)
			}
		})
	}
}

func TestRunnerClientCreateOptionsAndFailedStart(t *testing.T) {
	const parent = "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01"
	ctx := propagation.TraceContext{}.Extract(t.Context(), propagation.MapCarrier{"traceparent": parent, "tracestate": "tenant=test"})
	mux := http.NewServeMux()
	mux.HandleFunc("POST /v1/boxes", func(w http.ResponseWriter, r *http.Request) {
		var req struct {
			Env             map[string]string
			Cmd, Entrypoint []string
			WorkingDir      string `json:"working_dir"`
			User            string
			Secrets         []struct{ Headers map[string]string }
		}
		if err := json.NewDecoder(r.Body).Decode(&req); err != nil {
			t.Error(err)
		}
		if req.Env["LANG"] != "C" || req.Env["BOXLITE_BOX_ID"] != "public" || req.Env["BOXLITE_TRACEPARENT"] != parent || req.Env["BOXLITE_TRACESTATE"] != "tenant=test" {
			t.Errorf("runtime environment = %v", req.Env)
		}
		if !slices.Equal(req.Entrypoint, []string{"/app"}) || !slices.Equal(req.Cmd, []string{"serve"}) || req.WorkingDir != "/work" || req.User != "worker" {
			t.Errorf("process options = %+v", req)
		}
		if len(req.Secrets) != 1 || req.Secrets[0].Headers["X-Key"] != "{value}" {
			t.Errorf("secret headers = %v", req.Secrets)
		}
		writeClientBox(w, "configured")
	})
	var starts atomic.Int32
	mux.HandleFunc("POST /v1/boxes/native/start", func(w http.ResponseWriter, r *http.Request) {
		starts.Add(1)
		http.NotFound(w, r)
	})
	c := checkpointRESTClient(t, mux.ServeHTTP)
	enabled := true
	id, version, err := c.Create(ctx, dto.CreateBoxDTO{
		Id: "public", Image: "alpine", OutboundEnabled: &enabled,
		Env: map[string]string{"LANG": "C"}, Entrypoint: []string{"/app"}, Cmd: []string{"serve"}, WorkingDir: "/work", RunAsUser: "worker",
		Secrets: []dto.SecretDTO{{Name: "KEY", Value: "dummy", Hosts: []string{"api.example.com"}, Headers: map[string]string{"X-Key": "{value}"}}},
	})
	if !sdk.IsNotFound(err) || !strings.Contains(err.Error(), "failed to start box") || id != "native" || version != "" || starts.Load() != 1 {
		t.Fatalf("Create = %q, %q, %v; starts=%d", id, version, err, starts.Load())
	}
	if c.boxes["public"] == nil || len(c.pendingImageReports) != 0 {
		t.Fatal("failed start must retain the handle without reporting a pull")
	}
}

func TestRunnerClientRecoverAfterRemovalFailure(t *testing.T) {
	useVolumeMountBasePath(t, t.TempDir())
	var deleted atomic.Bool
	c := checkpointRESTClient(t, func(w http.ResponseWriter, r *http.Request) {
		switch r.Method + " " + r.URL.Path {
		case "DELETE /v1/boxes/public":
			deleted.Store(true)
			http.Error(w, "delete failed", http.StatusBadRequest)
		case "GET /v1/boxes/public":
			http.NotFound(w, r)
		case "POST /v1/boxes":
			if !deleted.Load() {
				t.Error("create before destroy")
			}
			http.NotFound(w, r)
		default:
			t.Errorf("unexpected %s %s", r.Method, r.URL)
		}
	})
	err := c.RecoverBox(t.Context(), "public", dto.RecoverBoxDTO{OutboundEnabled: new(bool)})
	if !sdk.IsNotFound(err) || !strings.Contains(err.Error(), "failed to create box") {
		t.Fatalf("expected recreate error, got %v", err)
	}
}

func TestRunnerClientHomeLookupFailure(t *testing.T) {
	t.Setenv("HOME", "")
	t.Setenv("BOXLITE_HOME", "")
	previous := currentUser
	t.Cleanup(func() { currentUser = previous })
	cause := errors.New("passwd unavailable")
	currentUser = func() (*user.User, error) { return nil, cause }
	if c, err := NewClient(t.Context(), ClientConfig{}); c != nil || !errors.Is(err, cause) || !strings.Contains(err.Error(), "BOXLITE_HOME_DIR") {
		t.Fatalf("NewClient = %v, %v", c, err)
	}
}

func TestRunnerClientImageInventoryAndLegacyAPI(t *testing.T) {
	ctx := t.Context()
	c, err := NewClient(ctx, ClientConfig{HomeDir: t.TempDir(), InsecureRegistries: []string{"http://registry.invalid:5000"}})
	if err != nil {
		skipOrFailRuntimeStart(t, err)
	}
	t.Cleanup(func() { _ = c.Close() })
	if images, err := c.ListImages(ctx); err != nil || len(images) != 0 {
		t.Fatalf("fresh runtime image inventory = %+v, %v", images, err)
	}
	if version, err := c.GetDaemonVersion(ctx, "public"); err != nil || version != "boxlite" {
		t.Errorf("GetDaemonVersion = %q, %v", version, err)
	}
	if err := c.UpdateNetworkSettings(ctx, "public", dto.UpdateNetworkSettingsDTO{}); !errdefs.IsNotImplemented(err) || !strings.Contains(err.Error(), "outbound policy") {
		t.Errorf("legacy patch should direct callers to outbound policy: %v", err)
	}
	if err := c.Close(); err != nil {
		t.Fatal(err)
	}
	if images, err := c.ListImages(ctx); err == nil || images != nil {
		t.Errorf("closed runtime reported a valid inventory: %+v, %v", images, err)
	}
}

func TestRunnerClientCreateRollsBackPreparedRecord(t *testing.T) {
	for _, scenario := range []string{"cancel before admission", "runtime rejects create"} {
		t.Run(scenario, func(t *testing.T) {
			useVolumeMountBasePath(t, t.TempDir())
			ctx, cancel := context.WithCancel(t.Context())
			defer cancel()
			c := checkpointRESTClient(t, func(w http.ResponseWriter, r *http.Request) {
				if ctx.Err() != nil {
					t.Errorf("cancelled create reached runtime: %s %s", r.Method, r.URL)
				}
				http.Error(w, "create rejected", http.StatusBadRequest)
			})
			c.volumeMutexes = make(map[string]*sync.Mutex)
			c.testProbeRunner = func(context.Context, string) (bool, error) { return true, nil }
			path := filepath.Join(getVolumeMountRecordDir(), "public.json")
			prepared := false
			c.writeRecordSeam = func(ctx context.Context, id string, record boxVolumeMountRecord) error {
				c.writeRecordSeam = nil
				if err := c.writeBoxVolumeMountRecord(ctx, id, record); err != nil {
					return err
				}
				prepared = true
				if scenario == "cancel before admission" {
					cancel()
				}
				return nil
			}
			skip := true
			_, _, err := c.Create(ctx, dto.CreateBoxDTO{Id: "public", Image: "alpine", OutboundEnabled: new(bool), SkipStart: &skip,
				Volumes: []dto.VolumeDTO{{VolumeId: "scratch", MountPath: "/data"}},
			})
			if !prepared || err == nil {
				t.Fatalf("prepared=%t, Create=%v", prepared, err)
			}
			if scenario == "cancel before admission" && !errors.Is(err, context.Canceled) || scenario == "runtime rejects create" && !strings.Contains(err.Error(), "failed to create box") {
				t.Fatalf("unexpected failure: %v", err)
			}
			if _, err := os.Stat(path); !errors.Is(err, os.ErrNotExist) || len(c.boxes) != 0 {
				t.Fatalf("failed create left a record or handle: stat=%v, handles=%d", err, len(c.boxes))
			}
		})
	}
}

func TestRunnerClientUnreadableRecordBlocksCreateNotDestroy(t *testing.T) {
	useVolumeMountBasePath(t, t.TempDir())
	path := filepath.Join(getVolumeMountRecordDir(), "public.json")
	if err := os.MkdirAll(path, 0700); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(path, "keep"), nil, 0600); err != nil {
		t.Fatal(err)
	}
	var removes atomic.Int32
	c := checkpointRESTClient(t, func(w http.ResponseWriter, r *http.Request) {
		if r.Method == http.MethodGet && r.URL.Path == "/v1/boxes/public" {
			http.NotFound(w, r)
			return
		}
		if r.Method != http.MethodDelete || r.URL.Path != "/v1/boxes/public" {
			t.Errorf("unexpected request: %s %s", r.Method, r.URL)
		}
		removes.Add(1)
		http.NotFound(w, r)
	})
	ctx := t.Context()
	_, _, err := c.Create(ctx, dto.CreateBoxDTO{Id: "public", OutboundEnabled: new(bool), Volumes: []dto.VolumeDTO{{Filestore: &dto.FilestoreRef{Instance: "scratch"}}}})
	if err == nil || !strings.Contains(err.Error(), "failed to read existing volume mount record") {
		t.Fatalf("Create = %v", err)
	}
	if err := c.Destroy(ctx, "public"); err != nil || removes.Load() != 1 {
		t.Fatalf("Destroy = %v, removes=%d", err, removes.Load())
	}
}

func TestRunnerClientCorruptBindingIsNotAbsence(t *testing.T) {
	c := checkpointRESTClient(t, func(w http.ResponseWriter, r *http.Request) {
		t.Errorf("corrupt binding fell through to native name: %s", r.URL)
		http.NotFound(w, r)
	})
	ctx := t.Context()
	if err := c.RetireCheckpointTarget(ctx, "public"); err != nil {
		t.Fatal(err)
	}
	paths, err := filepath.Glob(filepath.Join(c.checkpointOperations().Root, "*.json"))
	if err != nil || len(paths) != 1 {
		t.Fatalf("target journal: %v, %v", paths, err)
	}
	if err := os.WriteFile(paths[0], []byte("{"), 0600); err != nil {
		t.Fatal(err)
	}
	var syntax *json.SyntaxError
	if info, err := c.GetBoxInfo(ctx, "public"); !errors.As(err, &syntax) || info.BoxState != enums.BoxStateUnknown {
		t.Errorf("GetBoxInfo = %+v, %v", info, err)
	}
	if box, err := c.GetBox(ctx, "public"); !errors.As(err, &syntax) || box != nil {
		t.Errorf("GetBox = %v, %v", box, err)
	}
}
