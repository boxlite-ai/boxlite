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
	const volumeID = "53b2fe0a-0a0d-4ae1-936c-3d8ff5ac54aa"
	for _, tc := range []struct {
		source  string
		volume  string
		subPath string
		id      string
		path    string
		status  string
		added   MountState
		later   MountState
	}{
		{"/host/source", "", "", "", "", "running", MountMounted, MountDetaching},
		{"/host/source", "", "", "", "", "stopped", MountConfigured, MountConfigured},
		{"/host/source", "", "team/app", "", "team/app", "running", MountMounted, MountDetaching},
		{"", "data", "", volumeID, "team/backend", "running", MountMounted, MountDetaching},
		{"", "data", "team/backend", volumeID, "team/backend", "stopped", MountConfigured, MountConfigured},
		{"", volumeID, "", volumeID, "team/backend", "stopped", MountConfigured, MountConfigured},
	} {
		t.Run(tc.status+"/"+tc.volume+"/"+tc.subPath, func(t *testing.T) {
			options := MountOptions{Source: tc.source, ManagedVolume: tc.volume, SubPath: tc.subPath, Target: target, ReadOnly: true}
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
					want := MountInfo{Source: options.Source, ManagedVolume: options.ManagedVolume, SubPath: options.SubPath, Target: target, ReadOnly: true}
					if err := json.NewDecoder(r.Body).Decode(&info); err != nil || info != want {
						t.Errorf("unexpected mount request: %+v, %v", info, err)
						w.WriteHeader(400)
						return
					}
					info.ManagedVolume = tc.id
					info.State = tc.added
					w.WriteHeader(201)
					_ = json.NewEncoder(w).Encode(info)
					info.State = tc.later
					info.SubPath = tc.path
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
			want := MountInfo{Source: options.Source, ManagedVolume: tc.id, SubPath: options.SubPath, Target: target, ReadOnly: true, State: tc.added}
			if err != nil || added != want {
				t.Fatalf("Add = %+v, %v; want %+v", added, err, want)
			}
			want.State = tc.later
			want.SubPath = tc.path
			all, err := mount.List(ctx)
			if err != nil || len(all) != 1 || all[0] != want {
				t.Fatalf("List = %+v, %v; want [%+v]", all, err, want)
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
	if _, err := mount.Add(ctx, MountOptions{Source: "/host", ManagedVolume: "data", Target: "/data"}); !IsInvalidArgument(err) {
		t.Errorf("Add with mixed sources = %v, want invalid argument", err)
	}
	if _, err := mount.Add(ctx, MountOptions{SubPath: "team", Target: "/data"}); !IsInvalidArgument(err) {
		t.Errorf("Add with SubPath and neither source nor volume = %v, want invalid argument", err)
	}
	for _, path := range []string{"/bad\x00path", "/bad\xff"} {
		_, source := mount.Add(ctx, MountOptions{Source: path, Target: "/workspace"})
		_, volume := mount.Add(ctx, MountOptions{ManagedVolume: path, Target: "/workspace"})
		_, target := mount.Add(ctx, MountOptions{Source: "/host", Target: path})
		_, subPath := mount.Add(ctx, MountOptions{ManagedVolume: "data", SubPath: path, Target: "/workspace"})
		_, get := mount.Get(ctx, path)
		for operation, err := range map[string]error{
			"add source": source, "add managed volume": volume, "add target": target, "add sub path": subPath, "get": get, "remove": mount.Remove(ctx, path),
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
		_, _ = fmt.Fprintf(w, `{"box_id":"box1","status":%q,"image":"alpine:latest","cpus":1,"memory_mib":256,"disk_size_gb":10,"created_at":"2026-01-01T00:00:00Z","updated_at":"2026-01-01T00:00:00Z"}`, status)
	default:
		return false
	}
	return true
}

func openTestMount(t *testing.T, ctx context.Context, url string) (*Runtime, *Mount) {
	t.Helper()
	runtime, box := openTestRestBox(t, ctx, url)
	return runtime, box.Mount()
}

func openTestRestBox(t *testing.T, ctx context.Context, url string) (*Runtime, *Box) {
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
	return runtime, box
}
