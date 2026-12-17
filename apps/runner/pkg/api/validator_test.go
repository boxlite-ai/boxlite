// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

package api

import (
	"errors"
	"strings"
	"testing"

	"github.com/boxlite-ai/runner/pkg/api/dto"
)

func TestDefaultValidatorBoxRequests(t *testing.T) {
	var v DefaultValidator
	disabled := false
	request := dto.CreateBoxDTO{
		Id: "demo", Image: "alpine", OsUser: "root", MemoryQuota: 0.125, StorageQuota: 1,
		OutboundEnabled: &disabled, Registry: &dto.RegistryDTO{Url: "registry.example"},
	}
	batch := []dto.CreateBoxDTO{request}
	for _, input := range []any{nil, "metadata", request, &request, &batch} {
		if err := v.ValidateStruct(input); err != nil {
			t.Fatalf("%T: %v", input, err)
		}
	}
	if v.Engine() == nil || v.Engine() != v.validate {
		t.Fatal("Engine did not return the validator used to bind requests")
	}
	missingPolicy, tooSmall := request, request
	missingPolicy.OutboundEnabled = nil
	tooSmall.MemoryQuota = 0.124
	err := v.ValidateStruct([2]dto.CreateBoxDTO{missingPolicy, tooSmall})
	var failures SliceValidationError
	if !errors.As(err, &failures) || len(failures) != 2 ||
		!strings.Contains(failures[0].Error(), "OutboundEnabled") || !strings.Contains(failures[1].Error(), "MemoryQuota") {
		t.Fatalf("batch validation errors = %v", err)
	}
}

func TestSliceValidationErrorKeepsIndexes(t *testing.T) {
	if got := (SliceValidationError{}).Error(); got != "" {
		t.Errorf("empty errors = %q", got)
	}
	failures := SliceValidationError{nil, errors.New("invalid image"), nil, errors.New("missing user")}
	if got := failures.Error(); got != "[1]: invalid image\n[3]: missing user" {
		t.Errorf("got %q", got)
	}
}
