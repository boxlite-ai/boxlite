// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

package controllers

import (
	"context"
	"encoding/json"
	"errors"
	"io"
	"mime"
	"net/http"
	"os"
	"strconv"
	"strings"
	"sync"
	"time"

	boxlite "github.com/boxlite-ai/boxlite/sdks/go"
	"github.com/containerd/errdefs"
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
	ctx        context.Context
	prepare    func(context.Context, string, string, bool) (fileUploadTarget, error)
	mu         sync.Mutex
	uploads    map[string]*fileUploadSession
	pendingAll int
	pendingOrg map[string]int
}

func NewFileUploadSessions(
	ctx context.Context,
	prepare func(context.Context, string, string, bool) (fileUploadTarget, error),
) *FileUploadSessions {
	sessions := &FileUploadSessions{
		ctx:        ctx,
		prepare:    prepare,
		uploads:    make(map[string]*fileUploadSession),
		pendingOrg: make(map[string]int),
	}
	go sessions.expire()
	return sessions
}

func (m *FileUploadSessions) Register(routes *gin.RouterGroup) {
	routes.POST("/:boxId/file-uploads", m.create)
	routes.GET("/:boxId/file-uploads/:uploadId", m.status)
	routes.HEAD("/:boxId/file-uploads/:uploadId", m.status)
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

// HTTP/1 can drain unread bodies both when writing headers and when finishing
// the request. Closing the connection and expiring reads bound both paths.
func closeUnreadUploadBody(ctx *gin.Context) {
	if ctx.Request.ProtoMajor == 1 && ctx.Request.ContentLength != 0 {
		ctx.Header("Connection", "close")
		_ = uploadResponseController(ctx).SetReadDeadline(time.Now())
	}
}

func rejectUpload(ctx *gin.Context, status int, message, errorType, code string) {
	closeUnreadUploadBody(ctx)
	respondError(ctx, status, message, errorType, code)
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

func (m *FileUploadSessions) lookupSession(ctx *gin.Context) *fileUploadSession {
	m.mu.Lock()
	session := m.uploads[ctx.Param("uploadId")]
	m.mu.Unlock()
	if session == nil || session.owner != requestUploadOwner(ctx) {
		rejectUpload(ctx, http.StatusNotFound, "upload session not found", "NotFoundError", "upload_not_found")
		return nil
	}
	return session
}

func (m *FileUploadSessions) lookup(ctx *gin.Context) *fileUploadSession {
	session := m.lookupSession(ctx)
	if session == nil {
		return nil
	}
	if err := session.checkBox(ctx.Request.Context()); err != nil {
		closeUnreadUploadBody(ctx)
		respondUploadError(ctx, err)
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

func (m *FileUploadSessions) releasePendingLocked(org string) {
	m.pendingAll--
	if m.pendingOrg[org] <= 1 {
		delete(m.pendingOrg, org)
	} else {
		m.pendingOrg[org]--
	}
}

func (m *FileUploadSessions) create(ctx *gin.Context) {
	owner := requestUploadOwner(ctx)
	var body struct {
		Path      string          `json:"path"`
		Overwrite json.RawMessage `json:"overwrite"`
	}
	if owner.organization == "" || owner.principal == "" || bindUploadMetadata(ctx, &body) != nil {
		rejectUpload(ctx, http.StatusBadRequest, "upload owner and path are required", "InvalidArgumentError", "invalid_argument")
		return
	}
	if body.Path == "" || strings.ContainsRune(body.Path, 0) {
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
	if allActive+m.pendingAll >= 16 || len(m.uploads)+m.pendingAll >= 1024 ||
		orgActive+m.pendingOrg[owner.organization] >= 4 || orgRecords+m.pendingOrg[owner.organization] >= 256 {
		m.mu.Unlock()
		ctx.Header("Retry-After", "5")
		respondError(ctx, http.StatusTooManyRequests, "upload capacity exhausted", "ResourceExhaustedError", "upload_capacity")
		return
	}
	m.pendingAll++
	m.pendingOrg[owner.organization]++
	m.mu.Unlock()

	reserved := true
	defer func() {
		if !reserved {
			return
		}
		m.mu.Lock()
		m.releasePendingLocked(owner.organization)
		m.mu.Unlock()
	}()

	target, err := m.prepare(ctx.Request.Context(), owner.box, body.Path, overwrite)
	if err != nil {
		var runtimeError *boxlite.Error
		if errors.As(err, &runtimeError) && runtimeError.Code == boxlite.ErrUnsupported {
			respondError(ctx, http.StatusNotImplemented, runtimeError.Message, "UnsupportedError", "file_upload_chunks_unavailable")
			return
		}
		switch {
		case errdefs.IsInvalidArgument(err):
			respondError(ctx, http.StatusBadRequest, err.Error(), "InvalidArgumentError", "invalid_argument")
		case errdefs.IsConflict(err):
			respondError(ctx, http.StatusConflict, err.Error(), "InvalidStateError", "invalid_state")
		default:
			respondUploadError(ctx, err)
		}
		return
	}

	id := uuid.NewString()
	m.mu.Lock()
	m.releasePendingLocked(owner.organization)
	reserved = false
	var prepErr error
	if target.lifetime != nil && target.lifetime.Err() != nil {
		prepErr = errUploadBoxStopped
	} else {
		prepErr = ctx.Request.Context().Err()
	}
	if prepErr != nil {
		m.mu.Unlock()
		respondUploadError(ctx, prepErr)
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
	closeUnreadUploadBody(ctx)
	session.mu.Lock()
	session.expireLocked(time.Now())
	offset, state, err := session.offset, session.state, session.err
	session.mu.Unlock()
	ctx.Header("Cache-Control", "no-store")
	if ctx.Request.Method == http.MethodHead {
		ctx.Header(uploadOffsetHeader, strconv.FormatUint(offset, 10))
		ctx.Header("Content-Type", "application/json; charset=utf-8")
		ctx.Status(http.StatusOK)
		return
	}
	body := gin.H{"next_offset": offset, "state": state}
	if err != nil {
		class, message := uploadErrorDetails(err)
		body["error"] = gin.H{"message": message, "type": class.errorType, "code": class.code}
	}
	ctx.JSON(http.StatusOK, body)
}

func (m *FileUploadSessions) append(ctx *gin.Context) {
	offsets := ctx.Request.Header.Values(uploadOffsetHeader)
	if len(offsets) != 1 {
		rejectUpload(ctx, http.StatusBadRequest, "one Upload-Offset is required", "InvalidArgumentError", "invalid_argument")
		return
	}
	offset, err := strconv.ParseUint(offsets[0], 10, 64)
	if err != nil || strconv.FormatUint(offset, 10) != offsets[0] {
		rejectUpload(ctx, http.StatusBadRequest, "invalid Upload-Offset", "InvalidArgumentError", "invalid_argument")
		return
	}
	encodings := ctx.Request.Header.Values("Content-Encoding")
	contentType, _, mediaError := mime.ParseMediaType(ctx.GetHeader("Content-Type"))
	if mediaError != nil || contentType != "application/octet-stream" || len(encodings) > 1 ||
		(len(encodings) == 1 && !strings.EqualFold(encodings[0], "identity")) {
		rejectUpload(ctx, http.StatusUnsupportedMediaType, "expected an uncompressed binary chunk", "InvalidArgumentError", "invalid_media_type")
		return
	}
	size := ctx.Request.ContentLength
	if size <= 0 || len(ctx.Request.TransferEncoding) != 0 {
		rejectUpload(ctx, http.StatusBadRequest, "a positive Content-Length is required", "InvalidArgumentError", "invalid_argument")
		return
	}
	if size > fileUploadChunkBytes {
		rejectUpload(ctx, http.StatusRequestEntityTooLarge, "upload chunk too large", "ResourceExhaustedError", "upload_chunk_too_large")
		return
	}
	session := m.lookup(ctx)
	if session == nil {
		return
	}
	requestCtx, cancel := context.WithTimeout(ctx.Request.Context(), fileUploadIdle)
	defer cancel()
	if err := session.beginAppend(requestCtx, offset); err != nil {
		closeUnreadUploadBody(ctx)
		respondUploadError(ctx, err)
		return
	}
	deadline, _ := requestCtx.Deadline()
	writer := uploadResponseController(ctx)
	var stop func() bool
	var interrupted chan struct{}
	if err := writer.SetReadDeadline(deadline); err == nil {
		// Session cancellation must interrupt a body read after it has reserved a slot.
		interrupted = make(chan struct{})
		stop = context.AfterFunc(session.ctx, func() {
			_ = writer.SetReadDeadline(time.Now())
			close(interrupted)
		})
	}
	chunk := make([]byte, size)
	_, readErr := io.ReadFull(ctx.Request.Body, chunk)
	if stop != nil {
		if stop() {
			if readErr == nil {
				_ = writer.SetReadDeadline(time.Time{})
			}
		} else {
			<-interrupted
			if readErr == nil && ctx.Request.ProtoMajor == 1 {
				ctx.Header("Connection", "close")
			}
		}
	}
	if readErr != nil {
		_, finishErr := session.finishAppend(requestCtx, nil)
		closeUnreadUploadBody(ctx)
		switch {
		case errors.Is(finishErr, errUploadState):
			if cause := context.Cause(session.ctx); cause != nil {
				if class, _ := uploadErrorDetails(cause); class.code == "upload_timeout" {
					respondUploadError(ctx, cause)
					return
				}
			}
			respondUploadError(ctx, finishErr)
		case finishErr != nil && !errors.Is(finishErr, context.Canceled):
			respondUploadError(ctx, finishErr)
		case errors.Is(readErr, os.ErrDeadlineExceeded), errors.Is(readErr, context.DeadlineExceeded):
			respondUploadError(ctx, context.DeadlineExceeded)
		default:
			respondError(ctx, http.StatusBadRequest, "incomplete upload chunk", "InvalidArgumentError", "incomplete_upload_chunk")
		}
		return
	}
	if err := session.checkBox(requestCtx); err != nil {
		_, _ = session.finishAppend(requestCtx, nil)
		respondUploadError(ctx, err)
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
	if bindUploadMetadata(ctx, &body) != nil {
		rejectUpload(ctx, http.StatusBadRequest, "a positive total_bytes is required", "InvalidArgumentError", "invalid_argument")
		return
	}
	if body.TotalBytes == 0 {
		respondError(ctx, http.StatusBadRequest, "a positive total_bytes is required", "InvalidArgumentError", "invalid_argument")
		return
	}
	if err := session.checkBox(ctx.Request.Context()); err != nil {
		respondUploadError(ctx, err)
		return
	}
	if err := session.complete(ctx.Request.Context(), body.TotalBytes); err != nil {
		respondUploadError(ctx, err)
		return
	}
	ctx.Status(http.StatusNoContent)
}

func (m *FileUploadSessions) cancel(ctx *gin.Context) {
	session := m.lookupSession(ctx)
	if session == nil {
		return
	}
	closeUnreadUploadBody(ctx)
	if err := session.abort(); err != nil {
		respondUploadError(ctx, err)
		return
	}
	ctx.Status(http.StatusNoContent)
}
