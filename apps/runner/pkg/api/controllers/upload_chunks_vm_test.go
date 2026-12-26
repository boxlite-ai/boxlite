//go:build boxlite_dev && boxlite_upload_vm

// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

package controllers

import (
	"archive/tar"
	"bytes"
	"context"
	"crypto/sha256"
	"encoding/json"
	"fmt"
	"io"
	"net/http"
	"net/http/httptest"
	"strconv"
	"strings"
	"testing"
	"time"

	"github.com/boxlite-ai/runner/cmd/runner/config"
	"github.com/boxlite-ai/runner/pkg/api/dto"
	client "github.com/boxlite-ai/runner/pkg/boxlite"
	"github.com/boxlite-ai/runner/pkg/runner"
	"github.com/gin-gonic/gin"
)

// Run in its own test process: the production handlers use a singleton Runner.
func TestChunkedHTTPRealVM(t *testing.T) {
	ctx, cancel := context.WithTimeout(t.Context(), 5*time.Minute)
	defer cancel()
	_, _ = config.GetConfig()
	c, err := client.NewClient(ctx, client.ClientConfig{HomeDir: t.TempDir()})
	if err != nil {
		t.Fatal(err)
	}
	defer func() {
		if err := c.Close(); err != nil {
			t.Error(err)
		}
	}()
	r, err := runner.GetInstance(nil)
	if err != nil {
		r, err = runner.GetInstance(&runner.RunnerInstanceConfig{})
		if err != nil {
			t.Fatal(err)
		}
	}
	previous := r.Boxlite
	r.Boxlite = c
	defer func() { r.Boxlite = previous }()
	const name = "uploadchunks"
	cpu, outbound := 1.0, false
	t.Logf("isolated home=%s", c.HomeDir())
	defer func() {
		cleanup, done := context.WithTimeout(context.Background(), time.Minute)
		defer done()
		if err := c.Stop(cleanup, name, false); err != nil {
			t.Logf("cleanup stop: %v", err)
		} else {
			t.Log("stopped", name)
		}
		if err := c.Destroy(cleanup, name); err != nil {
			t.Errorf("destroy: %v", err)
		} else {
			t.Log("destroyed", name)
		}
	}()
	_, _, err = c.Create(ctx, dto.CreateBoxDTO{Id: name, Image: "alpine:3.21", CpuQuota: &cpu, MemoryQuota: 1, StorageQuota: 2, OutboundEnabled: &outbound, Entrypoint: []string{"sleep"}, Cmd: []string{"infinity"}})
	if err != nil {
		t.Fatal(err)
	}
	guest := func(cmd string) string {
		t.Helper()
		res, err := c.Exec(ctx, name, "sh", "-ec", cmd)
		if err != nil {
			t.Fatal(err)
		}
		t.Logf("guest %s => exit=%d %s %s", cmd, res.ExitCode, res.StdOut, res.StdErr)
		if res.ExitCode != 0 {
			t.FailNow()
		}
		return strings.TrimSpace(res.StdOut)
	}
	boot := guest("uname -a; cat /proc/sys/kernel/random/boot_id")
	gin.SetMode(gin.TestMode)
	router := gin.New()
	router.Use(PreserveFileUploadReadWriter)
	sessions := NewFileUploadSessions(ctx, PrepareBoxliteFileUpload)
	sessions.Register(router.Group("/v1/boxes"))
	srv := httptest.NewServer(router)
	defer srv.Close()
	base := srv.URL + "/v1/boxes/" + name + "/file-uploads"
	t.Log(base)
	do := func(method, suffix string, offset int, body []byte, want int) string {
		t.Helper()
		req, err := http.NewRequestWithContext(ctx, method, base+suffix, bytes.NewReader(body))
		if err != nil {
			t.Fatal(err)
		}
		req.Header.Set(uploadOrganizationHeader, "vm-org")
		req.Header.Set(uploadPrincipalHeader, "vm-user")
		req.Header.Set("Content-Type", "application/json")
		if method == "PATCH" {
			req.Header.Set("Content-Type", "application/octet-stream")
			req.Header.Set(uploadOffsetHeader, strconv.Itoa(offset))
		}
		resp, err := srv.Client().Do(req)
		if err != nil {
			t.Fatal(err)
		}
		defer resp.Body.Close()
		data, err := io.ReadAll(resp.Body)
		if err != nil {
			t.Fatal(err)
		}
		next := resp.Header.Get(uploadOffsetHeader)
		t.Logf("%s %s offset=%d bytes=%d => %d next=%s retry=%s %s", method, req.URL.Path, offset, len(body), resp.StatusCode, next, resp.Header.Get("Retry-After"), data)
		if resp.StatusCode != want {
			t.Fatalf("want HTTP %d", want)
		}
		if method == "PATCH" && want == 204 && next != strconv.Itoa(offset+len(body)) {
			t.Fatal("unexpected next offset")
		}
		if want == 429 && resp.Header.Get("Retry-After") != "5" {
			t.Fatal("missing retry interval")
		}
		return string(data)
	}
	create := func(path string) string {
		t.Helper()
		data := do("POST", "", 0, fmt.Appendf(nil, `{"path":%q}`, path), 201)
		var created struct {
			ID    string `json:"upload_id"`
			Chunk int    `json:"chunk_size_bytes"`
		}
		if err := json.Unmarshal([]byte(data), &created); err != nil || created.ID == "" || created.Chunk != 1<<20 {
			t.Fatal(data, err)
		}
		return "/" + created.ID
	}
	check := func(id, state string, offset int, code string) {
		t.Helper()
		data := do("GET", id, 0, nil, 200)
		var got struct {
			State string
			Next  int `json:"next_offset"`
			Error struct{ Code string }
		}
		if err := json.Unmarshal([]byte(data), &got); err != nil || got.State != state || got.Next != offset || got.Error.Code != code {
			t.Fatal(data, err)
		}
	}
	payload := make([]byte, (5<<20)+137)
	for i := range payload {
		payload[i] = byte(i*31 + i/257 + i/(1<<20))
	}
	var buf bytes.Buffer
	w := tar.NewWriter(&buf)
	if err := w.WriteHeader(&tar.Header{Name: "data.bin", Size: int64(len(payload)), Mode: 0600}); err != nil {
		t.Fatal(err)
	}
	if _, err := w.Write(payload); err != nil {
		t.Fatal(err)
	}
	if err := w.Close(); err != nil {
		t.Fatal(err)
	}
	archive := buf.Bytes()
	const chunk = 1 << 20
	complete := func(id, path string) {
		t.Helper()
		for off := 0; off < len(archive); off += chunk {
			part := archive[off:min(off+chunk, len(archive))]
			do("PATCH", id, off, part, 204)
			if off == 0 {
				if !strings.Contains(do("PATCH", id, off, part, 409), "upload_offset_mismatch") {
					t.Fatal("wrong replay error")
				}
				check(id, "receiving", chunk, "")
			}
		}
		total := fmt.Appendf(nil, `{"total_bytes":%d}`, len(archive))
		do("POST", id+"/complete", 0, total, 204)
		// A matching hash alone cannot distinguish a replayed overwrite.
		guest("mv " + path + " " + path + ".saved")
		do("POST", id+"/complete", 0, total, 204)
		guest("test ! -e " + path + "; mv " + path + ".saved " + path)
		check(id, "completed", len(archive), "")
		want := fmt.Sprintf("%d\n%x  %s", len(payload), sha256.Sum256(payload), path)
		if got := guest("wc -c < " + path + "; sha256sum " + path); got != want {
			t.Fatalf("guest bytes %q want %q", got, want)
		}
	}
	complete(create("/root/first"), "/root/first")
	active := create("/root/cancel")
	for off := 0; off < 3*chunk; off += chunk {
		do("PATCH", active, off, archive[off:off+chunk], 204)
	}
	guest("for i in $(seq 1 50); do if test -s /root/cancel; then wc -c /root/cancel; exit 0; fi; sleep 0.1; done; exit 1")
	held := []string{create("/root/a"), create("/root/b"), create("/root/c")}
	if !strings.Contains(do("POST", "", 0, []byte(`{"path":"/root/full"}`), 429), "upload_capacity") {
		t.Fatal("wrong quota error")
	}
	do("DELETE", active, 0, nil, 204)
	do("DELETE", active, 0, nil, 204)
	check(active, "cancelled", 3*chunk, "upload_state_conflict")
	sessions.mu.Lock()
	s := sessions.uploads[active[1:]]
	sessions.mu.Unlock()
	for deadline := time.Now().Add(10 * time.Second); ; time.Sleep(10 * time.Millisecond) {
		s.mu.Lock()
		clean := !s.worker && !s.appending && s.queue == nil && s.copy == nil && s.box.lifetime == nil
		s.mu.Unlock()
		if clean {
			t.Log("cancel: worker exited, queue and target released")
			break
		}
		if time.Now().After(deadline) {
			t.Fatal("cancel failed to release worker")
		}
	}
	guest("ls -la /root") // Streamed entries need not be rolled back.
	replacement := create("/root/cancel")
	for _, id := range held {
		do("DELETE", id, 0, nil, 204)
	}
	complete(replacement, "/root/cancel")
	old := create("/root/old")
	do("PATCH", old, 0, archive[:chunk], 204)
	if err := c.Stop(ctx, name, false); err != nil {
		t.Fatal(err)
	}
	do("POST", "", 0, []byte(`{"path":"/root/stopped"}`), 409)
	if _, err := c.Start(ctx, name, dto.StartBoxOptions{}); err != nil {
		t.Fatal(err)
	}
	if boot == guest("uname -a; cat /proc/sys/kernel/random/boot_id") {
		t.Fatal("unchanged boot")
	}
	check(old, "cancelled", chunk, "box_stopped")
	do("PATCH", old, chunk, archive[chunk:2*chunk], 409)
	if !strings.Contains(do("POST", old+"/complete", 0, fmt.Appendf(nil, `{"total_bytes":%d}`, chunk), 409), "box_stopped") {
		t.Fatal("missing stop error")
	}
	complete(create("/root/fresh"), "/root/fresh")
}
