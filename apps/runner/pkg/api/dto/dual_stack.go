// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

package dto

import (
	"bytes"
	"context"
	"crypto/sha256"
	"encoding/base64"
	"encoding/json"
	"fmt"
	"io"
	"net"
	"net/netip"
	"os"
	"slices"
	"strings"
	"sync"
	"time"
)

const DualStackCapability = "extended_dual_stack"
const networkEnv = "BOXLITE_GCP_NETWORK"
const kernelDigest = "3c6cfc8015a1ba05cebabecd37967d665f2a0f81424b69f8d43d6e87feaceb92"

func (p OutboundNetworkPolicy) RequiresNativeIPv6() bool {
	native := func(rule string) bool {
		host := strings.TrimSpace(rule)
		if strings.HasPrefix(host, "[") {
			host, _, _ = strings.Cut(host[1:], "]")
		}
		ip, _, _ := strings.Cut(host, "/")
		addr, err := netip.ParseAddr(ip)
		return err == nil && addr.Unmap().Is6()
	}
	return slices.ContainsFunc(p.AllowNet, native) || slices.ContainsFunc(p.DenyNet, native)
}

type networkScope struct {
	Version int          `json:"version"`
	Stage   string       `json:"stage"`
	Runner  netip.Prefix `json:"runner"`
	IPv6    netip.Prefix `json:"runner_ipv6"`
}

func readNetworkScope() (*networkScope, error) {
	raw, ok := os.LookupEnv(networkEnv)
	if !ok && os.Getenv("GCP_PROJECT_ID") == "" {
		return nil, nil
	}
	data, err := base64.RawURLEncoding.DecodeString(raw)
	// Accept full settings from hosts deployed before the compact format.
	var settings struct {
		networkScope
		CloudRun any `json:"cloud_run"`
		Proxy    any `json:"managed_proxy"`
		Pods     any `json:"gke_pods"`
		Services any `json:"gke_services"`
		Private  any `json:"private_services"`
	}
	scope := &settings.networkScope
	decoder := json.NewDecoder(bytes.NewReader(data))
	decoder.DisallowUnknownFields()
	if err != nil || decoder.Decode(&settings) != nil || decoder.Decode(new(any)) != io.EOF || scope.Version != 1 || scope.Stage == "" {
		return nil, fmt.Errorf("missing or invalid %s", networkEnv)
	}
	if prefix := scope.Runner; !prefix.Addr().Is4() || prefix.Bits() < 1 || prefix.Masked() != prefix {
		return nil, fmt.Errorf("invalid Runner IPv4 range")
	}
	if p := scope.IPv6; p.IsValid() && (p.Bits() != 64 || p.Masked() != p || !netip.MustParsePrefix("2000::/3").Contains(p.Addr())) {
		return nil, fmt.Errorf("invalid managed IPv6 range")
	}
	return scope, nil
}

func ValidateNetworkScope() error {
	_, err := readNetworkScope()
	return err
}

// The host artifact is immutable between upgrades. Each VM also verifies its
// own prepared copy, which may have survived an upgrade on retained storage.
var kernelCache struct {
	sync.Mutex
	verified os.FileInfo
}

func qualifiedKernel() bool {
	file, err := os.Open(os.Getenv("BOXLITE_KERNEL_PATH"))
	if err != nil {
		return false
	}
	defer file.Close()
	info, err := file.Stat()
	if err != nil || !info.Mode().IsRegular() {
		return false
	}
	kernelCache.Lock()
	defer kernelCache.Unlock()
	if old := kernelCache.verified; old != nil && os.SameFile(info, old) && info.ModTime() == old.ModTime() && info.Size() == old.Size() {
		return true
	}
	digest := sha256.New()
	if _, err = io.Copy(digest, file); err != nil || fmt.Sprintf("%x", digest.Sum(nil)) != kernelDigest {
		return false
	}
	kernelCache.verified = info
	return true
}

var readinessSlots = make(chan struct{}, 4)

func DualStackReady() bool {
	return DualStackReadyContext(context.Background())
}

// Kernel and interface reads can outlive a heartbeat. Only a completed worker
// frees its slot, so stuck reads cannot accumulate on subsequent polls.
func DualStackReadyContext(parent context.Context) bool {
	ctx, cancel := context.WithTimeout(parent, time.Second)
	defer cancel()
	if ctx.Err() != nil {
		return false
	}
	slots := readinessSlots
	select {
	case slots <- struct{}{}:
		if ctx.Err() != nil {
			<-slots
			return false
		}
	case <-ctx.Done():
		return false
	}
	result := make(chan bool, 1)
	go func() {
		defer func() { <-slots }()
		result <- probeDualStack()
	}()
	select {
	case ok := <-result:
		deadline, _ := ctx.Deadline()
		return ok && ctx.Err() == nil && time.Now().Before(deadline)
	case <-ctx.Done():
		return false
	}
}

func probeDualStack() bool {
	scope, err := readNetworkScope()
	if err != nil {
		return false
	}
	if scope == nil {
		return os.Getenv("BOXLITE_GUEST_DUAL_STACK") == "1"
	}
	if !scope.IPv6.IsValid() || !qualifiedKernel() {
		return false
	}
	// UDP connect asks for the selected source without sending a probe.
	conn, err := net.DialTimeout("udp6", "[2001:4860:4860::8888]:53", time.Second)
	if err != nil {
		return false
	}
	defer conn.Close()
	source := conn.LocalAddr().(*net.UDPAddr).AddrPort().Addr()
	if !scope.IPv6.Contains(source) {
		return false
	}
	interfaces, err := net.Interfaces()
	if err != nil {
		return false
	}
	matches := 0
	for _, iface := range interfaces {
		if iface.Flags&net.FlagUp == 0 || iface.Flags&net.FlagLoopback != 0 {
			continue
		}
		addresses, err := iface.Addrs()
		if err != nil {
			return false
		}
		var v4, v6 bool
		for _, addr := range addresses {
			ip, _, _ := strings.Cut(addr.String(), "/")
			literal, err := netip.ParseAddr(ip)
			if err != nil {
				return false
			}
			v4 = v4 || scope.Runner.Contains(literal.Unmap())
			v6 = v6 || source == literal
		}
		if v4 && v6 {
			matches++
		}
	}
	return matches == 1
}

func LiveCapabilities(compiled []string) []string {
	result := slices.DeleteFunc(slices.Clone(compiled), func(s string) bool { return s == DualStackCapability })
	if slices.Contains(result, ExtendedOutboundCapability) && DualStackReady() {
		result = append(result, DualStackCapability)
	}
	return result
}
