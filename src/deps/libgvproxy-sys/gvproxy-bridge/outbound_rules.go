package main

import (
	"fmt"
	"net"
	"net/netip"
	"strings"
)

type compiledRules struct {
	allow, deny ruleSet
}

type ruleSet []outboundRule

func compileRules(list []string) (ruleSet, error) {
	if len(list) > 64 {
		return nil, fmt.Errorf("at most 64 rules per list")
	}
	rules := make(ruleSet, len(list))
	for i, raw := range list {
		rule, err := parseOutboundRule(raw)
		if err != nil {
			return nil, err
		}
		rules[i] = rule
	}
	return rules, nil
}

// Old startup arrays were never validated. In particular, a stored name:port
// meant a bare name, not permission to connect on that port.
func (p *outboundPolicy) filter(replacement bool, internal ...string) (*AllowNetFilter, error) {
	if !replacement && p.DenyNet == nil {
		return NewAllowNetFilter(p.AllowNet, internal...), nil
	}
	if p.Mode != "enabled" && p.Mode != "disabled" {
		return nil, fmt.Errorf("invalid outbound mode")
	}
	if p.Mode == "disabled" && len(p.AllowNet) > 0 {
		return nil, fmt.Errorf("disabled policy cannot include allow_net")
	}
	allow, err := compileRules(p.AllowNet)
	if err != nil {
		return nil, fmt.Errorf("allow_net: %w", err)
	}
	deny, err := compileRules(p.DenyNet)
	if err != nil {
		return nil, fmt.Errorf("deny_net: %w", err)
	}
	if len(deny) == 0 {
		extended := false
		for _, rule := range p.AllowNet {
			if strings.Contains(rule, ":") {
				extended = true
				break
			}
		}
		if !extended {
			return NewAllowNetFilter(p.AllowNet, internal...), nil
		}
	}
	p.DenyNet = append(ruleList{}, p.DenyNet...)
	return &AllowNetFilter{policy: &compiledRules{allow: allow, deny: deny}}, nil
}

func (rules ruleSet) address(ip net.IP, port uint16) bool {
	addr, ok := netip.AddrFromSlice(ip)
	if !ok {
		return false
	}
	for _, rule := range rules {
		if rule.matches(addr, "", port) {
			return true
		}
	}
	return false
}

func (rules ruleSet) needsName(port uint16, deny bool) bool {
	for _, r := range rules {
		if r.name != "" && r.portMatches(port) && (deny || r.port != 0 || port == 80 || port == 443) {
			return true
		}
	}
	return false
}

type observedName struct {
	name string
	tls  bool
}

func (rules ruleSet) hostname(observed observedName, port uint16, deny bool) bool {
	for _, r := range rules {
		// A bare allow grants exactly the historical protocol and port pairs.
		if !deny && r.port == 0 && !observed.standardPort(port) {
			continue
		}
		if r.matches(netip.Addr{}, observed.name, port) {
			return true
		}
	}
	return false
}

func (n observedName) standardPort(port uint16) bool {
	return n.tls && port == 443 || !n.tls && port == 80
}

func (f *AllowNetFilter) admitsAddress(ip net.IP, port uint16) bool {
	return f == nil || f.policy != nil && len(f.policy.allow) == 0 || f.explicitAddress(ip, port)
}

func (f *AllowNetFilter) explicitAddress(ip net.IP, port uint16) bool {
	if f.policy != nil {
		return f.policy.allow.address(ip, port)
	}
	return f.MatchesIP(ip)
}

func (f *AllowNetFilter) deniesAddress(ip net.IP, port uint16) bool {
	return f != nil && f.policy != nil && f.policy.deny.address(ip, port)
}

func (f *AllowNetFilter) requiresName(port uint16) bool {
	return f != nil && f.policy != nil && f.policy.deny.needsName(port, true)
}

func (f *AllowNetFilter) permitsName(n observedName, port uint16) bool {
	if f.policy != nil {
		return f.policy.allow.hostname(n, port, false)
	}
	return n.standardPort(port) && f.MatchesHostname(n.name)
}
