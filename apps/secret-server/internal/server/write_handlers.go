package server

import (
	"context"
	"crypto/rand"
	"crypto/subtle"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"log/slog"
	"mime"
	"net/http"
	"slices"
	"time"

	"github.com/boxlite-ai/secret-server/internal/encryption"
	"github.com/boxlite-ai/secret-server/internal/secretstore"
	"github.com/jackc/pgx/v5"
	"github.com/jackc/pgx/v5/pgxpool"
)

const (
	maxTransferBody = 1 << 20
	metadataTimeout = 2 * time.Second
)

type writeAPI struct {
	pool   *pgxpool.Pool
	cipher *encryption.Cipher
}

func writeRoutes(pool *pgxpool.Pool, cipher *encryption.Cipher) http.Handler {
	a := &writeAPI{pool: pool, cipher: cipher}
	mux := http.NewServeMux()
	const transferPath = "/internal/v1/boxes/{box_id}/secrets"
	const metadataPath = "/internal/v1/secrets/{secret_id}"
	const orgPath = "/internal/v1/organizations/{org_id}/secrets"
	mux.HandleFunc("GET /internal/v1/box-secret-owners", a.listBoxOwners)
	mux.HandleFunc("POST "+orgPath, a.createOrganizationSecret)
	mux.HandleFunc("POST "+orgPath+"/resolve", a.resolveOrganizationSecrets)
	mux.HandleFunc("POST "+transferPath, a.transfer)
	mux.HandleFunc("GET "+metadataPath, a.metadata)
	mux.HandleFunc("DELETE "+transferPath, a.retireBoxSecrets)
	mux.HandleFunc(transferPath, writeMethodNotAllowed("POST, DELETE"))
	mux.HandleFunc(metadataPath, writeMethodNotAllowed("GET, HEAD"))
	mux.HandleFunc("/", func(w http.ResponseWriter, _ *http.Request) { problem(w, http.StatusNotFound, "not_found") })
	return mux
}

func writeMethodNotAllowed(allow string) http.HandlerFunc {
	return func(w http.ResponseWriter, _ *http.Request) {
		w.Header().Set("Allow", allow)
		problem(w, http.StatusMethodNotAllowed, "method_not_allowed")
	}
}

func writeProblem(w http.ResponseWriter, e *requestError) {
	w.Header().Set("Content-Type", "application/problem+json")
	w.WriteHeader(e.status)
	_ = json.NewEncoder(w).Encode(struct {
		Type   string `json:"type"`
		Title  string `json:"title"`
		Status int    `json:"status"`
		Code   string `json:"code"`
		Field  string `json:"field,omitempty"`
	}{"about:blank", http.StatusText(e.status), e.status, e.code, e.field})
}

func newSecretID() string {
	var id [16]byte
	rand.Read(id[:])
	id[6] = id[6]&0x0f | 0x40
	id[8] = id[8]&0x3f | 0x80
	return fmt.Sprintf("%x-%x-%x-%x-%x", id[:4], id[4:6], id[6:8], id[8:10], id[10:])
}

func readWriteBody(ctx context.Context, w http.ResponseWriter, r *http.Request) []byte {
	if r.ContentLength > maxTransferBody {
		writeProblem(w, &requestError{status: 413, code: "payload_too_large"})
		return nil
	}
	mediaType, _, err := mime.ParseMediaType(r.Header.Get("Content-Type"))
	if err != nil || mediaType != "application/json" {
		writeProblem(w, &requestError{status: 415, code: "unsupported_media_type"})
		return nil
	}
	// A context deadline alone cannot interrupt a blocked HTTP body read.
	deadline, _ := ctx.Deadline()
	if err := http.NewResponseController(w).SetReadDeadline(deadline); err != nil && !errors.Is(err, http.ErrNotSupported) {
		writeProblem(w, transferError(ctx, err))
		return nil
	}
	body, err := io.ReadAll(http.MaxBytesReader(w, r.Body, maxTransferBody))
	if !time.Now().Before(deadline) {
		clear(body)
		writeProblem(w, transferError(ctx, context.DeadlineExceeded))
		return nil
	}
	if err != nil {
		clear(body)
		var tooLarge *http.MaxBytesError
		if errors.As(err, &tooLarge) {
			writeProblem(w, &requestError{status: 413, code: "payload_too_large"})
			return nil
		}
		writeProblem(w, &requestError{status: 400, code: "malformed_json"})
		return nil
	}
	return body
}

func (a *writeAPI) transfer(w http.ResponseWriter, r *http.Request) {
	started := time.Now()
	result := "failure"
	var logBox, logOrg string
	var count int
	defer func() {
		slog.Info("secret transfer", "route", "/internal/v1/boxes/{box_id}/secrets", "box_id", logBox, "org_id", logOrg, "count", count, "result", result, "latency", time.Since(started))
	}()
	ctx, cancel := context.WithTimeout(r.Context(), 5*time.Second)
	defer cancel()
	body := readWriteBody(ctx, w, r)
	if body == nil {
		return
	}
	req, failure := decodeTransfer(body)
	clear(body)
	if failure != nil {
		writeProblem(w, failure)
		return
	}
	boxID := r.PathValue("box_id")
	if failure = validateTransfer(ctx, boxID, &req); failure != nil {
		writeProblem(w, failure)
		return
	}
	logBox, logOrg, count = boxID, req.OrgID, len(req.Secrets)
	secrets := make([]secretstore.Secret, len(req.Secrets))
	for i, s := range req.Secrets {
		prepared, err := a.encryptSecret(ctx, req.OrgID, req.CreatedBy, s)
		if err != nil {
			writeProblem(w, transferError(ctx, err))
			return
		}
		secrets[i] = prepared
	}
	results, err := secretstore.InsertBoxSecrets(ctx, a.pool, req.OrgID, boxID, secrets, func(ctx context.Context, i int, stored secretstore.Secret) error {
		return a.checkRetry(ctx, i, req.Secrets[i], stored)
	})
	if err != nil {
		writeProblem(w, transferError(ctx, err))
		return
	}
	status := http.StatusOK
	entries := make([]struct {
		Name string `json:"name"`
		ID   string `json:"secret_id"`
	}, len(results))
	for i, item := range results {
		if item.Inserted {
			status = http.StatusCreated
		}
		entries[i].Name, entries[i].ID = req.Secrets[i].Name, item.ID
	}
	result = "success"
	w.Header().Set("Content-Type", "application/json")
	w.WriteHeader(status)
	_ = json.NewEncoder(w).Encode(struct {
		Secrets any `json:"secrets"`
	}{entries})
}

func (a *writeAPI) encryptSecret(ctx context.Context, org, creator string, s transferSecret) (secretstore.Secret, error) {
	id := newSecretID()
	identity := encryption.SecretContext{OrganizationID: org, SecretID: id, Version: 1, Hosts: s.Hosts, Headers: s.Headers}
	value := []byte(s.Value)
	defer clear(value)
	envelope, err := a.cipher.Encrypt(ctx, identity, value)
	if err != nil {
		return secretstore.Secret{}, err
	}
	return secretstore.Secret{Metadata: secretstore.Metadata{ID: id, Name: s.Name, NormalizedName: s.Normalized, Hosts: s.Hosts, Headers: s.Headers, Placeholder: s.Placeholder, CreatedBy: creator}, Envelope: envelope}, nil
}

func transferError(ctx context.Context, err error) *requestError {
	if errors.Is(ctx.Err(), context.DeadlineExceeded) || errors.Is(err, context.DeadlineExceeded) {
		return &requestError{status: 503, code: "request_timeout"}
	}
	var requestErr *requestError
	if errors.As(err, &requestErr) {
		return requestErr
	}
	if errors.Is(err, secretstore.ErrBoxRetired) {
		return &requestError{status: 409, code: "box_retired"}
	}
	if errors.Is(err, secretstore.ErrBoxOrgMismatch) {
		return &requestError{status: 409, code: "box_org_mismatch"}
	}
	if errors.Is(err, secretstore.ErrBoxSecretsExist) {
		return &requestError{status: 409, code: "box_secrets_exist"}
	}
	if errors.Is(err, encryption.ErrProviderUnavailable) || errors.Is(err, encryption.ErrUnknownKey) || errors.Is(err, encryption.ErrAuthentication) || errors.Is(err, encryption.ErrInvalidInput) {
		return &requestError{status: 503, code: "encryption_unavailable"}
	}
	return &requestError{status: 500, code: "internal_error"}
}

func asciiLower(s string) string {
	b := []byte(s)
	for i, c := range b {
		if c >= 'A' && c <= 'Z' {
			b[i] = c + ('a' - 'A')
		}
	}
	return string(b)
}

func sameHosts(a, b []string) bool {
	normalize := func(input []string) []string {
		out := make([]string, len(input))
		for i, host := range input {
			out[i] = asciiLower(host)
		}
		slices.Sort(out)
		return slices.Compact(out)
	}
	return slices.Equal(normalize(a), normalize(b))
}

func sameHeaders(a, b map[string]string) bool {
	if len(a) != len(b) {
		return false
	}
	normalized := make(map[string]string, len(a))
	for name, value := range a {
		normalized[asciiLower(name)] = value
	}
	for name, value := range b {
		if v, ok := normalized[asciiLower(name)]; !ok || v != value {
			return false
		}
	}
	return true
}

func (a *writeAPI) checkRetry(ctx context.Context, index int, requested transferSecret, stored secretstore.Secret) error {
	conflict := &requestError{status: 409, code: "secret_conflict", field: fmt.Sprintf("secrets[%d]", index)}
	m := stored.Metadata
	if requested.Name != m.Name || requested.Placeholder != m.Placeholder || !sameHosts(requested.Hosts, m.Hosts) || !sameHeaders(requested.Headers, m.Headers) {
		return conflict
	}
	identity := encryption.SecretContext{OrganizationID: m.OrganizationID, SecretID: m.ID, Version: 1, Hosts: m.Hosts, Headers: m.Headers}
	plaintext, err := a.cipher.Decrypt(ctx, identity, stored.Envelope)
	if err != nil {
		return err
	}
	defer clear(plaintext)
	if subtle.ConstantTimeCompare(plaintext, []byte(requested.Value)) != 1 {
		return conflict
	}
	return nil
}

func (a *writeAPI) metadata(w http.ResponseWriter, r *http.Request) {
	started := time.Now()
	result := "failure"
	var logID string
	defer func() {
		slog.Info("secret metadata", "route", "/internal/v1/secrets/{secret_id}", "secret_id", logID, "result", result, "latency", time.Since(started))
	}()
	id := r.PathValue("secret_id")
	if !isUUID(id) {
		writeProblem(w, invalid("secret_id_invalid", "secret_id"))
		return
	}
	logID = id
	ctx, cancel := context.WithTimeout(r.Context(), metadataTimeout)
	defer cancel()
	m, err := secretstore.ReadMetadata(ctx, a.pool, id)
	if errors.Is(err, context.DeadlineExceeded) || errors.Is(ctx.Err(), context.DeadlineExceeded) {
		writeProblem(w, &requestError{status: 503, code: "request_timeout"})
		return
	}
	if errors.Is(err, pgx.ErrNoRows) {
		writeProblem(w, &requestError{status: 404, code: "secret_not_found"})
		return
	}
	if err != nil {
		writeProblem(w, &requestError{status: 500, code: "internal_error"})
		return
	}
	result = "success"
	w.Header().Set("Content-Type", "application/json")
	_ = json.NewEncoder(w).Encode(struct {
		ID             string            `json:"secret_id"`
		OrganizationID string            `json:"org_id"`
		Scope          string            `json:"scope"`
		BoxID          *string           `json:"box_id"`
		Name           string            `json:"name"`
		Disabled       bool              `json:"disabled"`
		Hosts          []string          `json:"hosts"`
		Headers        map[string]string `json:"headers"`
		Placeholder    string            `json:"placeholder"`
		KeyID          string            `json:"key_id"`
		CreatedBy      string            `json:"created_by"`
		CreatedAt      time.Time         `json:"created_at"`
	}{m.ID, m.OrganizationID, m.Scope, m.BoxID, m.Name, m.DisabledAt != nil, m.Hosts, m.Headers, m.Placeholder, m.KeyID, m.CreatedBy, m.CreatedAt})
}

func (a *writeAPI) retireBoxSecrets(w http.ResponseWriter, r *http.Request) {
	orgID, boxID := r.Header.Get("X-Boxlite-Organization-Id"), r.PathValue("box_id")
	if !isUUID(orgID) {
		writeProblem(w, invalid("org_id_invalid", "org_id"))
		return
	}
	if failure := validateBoxID(boxID); failure != nil {
		writeProblem(w, failure)
		return
	}
	ctx, cancel := context.WithTimeout(r.Context(), 5*time.Second)
	defer cancel()
	if err := secretstore.RetireBoxSecrets(ctx, a.pool, orgID, boxID); err != nil {
		writeProblem(w, transferError(ctx, err))
		return
	}
	w.WriteHeader(http.StatusNoContent)
}

func (a *writeAPI) listBoxOwners(w http.ResponseWriter, r *http.Request) {
	after := secretstore.BoxOwner{Organization: r.URL.Query().Get("organization_id"), Box: r.URL.Query().Get("box_id")}
	if after.Organization == "" && after.Box == "" {
		after.Organization = "00000000-0000-0000-0000-000000000000"
	} else if !isUUID(after.Organization) || validateBoxID(after.Box) != nil {
		writeProblem(w, invalid("cursor_invalid", "cursor"))
		return
	}
	ctx, cancel := context.WithTimeout(r.Context(), metadataTimeout)
	defer cancel()
	owners, err := secretstore.ListBoxOwners(ctx, a.pool, after)
	if err != nil {
		writeProblem(w, transferError(ctx, err))
		return
	}
	w.Header().Set("Content-Type", "application/json")
	w.Header().Set("Cache-Control", "no-store")
	_ = json.NewEncoder(w).Encode(owners)
}
