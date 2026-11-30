// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

package boxlite

import (
	"context"
	"crypto/sha256"
	"encoding/hex"
	"encoding/json"
	"errors"
	"io"
	"os"
	"strings"
	"syscall"

	sdk "github.com/boxlite-ai/boxlite/sdks/go"
	"github.com/boxlite-ai/runner/cmd/runner/config"
	"github.com/boxlite-ai/runner/internal"
)

const hostedInstallationFile = "/etc/boxlite/runner-installation.sha256"

type HostedOutboundReadiness struct {
	Version       string `json:"version"`
	RunnerSHA256  string `json:"runner_sha256"`
	RuntimeSHA256 string `json:"runtime_sha256"`
	TokenSHA256   string `json:"token_sha256"`
}

// Measure the running process, not the path that an upgrade can replace.
func (c *Client) MeasureHostedOutbound(ctx context.Context) (HostedOutboundReadiness, error) {
	cfg, err := config.GetConfig()
	if err != nil {
		return HostedOutboundReadiness{}, err
	}
	if cfg.CompleteOutboundLeaseToken == "" {
		return HostedOutboundReadiness{}, errors.New("managed Runner lease credential is unavailable")
	}
	expected, err := installedRunnerDigest(hostedInstallationFile)
	if err != nil {
		return HostedOutboundReadiness{}, err
	}
	running, err := os.Open("/proc/self/exe")
	if err != nil {
		return HostedOutboundReadiness{}, err
	}
	defer running.Close()
	digest := sha256.New()
	if _, err := io.Copy(digest, running); err != nil {
		return HostedOutboundReadiness{}, err
	}
	if hex.EncodeToString(digest.Sum(nil)) != expected {
		return HostedOutboundReadiness{}, errors.New("running executor differs from the installed Runner artifact")
	}
	runtimeHash, err := sdk.HostedOutboundArtifact()
	if err != nil {
		return HostedOutboundReadiness{}, err
	}
	if _, err := c.PrepareOutboundCreate(ctx, "readiness-probe", json.RawMessage(
		`{"mode":"enabled","allow_net":[],"deny_net":[]}`,
	)); err != nil {
		return HostedOutboundReadiness{}, err
	}
	if err := ctx.Err(); err != nil {
		return HostedOutboundReadiness{}, err
	}
	tokenHash := sha256.Sum256([]byte(cfg.CompleteOutboundLeaseToken))
	return HostedOutboundReadiness{
		Version: internal.Version, RunnerSHA256: expected, RuntimeSHA256: runtimeHash, TokenSHA256: hex.EncodeToString(tokenHash[:]),
	}, nil
}

func installedRunnerDigest(path string) (string, error) {
	file, err := os.Open(path)
	if err != nil {
		return "", err
	}
	defer file.Close()
	info, err := file.Stat()
	if err != nil {
		return "", err
	}
	stat, ok := info.Sys().(*syscall.Stat_t)
	if !ok || stat.Uid != 0 || !info.Mode().IsRegular() || info.Mode().Perm()&022 != 0 {
		return "", errors.New("Runner installation proof must come from its installer")
	}
	data, err := io.ReadAll(io.LimitReader(file, 67))
	if err != nil {
		return "", err
	}
	digest := strings.TrimSuffix(string(data), "\n")
	decoded, err := hex.DecodeString(digest)
	if err != nil || len(decoded) != sha256.Size || hex.EncodeToString(decoded) != digest {
		return "", errors.New("invalid installed Runner digest")
	}
	return digest, nil
}
