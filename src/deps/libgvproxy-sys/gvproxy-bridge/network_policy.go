package main

import (
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"net/http"
	"sync"
	"sync/atomic"

	"github.com/containers/gvisor-tap-vsock/pkg/types"
	"github.com/containers/gvisor-tap-vsock/pkg/virtualnetwork"
	"gvisor.dev/gvisor/pkg/tcpip"
	"gvisor.dev/gvisor/pkg/tcpip/stack"
)

type outboundPolicy struct {
	Mode     string   `json:"mode"`
	AllowNet ruleList `json:"allow_net"`
	DenyNet  ruleList `json:"deny_net,omitzero"`
}

// A missing list and an explicit [] have distinct replacement semantics.
type ruleList []string

func (list *ruleList) UnmarshalJSON(data []byte) error {
	if bytes.Equal(data, []byte("null")) {
		return fmt.Errorf("expected a rule array")
	}
	return json.Unmarshal(data, (*[]string)(list))
}

// Only the startup wire nests both lists in the legacy array slot. An old
// bridge cannot silently accept an extended configuration and drop its denies.
func (cfg *GvproxyConfig) UnmarshalJSON(data []byte) error {
	type plain GvproxyConfig
	wire := struct {
		*plain
		Rules json.RawMessage `json:"allow_net"`
	}{plain: (*plain)(cfg)}
	if err := json.Unmarshal(data, &wire); err != nil {
		return err
	}
	if len(wire.Rules) == 0 {
		return nil
	}
	if wire.Rules[0] == '[' {
		return json.Unmarshal(wire.Rules, &cfg.AllowNet)
	}
	var lists struct {
		Allow ruleList `json:"allow_net"`
		Deny  ruleList `json:"deny_net"`
	}
	decoder := json.NewDecoder(bytes.NewReader(wire.Rules))
	decoder.DisallowUnknownFields()
	if err := decoder.Decode(&lists); err != nil || lists.Allow == nil || lists.Deny == nil {
		return fmt.Errorf("invalid startup outbound rules")
	}
	cfg.AllowNet, cfg.DenyNet = lists.Allow, lists.Deny
	return nil
}

type egressTransport struct {
	link          *guestLink
	resolveFamily familyResolver
	resolve       resolveFunc
	dial          dialFunc
	connect       connectFunc
}

type nicOperations interface {
	EnableNIC(tcpip.NICID) tcpip.Error
	DisableNIC(tcpip.NICID) tcpip.Error
}

// One controller owns policy replacement for both transports and the NIC.
// Forwarders capture immutable snapshots, so established flows keep their policy and transport.
type outboundPolicyController struct {
	mu        sync.Mutex
	active    atomic.Pointer[outboundSnapshot]
	config    *types.Configuration
	guestIP   string
	stack     *stack.Stack
	nic       tcpip.NICID
	nicOps    nicOperations
	transport egressTransport

	// Under mu, only a failed transition between two unmarked policies
	// can be retried by a Runtime that cannot send deny_net.
	legacyNICRetry bool
}

func newOutboundPolicyController(vn *virtualnetwork.VirtualNetwork, config *types.Configuration, guestIP string, ca *BoxCA, secrets *SecretHostMatcher, initial outboundPolicy, transport egressTransport) (*outboundPolicyController, error) {
	s, err := stackOf(vn)
	if err != nil {
		return nil, err
	}
	nics := s.NICInfo()
	if len(nics) != 1 {
		return nil, fmt.Errorf("policy updates require one guest NIC, got %d", len(nics))
	}
	p := &outboundPolicyController{config: config, guestIP: guestIP, stack: s, nicOps: s, transport: transport}
	for id := range nics {
		p.nic = id
	}
	snapshot, err := p.compile(context.Background(), initial, nil)
	if err != nil {
		return nil, err
	}
	p.publish(snapshot, "pending")
	if err := installOutboundHandlers(p.stack, config, config.Ec2MetadataAccess, p.active.Load, ca, secrets); err != nil {
		return nil, err
	}
	if initial.Mode == "disabled" {
		if err := p.nicOps.DisableNIC(p.nic); err != nil {
			return nil, fmt.Errorf("suspend initial guest NIC: %s", err)
		}
	}
	p.publish(snapshot, "confirmed")
	return p, nil
}

func (p *outboundPolicyController) newDialer(filter *AllowNetFilter) (*egressDialer, error) {
	return p.transport.newDialer(filter, p.config.Subnet)
}

func (p *outboundPolicyController) apply(candidate *outboundSnapshot) error {
	policy := candidate.policy
	previous := p.active.Load()
	transition := previous
	var nicErr tcpip.Error
	if policy.Mode == "disabled" {
		transition = candidate
		p.publish(transition, "pending")
		nicErr = p.nicOps.DisableNIC(p.nic)
	} else if previous.policy.Mode == "disabled" {
		// Retain the disabled snapshot while the NIC is being enabled.
		p.publish(transition, "pending")
		nicErr = p.nicOps.EnableNIC(p.nic)
	}
	if nicErr != nil {
		p.legacyNICRetry = previous.policy.DenyNet == nil && policy.DenyNet == nil
		p.publish(transition, "uncertain")
		return fmt.Errorf("change guest NIC state: %s", nicErr)
	}
	p.legacyNICRetry = false
	p.publish(candidate, "confirmed")
	return nil
}

func (p *outboundPolicyController) ServeHTTP(w http.ResponseWriter, r *http.Request) {
	if r.URL.Path != "/network/outbound" {
		http.NotFound(w, r)
		return
	}
	switch r.Method {
	case http.MethodGet:
	case http.MethodPut:
		if len(r.Header.Values("If-Match")) != 0 || len(r.Header.Values("X-Boxlite-Outbound-Revision")) != 0 {
			http.Error(w, "conditional outbound updates are unsupported", http.StatusBadRequest)
			return
		}
		var policy outboundPolicy
		decoder := json.NewDecoder(http.MaxBytesReader(w, r.Body, 64<<10))
		decoder.DisallowUnknownFields()
		if err := decoder.Decode(&policy); err != nil {
			http.Error(w, "invalid outbound policy", http.StatusBadRequest)
			return
		}
		if err := decoder.Decode(new(any)); err != io.EOF {
			http.Error(w, "expected one outbound policy", http.StatusBadRequest)
			return
		}
		p.mu.Lock()
		defer p.mu.Unlock()
		if r.Context().Err() != nil {
			http.Error(w, "outbound request canceled", http.StatusServiceUnavailable)
			return
		}
		// An earlier request can reach this lock after a newer rule was installed.
		current := p.active.Load()
		canReplace := current.state == "confirmed" || (current.state == "uncertain" && p.legacyNICRetry)
		if policy.DenyNet == nil && (len(current.policy.DenyNet) != 0 || !canReplace) {
			http.Error(w, "specify deny_net to replace this policy", http.StatusBadRequest)
			return
		}
		candidate, err := p.compile(r.Context(), policy, current)
		if err != nil {
			if errors.Is(err, errNativeUnavailable) && r.Context().Err() == nil {
				http.Error(w, err.Error(), http.StatusPreconditionFailed)
				return
			}
			http.Error(w, err.Error(), http.StatusBadRequest)
			return
		}
		if r.Context().Err() != nil {
			http.Error(w, "outbound request canceled", http.StatusServiceUnavailable)
			return
		}
		if err := p.apply(candidate); err != nil {
			http.Error(w, err.Error(), http.StatusInternalServerError)
			return
		}
	default:
		w.Header().Set("Allow", "GET, PUT")
		http.Error(w, "GET or PUT required", http.StatusMethodNotAllowed)
		return
	}
	snapshot := p.active.Load()
	if snapshot.state != "confirmed" {
		http.Error(w, "outbound policy application is "+snapshot.state, http.StatusServiceUnavailable)
		return
	}
	w.Header().Set("Content-Type", "application/json")
	_ = json.NewEncoder(w).Encode(snapshot.policy)
}
