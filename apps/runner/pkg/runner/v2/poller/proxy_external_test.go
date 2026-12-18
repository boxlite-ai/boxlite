//go:build boxlite_dev

package poller

import (
	"context"
	"crypto/sha256"
	"crypto/tls"
	"crypto/x509"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"log/slog"
	"net/http"
	"os"
	"path/filepath"
	"strings"
	"testing"
	"time"

	"github.com/boxlite-ai/runner/cmd/runner/config"
	"github.com/boxlite-ai/runner/pkg/backend"
	blclient "github.com/boxlite-ai/runner/pkg/boxlite"
	"github.com/boxlite-ai/runner/pkg/checkpoint"
	"github.com/boxlite-ai/runner/pkg/runner/v2/executor"
)

// The fixture keeps a single captured artifact on local disk in lieu of
// cloud object storage. The normal download path verifies its size and digest.
type localCheckpoint string

func fixtureArchive(arc string) string {
	return filepath.Join(os.Getenv("BOXLITE_TEST_MIGRATION_STORE"), fmt.Sprintf("%x", sha256.Sum256([]byte(arc))))
}

func copyArchive(source, dest string) error {
	f, err := os.Open(source)
	if err != nil {
		return err
	}
	defer f.Close()
	out, err := os.OpenFile(dest, os.O_CREATE|os.O_TRUNC|os.O_WRONLY, 0600)
	if err != nil {
		return err
	}
	_, err = io.Copy(out, f)
	return errors.Join(err, out.Close())
}

func (localCheckpoint) Upload(_ context.Context, arc, path string) error {
	if os.Getenv("BOXLITE_TEST_MIGRATION_STORE") == "" {
		return errors.New("local fixture")
	}
	return copyArchive(path, fixtureArchive(arc))
}

func (localCheckpoint) Remove(_ context.Context, arc string) error {
	if os.Getenv("BOXLITE_TEST_MIGRATION_STORE") == "" {
		return errors.New("local fixture")
	}
	err := os.Remove(fixtureArchive(arc))
	if errors.Is(err, os.ErrNotExist) {
		return nil
	}
	return err
}

func (root localCheckpoint) Download(_ context.Context, arc, path string) error {
	if os.Getenv("BOXLITE_TEST_MIGRATION_STORE") != "" {
		return copyArchive(fixtureArchive(arc), path)
	}
	paths, err := filepath.Glob(filepath.Join(string(root), "*", "*", "artifact.json"))
	if err != nil || len(paths) != 1 {
		return errors.New("expected a single captured artifact")
	}
	metadata, err := os.ReadFile(paths[0])
	var record checkpoint.Artifact
	if err != nil || json.Unmarshal(metadata, &record) != nil || record.ArcPath != arc {
		return errors.New("wrong checkpoint")
	}
	data, err := os.ReadFile(filepath.Join(filepath.Dir(paths[0]), "archive.boxlite"))
	if err != nil {
		return err
	}
	return os.WriteFile(path, data, 0600)
}

func TestProtectedRunnerExternalControl(t *testing.T) {
	stopFile := os.Getenv("BOXLITE_TEST_PROTECTED_RUNNER_STOP_FILE")
	if stopFile == "" {
		t.Skip("requires the primary-store authorization fixture")
	}
	settings, err := config.GetConfig()
	if err != nil {
		t.Fatal(err)
	}
	home := os.Getenv("BOXLITE_TEST_PROTECTED_RUNTIME_HOME")
	if home == "" {
		home = t.TempDir()
	}
	runtime, err := blclient.NewClient(t.Context(), blclient.ClientConfig{HomeDir: home})
	if err != nil {
		t.Fatal(err)
	}
	defer runtime.Close()
	ctx, cancel := context.WithTimeout(t.Context(), 180*time.Second)
	defer cancel()
	root := t.TempDir()
	worker, err := executor.NewExecutor(ctx, &executor.ExecutorConfig{
		Logger: slog.Default(), Backend: backend.NewBoxliteAdapter(runtime),
		CheckpointWorkDir: root, ArchiveStore: localCheckpoint(root),
	})
	if err != nil {
		t.Fatal(err)
	}
	p := newProxyPoller(settings.BoxliteApiUrl, settings.ApiToken, worker)
	if p == nil {
		t.Fatal("invalid V2 poll configuration")
	}
	certificate, err := os.ReadFile(settings.TLSCertFile)
	if err != nil {
		t.Fatal(err)
	}
	roots := x509.NewCertPool()
	if !roots.AppendCertsFromPEM(certificate) {
		t.Fatal("invalid fixture certificate")
	}
	p.http.Transport = &http.Transport{TLSClientConfig: &tls.Config{RootCAs: roots, MinVersion: tls.VersionTLS12}}
	done := make(chan struct{})
	go func() { defer close(done); p.run(ctx, ctx) }()
	defer func() { cancel(); <-done }()
	ticker := time.NewTicker(100 * time.Millisecond)
	defer ticker.Stop()
	for {
		select {
		case <-ctx.Done():
			t.Fatal("fixture Runner completion signal was missing")
		case <-ticker.C:
			for _, mode := range []string{"write", "read"} {
				name := stopFile + "." + mode
				id, err := os.ReadFile(name)
				if errors.Is(err, os.ErrNotExist) {
					continue
				}
				if err != nil {
					t.Fatal(err)
				}
				if err := os.Remove(name); err != nil {
					t.Fatal(err)
				}
				if mode == "write" {
					out, err := runtime.Exec(ctx, string(id), "sh", "-c", "head -c 1024 /dev/urandom > /root/migration-probe && sync")
					if err != nil || out.ExitCode != 0 {
						if err != nil {
							t.Fatalf("probe write exec error %T", err)
						}
						t.Fatalf("probe write exit %d", out.ExitCode)
					}
				}
				out, err := runtime.Exec(ctx, string(id), "sha256sum", "/root/migration-probe")
				if err != nil || out.ExitCode != 0 {
					if err != nil {
						t.Fatalf("probe %s checksum exec error %T", mode, err)
					}
					t.Fatalf("probe %s checksum exit %d", mode, out.ExitCode)
				}
				if err := os.WriteFile(name+".digest", []byte(strings.TrimSpace(out.StdOut)), 0600); err != nil {
					t.Fatal(err)
				}
			}
			if _, err := os.Stat(stopFile); err == nil {
				return
			}
		}
	}
}
