package server

import (
	"context"
	"encoding/json"
	"errors"
	"net/http"
	"time"

	"github.com/boxlite-ai/secret-server/internal/database"
	"github.com/boxlite-ai/secret-server/internal/secretstore"
	"github.com/jackc/pgx/v5"
)

func organizationRequest(ctx context.Context, w http.ResponseWriter, r *http.Request, shape jsonShape, dest any) bool {
	if !isUUID(r.PathValue("org_id")) {
		writeProblem(w, invalid("org_id_invalid", "org_id"))
		return false
	}
	body := readWriteBody(ctx, w, r)
	if body == nil {
		return false
	}
	defer clear(body)
	if failure := decodeWriteJSON(body, shape, dest); failure != nil {
		writeProblem(w, failure)
		return false
	}
	return true
}

func (a *writeAPI) createOrganizationSecret(w http.ResponseWriter, r *http.Request) {
	ctx, cancel := context.WithTimeout(r.Context(), 5*time.Second)
	defer cancel()
	var req struct {
		CreatedBy string         `json:"created_by"`
		Secret    transferSecret `json:"secret"`
	}
	if !organizationRequest(ctx, w, r, orgCreateJSON, &req) {
		return
	}
	org := r.PathValue("org_id")
	batch := transferRequest{OrgID: org, CreatedBy: req.CreatedBy, Secrets: []transferSecret{req.Secret}}
	if failure := validateSecretBatch(ctx, &batch); failure != nil {
		writeProblem(w, failure)
		return
	}
	s, err := a.encryptSecret(ctx, org, req.CreatedBy, batch.Secrets[0])
	if err == nil {
		err = secretstore.InsertOrganizationSecret(ctx, a.pool, org, s)
	}
	if errors.Is(err, secretstore.ErrOrganizationNameConflict) {
		writeProblem(w, &requestError{status: 409, code: "secret_name_conflict"})
		return
	}
	if err != nil {
		writeProblem(w, transferError(ctx, err))
		return
	}
	w.Header().Set("Content-Type", "application/json")
	w.Header().Set("Cache-Control", "no-store")
	w.WriteHeader(http.StatusCreated)
	_ = json.NewEncoder(w).Encode(map[string]string{"id": s.Metadata.ID, "name": s.Metadata.Name})
}

func (a *writeAPI) resolveOrganizationSecrets(w http.ResponseWriter, r *http.Request) {
	ctx, cancel := context.WithTimeout(r.Context(), metadataTimeout)
	defer cancel()
	var req struct {
		Names []string `json:"names"`
	}
	if !organizationRequest(ctx, w, r, orgResolveJSON, &req) {
		return
	}
	if len(req.Names) == 0 || len(req.Names) > 64 {
		writeProblem(w, invalid("invalid_count", "names"))
		return
	}
	seen := make(map[string]bool, len(req.Names))
	for i, name := range req.Names {
		n, err := database.NormalizeName(name)
		if err != nil || seen[n] {
			writeProblem(w, invalid("name_invalid", "names"))
			return
		}
		req.Names[i], seen[n] = n, true
	}
	refs, err := secretstore.ResolveOrganizationSecrets(ctx, a.pool, r.PathValue("org_id"), req.Names)
	if errors.Is(err, pgx.ErrNoRows) {
		writeProblem(w, &requestError{status: 404, code: "secret_not_found"})
		return
	}
	if err != nil {
		writeProblem(w, transferError(ctx, err))
		return
	}
	w.Header().Set("Content-Type", "application/json")
	w.Header().Set("Cache-Control", "no-store")
	_ = json.NewEncoder(w).Encode(struct {
		Secrets []secretstore.Reference `json:"secrets"`
	}{refs})
}
