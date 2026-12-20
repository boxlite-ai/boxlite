package main

import (
	"encoding/json"
	"fmt"
	"io"
	"net"
	"net/http"
	"strings"
	"sync"
	"sync/atomic"

	"github.com/containers/gvisor-tap-vsock/pkg/types"
	"github.com/containers/gvisor-tap-vsock/pkg/virtualnetwork"
	"gvisor.dev/gvisor/pkg/tcpip"
	"gvisor.dev/gvisor/pkg/tcpip/stack"
)

type outboundPolicy struct {
	Mode     string   `json:"mode"`
	AllowNet []string `json:"allow_net"`
}

type egressTransport struct {
	resolve resolveFunc
	dial    dialFunc
	connect connectFunc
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
	snapshot, err := p.compile(initial)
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
	dialer, err := newEgressDialer(filter, p.config.Subnet)
	if err != nil {
		return nil, err
	}
	if p.transport.resolve != nil {
		dialer.resolve = p.transport.resolve
	}
	if p.transport.dial != nil {
		dialer.dial = p.transport.dial
	}
	dialer.connect = p.transport.connect
	return dialer, nil
}

func (p *outboundPolicyController) apply(policy outboundPolicy) error {
	candidate, err := p.compile(policy)
	if err != nil {
		return err
	}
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
		p.publish(transition, "uncertain")
		return fmt.Errorf("change guest NIC state: %s", nicErr)
	}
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
		if err := policy.validate(); err != nil {
			http.Error(w, err.Error(), http.StatusBadRequest)
			return
		}
		p.mu.Lock()
		defer p.mu.Unlock()
		if r.Context().Err() != nil {
			http.Error(w, "outbound request canceled", http.StatusServiceUnavailable)
			return
		}
		if err := p.apply(policy); err != nil {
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

func (p outboundPolicy) validate() error {
	if p.Mode != "enabled" && p.Mode != "disabled" {
		return fmt.Errorf("mode must be enabled or disabled")
	}
	if p.Mode == "disabled" && len(p.AllowNet) != 0 {
		return fmt.Errorf("disabled policy cannot include allow_net")
	}
	for _, rule := range p.AllowNet {
		// NewAllowNetFilter trims rules, and create accepts padded ones.
		rule = strings.TrimSpace(rule)
		if ip := net.ParseIP(rule); ip != nil && ip.To4() != nil {
			continue
		}
		if ip, _, err := net.ParseCIDR(rule); err == nil && ip.To4() != nil {
			continue
		}
		host := strings.TrimPrefix(rule, "*.")
		if host == "" || len(host) > 253 {
			return fmt.Errorf("invalid allow_net rule %q", rule)
		}
		if strings.Count(host, ".") == 3 && strings.Trim(host, "0123456789.") == "" {
			return fmt.Errorf("invalid IPv4 rule %q", rule)
		}
		for _, label := range strings.Split(host, ".") {
			if label == "" || len(label) > 63 || strings.HasPrefix(label, "-") || strings.HasSuffix(label, "-") {
				return fmt.Errorf("invalid allow_net rule %q", rule)
			}
			for _, c := range label {
				if !(c >= 'a' && c <= 'z' || c >= 'A' && c <= 'Z' || c >= '0' && c <= '9' || c == '-') {
					return fmt.Errorf("invalid allow_net rule %q", rule)
				}
			}
		}
	}
	return nil
}
