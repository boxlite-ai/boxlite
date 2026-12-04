package boxlite

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"net/http"
	"net/http/httptest"
	"sync"
	"testing"
	"time"
)

// Each case is one box status. A running box confirms MountMounted and may
// report another state later, so Add must return its own reply. A stopped box
// only saves the mount, and no mount call may start it.
func TestRuntimeMountsRoundTrip(t *testing.T) {
	const target = "/mount name & more"
	const base = "/v1/boxes/box1/mounts"
	for _, tc := range []struct {
		name   string
		typeOf string
		status string
		added  MountState
		later  MountState
	}{
		{"legacy-running", "", "running", MountMounted, MountDetaching},
		{"legacy-stopped", "", "stopped", MountConfigured, MountConfigured},
		{"typed-running", "bind", "running", MountMounted, MountDetaching},
		{"typed-stopped", "bind", "stopped", MountConfigured, MountConfigured},
	} {
		t.Run(tc.name, func(t *testing.T) {
			options := MountOptions{Type: tc.typeOf, Source: "/host/source", Target: target, ReadOnly: true}
			var mu sync.Mutex
			var saved *MountInfo
			// Requests outside the mount routes, such as one that starts the box.
			var other []string
			server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
				w.Header().Set("Content-Type", "application/json")
				mu.Lock()
				defer mu.Unlock()
				switch {
				case mountTestMetadataFor(w, r, tc.status):
				case r.URL.Path == base && r.Method == http.MethodPost:
					var info MountInfo
					want := MountInfo{Source: options.Source, Target: target, ReadOnly: true}
					if err := json.NewDecoder(r.Body).Decode(&info); err != nil || info != want {
						t.Errorf("unexpected mount request: %+v, %v", info, err)
						w.WriteHeader(400)
						return
					}
					info.State = tc.added
					w.WriteHeader(201)
					_ = json.NewEncoder(w).Encode(info)
					info.State = tc.later
					saved = &info
				case r.URL.Path == base && r.Method == http.MethodGet:
					mounts := []MountInfo{}
					if saved != nil {
						mounts = append(mounts, *saved)
					}
					_ = json.NewEncoder(w).Encode(map[string][]MountInfo{"mounts": mounts})
				case r.URL.Path == base+"/by-target" && r.URL.Query().Get("target") == target:
					if r.Method == http.MethodDelete {
						if saved == nil {
							w.WriteHeader(404)
							_, _ = fmt.Fprint(w, `{"error":{"code":"not_found","message":"no mount"}}`)
							return
						}
						saved = nil
						w.WriteHeader(204)
					} else {
						_ = json.NewEncoder(w).Encode(saved)
					}
				default:
					other = append(other, r.Method+" "+r.URL.Path)
					w.WriteHeader(404)
				}
			}))
			defer server.Close()
			ctx, cancel := context.WithTimeout(context.Background(), 10*time.Second)
			defer cancel()
			runtime, mount := openTestMount(t, ctx, server.URL)
			defer runtime.Close()
			added, err := mount.Add(ctx, options)
			want := MountInfo{Source: options.Source, Target: target, ReadOnly: true, State: tc.added}
			if err != nil || added != want {
				t.Fatalf("Add = %+v, %v; want %+v", added, err, want)
			}
			all, err := mount.List(ctx)
			if err != nil || len(all) != 1 || all[0].State != tc.later {
				t.Fatalf("List = %+v, %v; want one %s mount", all, err, tc.later)
			}
			if got, err := mount.Get(ctx, target); err != nil || got == nil || *got != all[0] {
				t.Fatalf("Get = %+v, %v; want %+v", got, err, all)
			}
			if err := mount.Remove(ctx, target); err != nil {
				t.Fatal(err)
			}
			if got, err := mount.Get(ctx, target); got != nil || err != nil {
				t.Fatalf("Get after Remove = %+v, %v", got, err)
			}
			if err := mount.Remove(ctx, target); !IsNotFound(err) {
				t.Fatalf("Remove of an absent target = %v", err)
			}
			mu.Lock()
			defer mu.Unlock()
			for _, route := range other {
				t.Errorf("a mount call sent %s; it must not start the box", route)
			}
		})
	}
}

func TestRuntimeMountsManagedVolume(t *testing.T) {
	const volumeID = "53b2fe0a-0a0d-4ae1-936c-3d8ff5ac54aa"
	const base = "/v1/boxes/box1/mounts"
	for _, tc := range []struct {
		mountType string
		selector  string
		readOnly  bool
	}{
		{"", "data", false},
		{"", volumeID, true},
		{"volume", "data", false},
		{"volume", volumeID, true},
	} {
		t.Run(tc.mountType+"/"+tc.selector, func(t *testing.T) {
			server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
				w.Header().Set("Content-Type", "application/json")
				switch {
				case mountTestMetadataFor(w, r, "stopped"):
				case r.URL.Path == base && r.Method == http.MethodPost:
					var request map[string]any
					if err := json.NewDecoder(r.Body).Decode(&request); err != nil {
						t.Error(err)
						w.WriteHeader(http.StatusBadRequest)
						return
					}
					if source, present := request["source"]; present && source != "" {
						t.Errorf("volume request source = %v, want absent or empty", source)
					}
					if request["managed_volume"] != tc.selector || request["target"] != "/data" || request["read_only"] != tc.readOnly {
						t.Errorf("unexpected volume request: %+v", request)
					}
					if _, present := request["sub_path"]; present {
						t.Error("runtime volume request contains sub_path")
					}
					w.WriteHeader(http.StatusCreated)
					_, _ = fmt.Fprintf(w, `{"source":"","managed_volume":%q,"target":"/data","read_only":%t,"state":"configured"}`, volumeID, tc.readOnly)
				case r.URL.Path == base && r.Method == http.MethodGet:
					_, _ = fmt.Fprintf(w, `{"mounts":[{"source":"","managed_volume":%q,"sub_path":"team/backend","target":"/data","read_only":%t,"state":"configured"}]}`, volumeID, tc.readOnly)
				case r.URL.Path == base+"/by-target" && r.URL.Query().Get("target") == "/data" && r.Method == http.MethodGet:
					_, _ = fmt.Fprintf(w, `{"source":"","managed_volume":%q,"sub_path":"team/backend","target":"/data","read_only":%t,"state":"configured"}`, volumeID, tc.readOnly)
				default:
					t.Errorf("unexpected request: %s %s", r.Method, r.URL)
					w.WriteHeader(http.StatusNotFound)
				}
			}))
			defer server.Close()
			ctx, cancel := context.WithTimeout(context.Background(), 10*time.Second)
			defer cancel()
			runtime, mount := openTestMount(t, ctx, server.URL)
			defer runtime.Close()
			want := MountInfo{ManagedVolume: volumeID, Target: "/data", ReadOnly: tc.readOnly, State: MountConfigured}
			options := MountOptions{ManagedVolume: tc.selector, Target: "/data", ReadOnly: tc.readOnly}
			if tc.mountType != "" {
				options.Type = tc.mountType
				options.Source = tc.selector
				options.ManagedVolume = ""
			}
			if got, err := mount.Add(ctx, options); err != nil || got != want {
				t.Fatalf("Add = %+v, %v; want %+v", got, err, want)
			}
			want.SubPath = "team/backend"
			if got, err := mount.List(ctx); err != nil || len(got) != 1 || got[0] != want {
				t.Fatalf("List = %+v, %v; want [%+v]", got, err, want)
			}
			if got, err := mount.Get(ctx, "/data"); err != nil || got == nil || *got != want {
				t.Fatalf("Get = %+v, %v; want %+v", got, err, want)
			}
		})
	}
}

func TestRuntimeMountsManagedVolumeErrors(t *testing.T) {
	for _, tc := range []struct {
		mountType string
		selector  string
		status    int
		code      string
	}{
		{"", "missing", http.StatusNotFound, "not_found"},
		{"", "bad/name", http.StatusBadRequest, "invalid_argument"},
		{"volume", "missing", http.StatusNotFound, "not_found"},
		{"volume", "bad/name", http.StatusBadRequest, "invalid_argument"},
	} {
		t.Run(tc.mountType+"/"+tc.code, func(t *testing.T) {
			server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
				w.Header().Set("Content-Type", "application/json")
				if mountTestMetadataFor(w, r, "stopped") {
					return
				}
				if r.URL.Path != "/v1/boxes/box1/mounts" || r.Method != http.MethodPost {
					t.Errorf("unexpected request: %s %s", r.Method, r.URL)
				}
				w.WriteHeader(tc.status)
				_, _ = fmt.Fprintf(w, `{"error":{"code":%q,"message":"volume refused"}}`, tc.code)
			}))
			defer server.Close()
			ctx, cancel := context.WithTimeout(context.Background(), 10*time.Second)
			defer cancel()
			runtime, mount := openTestMount(t, ctx, server.URL)
			defer runtime.Close()
			options := MountOptions{ManagedVolume: tc.selector, Target: "/data"}
			if tc.mountType != "" {
				options.Type = tc.mountType
				options.Source = tc.selector
				options.ManagedVolume = ""
			}
			_, err := mount.Add(ctx, options)
			if tc.status == http.StatusNotFound && !IsNotFound(err) || tc.status == http.StatusBadRequest && !IsInvalidArgument(err) {
				t.Fatalf("Add = %v; want %s", err, tc.code)
			}
		})
	}
}

func TestRuntimeMountsRequireExactlyOneSourceBeforeTheNativeCall(t *testing.T) {
	// A missing box proves invalid options return before entering the C binding.
	mount := new(Mount)
	for _, options := range []MountOptions{
		{Target: "/data"},
		{Source: "/host", ManagedVolume: "data", Target: "/data"},
		{Type: "bind", Source: "/host", ManagedVolume: "data", Target: "/data"},
		{Type: "volume", Source: "data", ManagedVolume: "data", Target: "/data"},
		{Type: "bind", ManagedVolume: "data", Target: "/data"},
		{Type: "volume", ManagedVolume: "data", Target: "/data"},
		{Type: "bind", Target: "/data"},
		{Type: "volume", Target: "/data"},
	} {
		if _, err := mount.Add(context.Background(), options); !IsInvalidArgument(err) {
			t.Errorf("Add(%+v) = %v, want invalid argument", options, err)
		}
	}
}

func TestRuntimeMountsRejectInvalidTypedInput(t *testing.T) {
	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		w.Header().Set("Content-Type", "application/json")
		if r.URL.Path == "/v1/boxes/box1/mounts" && r.Method == http.MethodPost {
			var request MountInfo
			if err := json.NewDecoder(r.Body).Decode(&request); err != nil {
				t.Error(err)
			}
			if request.Target == "" {
				w.WriteHeader(http.StatusBadRequest)
				_, _ = fmt.Fprint(w, `{"error":{"code":"invalid_argument","message":"target must be absolute"}}`)
				return
			}
		}
		if !mountTestMetadataFor(w, r, "stopped") {
			t.Errorf("invalid typed input sent %s %s", r.Method, r.URL)
			w.WriteHeader(http.StatusInternalServerError)
		}
	}))
	defer server.Close()
	ctx, cancel := context.WithTimeout(context.Background(), 10*time.Second)
	defer cancel()
	runtime, mount := openTestMount(t, ctx, server.URL)
	defer runtime.Close()
	for _, options := range []MountOptions{
		{Type: "unknown", Source: "/host", Target: "/data"},
		{Type: "Bind", Source: "/host", Target: "/data"},
		{Type: " volume", Source: "data", Target: "/data"},
		{Type: "bind", Source: "", Target: "/data"},
		{Type: "volume", Source: "", Target: "/data"},
		{Type: "bind", Source: "/host", Target: ""},
		{Type: "volume", Source: "data", Target: ""},
	} {
		if _, err := mount.Add(ctx, options); !IsInvalidArgument(err) {
			t.Errorf("Add(%+v) = %v, want invalid argument", options, err)
		}
	}
}

// Shutdown closes the liveness the retained Box handle shares, so C refuses
// the call before it could save a declaration on the stopped box.
func TestRuntimeMountsRefuseAddAfterShutdown(t *testing.T) {
	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		w.Header().Set("Content-Type", "application/json")
		if mountTestMetadataFor(w, r, "running") {
			return
		}
		t.Errorf("mount request after runtime shutdown: %s %s", r.Method, r.URL.Path)
		w.WriteHeader(http.StatusServiceUnavailable)
	}))
	defer server.Close()
	ctx, cancel := context.WithTimeout(context.Background(), 10*time.Second)
	defer cancel()
	runtime, mount := openTestMount(t, ctx, server.URL)
	defer runtime.Close()
	if err := runtime.Shutdown(ctx, time.Second); err != nil {
		t.Fatal(err)
	}
	options := MountOptions{Source: "/host/source", Target: "/workspace"}
	if _, err := mount.Add(ctx, options); !IsStopped(err) {
		t.Fatalf("Add after Shutdown = %v, want stopped", err)
	}
}

func TestRuntimeMountsReleaseWaitersOnCancelAndClose(t *testing.T) {
	for _, closeRuntime := range []bool{false, true} {
		t.Run(fmt.Sprintf("close_runtime=%v", closeRuntime), func(t *testing.T) {
			arrived := make(chan struct{})
			release := make(chan struct{})
			server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
				w.Header().Set("Content-Type", "application/json")
				if mountTestMetadataFor(w, r, "running") {
					return
				}
				close(arrived)
				<-release
				_, _ = fmt.Fprint(w, `{"mounts":[]}`)
			}))
			defer server.Close()
			deadline, done := context.WithTimeout(context.Background(), 10*time.Second)
			defer done()
			runtime, mount := openTestMount(t, deadline, server.URL)
			var closed chan struct{}
			defer func() {
				close(release)
				if closed == nil {
					_ = runtime.Close()
				} else {
					<-closed
				}
			}()
			ctx, cancel := context.WithCancel(deadline)
			defer cancel()
			result := make(chan error, 1)
			go func() {
				_, err := mount.List(ctx)
				result <- err
			}()
			select {
			case <-arrived:
			case <-deadline.Done():
				t.Fatal("mount list never reached the server")
			}
			var expected error = context.Canceled
			if closeRuntime {
				closed = make(chan struct{})
				go func() {
					_ = runtime.Close()
					close(closed)
				}()
				expected = ErrRuntimeClosed
			} else {
				cancel()
			}
			select {
			case err := <-result:
				if !errors.Is(err, expected) {
					t.Fatalf("List returned %v, want %v", err, expected)
				}
			case <-deadline.Done():
				t.Fatal("mount list waiter was not released")
			}
		})
	}
}

func TestRuntimeMountsRejectUnusablePathsBeforeTheNativeCall(t *testing.T) {
	ctx := context.Background()
	// Without a box, a path that passes validation would report a closed box.
	mount := new(Mount)
	for _, path := range []string{"/bad\x00path", "/bad\xff"} {
		_, source := mount.Add(ctx, MountOptions{Source: path, Target: "/workspace"})
		_, volume := mount.Add(ctx, MountOptions{ManagedVolume: path, Target: "/workspace"})
		_, target := mount.Add(ctx, MountOptions{Source: "/host", Target: path})
		_, get := mount.Get(ctx, path)
		_, typedSource := mount.Add(ctx, MountOptions{Type: "bind", Source: path, Target: "/workspace"})
		_, typedVolume := mount.Add(ctx, MountOptions{Type: "volume", Source: path, Target: "/workspace"})
		_, typedTarget := mount.Add(ctx, MountOptions{Type: "bind", Source: "/host", Target: path})
		_, mountType := mount.Add(ctx, MountOptions{Type: path, Source: "/host", Target: "/workspace"})
		for operation, err := range map[string]error{
			"add source": source, "add managed volume": volume, "add target": target, "get": get, "remove": mount.Remove(ctx, path),
			"typed source": typedSource, "typed volume": typedVolume, "typed target": typedTarget, "type": mountType,
		} {
			if !IsInvalidArgument(err) {
				t.Errorf("%s(%q) = %v, want invalid argument", operation, path, err)
			}
		}
	}
}

// mountTestMetadataFor answers the requests a mount call makes besides its own:
// the runtime capabilities and the metadata of a box1 in the given status.
func mountTestMetadataFor(w http.ResponseWriter, r *http.Request, status string) bool {
	switch r.URL.Path {
	case "/v1/config":
		_, _ = fmt.Fprint(w, `{"capabilities":{"runtime_mounts_enabled":true}}`)
	case "/v1/boxes/box1":
		_, _ = fmt.Fprintf(w, `{"box_id":"box1","status":%q,"image":"alpine:latest","cpus":1,"memory_mib":256,"created_at":"2026-01-01T00:00:00Z","updated_at":"2026-01-01T00:00:00Z"}`, status)
	default:
		return false
	}
	return true
}

func openTestMount(t *testing.T, ctx context.Context, url string) (*Runtime, *Mount) {
	t.Helper()
	runtime, err := NewRest(BoxliteRestOptions{URL: url})
	if err != nil {
		t.Fatal(err)
	}
	box, err := runtime.Get(ctx, "box1")
	if err != nil {
		_ = runtime.Close()
		t.Fatal(err)
	}
	t.Cleanup(func() { _ = box.Close() })
	return runtime, box.Mount()
}
