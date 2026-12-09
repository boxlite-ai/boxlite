package main

import (
	"bytes"
	"context"
	"encoding/json"
	"io"
	"net/http"
	"os"
	"strings"
	"testing"
	"time"

	"github.com/boxlite-ai/secret-server/internal/attest"
	"github.com/boxlite-ai/secret-server/internal/encryption"
	"github.com/jackc/pgx/v5/pgxpool"
)

func TestCredentialAPIIntegration(t *testing.T) {
	endpoint := os.Getenv("SECRET_TEST_CREDENTIAL_API_URL")
	if endpoint == "" {
		t.Skip("run make test:apps:secret-server:credential-api")
	}
	ctx, cancel := context.WithTimeout(context.Background(), 30*time.Second)
	defer cancel()
	dsn := runtimeDatabase(t, ctx)
	t.Setenv("SECRET_SERVER_ROLE", "all")
	t.Setenv("SECRET_SERVER_ATTESTORS", "dev")
	t.Setenv("SECRET_SERVER_INTROSPECTION_URL", endpoint+"/internal/v1/credentials/introspect")
	pool, err := pgxpool.New(ctx, dsn)
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(pool.Close)
	runtime := startRuntime(t, ctx)
	fetchURL := "http://" + runtime.awaitAddress(t, ctx) + "/internal/v1/secrets/fetch"

	provider, err := encryption.NewEnvKeyProvider(os.Getenv("SECRET_MASTER_KEY_ID"), os.Getenv("SECRET_MASTER_KEY_BASE64"))
	if err != nil {
		t.Fatal(err)
	}
	cipher, err := encryption.NewCipher(provider)
	if err != nil {
		t.Fatal(err)
	}
	const first = "22222222-2222-2222-2222-222222222222"
	const org = "11111111-1111-1111-1111-111111111111"
	hosts := []string{"api.example.com"}
	templates := map[string]string{"Authorization": "Bearer {value}"}
	placeholder := strings.Repeat("p", 920<<10)
	want := "plaintext-marker-" + strings.Repeat("a", 65536-len("plaintext-marker-"))
	envelope, err := cipher.Encrypt(ctx, encryption.SecretContext{
		OrganizationID: org, SecretID: first, Version: 1, Hosts: hosts, Headers: templates,
	}, []byte(want))
	if err != nil {
		t.Fatal(err)
	}
	headers, err := json.Marshal(templates)
	if err != nil {
		t.Fatal(err)
	}
	_, err = pool.Exec(ctx, `INSERT INTO secret(id,organization_id,scope,name,name_normalized,ciphertext,encrypted_dek,key_id,hosts,headers,placeholder,created_by)
 VALUES($1,$2,'org',$3,$3,$4,$5,$6,$7,$8,$9,'test')`, first, org, "KEY_2", envelope.Ciphertext, envelope.WrappedDEK.Ciphertext, envelope.WrappedDEK.KeyID, hosts, headers, placeholder)
	if err != nil {
		t.Fatal(err)
	}
	client := &http.Client{Timeout: 5 * time.Second}
	binding, _ := json.Marshal(map[string]any{"runnerId": "runner-a", "boxId": "box-a", "organizationId": org, "secretIds": []string{first}})
	response, err := client.Post(endpoint+"/__test/issue", "application/json", bytes.NewReader(binding))
	if err != nil {
		t.Fatal(err)
	}
	var issued struct {
		Token string `json:"token"`
	}
	err = json.NewDecoder(response.Body).Decode(&issued)
	response.Body.Close()
	if err != nil || response.StatusCode != 200 || !strings.HasPrefix(issued.Token, "bxsc_") {
		t.Fatal("production API did not issue credential")
	}
	body, _ := json.Marshal(map[string]string{"credential": issued.Token})
	for _, tc := range []struct {
		name, runner string
		status       int
		result       string
	}{
		{"missing proof does not consume", "", 401, "attestation_failed"},
		{"wrong runner does not consume", "runner-b", 401, "credential_invalid"},
		{"redeem", "runner-a", 200, "ok"},
		{"replay", "runner-a", 401, "credential_invalid"},
	} {
		t.Run(tc.name, func(t *testing.T) {
			request, err := http.NewRequestWithContext(ctx, http.MethodPost, fetchURL, bytes.NewReader(body))
			if err != nil {
				t.Fatal(err)
			}
			if tc.runner != "" {
				request.Header.Set(attest.DevHeader, tc.runner)
			}
			response, err := client.Do(request)
			if err != nil {
				t.Fatal(err)
			}
			data, err := io.ReadAll(response.Body)
			response.Body.Close()
			if err != nil {
				t.Fatal(err)
			}
			if response.StatusCode != tc.status {
				t.Fatalf("status %d, want %d", response.StatusCode, tc.status)
			}
			if response.Header.Get("Cache-Control") != "no-store" {
				t.Fatal("cacheable secret response")
			}
			if tc.status == 200 {
				var result struct {
					BoxID   string                                `json:"box_id"`
					Secrets []struct{ Value, Placeholder string } `json:"secrets"`
				}
				if json.Unmarshal(data, &result) != nil || result.BoxID != "box-a" || len(result.Secrets) != 1 || result.Secrets[0].Value != want || result.Secrets[0].Placeholder != placeholder {
					t.Fatal("wrong decrypted secret response")
				}
			} else if bytes.Contains(data, []byte("plaintext-marker")) {
				t.Fatal("denied request exposed plaintext")
			}
			var auditResult string
			if err = pool.QueryRow(ctx, "SELECT result FROM secret_access_log ORDER BY id DESC LIMIT 1").Scan(&auditResult); err != nil || auditResult != tc.result {
				t.Fatalf("audit %s, want %s: %v", auditResult, tc.result, err)
			}
		})
	}
	t.Run("mixed and shared Box bindings survive fresh grants and retirement", func(t *testing.T) {
		testMixedBoxGrants(t, ctx, strings.TrimSuffix(fetchURL, "/internal/v1/secrets/fetch"), endpoint, pool)
	})

}

// Verify that the IDs returned by the write role go through the production
// credential API and fetch role before and after private records are retired.
func testMixedBoxGrants(t *testing.T, ctx context.Context, server, issuer string, pool *pgxpool.Pool) {
	const org = "11111111-1111-1111-1111-111111111111"
	const foreign = "99999999-9999-4999-8999-999999999999"
	const a, b = "BoxMixed0001", "BoxMixed0002"
	call := func(method, url string, payload any, headers map[string]string, status int, result any) {
		t.Helper()
		var body io.Reader
		if payload != nil {
			wire, err := json.Marshal(payload)
			if err != nil {
				t.Fatal(err)
			}
			body = bytes.NewReader(wire)
		}
		req, err := http.NewRequestWithContext(ctx, method, url, body)
		if err != nil {
			t.Fatal(err)
		}
		for k, v := range headers {
			req.Header.Set(k, v)
		}
		req.Header.Set("Content-Type", "application/json")
		resp, err := http.DefaultClient.Do(req)
		if err != nil {
			t.Fatal(err)
		}
		defer resp.Body.Close()
		if resp.StatusCode != status {
			t.Fatalf("%s %s: got %d, want %d", method, req.URL.Path, resp.StatusCode, status)
		}
		if result != nil {
			if err := json.NewDecoder(resp.Body).Decode(result); err != nil {
				t.Fatal(err)
			}
		}
	}
	write := map[string]string{"Authorization": "Bearer " + os.Getenv("SECRET_SERVER_DEV_TOKEN")}
	secret := func(name string) map[string]any {
		return map[string]any{"name": name, "value": "value-" + name, "hosts": []string{name + ".example.com"},
			"headers": map[string]string{"X-Key": "{value}"}, "placeholder": "placeholder-" + name}
	}
	orgPath := func(id string) string { return server + "/internal/v1/organizations/" + id + "/secrets" }
	boxPath := server + "/internal/v1/boxes/" + a + "/secrets"
	var created struct{ ID string }
	call("POST", orgPath(org), map[string]any{"created_by": "owner", "secret": secret("shared")}, write, 201, &created)
	query := map[string]any{"names": []string{"shared"}}
	call("POST", orgPath(foreign)+"/resolve", query, write, 404, nil)
	var resolved struct{ Secrets []struct{ ID string } }
	call("POST", orgPath(org)+"/resolve", query, write, 200, &resolved)
	if len(resolved.Secrets) != 1 || resolved.Secrets[0].ID != created.ID || created.ID == "" {
		t.Fatal("shared resolution changed identity")
	}
	var stored struct {
		Secrets []struct {
			ID string `json:"secret_id"`
		}
	}
	call("POST", boxPath, map[string]any{"org_id": org, "created_by": "owner", "secrets": []any{secret("private")}}, write, 201, &stored)
	if len(stored.Secrets) != 1 || stored.Secrets[0].ID == "" {
		t.Fatal("missing private mapping")
	}
	fetchValues := func(box string, ids, names []string) {
		t.Helper()
		var issued struct{ Token string }
		call("POST", issuer+"/__test/issue", map[string]any{"runnerId": "runner-a", "boxId": box, "organizationId": org, "secretIds": ids}, nil, 200, &issued)
		var fetched struct {
			BoxID   string `json:"box_id"`
			Secrets []struct{ Name, Value string }
		}
		call("POST", server+"/internal/v1/secrets/fetch", map[string]string{"credential": issued.Token}, map[string]string{attest.DevHeader: "runner-a"}, 200, &fetched)
		if fetched.BoxID != box || len(fetched.Secrets) != len(names) {
			t.Fatal("incorrect fetch binding")
		}
		for i, name := range names {
			if fetched.Secrets[i].Name != name || fetched.Secrets[i].Value != "value-"+name {
				t.Fatal("incorrect fetched secret")
			}
		}
	}
	mixed := []string{stored.Secrets[0].ID, resolved.Secrets[0].ID}
	shared := mixed[1:]
	fetchValues(a, mixed, []string{"private", "shared"})
	fetchValues(b, shared, []string{"shared"})
	fetchValues(a, mixed, []string{"private", "shared"})
	write["X-Boxlite-Organization-Id"] = org
	call("DELETE", boxPath, nil, write, 204, nil)
	call("DELETE", boxPath, nil, write, 204, nil)
	var count int
	if err := pool.QueryRow(ctx, "SELECT count(*) FROM secret WHERE box_id=$1 AND scope='box'", a).Scan(&count); err != nil || count != 0 {
		t.Fatal("private record remained after retirement", err)
	}
	fetchValues(b, shared, []string{"shared"})
}
