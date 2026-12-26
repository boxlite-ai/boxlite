package main

import (
	"context"
	"errors"
	"fmt"
	"os"
	"time"

	boxlite "github.com/boxlite-ai/boxlite/sdks/go"
)

func main() {
	if err := run(); err != nil {
		fmt.Fprintln(os.Stderr, err)
		os.Exit(1)
	}
}

func run() error {
	if len(os.Args) != 3 {
		return errors.New("expected an operation and a Box ID")
	}
	rt, err := boxlite.NewRest(boxlite.BoxliteRestOptions{
		URL:        os.Getenv("BOXLITE_E2E_URL"),
		Credential: boxlite.NewApiKeyCredential(os.Getenv("BOXLITE_E2E_API_KEY")),
		PathPrefix: os.Getenv("BOXLITE_E2E_PREFIX"),
	})
	if err != nil {
		return err
	}
	defer rt.Close()
	ctx, cancel := context.WithTimeout(context.Background(), 60*time.Second)
	defer cancel()
	box, err := rt.Get(ctx, os.Args[2])
	if err != nil {
		return err
	}
	defer box.Close()
	switch os.Args[1] {
	case "commands":
		return commands(ctx, box)
	case "copy":
		const path = "/workspace/stream.bin"
		if err := box.CopyInStream(ctx, path, os.Stdin); err != nil {
			return fmt.Errorf("upload: %w", err)
		}
		return box.CopyOutStream(ctx, path, os.Stdout)
	default:
		return errors.New("unknown operation")
	}
}

func commands(ctx context.Context, box *boxlite.Box) error {
	result, err := box.Command("sh", "-c", "printf out; printf err >&2; exit 7").Exec(ctx)
	if err != nil {
		return err
	}
	if result.ExitCode != 7 || result.Stdout != "out" || result.Stderr != "err" {
		return fmt.Errorf("unexpected Exec result: %+v", result)
	}
	write := box.Command("sh", "-c", "printf saved >/tmp/go-result; exit 9")
	if err := write.Run(ctx); err != nil {
		return err
	}
	if write.ExitCode() != 9 {
		return fmt.Errorf("Run exit code: %d", write.ExitCode())
	}
	out, err := box.Command("sh", "-c", "cat /tmp/go-result; printf ignored >&2").Output(ctx)
	if err != nil {
		return err
	}
	if string(out) != "saved" {
		return fmt.Errorf("Output: %q", out)
	}
	both := box.Command("sh", "-c", "printf out; printf err >&2")
	both.Sync = true
	combined, err := both.CombinedOutput(ctx)
	if err != nil {
		return err
	}
	if string(combined) != "outerr" {
		return fmt.Errorf("CombinedOutput: %q", combined)
	}
	return nil
}
