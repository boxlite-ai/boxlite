// Copyright 2026 BoxLite Contributors
// SPDX-License-Identifier: Apache-2.0

package main

// Adapted from gvisor-tap-vsock v0.8.7, pkg/services/dns/dns.go.
// Keep the guest and control protocols while giving each lookup the lifetime
// of its network. The upstream resolver accepts no cancellation context.

import (
	"encoding/json"
	"net"
	"net/http"
	"slices"
	"strings"
	"time"

	"github.com/containers/gvisor-tap-vsock/pkg/types"
	"github.com/miekg/dns"
	log "github.com/sirupsen/logrus"
)

func (n *networkServices) serveDNS(server *dns.Server, maxSize int) error {
	mux := dns.NewServeMux()
	mux.HandleFunc(".", func(w dns.ResponseWriter, request *dns.Msg) {
		reply := new(dns.Msg).SetReply(request)
		reply.RecursionAvailable = true
		for _, q := range reply.Question {
			if err := n.answerDNS(reply, q); err != nil {
				reply.Rcode = dns.RcodeNameError
				break
			}
		}
		size := maxSize
		if edns := request.IsEdns0(); edns != nil {
			size = int(edns.UDPSize())
		}
		reply.Truncate(size)
		if err := w.WriteMsg(reply); err != nil && n.tasks.ctx.Err() == nil {
			log.WithError(err).Debug("gvproxy DNS reply failed")
		}
	})
	server.Handler = mux
	err := server.ActivateAndServe()
	// ActivateAndServe joins request handlers. The UDP buffer pool may keep
	// the server alive across a GC, so detach references to the network.
	if server.PacketConn != nil {
		_ = server.PacketConn.SetReadDeadline(time.Time{})
		server.PacketConn = nil
		server.Handler = nil
	}
	return err
}

func (n *networkServices) answerDNS(m *dns.Msg, q dns.Question) error {
	h := dns.RR_Header{Name: q.Name, Rrtype: q.Qtype, Class: dns.ClassINET}
	ctx := n.tasks.ctx
	var resolver net.Resolver
	switch q.Qtype {
	case dns.TypeA:
		if ip, match := n.localDNS(q.Name); match {
			if len(ip) == 0 {
				m.Rcode = dns.RcodeNameError
			} else {
				m.Answer = append(m.Answer, &dns.A{Hdr: h, A: ip})
			}
			return nil
		}
		addrs, err := resolver.LookupIPAddr(ctx, q.Name)
		if err != nil {
			return err
		}
		for _, addr := range addrs {
			if ip := addr.IP.To4(); ip != nil {
				m.Answer = append(m.Answer, &dns.A{Hdr: h, A: ip})
			}
		}
	case dns.TypeCNAME:
		name, err := resolver.LookupCNAME(ctx, q.Name)
		if err != nil {
			return err
		}
		m.Answer = append(m.Answer, &dns.CNAME{Hdr: h, Target: name})
	case dns.TypeMX:
		records, err := resolver.LookupMX(ctx, q.Name)
		if err != nil {
			return err
		}
		for _, mx := range records {
			m.Answer = append(m.Answer, &dns.MX{Hdr: h, Mx: mx.Host, Preference: mx.Pref})
		}
	case dns.TypeNS:
		records, err := resolver.LookupNS(ctx, q.Name)
		if err != nil {
			return err
		}
		for _, ns := range records {
			m.Answer = append(m.Answer, &dns.NS{Hdr: h, Ns: ns.Host})
		}
	case dns.TypeSRV:
		_, records, err := resolver.LookupSRV(ctx, "", "", q.Name)
		if err != nil {
			return err
		}
		for _, srv := range records {
			m.Answer = append(m.Answer, &dns.SRV{Hdr: h, Port: srv.Port, Priority: srv.Priority, Target: srv.Target, Weight: srv.Weight})
		}
	case dns.TypeTXT:
		records, err := resolver.LookupTXT(ctx, q.Name)
		if err != nil {
			return err
		}
		m.Answer = append(m.Answer, &dns.TXT{Hdr: h, Txt: records})
	}
	return nil
}

// A matching zone is authoritative even when it has no answer.
func (n *networkServices) localDNS(name string) (net.IP, bool) {
	n.zonesMu.RLock()
	defer n.zonesMu.RUnlock()
	for _, zone := range n.zones {
		label, match := strings.CutSuffix(name, "."+zone.Name)
		if !match {
			continue
		}
		for _, record := range zone.Records {
			if (record.Name != "" && record.Name == label) || (record.Regexp != nil && record.Regexp.MatchString(label)) {
				return record.IP, true
			}
		}
		return zone.DefaultIP, true
	}
	return nil, false
}

func (n *networkServices) DNS() http.Handler {
	mux := http.NewServeMux()
	mux.HandleFunc("/all", func(w http.ResponseWriter, _ *http.Request) {
		n.zonesMu.RLock()
		zones := slices.Clone(n.zones)
		n.zonesMu.RUnlock()
		_ = json.NewEncoder(w).Encode(zones)
	})
	mux.HandleFunc("/add", func(w http.ResponseWriter, r *http.Request) {
		if r.Method != http.MethodPost {
			http.Error(w, "post only", http.StatusBadRequest)
			return
		}
		var zone types.Zone
		if err := json.NewDecoder(r.Body).Decode(&zone); err != nil {
			http.Error(w, err.Error(), http.StatusBadRequest)
			return
		}
		n.zonesMu.Lock()
		defer n.zonesMu.Unlock()
		for i, previous := range n.zones {
			if previous.Name == zone.Name {
				zone.Records = append(zone.Records, previous.Records...)
				n.zones[i] = zone
				return
			}
		}
		n.zones = append(n.zones, zone)
	})
	return mux
}
