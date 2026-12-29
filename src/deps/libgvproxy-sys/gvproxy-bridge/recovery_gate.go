package main

import (
	"context"
	"encoding/json"
	"fmt"
	"io"
	"net/http"
	"time"
)

const outboundRecoveryGatePath = "/network/outbound/recovery-gate"

type recoveryGateID struct {
	Epoch      string `json:"epoch"`
	Generation string `json:"generation"`
}

func (id recoveryGateID) valid() bool {
	return validProxyID(id.Epoch) && validProxyID(id.Generation)
}

type recoveryGate struct {
	recoveryGateID
	Closed        bool `json:"closed"`
	Sealed        bool `json:"sealed"`
	UnbindPending bool `json:"unbind_pending"`

	// Retrying a seal must not confirm a previously uncertain policy.
	stateBeforeSeal string
}

type recoveryGateRequest struct {
	recoveryGateID
	Action  string               `json:"action"`
	Attempt string               `json:"attempt"`
	Binding *managedProxyBinding `json:"binding"`
}

type managedProxyUDP struct {
	recoveryGateID
	Phase string `json:"phase"`
}

func (s *outboundSnapshot) prepareProxyUDP() error {
	if s.policy.UDP != "proxy" {
		return nil
	}
	if s.proxyDNS == nil || s.proxyDNS.binding == nil {
		return fmt.Errorf("proxied UDP requires a managed binding")
	}
	if s.policy.Mode == "disabled" {
		return nil
	}
	generation, err := newProxyID()
	if err != nil {
		return err
	}
	s.proxyUDP = &managedProxyUDP{
		recoveryGateID: recoveryGateID{Epoch: s.proxyDNS.binding.Epoch, Generation: generation},
		Phase:          "installed_closed",
	}
	return nil
}

func (p *outboundPolicyController) serveRecoveryGate(w http.ResponseWriter, r *http.Request) {
	if r.Method == http.MethodGet {
		p.writeProxyReceipt(w)
		return
	}
	if r.Method != http.MethodPut {
		w.Header().Set("Allow", "GET, PUT")
		http.Error(w, "GET or PUT required", http.StatusMethodNotAllowed)
		return
	}
	if !p.beginPut() {
		http.Error(w, "managed network stopped", http.StatusServiceUnavailable)
		return
	}
	defer p.puts.Done()

	controller := http.NewResponseController(w)
	if controller.SetReadDeadline(time.Now().Add(5*time.Second)) == nil {
		defer controller.SetReadDeadline(time.Time{})
	}
	var request recoveryGateRequest
	decoder := json.NewDecoder(http.MaxBytesReader(w, r.Body, 4096))
	decoder.DisallowUnknownFields()
	if decoder.Decode(&request) != nil || decoder.Decode(new(any)) != io.EOF ||
		!request.valid() || !validProxyID(request.Attempt) ||
		(request.Action != "release" && request.Action != "release_udp" && request.Action != "seal" && request.Action != "settle_unbind") {
		http.Error(w, "invalid recovery gate request", http.StatusBadRequest)
		return
	}

	p.mu.Lock()
	defer p.mu.Unlock()
	if status := p.changeRecoveryGate(r.Context(), request); status != http.StatusNoContent {
		http.Error(w, "recovery gate change was not confirmed", status)
		return
	}
	w.WriteHeader(http.StatusNoContent)
}

func (p *outboundPolicyController) changeRecoveryGate(ctx context.Context, request recoveryGateRequest) int {
	if ctx.Err() != nil {
		return http.StatusServiceUnavailable
	}
	active := p.active.Load()
	if active.recoveryGate == nil || active.attempt != request.Attempt || !recoveryBindingMatches(active, request.Binding) {
		return http.StatusPreconditionFailed
	}
	gate := *active.recoveryGate
	if request.Action == "release_udp" {
		if active.proxyUDP == nil || active.proxyUDP.recoveryGateID != request.recoveryGateID {
			return http.StatusPreconditionFailed
		}
	} else if gate.recoveryGateID != request.recoveryGateID {
		return http.StatusPreconditionFailed
	}
	if request.Action == "seal" {
		return p.sealRoute(ctx, active, gate)
	}
	if gate.Sealed || active.state != "confirmed" {
		return http.StatusConflict
	}

	next := *active
	next.recoveryGate = &gate
	switch request.Action {
	case "release_udp":
		if active.ingressClosed() {
			return http.StatusConflict
		}
		if active.proxyUDP.Phase == "open" {
			return http.StatusNoContent
		}
		udp := *active.proxyUDP
		udp.Phase = "open"
		next.proxyUDP = &udp
	case "settle_unbind":
		// Settlement leaves a recovering boot closed until its own release.
		if active.proxyDNS != nil {
			return http.StatusConflict
		}
		if !gate.UnbindPending {
			return http.StatusNoContent
		}
		gate.UnbindPending = false
	case "release":
		if gate.UnbindPending {
			return http.StatusConflict
		}
		if !gate.Closed {
			return http.StatusNoContent
		}
		gate.Closed = false
	default:
		return http.StatusBadRequest
	}
	if !p.confirmManaged(&next) {
		return http.StatusServiceUnavailable
	}
	return http.StatusNoContent
}

func (p *outboundPolicyController) sealRoute(ctx context.Context, active *outboundSnapshot, gate recoveryGate) int {
	if gate.Sealed {
		return http.StatusNoContent
	}
	next := *active
	next.recoveryGate = &gate
	gate.Closed = true
	if gate.stateBeforeSeal == "" {
		gate.stateBeforeSeal = active.state
	}
	if !p.publish(&next, "pending") {
		return http.StatusServiceUnavailable
	}
	if active.retire(ctx, nil) != nil {
		p.publish(&next, "uncertain")
		return http.StatusServiceUnavailable
	}
	sealed := gate
	sealed.Sealed = true
	sealed.stateBeforeSeal = ""
	next.recoveryGate = &sealed
	next.udpRelay = nil
	if !p.publish(&next, gate.stateBeforeSeal) {
		return http.StatusServiceUnavailable
	}
	return http.StatusNoContent
}

func recoveryBindingMatches(snapshot *outboundSnapshot, expected *managedProxyBinding) bool {
	if snapshot.proxyDNS == nil {
		return expected == nil
	}
	actual := snapshot.proxyDNS.binding
	return expected != nil && actual != nil && *expected == *actual
}
