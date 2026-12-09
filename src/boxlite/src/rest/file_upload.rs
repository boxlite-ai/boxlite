//! Chunked file upload client over `/boxes/{id}/file-uploads` with legacy fallback.

use boxlite_shared::BoxByteStream;
use boxlite_shared::errors::{BoxliteError, BoxliteResult};
use bytes::{Bytes, BytesMut};
use futures::StreamExt;
use reqwest::{Method, Response, StatusCode};

use super::client::{ApiClient, transport_error};
use super::error::map_http_body;
use super::types::{
    CompleteFileUploadRequest, CreateFileUploadRequest, CreateFileUploadResponse,
    FileUploadStatusResponse,
};

const MAX_CLIENT_CHUNK_BYTES: usize = 8 * 1024 * 1024;

pub(super) async fn upload_stream(
    client: &ApiClient,
    box_id: impl AsRef<str>,
    stream: BoxByteStream,
    container_dst: &str,
    overwrite: bool,
) -> BoxliteResult<()> {
    let box_id = box_id.as_ref();
    if !client.file_upload_chunks_enabled().await? {
        if !overwrite {
            return Err(BoxliteError::Unsupported(
                "copy_into with overwrite=false is not supported over the REST backend; \
                 remote overwrite protection cannot be confirmed. \
                 Use the local backend for protected copies."
                    .into(),
            ));
        }
        return upload_stream_legacy(client, box_id, stream, container_dst).await;
    }
    upload_stream_chunked(client, box_id, stream, container_dst, overwrite).await
}

async fn upload_stream_legacy(
    client: &ApiClient,
    box_id: &str,
    stream: BoxByteStream,
    dst: &str,
) -> BoxliteResult<()> {
    let body = reqwest::Body::wrap_stream(stream.map(|r| r.map(Bytes::from)));
    let path = format!("/boxes/{box_id}/files?path={}", urlencoding::encode(dst));
    let resp = client
        .authorized_request(Method::PUT, &path)
        .await?
        .header("Content-Type", "application/x-tar")
        .body(body)
        .send()
        .await
        .map_err(transport_error)?;
    ensure_status(resp, None, "legacy file upload").await?;
    Ok(())
}

async fn upload_stream_chunked(
    client: &ApiClient,
    box_id: &str,
    mut stream: BoxByteStream,
    dst: &str,
    overwrite: bool,
) -> BoxliteResult<()> {
    // Guard against 0-byte streams before creating a remote upload session.
    let first_chunk = loop {
        match stream.next().await {
            Some(Ok(chunk)) if !chunk.is_empty() => break chunk,
            Some(Ok(_)) => continue,
            Some(Err(err)) => return Err(err.into()),
            None => {
                return Err(BoxliteError::InvalidArgument(
                    "cannot upload empty archive stream (0 bytes)".into(),
                ));
            }
        }
    };

    let req = CreateFileUploadRequest {
        path: dst.into(),
        overwrite,
    };
    let resp = client
        .authorized_request(Method::POST, &format!("/boxes/{box_id}/file-uploads"))
        .await?
        .json(&req)
        .send()
        .await
        .map_err(transport_error)?;

    if resp.status() == StatusCode::NOT_IMPLEMENTED {
        if !overwrite {
            return Err(BoxliteError::Unsupported(
                "remote runner does not support chunked uploads with overwrite=false".into(),
            ));
        }
        let combined: BoxByteStream =
            Box::pin(futures::stream::once(futures::future::ready(Ok(first_chunk))).chain(stream));
        return upload_stream_legacy(client, box_id, combined, dst).await;
    }

    let resp = ensure_status(resp, Some(StatusCode::CREATED), "create file upload").await?;
    let body = resp.text().await.map_err(transport_error)?;
    let session: CreateFileUploadResponse = serde_json::from_str(&body)
        .map_err(|e| BoxliteError::Internal(format!("invalid file upload session: {e}")))?;
    if session.upload_id.is_empty() {
        return Err(BoxliteError::Internal("empty upload_id".into()));
    }
    let id = urlencoding::encode(&session.upload_id);
    let session_path = format!("/boxes/{box_id}/file-uploads/{id}");
    if session.chunk_size_bytes == 0 {
        let _ = client.delete(&session_path).await;
        return Err(BoxliteError::Internal("chunk_size_bytes = 0".into()));
    }

    let chunk_size = session.chunk_size_bytes.min(MAX_CLIENT_CHUNK_BYTES);
    let mut uploader = ChunkedUploader {
        client,
        patch_path: session_path.clone(),
        chunk_size,
        buf: BytesMut::with_capacity(first_chunk.len().min(chunk_size)),
        offset: 0,
        terminal: false,
    };

    let total_bytes = match uploader.upload_all(Bytes::from(first_chunk), stream).await {
        Ok(total) => total,
        Err(err) => {
            if !uploader.terminal {
                let _ = client.delete(&session_path).await;
            }
            return Err(err);
        }
    };

    let resp = client
        .authorized_request(Method::POST, &format!("{session_path}/complete"))
        .await?
        .json(&CompleteFileUploadRequest { total_bytes })
        .send()
        .await
        .map_err(transport_error)?;
    ensure_status(resp, Some(StatusCode::NO_CONTENT), "complete file upload").await?;
    Ok(())
}

struct ChunkedUploader<'a> {
    client: &'a ApiClient,
    patch_path: String,
    chunk_size: usize,
    buf: BytesMut,
    offset: u64,
    terminal: bool,
}

impl ChunkedUploader<'_> {
    async fn upload_all(&mut self, first: Bytes, mut stream: BoxByteStream) -> BoxliteResult<u64> {
        self.push_bytes(first).await?;
        while let Some(item) = stream.next().await {
            let bytes = Bytes::from(item?);
            if !bytes.is_empty() {
                self.push_bytes(bytes).await?;
            }
        }
        if !self.buf.is_empty() {
            let tail = self.buf.split().freeze();
            self.send_chunk(tail).await?;
        }
        Ok(self.offset)
    }

    async fn push_bytes(&mut self, mut data: Bytes) -> BoxliteResult<()> {
        if !self.buf.is_empty() {
            let take = (self.chunk_size - self.buf.len()).min(data.len());
            self.buf.extend_from_slice(&data.split_to(take));
            if self.buf.len() == self.chunk_size {
                let chunk = self.buf.split().freeze();
                self.send_chunk(chunk).await?;
            }
        }
        while data.len() >= self.chunk_size {
            let chunk = data.split_to(self.chunk_size);
            self.send_chunk(chunk).await?;
        }
        if !data.is_empty() {
            self.buf.extend_from_slice(&data);
        }
        Ok(())
    }

    async fn send_chunk(&mut self, chunk: Bytes) -> BoxliteResult<()> {
        let expected = self
            .offset
            .checked_add(chunk.len() as u64)
            .ok_or_else(|| BoxliteError::Internal("upload byte offset overflow".into()))?;
        let resp = self
            .client
            .authorized_request(Method::PATCH, &self.patch_path)
            .await?
            .header("Upload-Offset", self.offset.to_string())
            .header("Content-Type", "application/octet-stream")
            .header(reqwest::header::CONTENT_LENGTH, chunk.len())
            .body(chunk)
            .send()
            .await
            .map_err(transport_error)?;

        if resp.status() == StatusCode::CONFLICT {
            let text = resp.text().await.unwrap_or_default();
            return Err(self
                .fetch_terminal_error()
                .await
                .unwrap_or_else(|| map_http_body(StatusCode::CONFLICT, &text)));
        }

        let resp = ensure_status(resp, Some(StatusCode::NO_CONTENT), "patch file upload").await?;
        let ack = resp
            .headers()
            .get("Upload-Offset")
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.parse::<u64>().ok())
            .ok_or_else(|| BoxliteError::Internal("missing or invalid Upload-Offset".into()))?;
        if ack != expected {
            return Err(BoxliteError::Internal(format!(
                "unexpected Upload-Offset: expected {expected}, got {ack}"
            )));
        }
        self.offset = ack;
        Ok(())
    }

    async fn fetch_terminal_error(&mut self) -> Option<BoxliteError> {
        let status: FileUploadStatusResponse = self.client.get(&self.patch_path).await.ok()?;
        if !matches!(status.state.as_str(), "failed" | "cancelled") {
            return None;
        }
        self.terminal = true;
        let wrapped = serde_json::json!({ "error": status.error? }).to_string();
        Some(map_http_body(StatusCode::CONFLICT, &wrapped))
    }
}

async fn ensure_status(
    resp: Response,
    want: Option<StatusCode>,
    op: &str,
) -> BoxliteResult<Response> {
    let status = resp.status();
    if want.map_or(status.is_success(), |code| status == code) {
        return Ok(resp);
    }
    if !status.is_success() {
        let text = resp.text().await.unwrap_or_default();
        return Err(map_http_body(status, &text));
    }
    Err(BoxliteError::Internal(format!(
        "unexpected {op} status: {status}"
    )))
}

#[cfg(test)]
#[path = "tests/file_upload.rs"]
mod tests;
