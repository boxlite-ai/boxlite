// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

package proxy

import (
	"context"
	"crypto/hmac"
	"crypto/sha256"
	"encoding/hex"
	"net/http"
	"strconv"
	"strings"
	"time"
)

// The API signs the visitor-facing host as <expiry>.<hmac>.<host>.
const publicHostHeader = "X-BoxLite-Public-Host"

type publicHostProofKey struct{}

// Remove the proof before forwarding any request to the guest.
func capturePublicHost(request *http.Request) *http.Request {
	proof := request.Header.Get(publicHostHeader)
	request.Header.Del(publicHostHeader)
	if proof == "" {
		return request
	}
	return request.WithContext(context.WithValue(request.Context(), publicHostProofKey{}, proof))
}

func (p *Proxy) verifiedPublicHost(request *http.Request) string {
	proof, _ := request.Context().Value(publicHostProofKey{}).(string)
	if proof == "" || p.config == nil || p.config.ProxyApiKey == "" {
		return ""
	}
	expiry, rest, _ := strings.Cut(proof, ".")
	signature, host, ok := strings.Cut(rest, ".")
	if !ok || !validPublicHost(host) {
		return ""
	}
	deadline, err := strconv.ParseInt(expiry, 10, 64)
	now := time.Now().Unix()
	if err != nil || deadline < now || deadline > now+60 {
		return ""
	}
	supplied, err := hex.DecodeString(signature)
	if err != nil {
		return ""
	}
	mac := hmac.New(sha256.New, []byte(p.config.ProxyApiKey))
	mac.Write([]byte(strings.Join([]string{"boxlite-public-host-v1", expiry, host}, "\n")))
	if !hmac.Equal(mac.Sum(nil), supplied) {
		return ""
	}
	return host
}

// A DNS name with an optional port: nothing that could bend a header line.
func validPublicHost(host string) bool {
	if host == "" || len(host) > 253 {
		return false
	}
	for _, r := range host {
		switch {
		case r >= 'a' && r <= 'z', r >= '0' && r <= '9', r == '.', r == '-', r == ':':
		default:
			return false
		}
	}
	return true
}
