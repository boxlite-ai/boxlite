package main

import (
	"bytes"
	"crypto/rand"
	"encoding/hex"
	"encoding/json"
	"fmt"
	"net/http"
)

// Only the trusted host can send this member of a policy PUT. A missing
// route is malformed. Explicit null starts an unbind. "keep" applies
// policy to the already authenticated route without receiving credentials.
type proxyChange struct {
	Epoch    string          `json:"epoch"`
	Previous string          `json:"previous"`
	Attempt  string          `json:"attempt"`
	Route    json.RawMessage `json:"route"`
}

func newProxyID() (string, error) {
	var value [16]byte
	if _, err := rand.Read(value[:]); err != nil {
		return "", fmt.Errorf("allocate proxy identity: %w", err)
	}
	return hex.EncodeToString(value[:]), nil
}

func validProxyID(id string) bool {
	if len(id) == 0 || len(id) > 128 {
		return false
	}
	for _, c := range id {
		if !(c >= 'a' && c <= 'z' || c >= 'A' && c <= 'Z' || c >= '0' && c <= '9' || c == '-' || c == '_') {
			return false
		}
	}
	return true
}

// Called with the controller lock held. Only the matching boot and
// predecessor can retire the installed route.
func (p *outboundPolicyController) applyProxyChange(w http.ResponseWriter, r *http.Request, policy outboundPolicy, change proxyChange, current *outboundSnapshot) {
	gate := current.recoveryGate
	if gate == nil {
		http.Error(w, "managed proxy network is unavailable", http.StatusConflict)
		return
	}
	if gate.Epoch != change.Epoch || current.attempt != change.Previous {
		http.Error(w, "proxy owner changed", http.StatusPreconditionFailed)
		return
	}
	if !validProxyID(change.Attempt) || change.Attempt == current.attempt {
		http.Error(w, "invalid proxy attempt", http.StatusBadRequest)
		return
	}
	route := current.proxyDNS
	if bytes.Equal(change.Route, []byte(`"keep"`)) {
		if route == nil || route.binding == nil || route.binding.Epoch != gate.Epoch {
			http.Error(w, "invalid existing proxy route", http.StatusPreconditionFailed)
			return
		}
	} else {
		var config *managedRouteConfig
		decoder := json.NewDecoder(bytes.NewReader(change.Route))
		decoder.DisallowUnknownFields()
		if decoder.Decode(&config) != nil {
			http.Error(w, "invalid proxy change", http.StatusBadRequest)
			return
		}
		if config != nil && (config.Binding == nil || config.Binding.Epoch != gate.Epoch) {
			http.Error(w, "proxy boot changed", http.StatusPreconditionFailed)
			return
		}
		if config == nil && policy.UDP != "" {
			http.Error(w, "udp requires a proxy", http.StatusBadRequest)
			return
		}
		var err error
		route, err = config.resolver(p.config.Subnet, p.dnsWork, p.transport.link)
		if err != nil {
			http.Error(w, "invalid proxy configuration", http.StatusBadRequest)
			return
		}
	}
	if err := p.replaceManagedRoute(r.Context(), policy, change.Attempt, route); err != nil {
		http.Error(w, err.Error(), http.StatusInternalServerError)
		return
	}
	p.writeProxyReceipt(w)
}

// Return the installed identity, never dial parameters or credentials.
func (p *outboundPolicyController) writeProxyReceipt(w http.ResponseWriter) {
	s := p.active.Load()
	// Managed receipts use the persisted spelling. Ordinary PUT still
	// echoes an explicit [] when it clears the last denial.
	policy := s.policy
	if len(policy.DenyNet) == 0 && (s.filter == nil || s.filter.policy == nil) {
		policy.DenyNet = nil
	}
	var binding *managedProxyBinding
	var diagnostic *proxyFailure
	if s.proxyDNS != nil {
		binding = s.proxyDNS.binding
		if binding != nil && s.state == "confirmed" && !s.ingressClosed() && s.dialer.diagnostic != nil {
			diagnostic = s.dialer.diagnostic.Load()
		}
	}
	var udp *managedProxyUDP
	if s.state == "confirmed" && s.recoveryGate != nil && !s.recoveryGate.Sealed {
		udp = s.proxyUDP
	}
	w.Header().Set("Content-Type", "application/json")
	_ = json.NewEncoder(w).Encode(struct {
		Policy       outboundPolicy       `json:"policy"`
		Attempt      string               `json:"attempt"`
		State        string               `json:"application_state"`
		Binding      *managedProxyBinding `json:"binding,omitempty"`
		RecoveryGate *recoveryGate        `json:"recovery_gate"`
		ProxyUDP     *managedProxyUDP     `json:"proxy_udp,omitempty"`
		Diagnostic   *proxyFailure        `json:"proxy_diagnostic,omitempty"`
	}{policy, s.attempt, s.state, binding, s.recoveryGate, udp, diagnostic})
}
