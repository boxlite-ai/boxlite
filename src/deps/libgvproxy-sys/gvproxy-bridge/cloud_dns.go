package main

import (
	"context"
	"fmt"
	"net/netip"
	"time"

	"github.com/miekg/dns"
)

const cloudDNSLookupTimeout = 4 * time.Second

// Only managed Guest AAAA requests need the original DNS response code.
// IPv4 and host-side forwarding use the normal host resolver.
type cloudDNSResolver struct {
	endpoint netip.AddrPort
}

func (r *cloudDNSResolver) ResolveDNS(ctx context.Context, question dns.Question) ([]dns.RR, int) {
	response, err := r.query(ctx, question)
	if err != nil {
		return nil, dns.RcodeServerFailure
	}
	return response.Answer, response.Rcode
}

func (r *cloudDNSResolver) query(ctx context.Context, question dns.Question) (*dns.Msg, error) {
	if _, valid := dns.IsDomainName(question.Name); !valid || question.Qclass != dns.ClassINET || question.Qtype != dns.TypeAAAA {
		return nil, fmt.Errorf("invalid Cloud DNS question")
	}
	ctx, cancel := context.WithTimeout(ctx, cloudDNSLookupTimeout)
	defer cancel()
	request := new(dns.Msg).SetQuestion(question.Name, question.Qtype)
	response, err := exchangeCloudDNS(ctx, request, r.endpoint, "udp4")
	if err == nil && response.Truncated {
		response, err = exchangeCloudDNS(ctx, request, r.endpoint, "tcp4")
	}
	if ctx.Err() != nil {
		return nil, ctx.Err()
	}
	if err != nil {
		return nil, err
	}
	if response.Truncated || (response.Rcode != dns.RcodeSuccess && response.Rcode != dns.RcodeNameError) {
		return nil, fmt.Errorf("unusable Cloud DNS response")
	}
	return response, nil
}

func exchangeCloudDNS(ctx context.Context, request *dns.Msg, endpoint netip.AddrPort, network string) (*dns.Msg, error) {
	client := dns.Client{Net: network}
	conn, err := client.DialContext(ctx, endpoint.String())
	if err != nil {
		return nil, err
	}
	defer conn.Close()
	stop := context.AfterFunc(ctx, func() { _ = conn.Close() })
	defer stop()
	response, _, err := client.ExchangeWithConnContext(ctx, request, conn)
	if err != nil {
		return nil, err
	}
	if response.Id != request.Id || !response.Response || response.Opcode != dns.OpcodeQuery || len(response.Question) != 1 {
		return nil, fmt.Errorf("Cloud DNS response does not match its question")
	}
	responseQuestion, requestQuestion := response.Question[0], request.Question[0]
	if dns.CanonicalName(responseQuestion.Name) != dns.CanonicalName(requestQuestion.Name) ||
		responseQuestion.Qtype != requestQuestion.Qtype || responseQuestion.Qclass != requestQuestion.Qclass {
		return nil, fmt.Errorf("Cloud DNS response does not match its question")
	}
	return response, nil
}
