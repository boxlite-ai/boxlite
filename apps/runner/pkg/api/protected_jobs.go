package api

import (
	"bytes"
	"context"
	"crypto/tls"
	"encoding/json"
	"errors"
	"io"
	"net"
	"net/http"
	"strings"
	"sync"
	"time"

	sdk "github.com/boxlite-ai/boxlite/sdks/go"
	"github.com/boxlite-ai/runner/pkg/api/dto"
	runnerbox "github.com/boxlite-ai/runner/pkg/boxlite"
	"github.com/google/uuid"
)

type protectedJob struct {
	ID      string `json:"id"`
	BoxID   string `json:"box_id"`
	Command struct {
		Operation  string           `json:"operation"`
		Key        protectedBootKey `json:"key"`
		Body       string           `json:"body"`
		Nonce      string           `json:"nonce"`
		Epoch      string           `json:"epoch"`
		Generation string           `json:"generation"`
		Outbound   json.RawMessage  `json:"outbound"`
		Managed    json.RawMessage  `json:"command"`
		Challenge  string           `json:"challenge"`
	} `json:"command"`
}

type protectedJobGrant struct {
	runnerbox.ProtectedBootAdmission
	CandidateRoute   json.RawMessage `json:"candidate_route"`
	PredecessorRoute json.RawMessage `json:"predecessor_route"`
}

func (c ProtectedBootConfig) AuthorizeOrdinaryCreateJob(ctx context.Context, jobID, boxID string) error {
	if c.controlPlane == nil || c.client == nil {
		return nil
	}
	if uuid.Validate(jobID) != nil || !validProtectedBoxID(boxID) {
		return errProtectedAuthorization
	}
	status, err := c.protectedJobRequest(
		ctx, http.MethodPost, jobID+"/ordinary-create", map[string]string{"box_id": boxID}, nil, false,
	)
	// API revisions predating this endpoint serve ordinary jobs during rollout.
	// Versions that understand protected jobs return 403 for an unknown Box or Job.
	if status == http.StatusNotFound {
		return nil
	}
	return err
}

// RunProtectedJobs consumes the versioned partition of the normal V2 jobs.
// Each poll returns the complete in-progress set, allowing immediate recovery
// after a lost poll reply or process restart.
func (c ProtectedBootConfig) RunProtectedJobs(ctx context.Context, runtime *runnerbox.Client, wake <-chan struct{}) {
	if c.controlPlane == nil || c.client == nil {
		return
	}
	var active sync.Map
	process := uuid.NewString()
	poll := time.NewTicker(5 * time.Second)
	defer poll.Stop()
	var nextProbe time.Time
	ready := false
	path := "recover"
	for ctx.Err() == nil {
		if time.Now().After(nextProbe) {
			ready = protectedRuntimeReady(ctx, runtime) && protectedResolverReady(ctx)
			nextProbe = time.Now().Add(10 * time.Second)
		}
		var reply struct {
			Jobs []protectedJob `json:"jobs"`
		}
		if _, err := c.protectedJobRequest(ctx, http.MethodGet, path, nil, &reply, ready); err == nil {
			for _, job := range reply.Jobs {
				if uuid.Validate(job.ID) != nil || !validProtectedBoxID(job.BoxID) {
					continue
				}
				if _, exists := active.LoadOrStore(job.ID, true); exists {
					continue
				}
				go func(job protectedJob, ready bool) {
					defer active.Delete(job.ID)
					if ctx.Err() == nil {
						c.runProtectedJob(ctx, runtime, job, ready, process)
					}
				}(job, ready)
			}
		}
		select {
		case <-ctx.Done():
			return
		case <-poll.C:
			path = "recover"
		case <-wake:
			path = "poll"
		}
	}
}

func protectedRuntimeReady(ctx context.Context, runtime *runnerbox.Client) bool {
	if runtime == nil {
		return false
	}
	probe, cancel := context.WithTimeout(ctx, 2*time.Second)
	defer cancel()
	return runtime.Ping(probe) == nil
}

func protectedResolverReady(ctx context.Context) bool {
	dialer := tls.Dialer{
		NetDialer: &net.Dialer{Timeout: 2 * time.Second},
		Config:    &tls.Config{ServerName: "cloudflare-dns.com", MinVersion: tls.VersionTLS12},
	}
	conn, err := dialer.DialContext(ctx, "tcp", protectedDoHAddress)
	if err != nil {
		return false
	}
	_ = conn.Close()
	return true
}

func (c ProtectedBootConfig) protectedJobRequest(
	ctx context.Context, method, path string, payload, destination any, ready bool,
) (int, error) {
	endpoint := c.controlPlane.JoinPath("runners", "protected-bootstrap", "jobs", "v1", path)
	var body io.Reader
	if payload != nil {
		encoded, err := json.Marshal(payload)
		if err != nil {
			return 0, errProtectedAuthorization
		}
		body = bytes.NewReader(encoded)
	}
	request, err := http.NewRequestWithContext(ctx, method, endpoint.String(), body)
	if err != nil {
		return 0, errProtectedAuthorization
	}
	request.Header.Set("Authorization", "Bearer "+c.token)
	if body != nil {
		request.Header.Set("Content-Type", "application/json")
	}
	if ready {
		request.Header.Set("X-BoxLite-Protected-Ready", "true")
		request.Header.Set("X-BoxLite-Protected-UDP", "true")
	}
	response, err := c.client.Do(request)
	if err != nil {
		return 0, errProtectedAuthorization
	}
	defer response.Body.Close()
	if destination == nil && response.StatusCode == http.StatusNoContent {
		return response.StatusCode, nil
	}
	if destination != nil && response.StatusCode == http.StatusOK &&
		json.NewDecoder(io.LimitReader(response.Body, 4<<20)).Decode(destination) == nil {
		return response.StatusCode, nil
	}
	return response.StatusCode, errProtectedAuthorization
}

func (c ProtectedBootConfig) runProtectedJob(
	ctx context.Context, runtime *runnerbox.Client, job protectedJob, ready bool, process string,
) {
	var result any
	var err error
	if job.Command.Operation == "readiness" {
		result = map[string]any{
			"box_id": job.BoxID, "challenge": job.Command.Challenge, "process": process,
			"ready": ready && protectedRuntimeReady(ctx, runtime),
		}
	} else {
		result, err = c.executeProtectedJob(ctx, runtime, job)
	}
	if err != nil {
		return
	}
	for ctx.Err() == nil {
		status, err := c.protectedJobRequest(ctx, http.MethodPost, job.ID+"/result", result, nil, false)
		if err == nil || (status >= 400 && status < 500 && status != http.StatusTooManyRequests) {
			return
		}
		timer := time.NewTimer(time.Second)
		select {
		case <-ctx.Done():
			timer.Stop()
			return
		case <-timer.C:
		}
	}
}

func (c ProtectedBootConfig) executeProtectedJob(
	ctx context.Context, runtime *runnerbox.Client, job protectedJob,
) (any, error) {
	command := job.Command
	key := command.Key
	normalizeProtectedKey(&key)
	authorize := func(leaseContext context.Context, fingerprint, nativeID string, replay bool) (protectedJobGrant, error) {
		var grant protectedJobGrant
		_, err := c.protectedJobRequest(leaseContext, http.MethodPost, job.ID+"/authorize", map[string]any{
			"box_id": job.BoxID, "fingerprint": fingerprint, "native_id": nativeID, "replay": replay,
		}, &grant, false)
		if err != nil || grant.RunnerID == "" || (key.RunnerID != "" && grant.RunnerID != key.RunnerID) {
			return protectedJobGrant{}, errProtectedAuthorization
		}
		return grant, nil
	}
	runBoot := func(operation sdk.ProtectedBootOperation, payload any, fingerprint string, replay bool) (json.RawMessage, error) {
		return runtime.AuthorizedProtectedBoot(ctx, job.BoxID, key.AttemptID, operation, payload,
			func(leaseContext context.Context, nativeID string) (runnerbox.ProtectedBootAdmission, error) {
				grant, err := authorize(leaseContext, fingerprint, nativeID, replay)
				return grant.ProtectedBootAdmission, err
			})
	}
	wrap := func(receipt json.RawMessage, err error) (any, error) {
		return map[string]any{"box_id": job.BoxID, "receipt": receipt}, err
	}
	switch command.Operation {
	case "prepare":
		var payload struct {
			Key           protectedBootKey `json:"key"`
			Configuration dto.CreateBoxDTO `json:"configuration"`
		}
		fingerprint, err := requestFingerprint([]byte(command.Body), command.Nonce)
		if err != nil || decodeProtectedJobBody(command.Body, &payload) != nil ||
			payload.Key.AttemptID != key.AttemptID || payload.Configuration.Id != job.BoxID {
			return nil, errProtectedAuthorization
		}
		nativeID, err := runtime.AllocateProtectedPlaceholder(ctx, payload.Configuration, runnerbox.ProtectedPreparation{
			AttemptID: key.AttemptID, Fingerprint: fingerprint,
			Authorize: func(leaseContext context.Context) error {
				_, err := authorize(leaseContext, fingerprint, "", false)
				return err
			},
		})
		return map[string]any{"box_id": job.BoxID, "native_id": nativeID}, err
	case "start":
		var route protectedBootRoute
		fingerprint, err := requestFingerprint([]byte(command.Body), command.Nonce)
		if err != nil || decodeProtectedJobBody(command.Body, &route) != nil ||
			route.Key.AttemptID != key.AttemptID || route.Generation == "" || route.Credential != nil ||
			(route.Volumes != nil && !route.Restart) || !validRestartVolumes(route.Volumes) {
			return nil, errProtectedAuthorization
		}
		route.Key = key
		// A lost start reply is recoverable by reading the exact Runtime
		// receipt. Only an unclaimed start can obtain credentials again.
		if proof, err := runBoot(sdk.ProtectedBootRead, key, "", true); err == nil {
			var outcome struct {
				Outcome string `json:"outcome"`
			}
			if json.Unmarshal(proof, &outcome) == nil && outcome.Outcome == "confirmed" {
				return wrap(proof, nil)
			}
		}
		return wrap(runBoot(sdk.ProtectedBootStart, protectedStartPayload(route), fingerprint, false))
	case "receipt":
		return wrap(runBoot(sdk.ProtectedBootRead, key, "", false))
	case "retire":
		return wrap(runBoot(sdk.ProtectedBootRetire, key, "", false))
	case "seal-gate", "release-gate":
		if _, err := authorize(ctx, "", "", false); err != nil {
			return nil, err
		}
		if err := ctx.Err(); err != nil {
			return nil, err
		}
		operation := sdk.ProtectedBootSealGate
		if command.Operation == "release-gate" {
			operation = sdk.ProtectedBootReleaseGate
		}
		receipt, nativeID, err := runtime.ControlProtectedEpoch(ctx, job.BoxID, operation, protectedBootGate{
			Key: key, Epoch: command.Epoch, Generation: command.Generation, Outbound: command.Outbound,
		})
		return map[string]any{"box_id": job.BoxID, "native_id": nativeID, "receipt": receipt}, err
	case "managed-route":
		grant, err := authorize(ctx, "", "", false)
		if err != nil {
			return nil, err
		}
		if err := ctx.Err(); err != nil {
			return nil, err
		}
		var managed map[string]json.RawMessage
		if json.Unmarshal(command.Managed, &managed) != nil || managed == nil {
			return nil, errProtectedAuthorization
		}
		applying := bytes.Equal(managed["operation"], []byte(`"apply"`))
		if applying {
			managed["route"], managed["predecessor_route"] = grant.CandidateRoute, grant.PredecessorRoute
		}
		payload := struct {
			RunnerID   string                     `json:"runner_id"`
			Epoch      string                     `json:"epoch"`
			Command    map[string]json.RawMessage `json:"command"`
			DoHURL     string                     `json:"doh_url"`
			DoHAddress string                     `json:"doh_address"`
		}{grant.RunnerID, command.Epoch, managed, protectedDoHURL, protectedDoHAddress}
		receipt, _, err := runtime.ControlProtectedEpoch(ctx, job.BoxID, sdk.ProtectedOutboundControl, payload)
		if (applying || bytes.Equal(managed["operation"], []byte(`"retire_prepared"`))) && err != nil && ctx.Err() == nil {
			// Runtime may have installed a route before the worker lost its
			// reply. The API settles only a matching installed/rollback receipt.
			payload.Command = map[string]json.RawMessage{"operation": json.RawMessage(`"inspect"`)}
			receipt, _, err = runtime.ControlProtectedEpoch(ctx, job.BoxID, sdk.ProtectedOutboundControl, payload)
		}
		return wrap(receipt, err)
	}
	return nil, errProtectedAuthorization
}

func decodeProtectedJobBody(body string, target any) error {
	decoder := json.NewDecoder(strings.NewReader(body))
	decoder.DisallowUnknownFields()
	if err := decoder.Decode(target); err != nil {
		return err
	}
	if decoder.Decode(new(any)) != io.EOF {
		return errors.New("invalid protected job body")
	}
	return nil
}
