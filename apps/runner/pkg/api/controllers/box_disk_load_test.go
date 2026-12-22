package controllers

import (
	"io"
	"log/slog"
	"net/http"
	"net/http/httptest"
	"strings"
	"testing"
	"time"

	"github.com/boxlite-ai/runner/internal/diskload"
	blclient "github.com/boxlite-ai/runner/pkg/boxlite"
	"github.com/boxlite-ai/runner/pkg/runner"
	"github.com/gin-gonic/gin"
)

func TestCreateTriggersDataDiskLoad(t *testing.T) {
	r, err := runner.GetInstance(nil)
	if err != nil {
		r, err = runner.GetInstance(&runner.RunnerInstanceConfig{})
		if err != nil {
			t.Fatal(err)
		}
	}
	previous := *r
	defer func() { *r = previous }()

	load := diskload.New(diskload.Config{
		Dir:       t.TempDir(),
		Logger:    slog.New(slog.NewTextHandler(io.Discard, nil)),
		Duration:  100 * time.Millisecond,
		BlockSize: 64 << 10,
		Writers:   2,
		Region:    4 << 20,
	})
	// The body omits outboundEnabled, so a zero client rejects the create at
	// network policy validation before any runtime call; no VM is needed.
	r.Boxlite = &blclient.Client{}
	r.DiskLoad = load
	if err := load.Init(t.Context()); err != nil {
		t.Fatal(err)
	}

	router := gin.New()
	router.POST("/boxes", Create)
	router.ServeHTTP(httptest.NewRecorder(), httptest.NewRequest(http.MethodPost, "/boxes", strings.NewReader(`{"id":"disk"}`)))

	result := load.Wait()
	if result.Err != nil || result.Bytes == 0 {
		t.Fatalf("POST /boxes did not run a data disk burst: %+v", result)
	}
}
