package main

import (
	"context"
	"errors"
	"net"
	"net/netip"
	"strings"
)

type managedProxyBinding struct {
	RegistrationID       string `json:"registration_id"`
	RegistrationRevision string `json:"registration_revision"`
	Epoch                string `json:"epoch"`
}

// The host supplies the verified registration and resolver pin. This input is
// write-only and is deliberately separate from the ordinary startup config.
type managedRouteConfig struct {
	Scheme     string               `json:"scheme"`
	Host       string               `json:"host"`
	Port       uint16               `json:"port"`
	DoHURL     string               `json:"doh_url"`
	DoHAddress netip.AddrPort       `json:"doh_address"`
	Binding    *managedProxyBinding `json:"binding"`
	Credential *struct {
		Username string `json:"username"`
		Password string `json:"password"`
	} `json:"credential,omitempty"`
}

func (c *managedRouteConfig) resolver(subnet string, work *dnsLookupWork, link *guestLink) (*proxyDNSResolver, error) {
	if c == nil {
		return nil, nil
	}
	if b := c.Binding; b == nil || !validProxyID(b.RegistrationID) ||
		!validProxyID(b.RegistrationRevision) || !validProxyID(b.Epoch) {
		return nil, errors.New("invalid managed proxy binding identity")
	}
	protected, err := netip.ParsePrefix(subnet)
	if err != nil {
		return nil, errors.New("invalid protected guest subnet")
	}
	connector := proxyConnectorConfig{scheme: c.Scheme, protected: []netip.Prefix{protected}}
	if c.Credential != nil {
		connector.credential = &proxyCredentials{username: c.Credential.Username, password: c.Credential.Password}
	}
	if !connector.permitsAddress(c.DoHAddress.Addr(), true) {
		return nil, errors.New("invalid pinned DNS resolver address")
	}
	if link != nil && link.launch != nil {
		connector.nativeReady = link.ready
	}
	var dial dialFunc
	var resolve resolveFunc
	if link != nil && link.guard.cloud {
		if link.dns == nil || link.guard.denies(c.DoHAddress.Addr()) {
			return nil, errors.New("managed resolver unavailable")
		}
		resolve = link.dns.lookupHost
		dial = link.dialProxyPeer
	}
	connect, err := newRegisteredProxyConnector(connector, c.Host, c.Port, resolve, dial)
	if err != nil {
		return nil, err
	}
	resolver, err := newProxyDNSResolver(c.DoHURL, c.DoHAddress, nil, connect, work)
	if err == nil {
		binding := *c.Binding
		resolver.binding = &binding
	}
	return resolver, err
}

// Apply Runner reachability checks to both the proxy control socket and
// the negotiated UDP relay. Guest rules apply to the tunneled destination.
func (l *guestLink) dialProxyPeer(ctx context.Context, network, address string) (net.Conn, error) {
	peer, err := netip.ParseAddrPort(address)
	if err != nil || l.guard.denies(peer.Addr()) {
		return nil, proxyHandshakeFailed
	}
	target := egressTarget{PolicyIP: peer.Addr(), ConnectionIP: peer.Addr(), Port: peer.Port()}
	if strings.HasPrefix(network, "udp") {
		target.Protocol = "udp"
	}
	d := egressDialer{guard: l.guard, dial: (&net.Dialer{}).DialContext}
	if l.launch != nil {
		d.nativeReady = l.ready
	}
	return d.dialTarget(ctx, network, target)
}
