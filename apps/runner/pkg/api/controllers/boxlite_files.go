package controllers

import (
	"context"
	"errors"
	"io"
	"log/slog"
	"net/http"
	"net/url"
	"strconv"

	boxlite "github.com/boxlite-ai/boxlite/sdks/go"
	"github.com/boxlite-ai/runner/pkg/runner"
	"github.com/gin-gonic/gin"
)

type fileUploadTarget struct {
	copy       func(context.Context, io.Reader) error
	lifetime   context.Context
	checkLive  func(context.Context) error
	lockCommit func() func()
}

type uploadBoxHandle interface {
	Info(ctx context.Context) (*boxlite.BoxInfo, error)
	CopyInStream(ctx context.Context, guestDst string, r io.Reader, options ...boxlite.CopyInOption) error
}

// PrepareBoxliteFileUpload binds the stream to the currently running box handle.
func PrepareBoxliteFileUpload(ctx context.Context, boxID, path string, overwrite bool) (fileUploadTarget, error) {
	r, err := runner.GetInstance(nil)
	if err != nil {
		return fileUploadTarget{}, err
	}
	box, incarnation, err := r.Boxlite.PrepareFileUpload(ctx, boxID)
	if err != nil {
		return fileUploadTarget{}, err
	}
	return bindBoxUploadTarget(ctx, box, incarnation.Context(), incarnation.LockCommit, path, overwrite)
}

func bindBoxUploadTarget(
	ctx context.Context,
	box uploadBoxHandle,
	lifetime context.Context,
	lockCommit func() func(),
	path string,
	overwrite bool,
) (fileUploadTarget, error) {
	initial, err := box.Info(ctx)
	if err != nil {
		return fileUploadTarget{}, err
	}
	if initial.State != boxlite.StateRunning || (lifetime != nil && lifetime.Err() != nil) {
		return fileUploadTarget{}, errUploadBoxStopped
	}
	return fileUploadTarget{
		lifetime:   lifetime,
		lockCommit: lockCommit,
		copy: func(ctx context.Context, stream io.Reader) error {
			return box.CopyInStream(ctx, path, stream, boxlite.WithCopyOverwrite(overwrite))
		},
		checkLive: func(ctx context.Context) error {
			current, err := box.Info(ctx)
			if boxlite.IsNotFound(err) || boxlite.IsStopped(err) {
				return errUploadBoxStopped
			}
			if err != nil {
				return err
			}
			if current.State != boxlite.StateRunning || current.PID != initial.PID || !current.StartedAt.Equal(initial.StartedAt) {
				return errUploadBoxStopped
			}
			return nil
		},
	}, nil
}

func BoxliteFileUpload(ctx *gin.Context) {
	query, err := url.ParseQuery(ctx.Request.URL.RawQuery)
	if err != nil {
		respondError(ctx, http.StatusBadRequest, "invalid query encoding", "InvalidArgumentError", "invalid_argument")
		return
	}
	overwrite := true
	if values, present := query["overwrite"]; present {
		overwrite, err = strconv.ParseBool(values[0])
		if err != nil {
			respondError(ctx, http.StatusBadRequest, "overwrite must be a boolean", "InvalidArgumentError", "invalid_argument")
			return
		}
	}
	r, err := runner.GetInstance(nil)
	if err != nil {
		respondError(ctx, http.StatusInternalServerError, err.Error(), "InternalError", "internal")
		return
	}

	boxId := ctx.Param("boxId")
	destPath := query.Get("path")
	if destPath == "" {
		respondError(ctx, http.StatusBadRequest, "path query parameter required", "InvalidArgumentError", "invalid_argument")
		return
	}

	// Stream straight into the guest, which lands the upload by the archive's
	// first entry. No runner-side staging; an old client's source_is_dir
	// query parameter is ignored.
	if err := r.Boxlite.CopyInStream(ctx.Request.Context(), boxId, destPath, ctx.Request.Body, boxlite.WithCopyOverwrite(overwrite)); err != nil {
		respondCopyError(ctx, err)
		return
	}

	ctx.Status(http.StatusNoContent)
}

func BoxliteFileDownload(ctx *gin.Context) {
	r, err := runner.GetInstance(nil)
	if err != nil {
		respondError(ctx, http.StatusInternalServerError, err.Error(), "InternalError", "internal")
		return
	}

	boxId := ctx.Param("boxId")
	srcPath := ctx.Query("path")
	if srcPath == "" {
		respondError(ctx, http.StatusBadRequest, "path query parameter required", "InvalidArgumentError", "invalid_argument")
		return
	}

	ctx.Header("Content-Type", "application/x-tar")

	// Stream straight from the guest into the response.
	err = r.Boxlite.CopyOutStream(ctx.Request.Context(), boxId, srcPath, ctx.Writer)
	if err == nil {
		return
	}
	if !ctx.Writer.Written() {
		// The copy failed before any body byte was produced (e.g. the source
		// does not exist) — the response is not yet committed, so we can still
		// surface an error status.
		ctx.Writer.Header().Del("Content-Type")
		respondCopyError(ctx, err)
		return
	}
	// A 200 is already on the wire and the archive is incomplete. Returning
	// normally would finish the body cleanly, which the client cannot tell
	// apart from a whole archive — a tar cut on a 512-byte block boundary
	// extracts without error, just missing entries. Severing the connection is
	// the only remaining way to say "this is not the whole thing".
	slog.Error("boxlite copy_out failed mid-stream, aborting the response",
		"boxId", boxId, "path", srcPath, "error", err)
	panic(http.ErrAbortHandler)
}

// copyErrorClass is the (status, type, code) triple a BoxLite error crosses the
// wire as. Mirrors `BoxliteError::http()` in src/shared/src/errors.rs, which the
// client inverts in src/boxlite/src/rest/error.rs by dispatching on `code` —
// both sides have to name the same triple or a refusal arrives as something
// else.
type copyErrorClass struct {
	status    int
	errorType string
	code      string
}

var internalCopyErrorClass = copyErrorClass{http.StatusInternalServerError, "InternalError", "internal"}

// copyErrorClasses covers every code the Go SDK can return (sdks/go/errors.go),
// which is every runtime error variant — the FFI maps them one-for-one in
// sdks/c/src/error.rs. The whole table rather than the mount refusal alone: a
// copy also reports a missing source, an oversized upload and a stopped box,
// and every one of those was being reported as a server fault too.
var copyErrorClasses = map[boxlite.ErrorCode]copyErrorClass{
	boxlite.ErrInternal:            internalCopyErrorClass,
	boxlite.ErrNotFound:            {http.StatusNotFound, "NotFoundError", "not_found"},
	boxlite.ErrAlreadyExists:       {http.StatusConflict, "AlreadyExistsError", "already_exists"},
	boxlite.ErrInvalidState:        {http.StatusConflict, "InvalidStateError", "invalid_state"},
	boxlite.ErrInvalidArgument:     {http.StatusBadRequest, "InvalidArgumentError", "invalid_argument"},
	boxlite.ErrConfig:              {http.StatusInternalServerError, "ConfigError", "config_error"},
	boxlite.ErrStorage:             {http.StatusInternalServerError, "StorageError", "storage_error"},
	boxlite.ErrImage:               {http.StatusUnprocessableEntity, "ImageError", "image_pull_failed"},
	boxlite.ErrNetwork:             {http.StatusServiceUnavailable, "NetworkError", "network_unavailable"},
	boxlite.ErrExecution:           {http.StatusUnprocessableEntity, "ExecutionError", "execution_failed"},
	boxlite.ErrStopped:             {http.StatusConflict, "StoppedError", "stopped"},
	boxlite.ErrEngine:              {http.StatusServiceUnavailable, "EngineError", "engine_unavailable"},
	boxlite.ErrUnsupported:         {http.StatusBadRequest, "UnsupportedError", "unsupported"},
	boxlite.ErrDatabase:            {http.StatusInternalServerError, "DatabaseError", "database_error"},
	boxlite.ErrPortal:              {http.StatusServiceUnavailable, "UpstreamUnavailableError", "upstream_unavailable"},
	boxlite.ErrRpc:                 {http.StatusServiceUnavailable, "UpstreamUnavailableError", "upstream_unavailable"},
	boxlite.ErrRpcTransport:        {http.StatusServiceUnavailable, "UpstreamUnavailableError", "upstream_unavailable"},
	boxlite.ErrMetadata:            {http.StatusInternalServerError, "MetadataError", "metadata_error"},
	boxlite.ErrUnsupportedEngine:   {http.StatusBadRequest, "UnsupportedError", "unsupported"},
	boxlite.ErrResourceExhausted:   {http.StatusTooManyRequests, "ResourceExhaustedError", "resource_exhausted"},
	boxlite.ErrInsufficientBalance: {http.StatusForbidden, "InsufficientBalanceError", "insufficient_balance"},
	boxlite.ErrSessionReaped:       {http.StatusGone, "SessionReapedError", "session_reaped"},
}

// respondCopyError answers a failed copy with the class the runtime gave it.
//
// A destination the guest refuses because a mount hides it is the caller's
// mistake, and openapi/box.openapi.yaml declares that refusal a `400` on both
// file routes. The class survives every hop up to here — the guest answers
// FailedPrecondition, and the FFI hands Go an *Error carrying ErrUnsupported —
// so calling every copy failure a 500 threw away an answer the runtime had
// already worked out, and left the client (src/boxlite/src/rest/error.rs) no
// envelope to read it from.
func respondCopyError(ctx *gin.Context, err error) {
	class, message := copyErrorDetails(err)
	respondError(ctx, class.status, message, class.errorType, class.code)
}

func copyErrorDetails(err error) (copyErrorClass, string) {
	class, message := internalCopyErrorClass, err.Error()

	var runtimeErr *boxlite.Error
	if errors.As(err, &runtimeErr) {
		if known, ok := copyErrorClasses[runtimeErr.Code]; ok {
			class = known
		}
		// Message already holds the runtime's own rendering of the failure,
		// which is exactly what the local `boxlite serve` route emits for the
		// same refusal. `err.Error()` would wrap it in Go framing that route
		// never adds, leaving the two servers answering one refusal in two
		// different wordings.
		message = runtimeErr.Message
	}

	return class, message
}

// respondError writes the error envelope openapi/box.openapi.yaml declares for
// these routes: `{error: {message, type, code}}`.
//
// A bare `{"error": "<text>"}` names no class, so the client
// (src/boxlite/src/rest/error.rs) reads the status alone. That baseline is
// coarser than what these routes state — `already_exists` and `invalid_state`
// both collapse into the 409 baseline — and the 410 and 422 they use have no
// baseline arm at all, so such a refusal still reaches the caller as a server
// fault.
func respondError(ctx *gin.Context, status int, message, errorType, code string) {
	ctx.JSON(status, gin.H{"error": gin.H{
		"message": message,
		"type":    errorType,
		"code":    code,
	}})
}
