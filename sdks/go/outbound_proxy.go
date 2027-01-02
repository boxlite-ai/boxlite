package boxlite

/*
#include "bridge.h"
#include <stdlib.h>
*/
import "C"

import (
	"context"
	"encoding/json"
	"fmt"
	"strings"
	"unsafe"
)

// OutboundProxy is the public projection of an organization registration.
type OutboundProxy struct {
	RegistrationID       string `json:"registration_id"`
	Name                 string `json:"name"`
	URL                  string `json:"url"`
	CredentialConfigured bool   `json:"credential_configured"`
}

// ProxyCredential is write-only. Use NewProxyCredential to validate its fields.
type ProxyCredential struct{ username, password string }

func NewProxyCredential(username, password string) (*ProxyCredential, error) {
	for _, field := range []string{username, password} {
		if len(field) == 0 || len(field) > 255 || strings.ContainsFunc(field, func(r rune) bool { return r < ' ' || r > '~' }) {
			return nil, fmt.Errorf("boxlite: proxy credentials require 1 to 255 printable ASCII characters per field")
		}
	}
	return &ProxyCredential{username, password}, nil
}

func (ProxyCredential) String() string     { return "ProxyCredential{[redacted]}" }
func (c ProxyCredential) GoString() string { return c.String() }

// ProxyUpdate preserves omitted fields. Set ClearCredential to clear a login.
type ProxyUpdate struct {
	RegistrationID  string
	URL             *string
	Credential      *ProxyCredential
	ClearCredential bool
}

type ProxyMutationState string

const (
	ProxyRejected ProxyMutationState = "rejected"
	ProxyAccepted ProxyMutationState = "accepted"
	ProxyUnknown  ProxyMutationState = "unknown"
)

type ProxyMutation struct {
	State          ProxyMutationState `json:"state"`
	HTTPStatus     uint16             `json:"http_status"`
	RegistrationID string             `json:"registration_id"` // Set only on confirmed creation.
}

type ProxyMutationError struct{ Outcome ProxyMutation }

func (e *ProxyMutationError) Error() string {
	return fmt.Sprintf("boxlite: proxy change %s (HTTP %d)", e.Outcome.State, e.Outcome.HTTPStatus)
}

func proxyMutationResult(code C.enum_BoxliteErrorCode, failure *C.CBoxliteError, value *C.char) (ProxyMutation, error) {
	defer C.boxlite_free_string(value)
	if code != C.Ok {
		return ProxyMutation{State: ProxyRejected}, freeError(failure)
	}
	var result ProxyMutation
	if json.Unmarshal([]byte(C.GoString(value)), &result) != nil || (result.State != ProxyAccepted && result.State != ProxyRejected && result.State != ProxyUnknown) {
		result = ProxyMutation{State: ProxyUnknown}
	}
	if result.State != ProxyAccepted {
		return result, &ProxyMutationError{Outcome: result}
	}
	return result, nil
}

// The native proxy operations are blocking. Cancellation is checked before I/O.
func (r *Runtime) lockProxyRuntime(ctx context.Context) (func(), error) {
	if r == nil {
		return nil, ErrRuntimeClosed
	}
	r.proxyMu.RLock()
	select {
	case <-r.closing:
		r.proxyMu.RUnlock()
		return nil, ErrRuntimeClosed
	default:
	}
	if r.handle == nil {
		r.proxyMu.RUnlock()
		return nil, ErrRuntimeClosed
	}
	if err := ctx.Err(); err != nil {
		r.proxyMu.RUnlock()
		return nil, err
	}
	return r.proxyMu.RUnlock, nil
}

func optionalProxyCString(value *string) (*C.char, func(), error) {
	if value == nil {
		return nil, func() {}, nil
	}
	if strings.IndexByte(*value, 0) >= 0 {
		return nil, nil, fmt.Errorf("boxlite: proxy argument contains a NUL byte")
	}
	result := C.CString(*value)
	return result, func() { C.free(unsafe.Pointer(result)) }, nil
}

func (r *Runtime) readProxies(ctx context.Context, name *string, result any) error {
	unlock, err := r.lockProxyRuntime(ctx)
	if err != nil {
		return err
	}
	defer unlock()
	cName, freeName, err := optionalProxyCString(name)
	if err != nil {
		return err
	}
	defer freeName()
	var value *C.char
	var failure C.CBoxliteError
	code := C.boxlite_outbound_proxy_read(r.handle, cName, &value, &failure)
	defer C.boxlite_free_string(value)
	if code != C.Ok {
		return freeError(&failure)
	}
	return json.Unmarshal([]byte(C.GoString(value)), result)
}

func (r *Runtime) ListOutboundProxies(ctx context.Context) ([]OutboundProxy, error) {
	var result []OutboundProxy
	err := r.readProxies(ctx, nil, &result)
	return result, err
}

func (r *Runtime) OutboundProxy(ctx context.Context, name string) (OutboundProxy, error) {
	var result OutboundProxy
	err := r.readProxies(ctx, &name, &result)
	return result, err
}

func (r *Runtime) CreateOutboundProxy(ctx context.Context, name, url string, credential *ProxyCredential) (ProxyMutation, error) {
	return r.mutateOutboundProxy(ctx, name, ProxyUpdate{URL: &url, Credential: credential}, "create")
}

func (r *Runtime) UpdateOutboundProxy(ctx context.Context, name string, update ProxyUpdate) (ProxyMutation, error) {
	return r.mutateOutboundProxy(ctx, name, update, "update")
}

func (r *Runtime) DeleteOutboundProxy(ctx context.Context, name, registrationID string) (ProxyMutation, error) {
	return r.mutateOutboundProxy(ctx, name, ProxyUpdate{RegistrationID: registrationID}, "delete")
}

func (r *Runtime) mutateOutboundProxy(ctx context.Context, name string, update ProxyUpdate, method string) (ProxyMutation, error) {
	result := ProxyMutation{State: ProxyRejected}
	unlock, err := r.lockProxyRuntime(ctx)
	if err != nil {
		return result, err
	}
	defer unlock()
	cName, freeName, err := optionalProxyCString(&name)
	if err != nil {
		return result, err
	}
	defer freeName()
	cURL, freeURL, err := optionalProxyCString(update.URL)
	if err != nil {
		return result, err
	}
	defer freeURL()
	var id *C.char
	if method != "create" {
		if update.RegistrationID == "" {
			return result, fmt.Errorf("registration ID is required")
		}
		var freeID func()
		id, freeID, err = optionalProxyCString(&update.RegistrationID)
		if err != nil {
			return result, err
		}
		defer freeID()
	}
	var username, password *C.char
	if update.Credential != nil {
		if _, err := NewProxyCredential(update.Credential.username, update.Credential.password); err != nil {
			return result, err
		}
		username = C.CString(update.Credential.username)
		password = C.CString(update.Credential.password)
		defer C.free(unsafe.Pointer(username))
		defer C.free(unsafe.Pointer(password))
	}
	var value *C.char
	var failure C.CBoxliteError
	var code C.enum_BoxliteErrorCode
	switch method {
	case "create":
		code = C.boxlite_outbound_proxy_create(r.handle, cName, cURL, username, password, &value, &failure)
	case "update":
		var clear C.uint8_t
		if update.ClearCredential {
			clear = 1
		}
		code = C.boxlite_outbound_proxy_update(r.handle, cName, id, cURL, username, password, clear, &value, &failure)
	default:
		code = C.boxlite_outbound_proxy_delete(r.handle, cName, id, &value, &failure)
	}
	return proxyMutationResult(code, &failure, value)
}

// SetManagedProxy uses a binding-only outbound update. A nil name unbinds.
func (n *Network) SetManagedProxy(ctx context.Context, name *string) error {
	body, err := json.Marshal(map[string]*string{"proxy": name})
	if err != nil {
		return err
	}
	err = n.sendPolicy(ctx, body, false)
	if native, ok := err.(*Error); ok {
		var receipt struct {
			Kind string
			ProxyMutation
		}
		if json.Unmarshal([]byte(native.Message), &receipt) == nil && receipt.Kind == "proxy_binding" {
			return &ProxyMutationError{Outcome: receipt.ProxyMutation}
		}
	}
	return err
}

type ManagedProxyStatus struct {
	Proxy *string          `json:"proxy"`
	UDP   *OutboundUDPMode `json:"udp,omitempty"`
}

type ManagedCreateAdmission string

const (
	ManagedCreateRejected ManagedCreateAdmission = "rejected"
	ManagedCreateAdmitted ManagedCreateAdmission = "admitted"
	ManagedCreateUnknown  ManagedCreateAdmission = "unknown"
)

type ManagedCreateError struct {
	Admission  ManagedCreateAdmission
	HTTPStatus uint16
	BoxID      string
	Cause      error
}

func (e *ManagedCreateError) Error() string {
	return fmt.Sprintf("boxlite: managed Box create %s (HTTP %d, Box %q): %v", e.Admission, e.HTTPStatus, e.BoxID, e.Cause)
}

func (e *ManagedCreateError) Unwrap() error { return e.Cause }

type proxySelection struct {
	name *string
	udp  []OutboundUDPMode
}

// WithOutboundProxy selects a Cloud registration. A nil name requests explicit
// unbound creation. Omit this option for an ordinary local or remote create.
func WithOutboundProxy(name *string, udp ...OutboundUDPMode) BoxOption {
	return func(c *boxConfig) { c.checkpointOverride = true; c.proxy = &proxySelection{name, udp} }
}

func (p *proxySelection) apply(options *C.CBoxliteOptions) error {
	name, freeName, err := optionalProxyCString(p.name)
	if err != nil {
		return err
	}
	defer freeName()
	var mode *string
	if len(p.udp) > 1 {
		return fmt.Errorf("expected at most one UDP preference")
	}
	if len(p.udp) == 1 {
		value := string(p.udp[0])
		mode = &value
	}
	udp, freeUDP, err := optionalProxyCString(mode)
	if err != nil {
		return err
	}
	defer freeUDP()
	if C.boxlite_options_set_outbound_proxy(options, name, udp) != C.Ok {
		return &Error{Code: ErrInvalidArgument, Message: "invalid outbound proxy selection"}
	}
	return nil
}

func (c *boxConfig) creationError(err error, admission ManagedCreateAdmission) error {
	if c.proxy == nil {
		return err
	}
	result := &ManagedCreateError{Admission: admission, Cause: err}
	if native, ok := err.(*Error); ok && admission == ManagedCreateUnknown {
		var receipt struct {
			Kind       string
			Admission  ManagedCreateAdmission
			HTTPStatus uint16 `json:"http_status"`
			BoxID      string `json:"box_id"`
			Detail     string
		}
		if json.Unmarshal([]byte(native.Message), &receipt) == nil && receipt.Kind == "proxy_create" {
			result.Admission = receipt.Admission
			result.HTTPStatus = receipt.HTTPStatus
			result.BoxID = receipt.BoxID
			result.Cause = &Error{Code: native.Code, Message: receipt.Detail}
		}
	}
	return result
}
