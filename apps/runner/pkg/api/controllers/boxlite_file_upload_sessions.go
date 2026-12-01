package controllers

import (
	"context"
	"encoding/json"
	"errors"
	"io"
	"mime"
	"net/http"
	"strconv"
	"strings"
	"sync"
	"time"

	boxlite "github.com/boxlite-ai/boxlite/sdks/go"
	"github.com/gin-gonic/gin"
	"github.com/google/uuid"
)

const (
	uploadOrganizationHeader = "X-Boxlite-Upload-Organization"
	uploadPrincipalHeader    = "X-Boxlite-Upload-Principal"
	uploadOffsetHeader       = "Upload-Offset"
	uploadMetadataBytes      = 8 << 10
	uploadReadWriterKey      = "boxlite.upload-read-writer"
)

type FileUploadSessions struct {
	ctx     context.Context
	prepare func(context.Context, string, string, bool) (fileUploadTarget, error)
	mu      sync.Mutex
	uploads map[string]*fileUploadSession
}

type fileUploadTarget struct {
	copy       func(context.Context, io.Reader) error
	lifetime   context.Context
	checkLive  func(context.Context) error
	lockCommit func() func()
}

func NewFileUploadSessions(
	ctx context.Context,
	prepare func(context.Context, string, string, bool) (fileUploadTarget, error),
) *FileUploadSessions {
	sessions := &FileUploadSessions{
		ctx: ctx, prepare: prepare, uploads: make(map[string]*fileUploadSession),
	}
	go sessions.expire()
	return sessions
}

func (m *FileUploadSessions) Register(routes *gin.RouterGroup) {
	routes.POST("/:boxId/file-uploads", m.create)
	routes.GET("/:boxId/file-uploads/:uploadId", m.status)
	routes.PATCH("/:boxId/file-uploads/:uploadId", m.append)
	routes.POST("/:boxId/file-uploads/:uploadId/complete", m.complete)
	routes.DELETE("/:boxId/file-uploads/:uploadId", m.cancel)
}

// PreserveFileUploadReadWriter retains the writer below request logging wrappers.
func PreserveFileUploadReadWriter(ctx *gin.Context) {
	if strings.Contains(ctx.FullPath(), "/file-uploads") {
		ctx.Set(uploadReadWriterKey, ctx.Writer)
	}
}

func uploadResponseController(ctx *gin.Context) *http.ResponseController {
	if writer, ok := ctx.Get(uploadReadWriterKey); ok {
		return http.NewResponseController(writer.(gin.ResponseWriter))
	}
	return http.NewResponseController(ctx.Writer)
}

func bindUploadMetadata(ctx *gin.Context, body any) error {
	writer := uploadResponseController(ctx)
	if err := writer.SetReadDeadline(time.Now().Add(fileUploadIdle)); err == nil {
		defer writer.SetReadDeadline(time.Time{})
	}
	decoder := json.NewDecoder(http.MaxBytesReader(ctx.Writer, ctx.Request.Body, uploadMetadataBytes))
	if err := decoder.Decode(body); err != nil {
		return err
	}
	if err := decoder.Decode(new(json.RawMessage)); err != io.EOF {
		return errors.New("expected one upload metadata object")
	}
	return nil
}

func requestUploadOwner(ctx *gin.Context) uploadOwner {
	return uploadOwner{
		organization: ctx.GetHeader(uploadOrganizationHeader),
		principal:    ctx.GetHeader(uploadPrincipalHeader),
		box:          ctx.Param("boxId"),
	}
}

func (m *FileUploadSessions) lookup(ctx *gin.Context) *fileUploadSession {
	m.mu.Lock()
	session := m.uploads[ctx.Param("uploadId")]
	m.mu.Unlock()
	if session == nil || session.owner != requestUploadOwner(ctx) {
		respondError(ctx, http.StatusNotFound, "upload session not found", "NotFoundError", "upload_not_found")
		return nil
	}
	if err := session.checkBox(ctx.Request.Context()); err != nil {
		respondCopyError(ctx, err)
		return nil
	}
	return session
}

func (m *FileUploadSessions) expire() {
	ticker := time.NewTicker(time.Second)
	defer ticker.Stop()
	for {
		select {
		case now := <-ticker.C:
			m.mu.Lock()
			for id, session := range m.uploads {
				session.mu.Lock()
				session.expireLocked(now)
				expired := !session.terminalAt.IsZero() && !session.worker && !session.appending &&
					now.Sub(session.terminalAt) >= fileUploadRetention
				session.mu.Unlock()
				if expired {
					delete(m.uploads, id)
				}
			}
			m.mu.Unlock()
		case <-m.ctx.Done():
			return
		}
	}
}

func (m *FileUploadSessions) create(ctx *gin.Context) {
	owner := requestUploadOwner(ctx)
	var body struct {
		Path      string          `json:"path"`
		Overwrite json.RawMessage `json:"overwrite"`
	}
	if owner.organization == "" || owner.principal == "" || bindUploadMetadata(ctx, &body) != nil ||
		body.Path == "" || strings.ContainsRune(body.Path, 0) {
		respondError(ctx, http.StatusBadRequest, "upload owner and path are required", "InvalidArgumentError", "invalid_argument")
		return
	}
	overwrite := true
	if body.Overwrite != nil {
		switch string(body.Overwrite) {
		case "false":
			overwrite = false
		case "true":
		default:
			respondError(ctx, http.StatusBadRequest, "overwrite must be a boolean", "InvalidArgumentError", "invalid_argument")
			return
		}
	}
	target, err := m.prepare(ctx.Request.Context(), owner.box, body.Path, overwrite)
	if err != nil {
		if errors.Is(err, errUploadBoxStopped) {
			respondUploadError(ctx, err)
			return
		}
		var runtimeError *boxlite.Error
		if errors.As(err, &runtimeError) && runtimeError.Code == boxlite.ErrUnsupported {
			respondError(ctx, http.StatusNotImplemented, runtimeError.Message, "UnsupportedError", "file_upload_chunks_unavailable")
			return
		}
		respondCopyError(ctx, err)
		return
	}

	m.mu.Lock()
	allActive, orgActive, orgRecords := 0, 0, 0
	for _, session := range m.uploads {
		session.mu.Lock()
		active := session.terminalAt.IsZero() || session.worker || session.appending
		session.mu.Unlock()
		if active {
			allActive++
		}
		if session.owner.organization == owner.organization {
			orgRecords++
			if active {
				orgActive++
			}
		}
	}
	if allActive >= 16 || len(m.uploads) >= 1024 || orgActive >= 4 || orgRecords >= 256 {
		m.mu.Unlock()
		ctx.Header("Retry-After", "5")
		respondError(ctx, http.StatusTooManyRequests, "upload capacity exhausted", "ResourceExhaustedError", "upload_capacity")
		return
	}
	id := uuid.NewString()
	if target.lifetime != nil && target.lifetime.Err() != nil {
		m.mu.Unlock()
		respondUploadError(ctx, errUploadBoxStopped)
		return
	}
	session := newFileUploadSession(m.ctx, owner, target.copy)
	session.bindTarget(target)
	m.uploads[id] = session
	m.mu.Unlock()
	ctx.JSON(http.StatusCreated, gin.H{"upload_id": id, "chunk_size_bytes": fileUploadChunkBytes})
}

func (m *FileUploadSessions) status(ctx *gin.Context) {
	session := m.lookup(ctx)
	if session == nil {
		return
	}
	session.mu.Lock()
	session.expireLocked(time.Now())
	body := gin.H{"next_offset": session.offset, "state": session.state}
	if session.err != nil {
		class, message := uploadErrorDetails(session.err)
		body["error"] = gin.H{"message": message, "type": class.errorType, "code": class.code}
	}
	session.mu.Unlock()
	ctx.Header("Cache-Control", "no-store")
	ctx.JSON(http.StatusOK, body)
}

func (m *FileUploadSessions) append(ctx *gin.Context) {
	offsets := ctx.Request.Header.Values(uploadOffsetHeader)
	if len(offsets) != 1 {
		respondError(ctx, http.StatusBadRequest, "one Upload-Offset is required", "InvalidArgumentError", "invalid_argument")
		return
	}
	offset, err := strconv.ParseUint(offsets[0], 10, 64)
	if err != nil || strconv.FormatUint(offset, 10) != offsets[0] {
		respondError(ctx, http.StatusBadRequest, "invalid Upload-Offset", "InvalidArgumentError", "invalid_argument")
		return
	}
	encodings := ctx.Request.Header.Values("Content-Encoding")
	contentType, _, mediaError := mime.ParseMediaType(ctx.GetHeader("Content-Type"))
	if mediaError != nil || contentType != "application/octet-stream" || len(encodings) > 1 ||
		(len(encodings) == 1 && !strings.EqualFold(encodings[0], "identity")) {
		respondError(ctx, http.StatusUnsupportedMediaType, "expected an uncompressed binary chunk", "InvalidArgumentError", "invalid_media_type")
		return
	}
	size := ctx.Request.ContentLength
	if size <= 0 || len(ctx.Request.TransferEncoding) != 0 {
		respondError(ctx, http.StatusBadRequest, "a positive Content-Length is required", "InvalidArgumentError", "invalid_argument")
		return
	}
	if size > fileUploadChunkBytes {
		respondError(ctx, http.StatusRequestEntityTooLarge, "upload chunk too large", "ResourceExhaustedError", "upload_chunk_too_large")
		return
	}
	session := m.lookup(ctx)
	if session == nil {
		return
	}
	requestCtx, cancel := context.WithTimeout(ctx.Request.Context(), fileUploadIdle)
	defer cancel()
	if err := session.beginAppend(requestCtx, offset); err != nil {
		respondUploadError(ctx, err)
		return
	}
	deadline, _ := requestCtx.Deadline()
	writer := uploadResponseController(ctx)
	if err := writer.SetReadDeadline(deadline); err == nil {
		// Session cancellation must interrupt a body read after it has reserved a slot.
		interrupted := make(chan struct{})
		stop := context.AfterFunc(session.ctx, func() {
			_ = writer.SetReadDeadline(time.Now())
			close(interrupted)
		})
		defer func() {
			if stop() {
				_ = writer.SetReadDeadline(time.Time{})
			} else {
				<-interrupted
			}
		}()
	}
	chunk := make([]byte, size)
	if _, err := io.ReadFull(ctx.Request.Body, chunk); err != nil {
		_, _ = session.finishAppend(requestCtx, nil)
		if ctx.Request.ProtoMajor == 1 {
			// The server can reply immediately without draining the incomplete body.
			ctx.Header("Connection", "close")
		}
		respondError(ctx, http.StatusBadRequest, "incomplete upload chunk", "InvalidArgumentError", "incomplete_upload_chunk")
		return
	}
	if err := session.checkBox(requestCtx); err != nil {
		_, _ = session.finishAppend(requestCtx, nil)
		respondCopyError(ctx, err)
		return
	}
	next, err := session.finishAppend(requestCtx, chunk)
	if err != nil {
		respondUploadError(ctx, err)
		return
	}
	ctx.Header(uploadOffsetHeader, strconv.FormatUint(next, 10))
	ctx.Status(http.StatusNoContent)
}

func (m *FileUploadSessions) complete(ctx *gin.Context) {
	session := m.lookup(ctx)
	if session == nil {
		return
	}
	var body struct {
		TotalBytes uint64 `json:"total_bytes"`
	}
	if bindUploadMetadata(ctx, &body) != nil || body.TotalBytes == 0 {
		respondError(ctx, http.StatusBadRequest, "a positive total_bytes is required", "InvalidArgumentError", "invalid_argument")
		return
	}
	if err := session.checkBox(ctx.Request.Context()); err != nil {
		respondCopyError(ctx, err)
		return
	}
	if err := session.complete(ctx.Request.Context(), body.TotalBytes); err != nil {
		respondUploadError(ctx, err)
		return
	}
	ctx.Status(http.StatusNoContent)
}

func (m *FileUploadSessions) cancel(ctx *gin.Context) {
	session := m.lookup(ctx)
	if session == nil {
		return
	}
	if err := session.abort(); err != nil {
		respondUploadError(ctx, err)
		return
	}
	ctx.Status(http.StatusNoContent)
}

type uploadFailure struct {
	class   copyErrorClass
	message string
}

func (e uploadFailure) Error() string { return e.message }

func retainUploadError(err error) error {
	if err == nil {
		return nil
	}
	class, message := uploadErrorDetails(err)
	const maxRetainedErrorBytes = 2048
	message = strings.ToValidUTF8(message[:min(len(message), maxRetainedErrorBytes)], "")
	if message == "" {
		message = class.code
	}
	return uploadFailure{class: class, message: strings.Clone(message)}
}

func uploadErrorDetails(err error) (copyErrorClass, string) {
	if retained, ok := err.(uploadFailure); ok {
		return retained.class, retained.message
	}
	switch {
	case errors.Is(err, errUploadBoxStopped):
		return copyErrorClass{http.StatusConflict, "StoppedError", "box_stopped"}, err.Error()
	case errors.Is(err, errUploadOffset):
		return copyErrorClass{http.StatusConflict, "ConflictError", "upload_offset_mismatch"}, err.Error()
	case errors.Is(err, errUploadAppendBusy):
		return copyErrorClass{http.StatusConflict, "ConflictError", "upload_append_in_progress"}, err.Error()
	case errors.Is(err, errUploadFinishing):
		return copyErrorClass{http.StatusConflict, "ConflictError", "completion_in_progress"}, err.Error()
	case errors.Is(err, errUploadTotal):
		return copyErrorClass{http.StatusConflict, "ConflictError", "upload_total_mismatch"}, err.Error()
	case errors.Is(err, errUploadState), errors.Is(err, errUploadCancelled):
		return copyErrorClass{http.StatusConflict, "ConflictError", "upload_state_conflict"}, err.Error()
	case errors.Is(err, errUploadTimeout), errors.Is(err, context.DeadlineExceeded):
		return copyErrorClass{http.StatusGatewayTimeout, "TimeoutError", "upload_timeout"}, err.Error()
	default:
		return copyErrorDetails(err)
	}
}

func respondUploadError(ctx *gin.Context, err error) {
	if errors.Is(err, errUploadFinishing) {
		ctx.Header("Retry-After", "1")
	}
	class, message := uploadErrorDetails(err)
	respondError(ctx, class.status, message, class.errorType, class.code)
}
