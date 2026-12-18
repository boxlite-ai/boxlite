// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

package executor

import (
	"context"
	"crypto/hmac"
	"crypto/sha256"
	"encoding/base64"
	"encoding/hex"
	"encoding/json"
	"errors"
	"io"
	"path/filepath"
	"strings"

	sdk "github.com/boxlite-ai/boxlite/sdks/go"
	"github.com/boxlite-ai/runner/pkg/api/dto"
	bl "github.com/boxlite-ai/runner/pkg/boxlite"
	"github.com/boxlite-ai/runner/pkg/checkpoint"
	"github.com/boxlite-ai/runner/pkg/validutil"
	"github.com/google/uuid"
)

var errProxyWork = errors.New("unconfirmed V2 proxy work")

// ProxyWork is delivered outside the ordinary job queue. Body preserves the
// exact bytes whose HMAC was committed with the Box before the poll.
type ProxyWork struct {
	ID        string `json:"id"`
	RunnerID  string `json:"runner_id"`
	BoxID     string `json:"box_id"`
	Operation string `json:"operation"`
	Nonce     string `json:"nonce"`
	Body      string `json:"body"`
}

type ProxyClaim struct {
	ID          string `json:"id"`
	RunnerID    string `json:"runner_id"`
	BoxID       string `json:"box_id"`
	Operation   string `json:"operation"`
	Nonce       string `json:"nonce"`
	Fingerprint string `json:"fingerprint"`
	NativeID    string `json:"native_id,omitempty"`
	Recheck     bool   `json:"recheck,omitempty"`
}

type ProxyAuthorize func(context.Context, ProxyClaim) (bl.ProtectedBootAdmission, error)

func (w ProxyWork) Claim() (ProxyClaim, error) {
	if len(w.Nonce) != base64.RawURLEncoding.EncodedLen(32) {
		return ProxyClaim{}, errProxyWork
	}
	key, err := base64.RawURLEncoding.Strict().DecodeString(w.Nonce)
	if err != nil || len(key) != 32 || !validutil.BoxID(w.BoxID) || w.RunnerID == "" ||
		uuid.Validate(w.ID) != nil || len(w.Body) == 0 || len(w.Body) > 4<<20 {
		return ProxyClaim{}, errProxyWork
	}
	digest := hmac.New(sha256.New, key)
	_, _ = digest.Write([]byte(w.Body))
	return ProxyClaim{ID: w.ID, RunnerID: w.RunnerID, BoxID: w.BoxID, Operation: w.Operation,
		Nonce: w.Nonce, Fingerprint: hex.EncodeToString(digest.Sum(nil))}, nil
}

func (w ProxyWork) decode(target any) error {
	decoder := json.NewDecoder(strings.NewReader(w.Body))
	decoder.DisallowUnknownFields()
	if decoder.Decode(target) != nil || decoder.Decode(new(any)) != io.EOF {
		return errProxyWork
	}
	return nil
}

type bootIdentity struct {
	RunnerID             string          `json:"runner_id"`
	AttemptID            string          `json:"attempt_id"`
	RegistrationID       *string         `json:"registration_id"`
	RegistrationRevision *string         `json:"registration_revision"`
	Policy               json.RawMessage `json:"policy"`
}

func (key bootIdentity) matches(runnerID string) bool {
	attempt, err := uuid.Parse(key.AttemptID)
	return err == nil && attempt != uuid.Nil && attempt.String() == key.AttemptID &&
		key.RunnerID == runnerID && len(key.Policy) > 0 &&
		(key.RegistrationID == nil) == (key.RegistrationRevision == nil)
}

type proxyStart struct {
	Key        bootIdentity    `json:"key"`
	Generation string          `json:"recovery_generation"`
	Restart    bool            `json:"restart,omitempty"`
	Volumes    []dto.VolumeDTO `json:"restart_volumes,omitempty"`
}

func (start proxyStart) launch() (bl.ProtectedStart, error) {
	if start.Generation == "" || (!start.Restart && len(start.Volumes) > 0) {
		return bl.ProtectedStart{}, errProxyWork
	}
	for _, v := range start.Volumes {
		if !filepath.IsLocal(v.VolumeId) || filepath.Base(v.VolumeId) != v.VolumeId ||
			!filepath.IsAbs(v.MountPath) || strings.ContainsRune(v.VolumeId+v.MountPath, 0) ||
			(v.Subpath != nil && *v.Subpath != "" && (!filepath.IsLocal(*v.Subpath) || strings.ContainsRune(*v.Subpath, 0))) {
			return bl.ProtectedStart{}, errProxyWork
		}
	}
	launch := bl.ProtectedStart{Restart: start.Restart, Volumes: start.Volumes}
	start.Volumes = nil
	launch.Payload = func(route *bl.ProtectedProxyRoute) (any, error) {
		if route == nil || start.Key.RegistrationID == nil || start.Key.RegistrationRevision == nil {
			return nil, errProxyWork
		}
		return struct {
			proxyStart
			*bl.ProtectedProxyRoute
			DoHURL     string `json:"doh_url"`
			DoHAddress string `json:"doh_address"`
		}{start, route, "https://cloudflare-dns.com/dns-query", "1.1.1.1:443"}, nil
	}
	return launch, nil
}

type ProxyBootResult struct {
	BoxID    string          `json:"box_id"`
	NativeID string          `json:"native_id,omitempty"`
	Receipt  json.RawMessage `json:"receipt,omitempty"`
}

// ExecuteProxyBoot shares the V2 Box lock with ordinary jobs. The authorization
// callback runs inside the native target lease, including on replay.
func (e *Executor) ExecuteProxyBoot(ctx context.Context, work ProxyWork, authorize ProxyAuthorize) (ProxyBootResult, error) {
	var empty ProxyBootResult
	claim, err := work.Claim()
	adapter, ok := e.backend.(interface{ BoxliteClient() *bl.Client })
	if err != nil || !ok || authorize == nil || adapter.BoxliteClient() == nil {
		return empty, errProxyWork
	}
	unlock := e.lockBox(work.BoxID)
	defer unlock()
	if err := ctx.Err(); err != nil {
		return empty, err
	}
	runtime := adapter.BoxliteClient()
	grant := func(ctx context.Context, native string) (bl.ProtectedBootAdmission, error) {
		request := claim
		request.NativeID = native
		answer, err := authorize(ctx, request)
		if err != nil || answer.RunnerID != work.RunnerID || answer.BoxID != work.BoxID ||
			(work.Operation == "start" && !answer.StartClaimed) || (answer.Route != nil && work.Operation != "start") ||
			(len(answer.AppliedCommand) > 0 && work.Operation != "managed-route") {
			return bl.ProtectedBootAdmission{}, errProxyWork
		}
		return answer, nil
	}
	var key bootIdentity
	var operation sdk.ProtectedBootOperation
	var payload any
	switch work.Operation {
	case "migration":
		return e.migrateProtected(ctx, work, runtime, grant, &claim)
	case "capture":
		var request struct {
			Reference checkpoint.Reference         `json:"reference"`
			Source    bl.ProtectedCheckpointSource `json:"source"`
		}
		if work.decode(&request) != nil || request.Reference.Kind != checkpoint.KindDisk ||
			request.Reference.SourceBoxID != work.BoxID || request.Source.BoxID != work.BoxID ||
			request.Source.RunnerID != work.RunnerID {
			return empty, errProxyWork
		}
		artifacts, err := e.checkpointSetup(request.Reference.ArcPath)
		if err != nil {
			return empty, err
		}
		archive, err := artifacts.Export(ctx, request.Reference, func(ctx context.Context, directory string) (checkpoint.CaptureResult, error) {
			return runtime.ExportProtectedCheckpoint(ctx, request.Source, directory, func(ctx context.Context) error {
				admission, err := grant(ctx, request.Source.NativeID)
				if err != nil || admission.NativeID != request.Source.NativeID {
					return errProxyWork
				}
				return nil
			})
		})
		if err != nil {
			return empty, err
		}
		receipt, err := json.Marshal(archive)
		return ProxyBootResult{BoxID: work.BoxID, NativeID: request.Source.NativeID, Receipt: receipt}, err
	case "release-gate", "managed-route":
		return work.control(ctx, runtime, grant)
	case "prepare":
		var request struct {
			Key           bootIdentity               `json:"key"`
			Configuration *createBoxJobPayload       `json:"configuration,omitempty"`
			Restore       *checkpoint.RestoreRequest `json:"restore,omitempty"`
		}
		if work.decode(&request) != nil || !request.Key.matches(work.RunnerID) ||
			request.Key.RegistrationID == nil || request.Key.RegistrationRevision == nil ||
			(request.Configuration == nil) == (request.Restore == nil) {
			return empty, errProxyWork
		}
		prep := bl.ProtectedPreparation{AttemptID: request.Key.AttemptID, Fingerprint: claim.Fingerprint,
			Authorize: func(ctx context.Context) error {
				_, err := grant(ctx, "")
				if err == nil && request.Restore != nil {
					claim.Recheck = true
				}
				return err
			},
		}
		var id string
		switch {
		case request.Configuration != nil && request.Configuration.Id == work.BoxID:
			config := request.Configuration
			if config.SecretCredential != nil {
				var raw struct {
					Configuration json.RawMessage `json:"configuration"`
				}
				if json.Unmarshal([]byte(work.Body), &raw) != nil || validateSecretWire(work.BoxID, raw.Configuration, *config) != nil ||
					e.resolveCreateSecrets(ctx, &config.CreateBoxDTO, config.SecretCredential.Token) != nil {
					return empty, errProxyWork
				}
			}
			id, err = runtime.AllocateProtectedPlaceholder(ctx, config.CreateBoxDTO, prep)
		case request.Restore != nil && request.Restore.Target == work.BoxID:
			artifacts, setupErr := e.checkpointSetup(request.Restore.Archive.ArcPath)
			if setupErr != nil {
				return empty, setupErr
			}
			id, err = runtime.ImportProtectedCheckpoint(ctx, *request.Restore, prep, artifacts, e.archiveStore)
		default:
			return empty, errProxyWork
		}
		if err != nil {
			return empty, err
		}
		return ProxyBootResult{BoxID: work.BoxID, NativeID: id}, nil
	case "start":
		var start proxyStart
		if work.decode(&start) != nil {
			return empty, errProxyWork
		}
		key = start.Key
		operation = sdk.ProtectedBootStart
		payload, err = start.launch()
		if err != nil {
			return empty, err
		}
	case "receipt", "retire":
		if work.decode(&key) != nil {
			return empty, errProxyWork
		}
		operation = sdk.ProtectedBootRead
		if work.Operation == "retire" {
			operation = sdk.ProtectedBootRetire
		}
		payload = key
	default:
		return empty, errProxyWork
	}
	if !key.matches(work.RunnerID) {
		return empty, errProxyWork
	}
	receipt, err := runtime.AuthorizedProtectedBoot(ctx, work.BoxID, key.AttemptID, operation, payload, grant)
	if err != nil {
		return empty, err
	}
	return ProxyBootResult{BoxID: work.BoxID, Receipt: receipt}, nil
}
