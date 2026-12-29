package main

import (
	"context"
	"net"

	"github.com/miekg/dns"
)

type gatewayDNS struct {
	link        *guestLink
	snapshot    snapshotSource
	work        *dnsLookupWork
	resolver    hostDNSResolver
	server      *gatewayDNSServer
	localAnswer func(*dns.Msg, dns.Question, bool) bool
}

func (g *gatewayDNS) respond(ctx context.Context, query *dns.Msg, send sendDNSReply) error {
	// An established TCP session or a queued datagram can outlive the
	// snapshot that admitted its packets. Admit each DNS message here.
	snapshot := g.snapshot()
	if snapshot.ingressClosed() {
		return context.Canceled
	}
	// Local answers and SERVFAIL during a switch use the shared socket too.
	// Keep its owner stable until the writer returns.
	ctx, done, err := snapshot.lookups.begin(ctx)
	if err != nil {
		return err
	}
	defer done()
	reply := g.resolve(ctx, snapshot, query)
	if err := ctx.Err(); err != nil {
		return err
	}
	return send(reply, snapshot.dnsReplies)
}

func (g *gatewayDNS) resolve(ctx context.Context, snapshot *outboundSnapshot, query *dns.Msg) *dns.Msg {
	reply := new(dns.Msg).SetReply(query)
	reply.RecursionAvailable = true
	if query.Response || query.Opcode != dns.OpcodeQuery || len(query.Question) != 1 {
		reply.Rcode = dns.RcodeFormatError
		return reply
	}
	question := query.Question[0]
	if g.localAnswer(reply, question, snapshot.proxyDNS != nil) {
		return reply
	}
	if snapshot.state != "confirmed" {
		reply.Rcode = dns.RcodeServerFailure
		return reply
	}
	if snapshot.proxyDNS != nil {
		answer, err := snapshot.proxyDNS.query(ctx, query)
		if err != nil {
			reply.Rcode = dns.RcodeServerFailure
			return reply
		}
		return answer
	}
	lookup, done, err := g.work.begin(ctx)
	if err != nil {
		reply.Rcode = dns.RcodeServerFailure
		return reply
	}
	defer done()
	if g.link != nil && g.link.guard.cloud {
		if g.link.dns == nil {
			reply.Rcode = dns.RcodeServerFailure
			return reply
		}
		if question.Qtype == dns.TypeAAAA && (g.link.launch == nil || !g.link.ready()) {
			return reply
		}
		reply.Answer, reply.Rcode = g.link.dns.ResolveDNS(lookup, question)
		return reply
	}
	reply.Answer, err = systemDNSAnswer(lookup, g.resolver, question)
	if err != nil {
		reply.Rcode = dns.RcodeNameError
		if lookup.Err() != nil {
			reply.Rcode = dns.RcodeServerFailure
		}
	}
	return reply
}

type hostDNSResolver interface {
	LookupIPAddr(context.Context, string) ([]net.IPAddr, error)
	LookupCNAME(context.Context, string) (string, error)
	LookupMX(context.Context, string) ([]*net.MX, error)
	LookupNS(context.Context, string) ([]*net.NS, error)
	LookupSRV(context.Context, string, string, string) (string, []*net.SRV, error)
	LookupTXT(context.Context, string) ([]string, error)
}

func gatewayRR(question dns.Question) dns.RR_Header {
	return dns.RR_Header{Name: question.Name, Rrtype: question.Qtype, Class: dns.ClassINET}
}

// Keep the stock gateway's supported system lookup record types for unbound
// instances, including its A-only treatment of address lookups.
func systemDNSAnswer(ctx context.Context, resolver hostDNSResolver, question dns.Question) ([]dns.RR, error) {
	var answers []dns.RR
	name, header := question.Name, gatewayRR(question)
	switch question.Qtype {
	case dns.TypeA:
		addresses, err := resolver.LookupIPAddr(ctx, name)
		for _, address := range addresses {
			if ip := address.IP.To4(); ip != nil {
				answers = append(answers, &dns.A{Hdr: header, A: ip})
			}
		}
		return answers, err
	case dns.TypeCNAME:
		canonical, err := resolver.LookupCNAME(ctx, name)
		if err != nil {
			return nil, err
		}
		return []dns.RR{&dns.CNAME{Hdr: header, Target: canonical}}, nil
	case dns.TypeMX:
		values, err := resolver.LookupMX(ctx, name)
		for _, value := range values {
			answers = append(answers, &dns.MX{Hdr: header, Mx: value.Host, Preference: value.Pref})
		}
		return answers, err
	case dns.TypeNS:
		values, err := resolver.LookupNS(ctx, name)
		for _, value := range values {
			answers = append(answers, &dns.NS{Hdr: header, Ns: value.Host})
		}
		return answers, err
	case dns.TypeSRV:
		_, values, err := resolver.LookupSRV(ctx, "", "", name)
		for _, value := range values {
			answers = append(answers, &dns.SRV{Hdr: header, Priority: value.Priority, Weight: value.Weight, Port: value.Port, Target: value.Target})
		}
		return answers, err
	case dns.TypeTXT:
		values, err := resolver.LookupTXT(ctx, name)
		for _, value := range values {
			answers = append(answers, &dns.TXT{Hdr: header, Txt: []string{value}})
		}
		return answers, err
	default:
		return nil, nil
	}
}
