//go:build boxlite_integration

// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

package controllers

import (
	"bufio"
	"context"
	"encoding/json"
	"fmt"
	"io"
	"net"
	"net/http"
	"net/http/httptest"
	"net/url"
	"os"
	"path/filepath"
	"runtime"
	"strings"
	"sync"
	"testing"
	"time"

	boxlite "github.com/boxlite-ai/boxlite/sdks/go"
	"github.com/boxlite-ai/runner/pkg/api/dto"
	"github.com/boxlite-ai/runner/pkg/api/middlewares"
	runnerbox "github.com/boxlite-ai/runner/pkg/boxlite"
	"github.com/gin-gonic/gin"
)

type agentTestVM struct {
	box                   *boxlite.Box
	collection            string
	agentID, agentPath    string
	server                *httptest.Server
	waiting, observerDone <-chan struct{}
	releaseModel          func()
	stopStreams           context.CancelFunc
}

func newAgentTestVM(t *testing.T, ctx context.Context) *agentTestVM {
	t.Helper()
	binary := os.Getenv("BOXLITE_TEST_OPENCODE_BINARY")
	if binary == "" {
		t.Skip("set BOXLITE_TEST_OPENCODE_BINARY to the guest OpenCode binary")
	}
	waiting := make(chan struct{})
	answer := make(chan struct{})
	markWaiting := sync.OnceFunc(func() { close(waiting) })
	releaseModel := sync.OnceFunc(func() { close(answer) })
	model := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		var request struct {
			Stream   bool
			Messages []struct{ Content json.RawMessage }
		}
		if err := json.NewDecoder(r.Body).Decode(&request); err != nil {
			http.Error(w, "invalid model request", 400)
			return
		}
		if !request.Stream {
			w.Header().Set("Content-Type", "application/json")
			io.WriteString(w, `{"id":"c","object":"chat.completion","model":"fake-model","choices":[{"index":0,"message":{"role":"assistant","content":"title"},"finish_reason":"stop"}]}`)
			return
		}
		for _, message := range request.Messages {
			if strings.Contains(string(message.Content), "wait-for-observer") {
				markWaiting()
				select {
				case <-answer:
				case <-r.Context().Done():
					return
				}
				break
			}
		}
		w.Header().Set("Content-Type", "text/event-stream")
		io.WriteString(w, "data: "+`{"id":"c","object":"chat.completion.chunk","model":"fake-model","choices":[{"index":0,"delta":{"role":"assistant","content":"finished"},"finish_reason":null}]}`+"\n\n")
		io.WriteString(w, "data: "+`{"id":"c","object":"chat.completion.chunk","model":"fake-model","choices":[{"index":0,"delta":{},"finish_reason":"stop"}]}`+"\n\ndata: [DONE]\n\n")
	}))
	t.Cleanup(model.Close)

	clientConfig := runnerbox.ClientConfig{HomeDir: t.TempDir()}
	image := "debian:bookworm-slim"
	if registry := os.Getenv("BOXLITE_TEST_REGISTRY"); registry != "" {
		clientConfig.InsecureRegistries = []string{registry}
		image = registry + "/library/" + image
	}
	client, err := runnerbox.NewClient(ctx, clientConfig)
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() {
		shutdown, cancel := context.WithTimeout(context.Background(), 30*time.Second)
		defer cancel()
		if err := client.Shutdown(shutdown, 30*time.Second); err != nil {
			t.Error(err)
		}
		client.Close()
	})
	// Create and resolve the same public Box name the production router receives.
	const boxName = "agentTestBox"
	outbound := true
	boxID, _, err := client.Create(ctx, dto.CreateBoxDTO{
		Id: boxName, Image: image, MemoryQuota: 1, OutboundEnabled: &outbound,
		Entrypoint: []string{"sleep"}, Cmd: []string{"infinity"},
	})
	if boxID != "" {
		// Stop the detached VM before TempDir removes its runtime home and disks.
		t.Cleanup(func() {
			cleanup, cancel := context.WithTimeout(context.Background(), 30*time.Second)
			defer cancel()
			if err := client.Stop(cleanup, boxName, false); err != nil {
				t.Error(err)
			}
		})
	}
	if err != nil {
		t.Fatal(err)
	}
	box, err := client.GetBox(ctx, boxName)
	if err != nil {
		t.Fatal(err)
	}
	cfg := fmt.Sprintf(`{"provider":{"fake":{"npm":"@ai-sdk/openai-compatible","name":"Fake","options":{"baseURL":"http://host.boxlite.internal:%d/v1","apiKey":"fake"},"models":{"fake-model":{"name":"Fake"}}}},"small_model":"fake/fake-model"}`, model.Listener.Addr().(*net.TCPAddr).Port)
	configFile := filepath.Join(t.TempDir(), "opencode.json")
	if err := os.WriteFile(configFile, []byte(cfg), 0600); err != nil {
		t.Fatal(err)
	}
	if err := box.CopyInto(ctx, binary, "/usr/local/bin/opencode"); err != nil {
		t.Fatal(err)
	}
	exec, err := box.Exec(ctx, "sh", "-c", "chmod 755 /usr/local/bin/opencode && mkdir -p /root/.config/opencode")
	if err != nil || exec.ExitCode != 0 {
		t.Fatalf("prepare OpenCode: %v %v", exec, err)
	}
	if err := box.CopyInto(ctx, configFile, "/root/.config/opencode/opencode.json"); err != nil {
		t.Fatal(err)
	}
	router := gin.New()
	handler := middlewares.WithAgentPathRouting(router)
	observerDone := make(chan struct{})
	group := router.Group("/v1/boxes", AgentAuthentication("test-token"), func(c *gin.Context) {
		if strings.HasSuffix(c.Request.URL.Path, "/events") {
			defer close(observerDone)
		}
		c.Next()
	})
	streamLifetime, stopStreams := context.WithCancel(ctx)
	registerAgentRoutes(group, streamLifetime, client.GetBox)
	server := httptest.NewServer(handler)
	t.Cleanup(server.Close)
	t.Cleanup(stopStreams)
	t.Cleanup(releaseModel)
	vm := &agentTestVM{
		box:        box,
		collection: "/v1/boxes/" + boxName + "/agents",
		server:     server, waiting: waiting, observerDone: observerDone, releaseModel: releaseModel, stopStreams: stopStreams,
	}
	vm.agentID, vm.agentPath = vm.createAgent(t, ctx)
	return vm
}

func (vm *agentTestVM) request(ctx context.Context, method, path, data string) (*http.Response, error) {
	req, err := http.NewRequestWithContext(ctx, method, vm.server.URL+path, strings.NewReader(data))
	if err != nil {
		return nil, err
	}
	req.Header.Set("Authorization", "Bearer test-token")
	return vm.server.Client().Do(req)
}

// The model holds its answer until the runner finishes releasing the observer.
func TestAgentVMObserverRelease(t *testing.T) {
	verifyVMObserverRelease(t, false)
}

func TestAgentVMQuietStreamAndShutdown(t *testing.T) {
	verifyVMObserverRelease(t, true)
}

func verifyVMObserverRelease(t *testing.T, shutdown bool) {
	t.Helper()
	ctx, cancel := context.WithTimeout(t.Context(), 5*time.Minute)
	defer cancel()
	vm := newAgentTestVM(t, ctx)
	defer vm.releaseModel()
	do := func(method, path, data string, status int) *http.Response {
		t.Helper()
		resp, err := vm.request(ctx, method, path, data)
		if err != nil {
			t.Fatal(err)
		}
		if resp.StatusCode != status {
			defer resp.Body.Close()
			body, _ := io.ReadAll(resp.Body)
			t.Fatalf("%s %s: %d %s", method, path, resp.StatusCode, body)
		}
		return resp
	}
	stream := do("GET", vm.agentPath+"/events", "", 200)
	defer stream.Body.Close()
	frames := bufio.NewReader(stream.Body)
	if frame := readAgentTestFrame(t, frames); frame != ": connected\n\n" {
		t.Fatalf("ready frame %q", frame)
	}
	if shutdown {
		for {
			frame := readAgentTestFrame(t, frames)
			if frame == ": heartbeat\n\n" {
				break
			}
			if !strings.Contains(frame, "event: agent\n") {
				t.Fatalf("waiting for idle heartbeat: %q", frame)
			}
		}
	}
	sent := do("POST", vm.agentPath+"/turns", `{"text":"wait-for-observer"}`, 201)
	sent.Body.Close()
	turnPath := sent.Header.Get("Location")
	select {
	case <-vm.waiting:
	case <-ctx.Done():
		t.Fatal("model did not receive the turn before the deadline")
	}
	if shutdown {
		// A read timeout must leave the same subscription usable for the new turn.
		for {
			frame := readAgentTestFrame(t, frames)
			if frame == ": heartbeat\n\n" {
				continue
			}
			var event struct {
				AgentID string `json:"agent_id"`
				TurnID  string `json:"turn_id"`
			}
			_, record, ok := strings.Cut(frame, "event: agent\ndata: ")
			if !ok || json.Unmarshal([]byte(record), &event) != nil || event.AgentID != vm.agentID {
				t.Fatalf("event after heartbeat: %q", frame)
			}
			if event.TurnID != "" && turnPath == vm.agentPath+"/turns/"+event.TurnID {
				break
			}
		}
		vm.stopStreams()
	} else {
		stream.Body.Close()
	}
	select {
	case <-vm.observerDone:
	case <-time.After(5 * time.Second):
		t.Fatal("runner retained the observer")
	}
	if shutdown {
		tail, err := io.ReadAll(frames)
		if err != nil || !strings.Contains(string(tail), "event: error\n") || !strings.Contains(string(tail), `"code":"upstream_unavailable"`) {
			t.Fatalf("shutdown response %q, %v", tail, err)
		}
	}
	runtime.GC()
	vm.releaseModel()
	for {
		resp := do("GET", turnPath, "", 200)
		var snapshot struct {
			Status string
			Result *struct{ Text string }
		}
		err := json.NewDecoder(resp.Body).Decode(&snapshot)
		resp.Body.Close()
		if err != nil {
			t.Fatal(err)
		}
		switch snapshot.Status {
		case "completed":
			if snapshot.Result == nil || snapshot.Result.Text != "finished" {
				t.Fatalf("unexpected turn result: %+v", snapshot.Result)
			}
			return
		case "queued", "running":
		default:
			t.Fatalf("unexpected turn status %s", snapshot.Status)
		}
		select {
		case <-ctx.Done():
			t.Fatal(ctx.Err())
		case <-time.After(250 * time.Millisecond):
		}
	}
}

func (vm *agentTestVM) createAgent(t *testing.T, ctx context.Context) (string, string) {
	t.Helper()
	response, err := vm.request(ctx, http.MethodPost, vm.collection, `{"agent":"opencode","options":{"config":{"model":"fake/fake-model"}}}`)
	if err != nil {
		t.Fatal(err)
	}
	defer response.Body.Close()
	type agentIdentity struct {
		ID    string
		Agent string
	}
	var resource agentIdentity
	if err := json.NewDecoder(response.Body).Decode(&resource); err != nil || response.StatusCode != http.StatusCreated || resource.ID == "" || resource.Agent != "opencode" {
		t.Fatalf("create agent: HTTP %d resource=%+v decode=%v", response.StatusCode, resource, err)
	}
	location := response.Header.Get("Location")
	if location != vm.collection+"/"+resource.ID {
		t.Fatalf("unexpected agent Location %q for %q", location, resource.ID)
	}
	get, err := vm.request(ctx, http.MethodGet, location, "")
	if err != nil {
		t.Fatal(err)
	}
	defer get.Body.Close()
	var observed agentIdentity
	if err := json.NewDecoder(get.Body).Decode(&observed); err != nil || get.StatusCode != http.StatusOK || observed != resource {
		t.Fatalf("get agent: HTTP %d resource=%+v decode=%v", get.StatusCode, observed, err)
	}
	return resource.ID, location
}

// Seed a native child to verify root discovery and recursive deletion via Runner.
func (vm *agentTestVM) createNativeChild(t *testing.T, ctx context.Context, parentID string) string {
	t.Helper()
	password, err := vm.box.Exec(ctx, "/usr/local/bin/opencode", "service", "get", "password")
	if err != nil || password.ExitCode != 0 {
		t.Fatalf("read fixture service credential: %v", err)
	}
	network, err := vm.box.Network()
	if err != nil {
		t.Fatal(err)
	}
	transport := &http.Transport{DialContext: func(ctx context.Context, _, _ string) (net.Conn, error) {
		tunnel, err := network.Tunnel(ctx, &net.TCPAddr{Port: 47096}, boxlite.DefaultTunnelOptions())
		if err != nil {
			return nil, err
		}
		defer tunnel.Close()
		return tunnel.Connect(ctx)
	}}
	defer transport.CloseIdleConnections()
	body, err := json.Marshal(map[string]any{"parentID": parentID, "model": map[string]string{"providerID": "fake", "id": "fake-model"}})
	if err != nil {
		t.Fatal(err)
	}
	req, err := http.NewRequestWithContext(ctx, http.MethodPost, "http://localhost/api/session", strings.NewReader(string(body)))
	if err != nil {
		t.Fatal(err)
	}
	req.Header.Set("Content-Type", "application/json")
	req.SetBasicAuth("opencode", strings.TrimSpace(password.Stdout))
	resp, err := transport.RoundTrip(req)
	if err != nil {
		t.Fatal(err)
	}
	defer resp.Body.Close()
	var child struct{ Data struct{ ID, ParentID string } }
	if err := json.NewDecoder(resp.Body).Decode(&child); err != nil || resp.StatusCode/100 != 2 || child.Data.ParentID != parentID || child.Data.ID == "" {
		t.Fatalf("native child: HTTP %d, decode %v", resp.StatusCode, err)
	}
	return child.Data.ID
}

func TestAgentVMLifecycle(t *testing.T) {
	ctx, cancel := context.WithTimeout(t.Context(), 5*time.Minute)
	defer cancel()
	vm := newAgentTestVM(t, ctx)
	defer vm.releaseModel()
	call := func(method, path, input string, status int, value any) {
		t.Helper()
		response, err := vm.request(ctx, method, path, input)
		if err != nil {
			t.Fatal(err)
		}
		defer response.Body.Close()
		body, err := io.ReadAll(response.Body)
		if err != nil || response.StatusCode != status {
			t.Fatalf("%s %s: %d %s %v", method, path, response.StatusCode, body, err)
		}
		if value != nil {
			if err := json.Unmarshal(body, value); err != nil {
				t.Fatal(err)
			}
		}
	}
	otherID, otherPath := vm.createAgent(t, ctx)
	childPath := vm.collection + "/" + vm.createNativeChild(t, ctx, otherID)
	var first, second boxlite.AgentListPage
	call("GET", vm.collection+"?pageSize=1", "", 200, &first)
	if len(first.Agents) != 1 || first.NextPageToken == "" {
		t.Fatalf("first page: %+v", first)
	}
	call("GET", vm.collection+"?pageSize=1&pageToken="+url.QueryEscape(first.NextPageToken), "", 200, &second)
	if len(second.Agents) != 1 || second.NextPageToken != "" {
		t.Fatalf("second page: %+v", second)
	}
	ids := map[string]bool{first.Agents[0].ID: true, second.Agents[0].ID: true}
	if !ids[vm.agentID] || !ids[otherID] {
		t.Fatalf("listed agents: %v", ids)
	}
	var running, queued, toDelete, childTurn struct{ ID string }
	call("POST", vm.agentPath+"/turns", `{"text":"wait-for-observer"}`, 201, &running)
	select {
	case <-vm.waiting:
	case <-ctx.Done():
		t.Fatal(ctx.Err())
	}
	call("POST", vm.agentPath+"/turns", `{"text":"second input"}`, 201, &queued)
	var turns boxlite.AgentTurnListPage
	call("GET", vm.agentPath+"/turns?pageSize=1", "", 200, &turns)
	if len(turns.Turns) != 1 || turns.Turns[0].ID != queued.ID || turns.Turns[0].InputPreview != "second input" || turns.Turns[0].Status != boxlite.AgentTurnQueued || turns.NextPageToken == "" {
		t.Fatalf("queued page: %+v", turns)
	}
	waitStatus := func(path, status string) {
		t.Helper()
		for {
			var state struct{ Status string }
			call("GET", path, "", 200, &state)
			if state.Status == status {
				return
			}
			select {
			case <-time.After(100 * time.Millisecond):
			case <-ctx.Done():
				t.Fatal(ctx.Err())
			}
		}
	}
	call("POST", otherPath+"/turns", `{"text":"wait-for-observer"}`, 201, &toDelete)
	waitStatus(otherPath+"/turns/"+toDelete.ID, "running")
	call("POST", childPath+"/turns", `{"text":"wait-for-observer"}`, 201, &childTurn)
	waitStatus(childPath+"/turns/"+childTurn.ID, "running")
	call("DELETE", otherPath, "", 204, nil)
	call("GET", otherPath, "", 404, nil)
	call("GET", childPath, "", 404, nil)
	vm.releaseModel()
	waitStatus(vm.agentPath+"/turns/"+queued.ID, "completed")
	var older boxlite.AgentTurnListPage
	call("GET", vm.agentPath+"/turns?pageSize=1&pageToken="+url.QueryEscape(turns.NextPageToken), "", 200, &older)
	if len(older.Turns) != 1 || older.Turns[0].ID != running.ID || older.NextPageToken != "" {
		t.Fatalf("page after delivery: %+v", older)
	}
	call("DELETE", vm.agentPath, "", 204, nil)
	var empty boxlite.AgentListPage
	call("GET", vm.collection, "", 200, &empty)
	if empty.Agents == nil || len(empty.Agents) != 0 {
		t.Fatalf("after delete: %+v", empty)
	}
}
