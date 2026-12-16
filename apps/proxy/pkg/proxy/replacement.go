// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

package proxy

import (
	"crypto/hmac"
	"crypto/sha256"
	"encoding/hex"
	"net/http"
	"strconv"
	"strings"
	"time"
)

const replacementProofHeader = "X-BoxLite-Replacement-Proof"

type replacementProofKey struct{}
type activeReplacementKey struct{}

const activeReplacementHeader = "X-BoxLite-Active-Replacement"

// The Apps worker signs private supervisor calls for an admitted Box replacement.
func (p *Proxy) isReplacementCall(request *http.Request) bool {
	private, _ := request.Context().Value(privateTunnelKey{}).(bool)
	proof, _ := request.Context().Value(replacementProofKey{}).(string)
	if !private || proof == "" || p.config == nil || p.config.ProxyApiKey == "" || request.URL.RawQuery != "" || request.Header.Get("Upgrade") != "" {
		return false
	}
	path := request.URL.EscapedPath()
	switch request.Method + " " + path {
	case "GET /.boxlite/sv/health", "POST /.boxlite/sv/deploy", "POST /.boxlite/sv/activate":
	default:
		return false
	}
	expiry, signature, ok := strings.Cut(proof, ".")
	if !ok {
		return false
	}
	deadline, err := strconv.ParseInt(expiry, 10, 64)
	now := time.Now().Unix()
	if err != nil || deadline < now || deadline > now+60 {
		return false
	}
	supplied, err := hex.DecodeString(signature)
	if err != nil {
		return false
	}
	mac := hmac.New(sha256.New, []byte(p.config.ProxyApiKey))
	mac.Write([]byte(strings.Join([]string{"boxlite-replacement-v1", expiry, request.Method, bareHost(request.Host), path}, "\n")))
	return hmac.Equal(mac.Sum(nil), supplied)
}
