//go:build boxlite_dev

package boxlite

import (
	"context"
	"strings"
	"testing"
	"time"
)

func TestIntegrationExecutionInventoryControlsDoNotClaimOutput(t *testing.T) {
	rt := newTestRuntime(t)
	box := createStartedBoxOrSkip(t, rt, "alpine:latest", WithAutoRemove(false), WithCmd("sleep", "300"))
	ctx, cancel := context.WithTimeout(context.Background(), 20*time.Second)
	defer cancel()
	chunks := make(chan string, 32)
	execution, err := box.StartExecution(ctx, "cat", nil, &ExecutionOptions{
		TTY:      true,
		OnStdout: func(chunk []byte) { chunks <- string(chunk) },
	})
	if err != nil {
		t.Fatal(err)
	}
	defer execution.Close()
	if execution.ID() == "" {
		t.Fatal("exec did not expose its canonical guest ID")
	}
	inventory, err := box.Executions().List(ctx)
	if err != nil {
		t.Fatal(err)
	}
	found, foundMain := false, false
	for _, info := range inventory {
		foundMain = foundMain || (info.IsMainSession && info.Status == "running")
		if info.ExecutionID == execution.ID() {
			found = true
			if info.Status != "running" || info.StartedAt == 0 || !info.TTY || info.IsMainSession || len(info.Argv) != 1 || info.Argv[0] != "cat" {
				t.Fatalf("incorrect execution metadata: %+v", info)
			}
		}
	}
	if !found || !foundMain {
		t.Fatalf("inventory missing exec/main: %+v", inventory)
	}
	control, err := box.Executions().Get(ctx, execution.ID())
	if err != nil {
		t.Fatal(err)
	}
	if control.Stdin != nil || control.ID() != execution.ID() {
		t.Fatal("recovery claimed stdin or changed the guest ID")
	}
	if err := control.ResizeTTY(ctx, 24, 80); err != nil {
		t.Fatal(err)
	}
	if err := control.Signal(ctx, 28); err != nil {
		t.Fatal(err)
	}
	if err := control.Close(); err != nil {
		t.Fatal(err)
	}
	if _, err := execution.Write([]byte("reader-still-owned\n")); err != nil {
		t.Fatal(err)
	}
	var output strings.Builder
	for !strings.Contains(output.String(), "reader-still-owned") {
		select {
		case chunk := <-chunks:
			output.WriteString(chunk)
		case <-ctx.Done():
			t.Fatal("control recovery stole or closed the original output reader")
		}
	}
	control, err = box.Executions().Get(ctx, execution.ID())
	if err != nil {
		t.Fatal(err)
	}
	defer control.Close()
	if err := control.Kill(ctx); err != nil {
		t.Fatal(err)
	}
	if _, err := control.Wait(ctx); err != nil {
		t.Fatal(err)
	}
	if _, err := execution.Wait(ctx); err != nil {
		t.Fatal(err)
	}
	inventory, err = box.Executions().List(ctx)
	if err != nil {
		t.Fatal(err)
	}
	for _, info := range inventory {
		if info.ExecutionID == execution.ID() {
			if info.Status != "completed" || info.StartedAt == 0 || !info.TTY || info.IsMainSession || len(info.Argv) != 1 || info.Argv[0] != "cat" {
				t.Fatalf("incorrect completed execution metadata: %+v", info)
			}
			return
		}
	}
	t.Fatalf("completed execution absent from inventory: %+v", inventory)
}

func TestIntegrationAttachExecutionReaderRecovery(t *testing.T) {
	rt := newTestRuntime(t)
	box := createStartedBoxOrSkip(t, rt, "alpine:latest", WithAutoRemove(false),
		WithCmd("sh", "-c", "while true; do if [ -e /tmp/go-attached ]; then echo attached-live; break; fi; sleep 0.1; done; sleep 30"))
	ctx, cancel := context.WithTimeout(context.Background(), 20*time.Second)
	defer cancel()
	inventory, err := box.Executions().List(ctx)
	if err != nil {
		t.Fatal(err)
	}
	var mainID string
	for _, info := range inventory {
		if info.IsMainSession {
			mainID = info.ExecutionID
		}
	}
	if mainID == "" {
		t.Fatal("main command absent from live inventory")
	}
	reader, err := box.Executions().Attach(ctx, mainID, nil)
	if err != nil {
		t.Fatal(err)
	}
	defer reader.Close()
	if other, err := box.Executions().Attach(ctx, mainID, nil); err == nil {
		other.Close()
		t.Fatal("second active reader stole the original output stream")
	}
	if err := reader.Close(); err != nil {
		t.Fatal(err)
	}
	freshBox, err := rt.Get(ctx, box.ID())
	if err != nil {
		t.Fatal(err)
	}
	defer freshBox.Close()
	chunks := make(chan string, 32)
	var attached *Execution
	for attached == nil {
		attached, err = freshBox.Executions().Attach(ctx, mainID, &ExecutionOptions{
			OnStdout: func(chunk []byte) { chunks <- string(chunk) },
		})
		if err != nil {
			if !IsAlreadyExists(err) {
				t.Fatalf("reattach after reader close: %v", err)
			}
			select {
			case <-time.After(10 * time.Millisecond):
			case <-ctx.Done():
				t.Fatalf("reader was not released for fresh client: %v", err)
			}
		}
	}
	defer attached.Close()
	// Output the guest retained can satisfy a marker match on its own, so the
	// token asserted below is only produced after the trigger exec runs — that
	// is, after this attach. Replayed ring content cannot contain it.
	if _, err := box.Exec(ctx, "touch", "/tmp/go-attached"); err != nil {
		t.Fatalf("trigger live output: %v", err)
	}
	var output strings.Builder
	for !strings.Contains(output.String(), "attached-live") {
		select {
		case chunk := <-chunks:
			output.WriteString(chunk)
		case <-ctx.Done():
			t.Fatalf("fresh client received no live output: %q", output.String())
		}
	}
	if attached.ID() != mainID {
		t.Fatal("attach changed the guest execution ID")
	}
	if err := attached.Kill(ctx); err != nil {
		t.Fatal(err)
	}
}

func TestIntegrationListExecutionsNeverBootsCreatedBox(t *testing.T) {
	rt := newTestRuntime(t)
	ctx := context.Background()
	box, err := rt.Create(ctx, "alpine:latest", WithAutoRemove(false))
	if err != nil {
		t.Fatal(err)
	}
	defer box.Close()
	defer func() { _ = rt.ForceRemove(ctx, box.ID()) }()
	before, err := box.Info(ctx)
	if err != nil {
		t.Fatal(err)
	}
	inventory, err := box.Executions().List(ctx)
	if err != nil || len(inventory) != 0 {
		t.Fatalf("created box inventory = %+v, %v; want empty success", inventory, err)
	}
	after, err := box.Info(ctx)
	if err != nil {
		t.Fatal(err)
	}
	if after.State != before.State || after.Running || after.PID != before.PID {
		t.Fatalf("inventory booted box: before=%+v after=%+v", before, after)
	}
}
