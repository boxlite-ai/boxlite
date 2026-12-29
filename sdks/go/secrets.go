package boxlite

/*
#include "bridge.h"
*/
import "C"

import (
	"context"
	"encoding/json"
	"strings"
	"sync"
	"unicode/utf8"
	"unsafe"
)

// SecretIdentity pairs an immutable deletion ID with a Box binding name.
type SecretIdentity struct {
	ID   string `json:"id"`
	Name string `json:"name"`
}

// SecretMetadata describes the stored routing policy without the secret value.
type SecretMetadata struct {
	SecretIdentity
	Hosts       []string          `json:"hosts"`
	Headers     map[string]string `json:"headers"`
	Placeholder string            `json:"placeholder"`
}

// Secrets manages named organization secrets. Calls check cancellation before
// starting a synchronous native operation. Context cancellation cannot stop it.
type Secrets struct {
	mu     sync.Mutex
	handle *C.CBoxliteSecretHandle
}

// Secrets returns a hosted secret handle. Call Close to release it.
func (r *Runtime) Secrets() (*Secrets, error) {
	// Runtime.Close frees the native pointer under this lock.
	r.agentMu.RLock()
	defer r.agentMu.RUnlock()
	if r.agentClosed || r.handle == nil {
		return nil, ErrRuntimeClosed
	}
	var handle *C.CBoxliteSecretHandle
	var cerr C.CBoxliteError
	if C.boxlite_runtime_secrets(r.handle, &handle, &cerr) != C.Ok {
		return nil, freeError(&cerr)
	}
	return &Secrets{handle: handle}, nil
}

// Close waits for any running operation and releases the native handle.
func (s *Secrets) Close() error {
	if s != nil {
		s.mu.Lock()
		defer s.mu.Unlock()
		C.boxlite_free_secret_handle(s.handle)
		s.handle = nil
	}
	return nil
}

// On success the caller holds the lock until the C operation completes.
func (s *Secrets) begin(ctx context.Context) error {
	if err := ctx.Err(); err != nil {
		return err
	}
	if s != nil {
		s.mu.Lock()
		if err := ctx.Err(); err != nil {
			s.mu.Unlock()
			return err
		}
		if s.handle != nil {
			return nil
		}
		s.mu.Unlock()
	}
	return &Error{Code: ErrInvalidState, Message: "secret handle is closed"}
}

// encoding/json silently replaces invalid UTF-8, which would change credentials.
func secretInput(spec Secret) ([]byte, error) {
	fields := append([]string{spec.Name, spec.Value, spec.Placeholder}, spec.Hosts...)
	for key, template := range spec.Headers {
		fields = append(fields, key, template)
	}
	for _, field := range fields {
		if !utf8.ValidString(field) || strings.ContainsRune(field, 0) {
			return nil, &Error{Code: ErrInvalidArgument, Message: "secret fields require UTF-8 without NUL"}
		}
	}
	body := map[string]any{"name": spec.Name, "value": spec.Value, "hosts": spec.Hosts, "headers": spec.Headers}
	if spec.Placeholder != "" {
		body["placeholder"] = spec.Placeholder
	}
	return json.Marshal(body)
}

func secretResult[T *SecretIdentity | []SecretMetadata](result *C.char, cerr *C.CBoxliteError) (T, error) {
	if err := freeError(cerr); err != nil {
		return nil, err
	}
	defer freeBoxliteString(result)
	var value T
	if err := json.Unmarshal([]byte(cString(result)), &value); err != nil {
		return nil, err
	}
	return value, nil
}

// Create saves a secret for reuse with WithSecretReference. Requires write:secrets.
func (s *Secrets) Create(ctx context.Context, spec Secret) (*SecretIdentity, error) {
	if err := s.begin(ctx); err != nil {
		return nil, err
	}
	defer s.mu.Unlock()
	input, err := secretInput(spec)
	if err != nil {
		return nil, err
	}
	body := append(input, 0)
	var result *C.char
	var cerr C.CBoxliteError
	C.boxlite_secret_create(s.handle, (*C.char)(unsafe.Pointer(&body[0])), &result, &cerr)
	return secretResult[*SecretIdentity](result, &cerr)
}

// List returns all pages of routing metadata. Requires read:secrets.
func (s *Secrets) List(ctx context.Context) ([]SecretMetadata, error) {
	if err := s.begin(ctx); err != nil {
		return nil, err
	}
	defer s.mu.Unlock()
	var result *C.char
	var cerr C.CBoxliteError
	C.boxlite_secret_list(s.handle, &result, &cerr)
	return secretResult[[]SecretMetadata](result, &cerr)
}

// Remove deletes an unused secret by UUID. Requires write:secrets.
func (s *Secrets) Remove(ctx context.Context, id string) error {
	if err := s.begin(ctx); err != nil {
		return err
	}
	defer s.mu.Unlock()
	if strings.ContainsRune(id, 0) {
		return &Error{Code: ErrInvalidArgument, Message: "secret ID contains NUL"}
	}
	key := append([]byte(id), 0)
	var cerr C.CBoxliteError
	C.boxlite_secret_remove(s.handle, (*C.char)(unsafe.Pointer(&key[0])), &cerr)
	return freeError(&cerr)
}
