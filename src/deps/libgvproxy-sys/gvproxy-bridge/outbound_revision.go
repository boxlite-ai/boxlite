package main

import (
	"crypto/rand"
	"encoding/hex"
	"encoding/json"
	"fmt"
	"net/http"
	"strconv"
	"strings"
)

const outboundRevisionHeader = "X-Boxlite-Outbound-Revision"
const outboundStatusPath = "/network/outbound/status"
const outboundSnapshotPath = "/network/outbound/snapshot"

func newOutboundRevision() (string, error) {
	var value [16]byte
	if _, err := rand.Read(value[:]); err != nil {
		return "", fmt.Errorf("allocate outbound revision: %w", err)
	}
	return hex.EncodeToString(value[:]), nil
}

func validOutboundRevision(value string) bool {
	if len(value) == 0 || len(value) > 128 {
		return false
	}
	for _, c := range value {
		if !(c >= 'a' && c <= 'z' || c >= 'A' && c <= 'Z' || c >= '0' && c <= '9' || c == '-' || c == '_') {
			return false
		}
	}
	return true
}

// If-Match uses strong comparison. Parse the complete list before accepting a
// match, so a valid tag followed by malformed input cannot authorize a write.
func matchesOutboundRevision(condition, revision string) bool {
	condition = strings.TrimSpace(condition)
	if condition == "*" {
		return true
	}
	matched := false
	for condition != "" {
		weak := strings.HasPrefix(condition, "W/")
		if weak {
			condition = condition[2:]
		}
		if len(condition) < 2 || condition[0] != '"' {
			return false
		}
		end := strings.IndexByte(condition[1:], '"') + 1
		if end == 0 {
			return false
		}
		value := condition[1:end]
		for _, c := range []byte(value) {
			if c < 0x21 || c == 0x7f {
				return false
			}
		}
		matched = matched || !weak && value == revision
		condition = strings.TrimSpace(condition[end+1:])
		if condition == "" {
			return matched
		}
		if condition[0] != ',' {
			return false
		}
		condition = strings.TrimSpace(condition[1:])
		if condition == "" {
			return false
		}
	}
	return false
}

func requestedOutboundCandidate(r *http.Request) (string, error) {
	values := r.Header.Values(outboundRevisionHeader)
	if len(values) != 1 {
		return "", fmt.Errorf("expected one candidate revision")
	}
	candidate := values[0]
	if !validOutboundRevision(candidate) || candidate == "initial" {
		return "", fmt.Errorf("invalid candidate revision")
	}
	return candidate, nil
}

func revisionForOutboundUpdate(r *http.Request, current string) (string, int, error) {
	conditions := r.Header.Values("If-Match")
	condition := strings.TrimSpace(strings.Join(conditions, ","))
	candidate := r.Header.Get(outboundRevisionHeader)
	if r.URL.Path == outboundSnapshotPath {
		if len(condition) < 2 || condition[0] != '"' || condition[len(condition)-1] != '"' || !validOutboundRevision(condition[1:len(condition)-1]) {
			return "", http.StatusBadRequest, fmt.Errorf("candidate revision requires one strong expected revision")
		}
	}
	if len(conditions) > 0 && !matchesOutboundRevision(condition, current) {
		return "", http.StatusPreconditionFailed, fmt.Errorf("outbound revision precondition failed")
	}
	if candidate == "" {
		value, err := newOutboundRevision()
		if err != nil {
			return "", http.StatusInternalServerError, err
		}
		return value, http.StatusOK, nil
	}
	if candidate == current {
		return "", http.StatusBadRequest, fmt.Errorf("candidate revision must be fresh")
	}
	return candidate, http.StatusOK, nil
}

func (p *outboundPolicyController) serveStatus(w http.ResponseWriter, r *http.Request) {
	if r.Method != http.MethodGet {
		w.Header().Set("Allow", "GET")
		http.Error(w, "GET required", http.StatusMethodNotAllowed)
		return
	}
	snapshot := p.active.Load()
	var binding *managedProxyBinding
	var diagnostic *proxyFailure
	if snapshot.proxyDNS != nil {
		binding = snapshot.proxyDNS.binding
		if binding != nil && snapshot.state == "confirmed" && !snapshot.ingressClosed() && snapshot.dialer.diagnostic != nil {
			diagnostic = snapshot.dialer.diagnostic.Load()
		}
	}
	capabilities := []string{"revision-v1", "bounded-retry-v1"}
	if snapshot.managed {
		capabilities = append(capabilities, "managed-proxy-v1", "managed-proxy-udp-v1")
	}
	var proxyUDP *managedProxyUDP
	if snapshot.state == "confirmed" && (snapshot.recoveryGate == nil || !snapshot.recoveryGate.Sealed) {
		proxyUDP = snapshot.proxyUDP
	}
	w.Header().Set("Content-Type", "application/json")
	_ = json.NewEncoder(w).Encode(struct {
		Policy       outboundPolicy       `json:"policy"`
		Revision     string               `json:"revision"`
		State        string               `json:"application_state"`
		Capabilities []string             `json:"capabilities"`
		Binding      *managedProxyBinding `json:"binding,omitempty"`
		RecoveryGate *recoveryGate        `json:"recovery_gate,omitempty"`
		ProxyUDP     *managedProxyUDP     `json:"proxy_udp,omitempty"`
		Diagnostic   *proxyFailure        `json:"proxy_diagnostic,omitempty"`
	}{snapshot.policy, snapshot.revision, snapshot.state, capabilities, binding, snapshot.recoveryGate, proxyUDP, diagnostic})
}

func outboundETag(revision string) string { return strconv.Quote(revision) }
