package boxlite

import (
	"context"
	"encoding/json"
	"errors"
	"io"
	"net/http"
	"net/http/httptest"
	"reflect"
	"strings"
	"sync/atomic"
	"testing"
	"time"
)

const organizationSecretID = "9755b7d2-4a7a-4ef5-acf4-6ed175118d1a"

func writeSecretResponse(t *testing.T, w http.ResponseWriter, body string) {
	t.Helper()
	if _, err := io.WriteString(w, body); err != nil {
		t.Errorf("write secret test response: %v", err)
	}
}

func hostedSecrets(t *testing.T, handler http.HandlerFunc) (*Runtime, *Secrets) {
	t.Helper()
	server := httptest.NewServer(handler)
	t.Cleanup(server.Close)
	rt, err := NewRest(BoxliteRestOptions{
		URL: server.URL, PathPrefix: "boxes-only", Credential: NewApiKeyCredential("test"),
	})
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { rt.Close() })
	secrets, err := rt.Secrets()
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { secrets.Close() })
	return rt, secrets
}

func TestOrganizationSecretsAcrossNativeAPI(t *testing.T) {
	const identity = `{"id":"` + organizationSecretID + `","name":"provider"}`
	const policy = `"hosts":["trusted.example"],"headers":{"X-Key":"{value}"}`
	var calls atomic.Int32
	_, secrets := hostedSecrets(t, func(w http.ResponseWriter, r *http.Request) {
		if r.Header.Get("Authorization") != "Bearer test" {
			t.Error("missing bearer credential")
		}
		w.Header().Set("Content-Type", "application/json")
		switch calls.Add(1) {
		case 1, 2:
			var request map[string]any
			if r.Method != "POST" || r.URL.Path != "/v1/secrets" || json.NewDecoder(r.Body).Decode(&request) != nil {
				t.Error("invalid secret create request")
			}
			placeholder := "<BOXLITE_SECRET:provider>"
			if calls.Load() == 2 {
				placeholder = "custom"
			}
			if !reflect.DeepEqual(request, map[string]any{
				"name": "provider", "value": " synthetic<&> ", "placeholder": placeholder,
				"hosts": []any{"trusted.example"}, "headers": map[string]any{"X-Key": "{value}"},
			}) {
				t.Error("create request changed across C ABI")
			}
			w.WriteHeader(http.StatusCreated)
			writeSecretResponse(t, w, identity)
		case 3:
			if r.Method != "GET" || r.URL.Path != "/v1/secrets" || r.URL.Query().Has("pageToken") {
				t.Error("invalid first page request")
			}
			writeSecretResponse(t, w, `{"secrets":[{"id":"`+organizationSecretID+`","name":"provider",`+policy+`,"placeholder":"custom"}],"next_page_token":"a+/="}`)
		case 4:
			if r.Method != "GET" || r.URL.Path != "/v1/secrets" || r.URL.Query().Get("pageToken") != "a+/=" {
				t.Error("invalid continuation request")
			}
			writeSecretResponse(t, w, `{"secrets":[]}`)
		case 5:
			if r.Method != "DELETE" || r.URL.Path != "/v1/secrets/"+organizationSecretID {
				t.Error("invalid secret removal request")
			}
			w.WriteHeader(http.StatusNoContent)
		default:
			t.Error("unexpected secret request")
			w.WriteHeader(http.StatusBadRequest)
		}
	})

	ctx := context.Background()
	spec := Secret{Name: "provider", Value: " synthetic<&> ", Hosts: []string{"trusted.example"}, Headers: map[string]string{"X-Key": "{value}"}}
	for _, placeholder := range []string{"", "custom"} {
		spec.Placeholder = placeholder
		created, err := secrets.Create(ctx, spec)
		if err != nil || created.ID != organizationSecretID || created.Name != spec.Name {
			t.Fatalf("Create returned wrong identity or error: %v", err)
		}
	}
	list, err := secrets.List(ctx)
	want := []SecretMetadata{{
		SecretIdentity: SecretIdentity{ID: organizationSecretID, Name: spec.Name},
		Hosts:          spec.Hosts,
		Headers:        spec.Headers,
		Placeholder:    "custom",
	}}
	if err != nil || !reflect.DeepEqual(list, want) {
		t.Fatalf("List returned wrong metadata or error: %v", err)
	}
	if err := secrets.Remove(ctx, list[0].ID); err != nil {
		t.Fatal(err)
	}
	if calls.Load() != 5 {
		t.Fatalf("expected five requests, got %d", calls.Load())
	}
}

func TestOrganizationSecretsRejectInvalidInputAndClosedHandles(t *testing.T) {
	rt, secrets := hostedSecrets(t, func(w http.ResponseWriter, r *http.Request) {
		t.Error("invalid operation reached the API")
		w.WriteHeader(http.StatusBadRequest)
	})
	ctx := context.Background()
	for _, value := range []string{"", "bad\x00suffix", "bad\xff", strings.Repeat("x", 65537)} {
		spec := Secret{Name: "one", Value: value, Hosts: []string{"trusted.example"}, Headers: map[string]string{"X-Key": "{value}"}}
		if _, err := secrets.Create(ctx, spec); !IsInvalidArgument(err) {
			t.Errorf("invalid secret value: %v", err)
		}
	}
	for _, id := range []string{"../secrets", organizationSecretID + "\x00suffix"} {
		if err := secrets.Remove(ctx, id); !IsInvalidArgument(err) {
			t.Errorf("invalid secret ID: %v", err)
		}
	}
	cancelled, cancel := context.WithCancel(ctx)
	cancel()
	if _, err := secrets.List(cancelled); !errors.Is(err, context.Canceled) {
		t.Errorf("List with cancelled context: %v", err)
	}
	rt.Close()
	if _, err := rt.Secrets(); !errors.Is(err, ErrRuntimeClosed) {
		t.Errorf("Secrets after runtime close: %v", err)
	}
	if _, err := secrets.List(ctx); !IsStopped(err) {
		t.Errorf("List after runtime close: %v", err)
	}
	secrets.Close()
	if err := secrets.Remove(ctx, organizationSecretID); !IsInvalidState(err) {
		t.Errorf("Remove after handle close: %v", err)
	}
}

func TestOrganizationSecretRejectsURLHostBeforeDispatch(t *testing.T) {
	_, secrets := hostedSecrets(t, func(w http.ResponseWriter, r *http.Request) {
		t.Error("secret with a URL host reached the API")
		w.WriteHeader(http.StatusCreated)
		writeSecretResponse(t, w, `{"id":"`+organizationSecretID+`","name":"one"}`)
	})
	spec := Secret{
		Name:    "one",
		Value:   "secret-marker",
		Hosts:   []string{"trusted.example", "https://api.example.org/v1?key=url-marker"},
		Headers: map[string]string{"X-Key": "{value}"},
	}
	result, err := secrets.Create(context.Background(), spec)
	if result != nil || !IsInvalidArgument(err) {
		t.Fatal("expected InvalidArgument for a URL host")
	}
	if strings.Contains(err.Error(), "url-marker") || strings.Contains(err.Error(), spec.Value) {
		t.Fatal("expected a redacted InvalidArgument error for a URL host")
	}
}

func TestOrganizationSecretConflictHidesResponse(t *testing.T) {
	_, secrets := hostedSecrets(t, func(w http.ResponseWriter, r *http.Request) {
		http.Error(w, "reflected-marker", http.StatusConflict)
	})
	spec := Secret{Name: "one", Value: "reflected-marker", Hosts: []string{"trusted.example"}, Headers: map[string]string{"X-Key": "{value}"}}
	result, err := secrets.Create(context.Background(), spec)
	if result != nil || !IsAlreadyExists(err) || strings.Contains(err.Error(), spec.Value) {
		t.Fatal("duplicate creation must return a redacted AlreadyExists error")
	}
	if err := secrets.Remove(context.Background(), organizationSecretID); !IsInvalidState(err) || strings.Contains(err.Error(), spec.Value) {
		t.Fatal("in-use deletion must return a redacted InvalidState error")
	}
}

func TestOrganizationSecretsCancelQueuedRemoval(t *testing.T) {
	_, secrets := hostedSecrets(t, func(w http.ResponseWriter, r *http.Request) {
		t.Error("cancelled removal reached the API")
		w.WriteHeader(http.StatusNoContent)
	})
	base, cancel := context.WithCancel(context.Background())
	defer cancel()
	ctx := &observedDomainContext{Context: base, checked: make(chan struct{})}
	done := make(chan error, 1)
	secrets.mu.Lock()
	go func() { done <- secrets.Remove(ctx, organizationSecretID) }()
	select {
	case <-ctx.checked:
		cancel()
		secrets.mu.Unlock()
	case <-time.After(5 * time.Second):
		secrets.mu.Unlock()
		t.Fatal("Remove did not check cancellation before waiting")
	}
	select {
	case err := <-done:
		if !errors.Is(err, context.Canceled) {
			t.Fatalf("queued Remove returned %v", err)
		}
	case <-time.After(5 * time.Second):
		t.Fatal("queued Remove did not return")
	}
}
