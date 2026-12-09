package server

import (
	"bufio"
	"bytes"
	"context"
	"encoding/base64"
	"encoding/json"
	"fmt"
	"io"
	"log/slog"
	"net"
	"net/http"
	"net/http/httptest"
	"os"
	"strconv"
	"strings"
	"sync"
	"testing"
	"testing/iotest"
	"time"

	"github.com/boxlite-ai/secret-server/internal/database"
	"github.com/boxlite-ai/secret-server/internal/encryption"
	"github.com/boxlite-ai/secret-server/internal/testdb"
	"github.com/jackc/pgx/v5"
	"github.com/jackc/pgx/v5/pgxpool"
)

// TestIntegration exercises authentication, HTTP contracts, and persistence together.
func TestIntegration(t *testing.T) {
	dsn := os.Getenv("SECRET_TEST_DATABASE_URL")
	if dsn == "" {
		t.Skip("set SECRET_TEST_DATABASE_URL for PostgreSQL tests")
	}
	ctx, cancel := context.WithTimeout(context.Background(), time.Minute)
	defer cancel()
	admin, err := pgxpool.New(ctx, dsn)
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(admin.Close)
	_, testURL := testdb.Create(t, ctx, admin, dsn, false)
	pool, err := pgxpool.New(ctx, testURL)
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(pool.Close)
	if err := database.Migrate(ctx, pool); err != nil {
		t.Fatal(err)
	}
	provider, err := encryption.NewEnvKeyProvider("env:test", base64.StdEncoding.EncodeToString(make([]byte, 32)))
	if err != nil {
		t.Fatal(err)
	}
	cipher, err := encryption.NewCipher(provider)
	if err != nil {
		t.Fatal(err)
	}
	var logs bytes.Buffer
	previous := slog.Default()
	slog.SetDefault(slog.New(slog.NewTextHandler(&logs, nil)))
	t.Cleanup(func() { slog.SetDefault(previous) })
	config := Config{Role: "write", AuthMode: "dev", DevToken: "token"}
	handler := routes(config, pool.Ping, nil, nil, writeRoutes(pool, cipher))
	call := func(method, path, body, token, contentType string) *httptest.ResponseRecorder {
		t.Helper()
		req := httptest.NewRequest(method, path, strings.NewReader(body))
		if token != "" {
			req.Header.Set("Authorization", "Bearer "+token)
		}
		if contentType != "" {
			req.Header.Set("Content-Type", contentType)
		}
		w := httptest.NewRecorder()
		handler.ServeHTTP(w, req)
		return w
	}
	const path = "/internal/v1/boxes/Box123456789/secrets"
	const org = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa"
	type wireSecret struct {
		Name        string            `json:"name"`
		Value       string            `json:"value"`
		Hosts       []string          `json:"hosts"`
		Headers     map[string]string `json:"headers"`
		Placeholder string            `json:"placeholder"`
	}
	first := wireSecret{"API-KEY", "private-value-marker", []string{"EXAMPLE.com", "example.com"}, map[string]string{"Authorization": "template-marker {value}"}, "placeholder-marker"}
	second := wireSecret{"SECOND", "second-value", []string{"second.example"}, map[string]string{"X-Key": "{value}"}, "other"}
	encode := func(orgID string, secrets []wireSecret) string {
		t.Helper()
		body, err := json.Marshal(struct {
			OrgID     string       `json:"org_id"`
			CreatedBy string       `json:"created_by"`
			Secrets   []wireSecret `json:"secrets"`
		}{orgID, "creator", secrets})
		if err != nil {
			t.Fatal(err)
		}
		return string(body)
	}
	post := func(body string) *httptest.ResponseRecorder {
		return call(http.MethodPost, path, body, "token", "application/json")
	}
	assertCode := func(w *httptest.ResponseRecorder, status int, code string) {
		t.Helper()
		var body struct {
			Code string `json:"code"`
		}
		if err := json.Unmarshal(w.Body.Bytes(), &body); err != nil || w.Code != status || body.Code != code {
			t.Fatalf("status=%d body=%s, want %d %s", w.Code, w.Body.String(), status, code)
		}
	}
	t.Run("organization creation and metadata-only resolution", func(t *testing.T) {
		const otherOrg = "bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb"
		orgPath := func(id string) string { return "/internal/v1/organizations/" + id + "/secrets" }
		request := func(id, suffix, body string) *httptest.ResponseRecorder {
			return call(http.MethodPost, orgPath(id)+suffix, body, "token", "application/json")
		}
		data, err := json.Marshal(map[string]any{"created_by": "creator", "secret": first})
		if err != nil {
			t.Fatal(err)
		}
		assertCode(call(http.MethodPost, orgPath(org), string(data), "wrong", "application/json"), 401, "unauthorized")
		created := request(org, "", string(data))
		var reply map[string]string
		if created.Code != 201 || json.Unmarshal(created.Body.Bytes(), &reply) != nil || len(reply) != 2 || reply["name"] != first.Name || !isUUID(reply["id"]) {
			t.Fatalf("invalid organization secret creation response, status %d", created.Code)
		}
		var encrypted bool
		if err := pool.QueryRow(ctx, "SELECT scope='org' AND box_id IS NULL AND ciphertext <> $2 AND organization_id=$3 FROM secret WHERE id=$1", reply["id"], []byte(first.Value), org).Scan(&encrypted); err != nil || !encrypted {
			t.Fatalf("expected encrypted organization row: %v", err)
		}
		assertCode(request(org, "", strings.Replace(string(data), first.Name, "api_key", 1)), 409, "secret_name_conflict")
		resolve := `{"names":["api_key"]}`
		missing := request(otherOrg, "/resolve", resolve)
		assertCode(missing, 404, "secret_not_found")
		found := request(org, "/resolve", resolve)
		var refs struct {
			Secrets []map[string]json.RawMessage `json:"secrets"`
		}
		if found.Code != 200 || json.Unmarshal(found.Body.Bytes(), &refs) != nil || len(refs.Secrets) != 1 {
			t.Fatal("expected one resolved secret")
		}
		metadata := refs.Secrets[0]
		if len(metadata) != 5 || string(metadata["id"]) != strconv.Quote(reply["id"]) || string(metadata["name"]) != strconv.Quote(first.Name) || metadata["hosts"] == nil || metadata["headers"] == nil || string(metadata["placeholder"]) != strconv.Quote(first.Placeholder) || strings.Contains(found.Body.String(), first.Value) {
			t.Fatal("resolution must return only identity and routing policy")
		}
		if request(otherOrg, "", string(data)).Code != 201 {
			t.Fatal("another organization must be able to reuse the name")
		}
		if _, err := pool.Exec(ctx, "UPDATE secret SET disabled_at=now() WHERE id=$1", reply["id"]); err != nil {
			t.Fatal(err)
		}
		disabled := request(org, "/resolve", resolve)
		if disabled.Code != missing.Code || disabled.Body.String() != missing.Body.String() {
			t.Fatal("unavailable names must be indistinguishable")
		}
		resource := orgPath(org) + "/" + reply["id"]
		get := func(path string) *httptest.ResponseRecorder { return call(http.MethodGet, path, "", "token", "") }
		for _, method := range []string{http.MethodGet, http.MethodHead, http.MethodDelete} {
			target := resource
			if method == http.MethodGet {
				target = orgPath(org) + "?limit=1"
			}
			assertCode(call(method, target, "", "wrong", ""), 401, "unauthorized")
		}
		list := get(orgPath(org) + "?limit=1")
		var page struct {
			Secrets []map[string]json.RawMessage `json:"secrets"`
		}
		if list.Code != 200 || list.Header().Get("Cache-Control") != "no-store" || json.Unmarshal(list.Body.Bytes(), &page) != nil || len(page.Secrets) != 1 {
			t.Fatal("expected one organization secret")
		}
		want, err := json.Marshal(map[string]any{"id": reply["id"], "name": first.Name, "hosts": first.Hosts, "headers": first.Headers, "placeholder": first.Placeholder})
		if err != nil {
			t.Fatal(err)
		}
		if got, err := json.Marshal(page.Secrets[0]); err != nil || !bytes.Equal(got, want) {
			t.Fatal("expected exactly the stored identity, hosts, header templates and placeholder")
		}
		empty := get(orgPath(org) + "?limit=1&after=" + reply["id"])
		if empty.Code != 200 || strings.TrimSpace(empty.Body.String()) != `{"secrets":[]}` {
			t.Fatal("expected empty final page")
		}
		assertCode(get(orgPath(org)+"?limit=1002"), 422, "invalid_page")
		assertCode(get(orgPath(org)+"?limit=1&after=bad"), 422, "invalid_page")
		head := func(path string) int { return call(http.MethodHead, path, "", "token", "").Code }
		remove := func(path string) int { return call(http.MethodDelete, path, "", "token", "").Code }
		foreign := orgPath(otherOrg) + "/" + reply["id"]
		if head(foreign) != 404 || remove(foreign) != 204 || head(resource) != 204 {
			t.Fatal("foreign deletion changed the owner")
		}
		private := call(http.MethodPost, "/internal/v1/boxes/BoxListScope/secrets", encode(org, []wireSecret{second}), "token", "application/json")
		var privateID string
		if private.Code != 201 || pool.QueryRow(ctx, "SELECT id::text FROM secret WHERE box_id='BoxListScope'").Scan(&privateID) != nil {
			t.Fatal("could not create private secret")
		}
		privatePath := orgPath(org) + "/" + privateID
		if head(privatePath) != 404 || remove(privatePath) != 204 || get(orgPath(org)+"?limit=100").Body.String() != list.Body.String() {
			t.Fatal("box-owned secret appeared in organization management")
		}
		var exists bool
		if err := pool.QueryRow(ctx, "SELECT EXISTS (SELECT FROM secret WHERE id=$1)", privateID).Scan(&exists); err != nil || !exists {
			t.Fatal("box-owned secret was deleted")
		}
		if remove(resource) != 204 || remove(resource) != 204 || head(resource) != 404 {
			t.Fatal("expected idempotent scoped deletion")
		}
		recreated := request(org, "", string(data))
		var replacement map[string]string
		if recreated.Code != 201 || json.Unmarshal(recreated.Body.Bytes(), &replacement) != nil || replacement["id"] == reply["id"] || remove(resource) != 204 || request(org, "/resolve", resolve).Code != 200 {
			t.Fatal("stale deletion affected recreated name")
		}

	})
	t.Run("organization secret request validation", func(t *testing.T) {
		const collection = "/internal/v1/organizations/" + org + "/secrets"
		const badOwner = "/internal/v1/organizations/bad/secrets"
		const resolve = collection + "/resolve"
		tooManyNames := `{"names":[` + strings.Repeat(`"a",`, 64) + `"a"]}`
		for _, tc := range []struct {
			name, method, path, body string
			status                   int
			code, field              string
		}{
			{"list invalid owner", "GET", badOwner + "?limit=1", "", 422, "org_id_invalid", "org_id"},
			{"create invalid owner", "POST", badOwner, "{}", 422, "org_id_invalid", "org_id"},
			{"check invalid ID", "HEAD", collection + "/bad", "", 422, "", ""},
			{"delete invalid owner", "DELETE", badOwner + "/" + org, "", 422, "invalid_secret_owner", "path"},
			{"create unexpected field", "POST", collection, `{"org_id":"other"}`, 400, "malformed_json", ""},
			{"create missing creator", "POST", collection, `{"secret":{}}`, 422, "created_by_invalid", "created_by"},
			{"resolve oversize body", "POST", resolve, strings.Repeat("x", maxTransferBody+1), 413, "payload_too_large", ""},
			{"resolve unexpected field", "POST", resolve, `{"name":"a"}`, 400, "malformed_json", ""},
			{"resolve empty batch", "POST", resolve, `{"names":[]}`, 422, "invalid_count", "names"},
			{"resolve over 64 names", "POST", resolve, tooManyNames, 422, "invalid_count", "names"},
			{"resolve empty name", "POST", resolve, `{"names":[""]}`, 422, "name_invalid", "names"},
			{"resolve equivalent names", "POST", resolve, `{"names":["api-key","API_KEY"]}`, 422, "name_invalid", "names"},
		} {
			t.Run(tc.name, func(t *testing.T) {
				w := call(tc.method, tc.path, tc.body, "token", "application/json")
				if w.Code != tc.status {
					t.Fatalf("status = %d, want %d", w.Code, tc.status)
				}
				if tc.method == http.MethodHead {
					return
				}
				var problem struct{ Code, Field string }
				if err := json.Unmarshal(w.Body.Bytes(), &problem); err != nil || problem.Code != tc.code || problem.Field != tc.field {
					t.Fatalf("problem = %+v, error = %v; want %s %q", problem, err, tc.code, tc.field)
				}
			})
		}
	})
	t.Run("retirement is scoped and prevents delayed transfers", func(t *testing.T) {
		const otherOrg = "bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb"
		forget := func(boxID, orgID string) *httptest.ResponseRecorder {
			r := httptest.NewRequest(http.MethodDelete, "/internal/v1/boxes/"+boxID+"/secrets", nil)
			r.Header.Set("Authorization", "Bearer token")
			r.Header.Set("X-Boxlite-Organization-Id", orgID)
			w := httptest.NewRecorder()
			handler.ServeHTTP(w, r)
			return w
		}
		const a, b = "BoxRetire001", "BoxRetire002"
		assertCode(forget(a, ""), 422, "org_id_invalid")
		assertCode(forget("bad", org), 422, "box_id_invalid")
		write := func(id string) *httptest.ResponseRecorder {
			return call(http.MethodPost, "/internal/v1/boxes/"+id+"/secrets", encode(org, []wireSecret{second}), "token", "application/json")
		}
		if write(a).Code != 201 || write(b).Code != 201 {
			t.Fatal("box transfer failed")
		}
		if forget(a, otherOrg).Code != 204 || write(a).Code != 200 {
			t.Fatal("foreign cleanup affected owner")
		}
		for range 2 {
			if forget(a, org).Code != 204 {
				t.Fatal("repeated cleanup failed")
			}
		}
		assertCode(write(a), 409, "box_retired")
		var remaining []string
		rows, err := pool.Query(ctx, "SELECT box_id FROM secret WHERE box_id=ANY($1) ORDER BY box_id", []string{a, b})
		if err != nil {
			t.Fatal(err)
		}
		remaining, err = pgx.CollectRows(rows, pgx.RowTo[string])
		if err != nil || len(remaining) != 1 || remaining[0] != b {
			t.Fatalf("unexpected remaining box owners: %v", remaining)
		}
		if forget("BoxLateWrite", org).Code != 204 {
			t.Fatal("retirement before transfer failed")
		}
		assertCode(write("BoxLateWrite"), 409, "box_retired")
	})
	assertCode(call(http.MethodPost, path, "not json", "wrong", "application/json"), 401, "unauthorized")
	assertCode(call(http.MethodPost, path, "{}", "token", "text/plain"), 415, "unsupported_media_type")
	assertCode(post(`{"secrets":[]}`), 400, "malformed_json")
	assertCode(post(`{"org_id":"a","org_id":"b","secrets":[{}]}`), 400, "malformed_json")
	assertCode(post(strings.Repeat("x", maxTransferBody+1)), 413, "payload_too_large")
	validBody := encode(org, []wireSecret{first})
	for i, tc := range []struct{ name, before, after string }{
		{"organization alias", `"org_id":`, `"org_id":"bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb","ORG_ID":`},
		{"value alias", `"value":`, `"value":"synthetic","VALUE":`},
		{"incorrect case alone", `"org_id":`, `"ORG_ID":`},
		{"invalid UTF-8", first.Value, "\xff"},
		{"unpaired high surrogate", first.Value, `\uD800`},
		{"unpaired low surrogate", first.Value, `\uDC00`},
	} {
		t.Run(tc.name, func(t *testing.T) {
			boxID := fmt.Sprintf("Box%09d", 333333330+i)
			badPath := "/internal/v1/boxes/" + boxID + "/secrets"
			w := call(http.MethodPost, badPath, strings.Replace(validBody, tc.before, tc.after, 1), "token", "application/json")
			var problem struct{ Code string }
			if err := json.Unmarshal(w.Body.Bytes(), &problem); err != nil || w.Code != 400 || problem.Code != "malformed_json" {
				t.Errorf("status=%d code=%q decode error=%v", w.Code, problem.Code, err)
			}
			var count int
			if err := pool.QueryRow(ctx, "SELECT count(*) FROM secret WHERE box_id=$1", boxID).Scan(&count); err != nil || count != 0 {
				t.Errorf("rejected request left %d rows: %v", count, err)
			}
		})
	}
	invalid := first
	invalid.Value = "bad\rvalue"
	assertCode(post(encode(org, []wireSecret{invalid})), 422, "value_invalid")

	for _, field := range []string{"hosts", "placeholder"} {
		t.Run("NUL in "+field, func(t *testing.T) {
			invalid := second
			if field == "hosts" {
				invalid.Hosts = []string{"second.example", "bad\x00host"}
			} else {
				invalid.Placeholder = "before\x00after"
			}
			w := post(encode(org, []wireSecret{first, invalid}))
			var problem struct {
				Code  string `json:"code"`
				Field string `json:"field"`
			}
			err := json.Unmarshal(w.Body.Bytes(), &problem)
			if err != nil || w.Code != 422 || problem.Code != field+"_invalid" || problem.Field != "secrets[1]."+field {
				t.Errorf("status=%d code=%q field=%q decode error=%v", w.Code, problem.Code, problem.Field, err)
			}
			var count int
			if err := pool.QueryRow(ctx, "SELECT count(*) FROM secret WHERE box_id=$1", "Box123456789").Scan(&count); err != nil || count != 0 {
				t.Fatalf("rejected batch left %d rows: %v", count, err)
			}
		})
	}

	created := post(encode(org, []wireSecret{first, second}))
	var response struct {
		Secrets []struct {
			Name string `json:"name"`
			ID   string `json:"secret_id"`
		} `json:"secrets"`
	}
	if err := json.Unmarshal(created.Body.Bytes(), &response); err != nil || created.Code != 201 || len(response.Secrets) != 2 {
		t.Fatalf("create: %d %s", created.Code, created.Body.String())
	}
	firstID := response.Secrets[0].ID
	if !isUUID(firstID) {
		t.Fatalf("bad returned id %q", firstID)
	}
	for _, forbidden := range []string{"private-value-marker", "ciphertext", "encrypted_dek", "template-marker", "placeholder-marker"} {
		if strings.Contains(created.Body.String(), forbidden) {
			t.Fatalf("create response exposed %q", forbidden)
		}
	}
	metadata := call(http.MethodGet, "/internal/v1/secrets/"+firstID, "", "token", "")
	if metadata.Code != 200 {
		t.Fatalf("metadata: %d %s", metadata.Code, metadata.Body.String())
	}
	for _, forbidden := range []string{"private-value-marker", "ciphertext", "encrypted_dek"} {
		if strings.Contains(metadata.Body.String(), forbidden) {
			t.Fatalf("metadata exposed %q", forbidden)
		}
	}
	assertCode(call(http.MethodGet, "/internal/v1/secrets/bad", "", "token", ""), 422, "secret_id_invalid")
	assertCode(call(http.MethodGet, "/internal/v1/secrets/10000000-0000-4000-8000-000000000099", "", "token", ""), 404, "secret_not_found")
	for _, tc := range []struct {
		method, path, code, allow string
		status                    int
	}{
		{http.MethodGet, "/internal/v1/missing", "not_found", "", 404},
		{http.MethodGet, path, "method_not_allowed", "POST, DELETE", 405},
		{http.MethodPost, "/internal/v1/secrets/" + firstID, "method_not_allowed", "GET, HEAD", 405},
	} {
		w := call(tc.method, tc.path, "", "token", "")
		var problem struct{ Code string }
		if err := json.Unmarshal(w.Body.Bytes(), &problem); err != nil || w.Code != tc.status || problem.Code != tc.code ||
			w.Header().Get("Content-Type") != "application/problem+json" || w.Header().Get("Allow") != tc.allow {
			t.Errorf("%s %s: status=%d code=%q headers=%v decode error=%v", tc.method, tc.path, w.Code, problem.Code, w.Header(), err)
		}
	}
	t.Run("metadata deadline releases its connection", func(t *testing.T) {
		guard, err := pool.Begin(ctx)
		if err != nil {
			t.Fatal(err)
		}
		defer guard.Rollback(ctx)
		if _, err := guard.Exec(ctx, "LOCK TABLE secret IN ACCESS EXCLUSIVE MODE"); err != nil {
			t.Fatal(err)
		}
		if _, err := guard.Exec(ctx, "SET LOCAL idle_in_transaction_session_timeout = '4s'"); err != nil {
			t.Fatal(err)
		}
		w := call(http.MethodGet, "/internal/v1/secrets/"+firstID, "", "token", "")
		var problem struct{ Code string }
		if err := json.Unmarshal(w.Body.Bytes(), &problem); err != nil || w.Code != 503 || problem.Code != "request_timeout" {
			t.Errorf("metadata deadline: status=%d code=%q decode error=%v", w.Code, problem.Code, err)
		}
		waitForPoolConnections(t, pool, 1)
	})

	reordered := first
	reordered.Hosts = []string{"example.COM"}
	reordered.Headers = map[string]string{"authorization": "template-marker {value}"}
	retry := post(encode(strings.ToUpper(org), []wireSecret{reordered}))
	if retry.Code != 200 {
		t.Fatalf("retry: %d %s", retry.Code, retry.Body.String())
	}
	var again struct {
		Secrets []struct {
			ID string `json:"secret_id"`
		} `json:"secrets"`
	}
	if err := json.Unmarshal(retry.Body.Bytes(), &again); err != nil || len(again.Secrets) != 1 || again.Secrets[0].ID != firstID {
		t.Fatalf("retry id: %s", retry.Body.String())
	}
	for _, mutate := range []func(*wireSecret){
		func(s *wireSecret) { s.Value = "different" },
		func(s *wireSecret) { s.Name = "API_KEY" },
		func(s *wireSecret) { s.Hosts = []string{"different.example"} },
		func(s *wireSecret) { s.Headers = map[string]string{"Authorization": "changed {value}"} },
		func(s *wireSecret) {
			s.Headers = map[string]string{"Authorization": "template-marker {value}", "X-Extra": "{value}"}
		},
		func(s *wireSecret) { s.Placeholder = "changed" },
	} {
		changed := first
		mutate(&changed)
		assertCode(post(encode(org, []wireSecret{changed})), 409, "secret_conflict")
	}
	added := first
	added.Name = "THIRD"
	assertCode(post(encode(org, []wireSecret{added})), 409, "box_secrets_exist")
	assertCode(post(encode("bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb", []wireSecret{added})), 409, "box_org_mismatch")
	var count int
	if err := pool.QueryRow(ctx, "SELECT count(*) FROM secret WHERE box_id=$1", "Box123456789").Scan(&count); err != nil || count != 2 {
		t.Fatalf("row count %d: %v", count, err)
	}

	concurrentPath := "/internal/v1/boxes/Box222222222/secrets"
	concurrentBody := encode(org, []wireSecret{first})
	responses := make(chan *httptest.ResponseRecorder, 2)
	var wg sync.WaitGroup
	for i := 0; i < 2; i++ {
		wg.Add(1)
		go func() {
			defer wg.Done()
			responses <- call(http.MethodPost, concurrentPath, concurrentBody, "token", "application/json")
		}()
	}
	wg.Wait()
	left, right := <-responses, <-responses
	var leftBody, rightBody struct {
		Secrets []struct {
			ID string `json:"secret_id"`
		} `json:"secrets"`
	}
	if err := json.Unmarshal(left.Body.Bytes(), &leftBody); err != nil {
		t.Fatal(err)
	}
	if err := json.Unmarshal(right.Body.Bytes(), &rightBody); err != nil {
		t.Fatal(err)
	}
	statusesOK := left.Code == http.StatusCreated && right.Code == http.StatusOK || left.Code == http.StatusOK && right.Code == http.StatusCreated
	if len(leftBody.Secrets) != 1 || len(rightBody.Secrets) != 1 || leftBody.Secrets[0].ID != rightBody.Secrets[0].ID || !statusesOK {
		t.Fatalf("concurrent transfers: %d %s / %d %s", left.Code, left.Body.String(), right.Code, right.Body.String())
	}

	t.Run("different first transfers serialize", func(t *testing.T) {
		const boxID = "Box444444444"
		path := "/internal/v1/boxes/" + boxID + "/secrets"
		if pool.Config().MaxConns < 2 {
			t.Skip("competing transactions require two service connections")
		}
		// The two transfers may occupy every service connection.
		observer, err := pgx.ConnectConfig(ctx, pool.Config().ConnConfig)
		if err != nil {
			t.Fatal(err)
		}
		defer observer.Close(ctx)
		guard, err := observer.Begin(ctx)
		if err != nil {
			t.Fatal(err)
		}
		var workers sync.WaitGroup
		defer workers.Wait()
		defer guard.Rollback(ctx)
		if _, err := guard.Exec(ctx, "LOCK TABLE secret IN ACCESS EXCLUSIVE MODE"); err != nil {
			t.Fatal(err)
		}
		responses := make(chan *httptest.ResponseRecorder, 2)
		for _, secret := range []wireSecret{first, second} {
			body := encode(org, []wireSecret{secret})
			workers.Go(func() { responses <- call(http.MethodPost, path, body, "token", "application/json") })
		}
		wait, stop := context.WithTimeout(ctx, 2*time.Second)
		defer stop()
		ticker := time.NewTicker(10 * time.Millisecond)
		defer ticker.Stop()
		for {
			var waiting bool
			err := guard.QueryRow(wait, `SELECT EXISTS (SELECT FROM pg_locks WHERE locktype='advisory' AND NOT granted AND database=(SELECT oid FROM pg_database WHERE datname=current_database()))`).Scan(&waiting)
			if err != nil {
				t.Fatalf("wait for competing transfer to reach the advisory lock: %v", err)
			}
			if waiting {
				break
			}
			select {
			case <-wait.Done():
				t.Fatal("no competing transfer reached the advisory lock")
			case <-ticker.C:
			}
		}
		if err := guard.Rollback(ctx); err != nil {
			t.Fatal(err)
		}
		winner, conflict := <-responses, <-responses
		if conflict.Code == 201 {
			winner, conflict = conflict, winner
		}
		if winner.Code != 201 {
			t.Errorf("winning transfer status = %d", winner.Code)
		}
		var problem struct{ Code string }
		if err := json.Unmarshal(conflict.Body.Bytes(), &problem); err != nil || conflict.Code != 409 || problem.Code != "box_secrets_exist" {
			t.Errorf("competing transfer: status=%d code=%q decode error=%v", conflict.Code, problem.Code, err)
		}
		var count int
		if err := pool.QueryRow(ctx, "SELECT count(*) FROM secret WHERE box_id=$1", boxID).Scan(&count); err != nil || count != 1 {
			t.Errorf("competing transfers left %d rows: %v", count, err)
		}
	})

	t.Run("write deadline releases its connection", func(t *testing.T) {
		guard, err := pool.Begin(ctx)
		if err != nil {
			t.Fatal(err)
		}
		defer guard.Rollback(ctx)
		if _, err := guard.Exec(ctx, "LOCK TABLE secret IN ACCESS EXCLUSIVE MODE"); err != nil {
			t.Fatal(err)
		}
		const boxID = "Box555555555"
		requestCtx, cancel := context.WithTimeout(ctx, 300*time.Millisecond)
		defer cancel()
		r := httptest.NewRequestWithContext(requestCtx, http.MethodPost, "/internal/v1/boxes/"+boxID+"/secrets", strings.NewReader(validBody))
		r.Header.Set("Authorization", "Bearer token")
		r.Header.Set("Content-Type", "application/json")
		w := httptest.NewRecorder()
		handler.ServeHTTP(w, r)
		var problem struct{ Code string }
		if err := json.Unmarshal(w.Body.Bytes(), &problem); err != nil || w.Code != 503 || problem.Code != "request_timeout" {
			t.Errorf("write deadline: status=%d code=%q decode error=%v", w.Code, problem.Code, err)
		}
		waitForPoolConnections(t, pool, 1)
		if err := guard.Rollback(ctx); err != nil {
			t.Fatal(err)
		}
		var count int
		if err := pool.QueryRow(ctx, "SELECT count(*) FROM secret WHERE box_id=$1", boxID).Scan(&count); err != nil || count != 0 {
			t.Errorf("timed-out transfer left %d rows: %v", count, err)
		}
	})

	other := routes(Config{Role: "fetch", AuthMode: "dev", DevToken: "token"}, pool.Ping, nil, nil, writeRoutes(pool, cipher))
	req := httptest.NewRequest(http.MethodPost, path, strings.NewReader(encode(org, []wireSecret{first})))
	req.Header.Set("Authorization", "Bearer token")
	w := httptest.NewRecorder()
	other.ServeHTTP(w, req)
	if w.Code != 404 {
		t.Fatalf("fetch role exposed write route: %d", w.Code)
	}

	t.Run("retry cannot unwrap the stored data key", func(t *testing.T) {
		if _, err := pool.Exec(ctx, "UPDATE secret SET key_id=$1 WHERE id=$2", "env:unavailable-test-key", firstID); err != nil {
			t.Fatal(err)
		}
		w := post(validBody)
		var problem struct{ Code string }
		if err := json.Unmarshal(w.Body.Bytes(), &problem); err != nil || w.Code != 503 || problem.Code != "encryption_unavailable" {
			t.Errorf("retry: status=%d code=%q decode error=%v", w.Code, problem.Code, err)
		}
		var gotID string
		if err := pool.QueryRow(ctx, "SELECT id::text FROM secret WHERE box_id=$1 AND name_normalized='API_KEY'", "Box123456789").Scan(&gotID); err != nil || gotID != firstID {
			t.Errorf("stored ID after failed retry = %q, %v", gotID, err)
		}
	})

	t.Run("secret routes mask database errors", func(t *testing.T) {
		closed, err := pgxpool.NewWithConfig(ctx, pool.Config())
		if err != nil {
			t.Fatal(err)
		}
		closed.Close()
		handler := routes(config, closed.Ping, nil, nil, writeRoutes(closed, cipher))
		const collection = "/internal/v1/organizations/" + org + "/secrets"
		create, err := json.Marshal(map[string]any{"created_by": "creator", "secret": first})
		if err != nil {
			t.Fatal(err)
		}
		for _, tc := range []struct{ method, path, body string }{
			{"GET", "/internal/v1/secrets/" + firstID, ""},
			{"GET", collection + "?limit=1", ""},
			{"HEAD", collection + "/" + firstID, ""},
			{"DELETE", collection + "/" + firstID, ""},
			{"POST", collection, string(create)},
			{"POST", collection + "/resolve", `{"names":["api_key"]}`},
			{"DELETE", path, ""},
		} {
			t.Run(tc.method+" "+tc.path, func(t *testing.T) {
				r := httptest.NewRequest(tc.method, tc.path, strings.NewReader(tc.body))
				r.Header.Set("Authorization", "Bearer token")
				r.Header.Set("Content-Type", "application/json")
				r.Header.Set("X-Boxlite-Organization-Id", org)
				w := httptest.NewRecorder()
				handler.ServeHTTP(w, r)
				if w.Code != 500 {
					t.Fatalf("status = %d, want 500", w.Code)
				}
				if tc.method == http.MethodHead {
					return
				}
				var problem struct{ Code, Title string }
				if err := json.Unmarshal(w.Body.Bytes(), &problem); err != nil || problem.Code != "internal_error" || problem.Title != http.StatusText(500) {
					t.Fatalf("problem = %+v, decode error = %v", problem, err)
				}
			})
		}
	})

	for _, marker := range []string{"private-value-marker", "template-marker", "placeholder-marker"} {
		if strings.Contains(logs.String(), marker) {
			t.Fatalf("log contained %q", marker)
		}
	}
}

func waitForPoolConnections(t *testing.T, pool *pgxpool.Pool, want int32) {
	t.Helper()
	deadline := time.NewTimer(time.Second)
	defer deadline.Stop()
	ticker := time.NewTicker(10 * time.Millisecond)
	defer ticker.Stop()
	for pool.Stat().AcquiredConns() != want {
		select {
		case <-deadline.C:
			t.Fatalf("acquired connections after response = %d, want %d", pool.Stat().AcquiredConns(), want)
		case <-ticker.C:
		}
	}
}

type unavailableKeys struct{}

type failedReadDeadline struct{ *httptest.ResponseRecorder }

func (failedReadDeadline) SetReadDeadline(time.Time) error { return io.ErrClosedPipe }

func TestWriteBodyTransportErrors(t *testing.T) {
	handler := writeRoutes(nil, nil)
	for _, tc := range []struct {
		name, code string
		status     int
		writer     func(*httptest.ResponseRecorder) http.ResponseWriter
	}{
		{"body truncated", "malformed_json", 400, func(w *httptest.ResponseRecorder) http.ResponseWriter { return w }},
		{"read deadline failed", "internal_error", 500, func(w *httptest.ResponseRecorder) http.ResponseWriter { return failedReadDeadline{w} }},
	} {
		t.Run(tc.name, func(t *testing.T) {
			r := httptest.NewRequest(http.MethodPost, "/internal/v1/boxes/Box123456789/secrets", iotest.ErrReader(io.ErrUnexpectedEOF))
			r.Header.Set("Content-Type", "application/json")
			w := httptest.NewRecorder()
			handler.ServeHTTP(tc.writer(w), r)
			var problem struct{ Code string }
			if err := json.Unmarshal(w.Body.Bytes(), &problem); err != nil || w.Code != tc.status || problem.Code != tc.code {
				t.Fatalf("status=%d code=%q decode error=%v", w.Code, problem.Code, err)
			}
		})
	}
}

func (unavailableKeys) Wrap(context.Context, []byte, []byte) (encryption.WrappedDEK, error) {
	return encryption.WrappedDEK{}, encryption.ErrProviderUnavailable
}
func (unavailableKeys) Unwrap(context.Context, encryption.WrappedDEK, []byte) ([]byte, error) {
	return nil, encryption.ErrProviderUnavailable
}

type blockedKeys struct{ started chan struct{} }

func (p blockedKeys) Wrap(ctx context.Context, _ []byte, _ []byte) (encryption.WrappedDEK, error) {
	close(p.started)
	<-ctx.Done()
	return encryption.WrappedDEK{}, ctx.Err()
}

func (blockedKeys) Unwrap(ctx context.Context, _ encryption.WrappedDEK, _ []byte) ([]byte, error) {
	<-ctx.Done()
	return nil, ctx.Err()
}

func TestWriteProviderFailure(t *testing.T) {
	cipher, err := encryption.NewCipher(unavailableKeys{})
	if err != nil {
		t.Fatal(err)
	}
	h := writeRoutes(nil, cipher)
	body := `{"org_id":"aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa","created_by":"user","secrets":[{"name":"KEY","value":"value","hosts":["a"],"headers":{"A":"{value}"},"placeholder":"p"}]}`
	r := httptest.NewRequest(http.MethodPost, "/internal/v1/boxes/Box123456789/secrets", strings.NewReader(body))
	r.Header.Set("Content-Type", "application/json")
	w := httptest.NewRecorder()
	h.ServeHTTP(w, r)
	if w.Code != 503 || !strings.Contains(w.Body.String(), "encryption_unavailable") {
		t.Fatalf("provider: %d %s", w.Code, w.Body.String())
	}
}

func TestWriteDeadlineDuringEncryption(t *testing.T) {
	provider := blockedKeys{started: make(chan struct{})}
	cipher, err := encryption.NewCipher(provider)
	if err != nil {
		t.Fatal(err)
	}
	ctx, cancel := context.WithTimeout(context.Background(), 500*time.Millisecond)
	defer cancel()
	body := `{"org_id":"aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa","created_by":"user","secrets":[{"name":"KEY","value":"value","hosts":["a"],"headers":{"A":"{value}"},"placeholder":"p"}]}`
	r := httptest.NewRequest(http.MethodPost, "/internal/v1/boxes/Box123456789/secrets", strings.NewReader(body)).WithContext(ctx)
	r.Header.Set("Content-Type", "application/json")
	w := httptest.NewRecorder()
	writeRoutes(nil, cipher).ServeHTTP(w, r)
	select {
	case <-provider.started:
	default:
		t.Fatal("key provider was not reached")
	}
	if w.Code != 503 || !strings.Contains(w.Body.String(), "request_timeout") {
		t.Fatalf("deadline: %d %s", w.Code, w.Body.String())
	}
}

func TestWriteDeadlineDuringBodyRead(t *testing.T) {
	config := Config{Role: "write", AuthMode: "dev", DevToken: "test-token"}
	handler := routes(config, nil, nil, nil, writeRoutes(nil, nil))
	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		ctx, cancel := context.WithTimeout(r.Context(), 100*time.Millisecond)
		defer cancel()
		handler.ServeHTTP(w, r.WithContext(ctx))
	}))
	defer srv.Close()
	conn, err := net.DialTimeout("tcp", srv.Listener.Addr().String(), time.Second)
	if err != nil {
		t.Fatal(err)
	}
	defer conn.Close()
	if err := conn.SetDeadline(time.Now().Add(2 * time.Second)); err != nil {
		t.Fatal(err)
	}
	const partial = "POST /internal/v1/boxes/Box123456789/secrets HTTP/1.1\r\n" +
		"Host: localhost\r\nAuthorization: Bearer test-token\r\nContent-Type: application/json\r\n" +
		"Content-Length: 2\r\n\r\n{"
	if _, err := io.WriteString(conn, partial); err != nil {
		t.Fatal(err)
	}
	resp, err := http.ReadResponse(bufio.NewReader(conn), nil)
	if err != nil {
		t.Fatalf("did not receive a response with the request body still incomplete: %v", err)
	}
	defer resp.Body.Close()
	var body struct{ Code string }
	if err := json.NewDecoder(resp.Body).Decode(&body); err != nil || resp.StatusCode != 503 || body.Code != "request_timeout" {
		t.Fatalf("body deadline: status %d, code %q, decode error %v", resp.StatusCode, body.Code, err)
	}
}

func TestWriteRejectsOversizedChunkWithoutDraining(t *testing.T) {
	config := Config{Role: "write", AuthMode: "dev", DevToken: "test-token"}
	srv := httptest.NewServer(routes(config, nil, nil, nil, writeRoutes(nil, nil)))
	defer srv.Close()
	conn, err := net.DialTimeout("tcp", srv.Listener.Addr().String(), time.Second)
	if err != nil {
		t.Fatal(err)
	}
	defer conn.Close()
	if err := conn.SetDeadline(time.Now().Add(2 * time.Second)); err != nil {
		t.Fatal(err)
	}
	const headers = "POST /internal/v1/boxes/Box123456789/secrets HTTP/1.1\r\n" +
		"Host: localhost\r\nAuthorization: Bearer test-token\r\nContent-Type: application/json\r\n" +
		"Transfer-Encoding: chunked\r\n\r\n"
	if _, err := fmt.Fprintf(conn, "%s%x\r\n%s\r\n", headers, maxTransferBody+1, strings.Repeat("x", maxTransferBody+1)); err != nil {
		t.Fatal(err)
	}
	resp, err := http.ReadResponse(bufio.NewReader(conn), nil)
	if err != nil {
		t.Fatalf("read response before final chunk: %v", err)
	}
	defer resp.Body.Close()
	var body struct{ Code string }
	if err := json.NewDecoder(resp.Body).Decode(&body); err != nil || resp.StatusCode != 413 || body.Code != "payload_too_large" {
		t.Fatalf("body limit: status %d, code %q, decode error %v", resp.StatusCode, body.Code, err)
	}
}
