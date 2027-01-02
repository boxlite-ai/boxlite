//! RestBox — implements BoxBackend for the REST API.

use std::net::SocketAddr;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use async_trait::async_trait;
use reqwest::Method;
use serde::Serialize;
use tokio::sync::mpsc;

use boxlite_shared::errors::{BoxliteError, BoxliteResult};
use futures::StreamExt;
use std::io;
use tokio_tungstenite::tungstenite::Message;

use crate::BoxInfo;
use crate::litebox::copy::CopyOptions;
use crate::litebox::snapshot_mgr::SnapshotInfo;
use crate::litebox::{
    AttachOptions, BoxCommand, BoxConnection, BoxTunnel, ExecResult, ExecStderr, ExecStdin,
    ExecStdout, Execution, MountInfo, MountOptions, SshConfig, SshStatus, SyncExecResult,
    TunnelOptions,
};
use crate::metrics::BoxMetrics;
use crate::runtime::backend::{BoxBackend, BoxNetworkBackend, SnapshotBackend};
use crate::runtime::id::BoxID;
use crate::runtime::options::{
    CloneOptions, ExportOptions, InboundNetworkConfig, OutboundNetworkConfig, SnapshotOptions,
};

use super::client::{ApiClient, WsStream, transport_error};
use super::error::{decode_envelope, map_http_body};
use super::exec::RestExecControl;
use super::types::{
    BoxMetricsResponse, BoxResponse, CloneBoxRequest, CreateSnapshotRequest, ExecRequest,
    ExecResponse, ExecutionStatusResponse, ExportBoxRequest, ListMountsResponse,
    ListSnapshotsResponse, SnapshotResponse,
};

/// REST-backed box handle.
///
/// Holds immutable identity for synchronous accessors and delegates operations,
/// including `info()`, to the remote REST API.
pub(crate) struct RestBox {
    client: ApiClient,
    id: BoxID,
    name: Option<String>,
}

/// Retain the transport error class across tar extraction's I/O error mapping.
struct TarDownload {
    stream: boxlite_shared::BoxByteStream,
    transport_fault: Arc<Mutex<Option<BoxliteError>>>,
}

impl RestBox {
    pub(crate) fn agent_client(&self) -> &ApiClient {
        &self.client
    }

    pub fn new(client: ApiClient, info: BoxInfo) -> Self {
        Self {
            client,
            id: info.id.clone(),
            name: info.name.clone(),
        }
    }

    fn box_id_str(&self) -> String {
        self.id.to_string()
    }

    fn validate_info(&self, info: BoxInfo) -> BoxliteResult<BoxInfo> {
        if info.id != self.id {
            return Err(BoxliteError::Internal(format!(
                "REST response box_id {} does not match handle {}",
                info.id, self.id
            )));
        }
        Ok(info)
    }

    async fn upload_stream(
        &self,
        stream: boxlite_shared::BoxByteStream,
        container_dst: &str,
        overwrite: bool,
    ) -> BoxliteResult<()> {
        super::file_upload::upload_stream(
            &self.client,
            self.box_id_str(),
            stream,
            container_dst,
            overwrite,
        )
        .await
    }

    async fn download_stream(&self, container_src: &str) -> BoxliteResult<TarDownload> {
        let encoded_src = urlencoding::encode(container_src);
        let path = format!("/boxes/{}/files?path={}", self.box_id_str(), encoded_src);
        let resp = self
            .client
            .authorized_request(Method::GET, &path)
            .await?
            .header("Accept", "application/x-tar")
            .send()
            .await
            .map_err(transport_error)?;
        if !resp.status().is_success() {
            let status = resp.status();
            let text = resp.text().await.unwrap_or_default();
            return Err(map_http_body(status, &text));
        }

        // Extraction converts I/O failures to Storage. Keep the original
        // transport classification in a slot independent of task drop timing.
        let transport_fault = Arc::new(Mutex::new(None));
        let fault_slot = Arc::clone(&transport_fault);
        let stream = Box::pin(resp.bytes_stream().map(move |r| {
            r.map(|b| b.to_vec()).map_err(|e| {
                let classified = transport_error(e);
                let message = classified.to_string();
                if let Ok(mut slot) = fault_slot.lock() {
                    *slot = Some(classified);
                }
                io::Error::other(message)
            })
        }));
        Ok(TarDownload {
            stream,
            transport_fault,
        })
    }

    /// Wire an already-open attach WebSocket into an `Execution`.
    ///
    /// Shared by both arms of [`BoxBackend::attach`] — the box's main command
    /// session (`None`) and a tenant exec (`Some(id)`): once the socket is
    /// open, the two are the same session — same pump, same channels, same
    /// control routes (`RestExecControl` addresses both by execution id).
    /// Callers open the socket themselves, and do it synchronously, so a
    /// 404/409 surfaces at *their* await point rather than arriving later
    /// as a synthesized `ExecResult`.
    fn wire_attach(
        &self,
        box_id: String,
        execution_id: String,
        stream: WsStream,
        wire_stdin: bool,
    ) -> Execution {
        let (stdout_tx, stdout_rx) = mpsc::unbounded_channel::<String>();
        let (stderr_tx, stderr_rx) = mpsc::unbounded_channel::<String>();
        let (result_tx, result_rx) = mpsc::unbounded_channel::<BoxliteResult<ExecResult>>();
        let stdin = wire_stdin.then(mpsc::unbounded_channel::<Vec<u8>>);
        let (stdin_tx, stdin_rx) = match stdin {
            Some((tx, rx)) => (Some(tx), Some(rx)),
            None => (None, None),
        };

        let ws_client = self.client.clone();
        let ws_box_id = box_id.clone();
        let ws_exec_id = execution_id.clone();
        tokio::spawn(async move {
            attach_ws_pump(
                &ws_client,
                &ws_box_id,
                &ws_exec_id,
                stream,
                stdin_rx,
                stdout_tx,
                stderr_tx,
                result_tx,
            )
            .await;
        });

        let control = RestExecControl::new(self.client.clone(), box_id);
        Execution::new(
            execution_id,
            Box::new(control),
            result_rx,
            stdin_tx.map(ExecStdin::new),
            Some(ExecStdout::new(stdout_rx)),
            Some(ExecStderr::new(stderr_rx)),
        )
    }
}

/// Private REST request; public configuration types do not implement Serialize.
/// Explicit mapping preserves empty key lists and null CA values.
#[derive(Serialize)]
struct SshConfigRequest<'a> {
    listen_address: &'a str,
    host_private_key: &'a str,
    accounts: Vec<serde_json::Value>,
}

impl<'a> SshConfigRequest<'a> {
    fn new(config: &'a SshConfig) -> Self {
        let accounts = config.accounts.iter().map(|account| {
            serde_json::json!({
                "login": account.login,
                "authorized_keys": account.authorized_keys,
                "ca": account.ca.as_ref().map(|ca| {
                    serde_json::json!({"public_key": ca.public_key, "principal": ca.principal})
                }),
            })
        });
        Self {
            listen_address: &config.listen_address,
            host_private_key: &config.host_private_key,
            accounts: accounts.collect(),
        }
    }
}

#[async_trait]
impl BoxBackend for RestBox {
    fn id(&self) -> &BoxID {
        &self.id
    }

    fn name(&self) -> Option<&str> {
        self.name.as_deref()
    }

    fn as_any_arc(self: std::sync::Arc<Self>) -> std::sync::Arc<dyn std::any::Any + Send + Sync> {
        self
    }

    async fn details(&self, verify_proxy: bool) -> BoxliteResult<crate::BoxDetails> {
        let mut details = self
            .client
            .box_details(&self.box_id_str(), verify_proxy)
            .await?;
        details.info = self.validate_info(details.info).map_err(|err| {
            if verify_proxy || details.binding.is_some() {
                BoxliteError::Network("invalid Box binding".into())
            } else {
                err
            }
        })?;
        Ok(details)
    }

    async fn info(&self) -> BoxliteResult<BoxInfo> {
        let box_id = self.box_id_str();
        let path = format!("/boxes/{box_id}");
        let response: BoxResponse = self.client.get(&path).await?;
        let info = response.to_box_info()?;
        self.validate_info(info)
    }

    async fn start(&self, limits: Option<crate::litebox::state::BootLimits>) -> BoxliteResult<()> {
        if limits.is_some() {
            return Err(BoxliteError::Unsupported(
                "Boot limits require a local Box".into(),
            ));
        }
        let box_id = self.box_id_str();
        let path = format!("/boxes/{}/start", box_id);
        let resp: BoxResponse = self.client.post_empty(&path).await?;
        self.validate_info(resp.to_box_info()?)?;
        Ok(())
    }

    async fn resize(&self, options: crate::ResizeOptions) -> BoxliteResult<crate::BoxResources> {
        options.validate()?;
        let path = format!("/boxes/{}/resize", self.box_id_str());
        let resp = self
            .client
            .authorized_request(Method::POST, &path)
            .await?
            .json(&options)
            .send()
            .await
            .map_err(transport_error)?;
        let status = resp.status();
        if !status.is_success() {
            let text = resp.text().await.unwrap_or_default();
            if status == reqwest::StatusCode::NOT_IMPLEMENTED {
                if let Some(env) = decode_envelope(&text)
                    && !env.message.trim().is_empty()
                {
                    return Err(BoxliteError::Unsupported(env.message));
                }
                return Err(BoxliteError::Unsupported(
                    "server does not support box resize".into(),
                ));
            }
            if status == reqwest::StatusCode::NOT_FOUND
                && decode_envelope(&text).is_none_or(|env| env.code != "not_found")
            {
                return Err(BoxliteError::Unsupported(
                    "server does not support box resize".into(),
                ));
            }
            return Err(map_http_body(status, &text));
        }
        resp.json::<crate::BoxResources>()
            .await
            .map_err(|e| BoxliteError::Internal(format!("invalid resize response: {e}")))
    }

    async fn list_executions(&self) -> BoxliteResult<Vec<crate::ExecutionInfo>> {
        #[derive(serde::Deserialize)]
        struct Inventory {
            executions: Vec<crate::ExecutionInfo>,
        }
        let response: Inventory = self
            .client
            .get(&format!("/boxes/{}/executions", self.box_id_str()))
            .await?;
        Ok(response.executions)
    }

    async fn get_execution(&self, execution_id: &str) -> BoxliteResult<Execution> {
        // The by-id endpoint is authoritative: it can answer a live session,
        // a retained terminal one, or 404 when neither exists. Do not gate it
        // on the inventory — that would turn every list-side filtering or
        // snapshot difference into a false NotFound, and would drop a retained
        // status the endpoint can still serve.
        let path = format!("/boxes/{}/executions/{}", self.box_id_str(), execution_id);
        let initial = self.client.get::<ExecutionStatusResponse>(&path).await?;

        let (tx, rx) = mpsc::unbounded_channel();
        if matches!(
            initial.status.as_str(),
            "completed" | "killed" | "timed_out"
        ) {
            match initial.exit_code {
                Some(exit_code) => {
                    let _ = tx.send(Ok(ExecResult {
                        exit_code,
                        error_message: initial.error_message,
                    }));
                }
                None => tracing::warn!(
                    %path,
                    status = %initial.status,
                    "Recovered execution completed without an exit code"
                ),
            }
        } else {
            let client = self.client.clone();
            tokio::spawn(async move {
                // Start responsive and back off to 1s: a long-running session must
                // not generate a status request every 100ms.
                let mut delay = std::time::Duration::from_millis(100);
                let mut failures = 0u32;
                loop {
                    let response = tokio::select! {
                        _ = tx.closed() => return,
                        result = client.get::<ExecutionStatusResponse>(&path) => result,
                    };
                    match response {
                        Ok(info)
                            if matches!(
                                info.status.as_str(),
                                "completed" | "killed" | "timed_out"
                            ) =>
                        {
                            match info.exit_code {
                                Some(exit_code) => {
                                    let _ = tx.send(Ok(ExecResult {
                                        exit_code,
                                        error_message: info.error_message,
                                    }));
                                }
                                None => tracing::warn!(
                                    %path,
                                    status = %info.status,
                                    "Recovered execution completed without an exit code"
                                ),
                            }
                            return;
                        }
                        Ok(_) => {
                            failures = 0;
                        }
                        Err(error @ BoxliteError::InsufficientBalance(_)) => {
                            let _ = tx.send(Err(error));
                            return;
                        }
                        Err(BoxliteError::NotFound(_)) => {
                            // The server no longer retains this session; the waiter
                            // cannot observe an outcome any more.
                            tracing::debug!(%path, "Recovered execution left the retained window");
                            return;
                        }
                        Err(error) => {
                            // A transport blip is not a process exit. Retry with the
                            // same backoff, then give up rather than pinning the
                            // handle on a dead endpoint: `wait()` answers with an
                            // explicit "no longer observable" error the caller can
                            // act on. A single blip therefore never invents an exit,
                            // which is what this loop has to guarantee.
                            failures += 1;
                            if failures >= 5 {
                                tracing::warn!(
                                    %path,
                                    %error,
                                    "Recovered execution status unavailable; giving up"
                                );
                                return;
                            }
                            tracing::warn!(
                                %path,
                                %error,
                                "Recovered execution status unavailable; retrying"
                            );
                        }
                    }
                    tokio::select! {
                        _ = tx.closed() => return,
                        _ = tokio::time::sleep(delay) => {}
                    }
                    delay = (delay * 2).min(std::time::Duration::from_secs(1));
                }
            });
        }
        Ok(Execution::new(
            execution_id.to_owned(),
            Box::new(RestExecControl::new(self.client.clone(), self.box_id_str())),
            rx,
            None,
            None,
            None,
        ))
    }
    async fn run_sync(
        &self,
        command: BoxCommand,
        max_output_bytes: Option<usize>,
    ) -> BoxliteResult<SyncExecResult> {
        let (timeout, _) = command.sync_exec_limits(max_output_bytes)?;
        self.client.require_sync_exec_enabled().await?;
        if command.user.is_some() {
            self.client.require_exec_user_enabled().await?;
        }
        let mut req = ExecRequest::from_command(&command);
        req.sync = true;
        req.max_output_bytes = max_output_bytes;
        let res = self
            .client
            .post_sync_exec(
                &format!("/boxes/{}/exec", self.id),
                &req,
                // Let the server report its deadline before the transport times out.
                timeout + std::time::Duration::from_secs(30),
            )
            .await?;
        Ok(SyncExecResult {
            exit_code: res.exit_code,
            stdout: res.stdout,
            stderr: res.stderr,
            stdout_truncated: res.stdout_truncated,
            stderr_truncated: res.stderr_truncated,
            error_message: res.error_message,
        })
    }

    async fn exec(&self, command: BoxCommand) -> BoxliteResult<Execution> {
        let box_id = self.box_id_str();
        if command.user.is_some() {
            self.client.require_exec_user_enabled().await?;
        }

        // 1. Create execution on remote server
        let path = format!("/boxes/{}/exec", box_id);
        let req = ExecRequest::from_command(&command);
        let resp: ExecResponse = self.client.post(&path, &req).await?;
        let execution_id = resp.execution_id;

        // 2. Set up channels for stdout, stderr, stdin, and result
        let (stdout_tx, stdout_rx) = mpsc::unbounded_channel::<String>();
        let (stderr_tx, stderr_rx) = mpsc::unbounded_channel::<String>();
        let (stdin_tx, stdin_rx) = mpsc::unbounded_channel::<Vec<u8>>();
        let (result_tx, result_rx) = mpsc::unbounded_channel::<BoxliteResult<ExecResult>>();

        // 3. Spawn the bidirectional WebSocket pump (stdin + stdout + stderr + exit)
        let ws_client = self.client.clone();
        let ws_box_id = box_id.clone();
        let ws_exec_id = execution_id.clone();
        tokio::spawn(async move {
            attach_ws(
                &ws_client,
                &ws_box_id,
                &ws_exec_id,
                stdin_rx,
                stdout_tx,
                stderr_tx,
                result_tx,
            )
            .await;
        });

        // 4. Build Execution handle
        let control = RestExecControl::new(self.client.clone(), box_id);
        let stdout = ExecStdout::new(stdout_rx);
        let stderr = ExecStderr::new(stderr_rx);
        let stdin = ExecStdin::new(stdin_tx);

        Ok(Execution::new(
            execution_id,
            Box::new(control),
            result_rx,
            Some(stdin),
            Some(stdout),
            Some(stderr),
        ))
    }

    /// Attach to a session in the box.
    ///
    /// `None` follows create-before-start for the main command; an explicit
    /// guest ID addresses an existing exec or init session. The server must
    /// reject output-reader conflicts before accepting the WebSocket upgrade.
    async fn attach(&self, options: AttachOptions) -> BoxliteResult<Execution> {
        let box_id = self.box_id_str();

        // Open the WebSocket synchronously so a rejection (404 no-such-box /
        // reaped, 409 another client already attached) surfaces here, at the
        // caller's `await box.attach(..)`, not in a later ExecResult from `wait()`.
        // Read-only is asked for on the wire, not just honored locally: the
        // socket is bidirectional, so the server has to be the one refusing
        // writes.
        let query = if options.wants_stdin() {
            ""
        } else {
            "?stdin=0"
        };

        match options.execution_id() {
            None => {
                let path = format!("/boxes/{}/attach{}", box_id, query);
                let (stream, handshake) = self
                    .client
                    .connect_ws_with_response(&path)
                    .await
                    .map_err(|e| match e {
                        BoxliteError::AlreadyExists(msg) => BoxliteError::AlreadyExists(format!(
                            "box {} main session has another client attached: {}",
                            box_id, msg
                        )),
                        other => other,
                    })?;

                let execution_id = handshake
                    .headers()
                    .get(MAIN_SESSION_ID_HEADER)
                    .and_then(|value| value.to_str().ok())
                    .filter(|id| !id.is_empty())
                    .ok_or_else(|| {
                        BoxliteError::Unsupported(format!(
                            "server did not identify box {}'s main session (no {} header on the \
                             attach upgrade); the server predates container attach",
                            box_id, MAIN_SESSION_ID_HEADER
                        ))
                    })?
                    .to_string();

                Ok(self.wire_attach(box_id, execution_id, stream, options.wants_stdin()))
            }
            Some(execution_id) => {
                let path = format!(
                    "/boxes/{}/executions/{}/attach{}",
                    box_id, execution_id, query
                );
                let stream = self.client.connect_ws(&path).await.map_err(|e| match e {
                    BoxliteError::NotFound(msg) => BoxliteError::SessionReaped(format!(
                        "session {} not found — likely reaped after disconnect timeout: {}",
                        execution_id, msg
                    )),
                    BoxliteError::AlreadyExists(msg) => BoxliteError::AlreadyExists(format!(
                        "session {} has another client attached: {}",
                        execution_id, msg
                    )),
                    other => other,
                })?;

                Ok(self.wire_attach(
                    box_id,
                    execution_id.to_string(),
                    stream,
                    options.wants_stdin(),
                ))
            }
        }
    }

    async fn metrics(&self) -> BoxliteResult<BoxMetrics> {
        let box_id = self.box_id_str();
        let path = format!("/boxes/{}/metrics", box_id);
        let resp: BoxMetricsResponse = self.client.get(&path).await?;
        Ok(box_metrics_from_response(&resp))
    }

    async fn stop(&self) -> BoxliteResult<()> {
        let box_id = self.box_id_str();
        let path = format!("/boxes/{}/stop", box_id);
        let resp: BoxResponse = self.client.post_empty(&path).await?;
        self.validate_info(resp.to_box_info()?)?;
        Ok(())
    }

    async fn copy_into(
        &self,
        host_src: &Path,
        container_dst: &str,
        opts: CopyOptions,
    ) -> BoxliteResult<()> {
        // Stream a tar of the host source straight into the request body.
        let tar = boxlite_shared::tar::pack_stream(
            host_src.to_path_buf(),
            boxlite_shared::tar::PackContext {
                follow_symlinks: opts.follow_symlinks,
                include_parent: !boxlite_shared::tar::specifies_current_dir(host_src.as_os_str()),
            },
        )
        .await?;

        self.upload_stream(tar, container_dst, opts.overwrite).await
    }

    async fn copy_out(
        &self,
        container_src: &str,
        host_dst: &Path,
        _opts: CopyOptions,
    ) -> BoxliteResult<()> {
        let TarDownload {
            stream,
            transport_fault,
        } = self.download_stream(container_src).await?;

        let unpacked = boxlite_shared::tar::unpack_stream(
            stream,
            host_dst.to_path_buf(),
            boxlite_shared::tar::UnpackContext {
                overwrite: true,
                mkdir_parents: true,
                // The archive's first entry decides how it lands; `host_dst`
                // keeps any trailing '/' for the landing to read.
                force_directory: false,
            },
        )
        .await;

        match unpacked {
            Ok(_) => Ok(()),
            Err(unpack_err) => {
                let fault = transport_fault.lock().ok().and_then(|mut s| s.take());
                Err(fault.unwrap_or(unpack_err))
            }
        }
    }

    async fn copy_in_stream(
        self: Arc<Self>,
        stream: boxlite_shared::BoxByteStream,
        container_dst: String,
        opts: CopyOptions,
    ) -> BoxliteResult<()> {
        self.upload_stream(stream, &container_dst, opts.overwrite)
            .await
    }

    async fn copy_out_stream(
        self: Arc<Self>,
        container_src: String,
        _opts: CopyOptions,
    ) -> BoxliteResult<boxlite_shared::BoxByteStream> {
        Ok(self.download_stream(&container_src).await?.stream)
    }

    async fn clone_box(
        &self,
        options: CloneOptions,
        name: Option<String>,
    ) -> BoxliteResult<crate::LiteBox> {
        self.client.require_clone_enabled().await?;

        let box_id = self.box_id_str();
        let path = format!("/boxes/{}/clone", box_id);
        let req = CloneBoxRequest::from_options(&options, name.as_deref());
        let resp: BoxResponse = self.client.post(&path, &req).await?;

        let info = resp.to_box_info()?;
        let rest_box = Arc::new(RestBox::new(self.client.clone(), info));
        let box_backend: Arc<dyn BoxBackend> = rest_box.clone();
        let network_backend: Arc<dyn BoxNetworkBackend> = rest_box.clone();
        let snapshot_backend: Arc<dyn SnapshotBackend> = rest_box;
        Ok(crate::LiteBox::new(
            box_backend,
            network_backend,
            snapshot_backend,
        ))
    }

    async fn clone_boxes(
        &self,
        options: CloneOptions,
        count: usize,
        names: Vec<String>,
    ) -> BoxliteResult<Vec<crate::LiteBox>> {
        let mut results = Vec::with_capacity(count);
        for i in 0..count {
            let name = names.get(i).cloned();
            let litebox = self.clone_box(options.clone(), name).await?;
            results.push(litebox);
        }
        Ok(results)
    }

    async fn export_box(
        &self,
        options: ExportOptions,
        dest: &Path,
    ) -> BoxliteResult<crate::runtime::options::BoxArchive> {
        if options.include_memory {
            return Err(BoxliteError::Unsupported(
                "full memory checkpoint export is not supported over REST export".into(),
            ));
        }
        self.client.require_export_enabled().await?;

        let box_id = self.box_id_str();
        let path = format!("/boxes/{}/export", box_id);
        let req = ExportBoxRequest::from_options(&options);
        let archive_bytes = self.client.post_for_bytes(&path, &req).await?;

        let output_path = if dest.is_dir() {
            let name = self.name().unwrap_or("box");
            dest.join(format!("{}.boxlite", name))
        } else {
            dest.to_path_buf()
        };

        if let Some(parent) = output_path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| {
                BoxliteError::Storage(format!(
                    "Failed to create export destination directory {}: {}",
                    parent.display(),
                    e
                ))
            })?;
        }

        std::fs::write(&output_path, &archive_bytes).map_err(|e| {
            BoxliteError::Storage(format!(
                "Failed to write export archive {}: {}",
                output_path.display(),
                e
            ))
        })?;

        Ok(crate::runtime::options::BoxArchive::new(output_path))
    }

    async fn mount_add(&self, options: MountOptions) -> BoxliteResult<MountInfo> {
        self.client.require_runtime_mounts_enabled().await?;
        mount_path(&options.source, "source")?;
        mount_path(&options.target, "target")?;
        self.client
            .post(&format!("/boxes/{}/mounts", self.id), &options)
            .await
    }

    async fn mount_remove(&self, target: &Path) -> BoxliteResult<()> {
        self.client.require_runtime_mounts_enabled().await?;
        self.client
            .delete_with_query(
                &format!("/boxes/{}/mounts/by-target", self.id),
                &[("target", mount_path(target, "target")?)],
            )
            .await
    }

    async fn mount_list(&self) -> BoxliteResult<Vec<MountInfo>> {
        self.client.require_runtime_mounts_enabled().await?;
        let response: ListMountsResponse = self
            .client
            .get(&format!("/boxes/{}/mounts", self.id))
            .await?;
        Ok(response.mounts)
    }

    async fn mount_get(&self, target: &Path) -> BoxliteResult<Option<MountInfo>> {
        self.client.require_runtime_mounts_enabled().await?;
        self.client
            .get_with_query(
                &format!("/boxes/{}/mounts/by-target", self.id),
                &[("target", mount_path(target, "target")?)],
            )
            .await
    }

    async fn ssh_configure(&self, config: SshConfig) -> BoxliteResult<SshStatus> {
        // One request per call: the guest restarts SSH on every configure.
        let request = SshConfigRequest::new(&config);
        self.client
            .post(&format!("/boxes/{}/ssh", self.box_id_str()), &request)
            .await
    }

    async fn ssh_enable(&self) -> BoxliteResult<SshStatus> {
        self.client
            .post_empty(&format!("/boxes/{}/ssh/enable", self.box_id_str()))
            .await
    }

    async fn ssh_status(&self) -> BoxliteResult<SshStatus> {
        self.client
            .get(&format!("/boxes/{}/ssh", self.box_id_str()))
            .await
    }

    async fn ssh_disable(&self) -> BoxliteResult<SshStatus> {
        self.client
            .delete_json(&format!("/boxes/{}/ssh", self.box_id_str()))
            .await
    }
}

fn mount_path<'a>(path: &'a Path, field: &str) -> BoxliteResult<&'a str> {
    path.to_str()
        .ok_or_else(|| BoxliteError::InvalidArgument(format!("mount {field} must be UTF-8")))
}

#[async_trait]
impl BoxNetworkBackend for RestBox {
    async fn set_managed_proxy(&self, proxy: Option<&str>) -> BoxliteResult<crate::ProxyMutation> {
        self.client
            .replace_managed_binding(&self.box_id_str(), proxy)
            .await
    }

    async fn update_inbound(&self, config: InboundNetworkConfig) -> BoxliteResult<()> {
        self.client
            .put_no_content(
                &format!("/boxes/{}/network/inbound", self.box_id_str()),
                &config,
            )
            .await
    }

    async fn update_outbound_with_udp(
        &self,
        config: OutboundNetworkConfig,
        udp: crate::OutboundUdpMode,
    ) -> BoxliteResult<()> {
        self.client
            .replace_managed_policy(&self.box_id_str(), config, udp)
            .await
    }

    async fn update_outbound(&self, config: OutboundNetworkConfig) -> BoxliteResult<()> {
        config.validate_write()?;
        self.client
            .put_no_content(
                &format!("/boxes/{}/network/outbound", self.box_id_str()),
                &config,
            )
            .await
    }

    async fn tunnel(&self, target: SocketAddr, options: TunnelOptions) -> BoxliteResult<BoxTunnel> {
        let descriptor = self.tunnel_endpoint(target, options).await?;
        let endpoint = descriptor.uri;
        let client = self.client.clone();
        Ok(BoxTunnel::new(Some(endpoint.clone()), move || {
            let client = client.clone();
            let endpoint = endpoint.clone();
            async move {
                let connection = client.connect_box_network_tunnel(&endpoint).await?;
                Ok(BoxConnection::new(connection))
            }
        })
        .with_access(descriptor.is_public, descriptor.token))
    }

    async fn revoke_tunnel(&self, port: u16) -> BoxliteResult<()> {
        self.client
            .revoke_box_tunnel(&self.box_id_str(), port)
            .await
    }
}

impl RestBox {
    /// Register `target`'s port under `options` and return its descriptor.
    async fn tunnel_endpoint(
        &self,
        target: SocketAddr,
        options: TunnelOptions,
    ) -> BoxliteResult<super::client::TunnelDescriptor> {
        if target.ip().to_string() != crate::net::constants::GUEST_IP {
            return Err(BoxliteError::Unsupported(
                "REST box tunnels only support service ports on the guest IP".into(),
            ));
        }
        self.client
            .prepare_box_tunnel(&self.box_id_str(), target.port(), options.is_public)
            .await
    }
}

#[async_trait]
impl SnapshotBackend for RestBox {
    async fn create(&self, options: SnapshotOptions, name: &str) -> BoxliteResult<SnapshotInfo> {
        self.client.require_snapshots_enabled().await?;

        let box_id = self.box_id_str();
        let path = format!("/boxes/{}/snapshots", box_id);
        let req = CreateSnapshotRequest::from_options(&options, name);
        let resp: SnapshotResponse = self.client.post(&path, &req).await?;
        Ok(resp.to_snapshot_info())
    }

    async fn list(&self) -> BoxliteResult<Vec<SnapshotInfo>> {
        self.client.require_snapshots_enabled().await?;

        let box_id = self.box_id_str();
        let path = format!("/boxes/{}/snapshots", box_id);
        let resp: ListSnapshotsResponse = self.client.get(&path).await?;
        Ok(resp
            .snapshots
            .iter()
            .map(SnapshotResponse::to_snapshot_info)
            .collect())
    }

    async fn get(&self, name: &str) -> BoxliteResult<Option<SnapshotInfo>> {
        self.client.require_snapshots_enabled().await?;

        let box_id = self.box_id_str();
        let encoded_name = urlencoding::encode(name);
        let path = format!("/boxes/{}/snapshots/{}", box_id, encoded_name);
        match self.client.get::<SnapshotResponse>(&path).await {
            Ok(resp) => Ok(Some(resp.to_snapshot_info())),
            Err(BoxliteError::NotFound(_)) => Ok(None),
            Err(e) => Err(e),
        }
    }

    async fn remove(&self, name: &str) -> BoxliteResult<()> {
        self.client.require_snapshots_enabled().await?;

        let box_id = self.box_id_str();
        let encoded_name = urlencoding::encode(name);
        let path = format!("/boxes/{}/snapshots/{}", box_id, encoded_name);
        self.client.delete(&path).await
    }

    async fn restore(&self, name: &str) -> BoxliteResult<()> {
        self.client.require_snapshots_enabled().await?;

        let box_id = self.box_id_str();
        let encoded_name = urlencoding::encode(name);
        let path = format!("/boxes/{}/snapshots/{}/restore", box_id, encoded_name);
        self.client.post_empty_no_content(&path).await
    }
}

// ============================================================================
// WebSocket Attach
// ============================================================================
//
// One bidirectional WebSocket carries stdin (Binary frames), stdout/stderr
// with a 1-byte channel prefix (0x01 / 0x02), and control messages (text
// JSON: resize / signal / stdin_eof / exit / error). Wire format is the
// authoritative one defined by the server attach handler — see plan D1/D2.

/// Upgrade-response header carrying the main session's execution id (the
/// container id) on `/boxes/{id}/attach`. Server counterpart:
/// `MAIN_SESSION_ID_HEADER` in `src/cli/src/commands/serve/mod.rs`. Like
/// the channel prefixes and control frames above, the attach wire contract
/// is duplicated on each side of the boundary rather than shared through a
/// crate.
const MAIN_SESSION_ID_HEADER: &str = "x-boxlite-execution-id";

/// Maximum idle interval before the WS reader gives up on the connection.
///
/// The watchdog catches silent CDN/proxy cuts that would otherwise leave the
/// reader parked forever on `stream.next().await`. Tests override this via
/// `cfg(test)` so they don't have to wait 45 s to observe a timeout.
#[cfg(not(test))]
const WS_WATCHDOG: std::time::Duration = std::time::Duration::from_secs(45);
#[cfg(test)]
const WS_WATCHDOG: std::time::Duration = std::time::Duration::from_millis(300);

/// Time to wait for the *first* server frame after the WS upgrade
/// completes. The client Pings the moment it connects, and the server
/// answers that with a Pong, so a healthy connection sees its first frame
/// within one round trip no matter how long the command stays silent. A
/// connection with no frame at all in this window is dead (missing
/// box/exec, server upgraded the socket but has nothing to stream, or a
/// transport that tunnels the HTTP upgrade but not WS data frames — e.g.
/// an HTTP proxy). Using the full steady-state `WS_WATCHDOG` here meant
/// such cases burned the entire reconnect budget (~minutes) before
/// failing; this short bound fails them fast. Once any server frame
/// arrives the steady-state `WS_WATCHDOG` governs idle detection.
#[cfg(not(test))]
const WS_FIRST_FRAME_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);
#[cfg(test)]
const WS_FIRST_FRAME_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(300);

/// How long to wait for our Close frame to reach the old server when a
/// connection is given up. The close is best-effort; a stuck socket must
/// not hold up the reconnect.
const WS_CLOSE_FRAME_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(3);

/// Total wall-clock budget for reconnecting after a transient WS disconnect.
///
/// Aligned with the runner's `defaultReconnectGrace = 5 minutes` (Phase 4 reaper
/// in `exec_manager.go`) — we want to reattach before the runner SIGHUPs the
/// orphaned exec. Tests use a much shorter budget to keep them fast.
#[cfg(not(test))]
const WS_RECONNECT_BUDGET: std::time::Duration = std::time::Duration::from_secs(270);
#[cfg(test)]
const WS_RECONNECT_BUDGET: std::time::Duration = std::time::Duration::from_secs(1);

// Initial backoff between reconnect attempts. The pump closes the old
// connection (Close frame, then drop) before it gets here, so the runner
// has released its single attach slot by the time of the first attempt
// and a short wait is enough; doubling up to `WS_RECONNECT_BACKOFF_MAX`
// covers a server that is restarting. Tests use a short value so the
// budget below can still measure the backoff.
#[cfg(not(test))]
const WS_RECONNECT_BACKOFF_INITIAL: std::time::Duration = std::time::Duration::from_secs(2);
#[cfg(test)]
const WS_RECONNECT_BACKOFF_INITIAL: std::time::Duration = std::time::Duration::from_millis(20);
const WS_RECONNECT_BACKOFF_MAX: std::time::Duration = std::time::Duration::from_secs(30);

/// How often the client sends its own WebSocket Ping on an established,
/// otherwise-idle session.
///
/// The runner already pings client-ward every 15s, but those server->client
/// pings can be silently dropped or coalesced by an intermediary (ALB / CDN /
/// corporate proxy) that still tunnels the upgrade. With no client->server
/// traffic of its own, an idle interactive exec then looks dead to such an
/// intermediary, and the client's `WS_WATCHDOG` trips on a connection that is
/// actually fine. A client-initiated Ping guarantees bidirectional traffic and
/// feeds our own watchdog via the returned Pong, independent of whether the
/// server's pings survive every hop. Must stay comfortably below `WS_WATCHDOG`.
#[cfg(not(test))]
const WS_CLIENT_PING_INTERVAL: std::time::Duration = std::time::Duration::from_secs(15);
#[cfg(test)]
const WS_CLIENT_PING_INTERVAL: std::time::Duration = std::time::Duration::from_millis(100);

/// Whether a deadline-bounded WebSocket send finished, hit the connection
/// deadline, or reached a closed transport.
#[derive(Debug)]
enum BoundedWsSend {
    Sent,
    TimedOut,
    Failed,
}

/// Send one WebSocket message without taking longer than the connection's
/// current read deadline. A `TimedOut` send may already have queued bytes, so
/// the caller must treat the socket as poisoned and replace it; it must not
/// keep writing on or reading from the same sink.
async fn bounded_ws_send(
    sink: &mut (impl futures::Sink<Message, Error = tokio_tungstenite::tungstenite::Error> + Unpin),
    deadline: tokio::time::Instant,
    message: Message,
) -> BoundedWsSend {
    use futures::SinkExt;

    match tokio::time::timeout_at(deadline, sink.send(message)).await {
        Ok(Ok(())) => BoundedWsSend::Sent,
        Ok(Err(_)) => BoundedWsSend::Failed,
        Err(_) => BoundedWsSend::TimedOut,
    }
}

/// Drive the bidirectional WS attach for a single execution.
///
/// Wire contract (mirrors the server's `/executions/{id}/attach` handler):
///
/// - Client → Server: binary frames are stdin bytes; text JSON frames are
///   control (`resize`, `signal`, `stdin_eof`).
/// - Server → Client: binary frames have a 1-byte channel prefix
///   (`0x01` = stdout, `0x02` = stderr); text JSON frames are
///   `{"type":"exit","exit_code":N}` (terminal) or
///   `{"type":"error","message":"..."}` (informational, connection stays open).
///
/// Always emits exactly one `ExecResult` to `result_tx` before returning,
/// so `Execution::wait()` can never observe a silent close.
async fn attach_ws(
    client: &ApiClient,
    box_id: &str,
    execution_id: &str,
    stdin_rx: mpsc::UnboundedReceiver<Vec<u8>>,
    stdout_tx: mpsc::UnboundedSender<String>,
    stderr_tx: mpsc::UnboundedSender<String>,
    result_tx: mpsc::UnboundedSender<BoxliteResult<ExecResult>>,
) {
    let path = format!("/boxes/{}/executions/{}/attach", box_id, execution_id);
    let stream = match client.connect_ws(&path).await {
        Ok(s) => {
            tracing::debug!(path = %path, "WS attach: connected");
            s
        }
        Err(error @ BoxliteError::InsufficientBalance(_)) => {
            let _ = result_tx.send(Err(error));
            return;
        }
        Err(e) => {
            tracing::debug!(path = %path, error = %e, "WS attach: connect failed; falling back to status probe (output will not stream)");
            emit_or_fallback(
                client,
                box_id,
                execution_id,
                &result_tx,
                &format!("WS connect failed: {}", e),
                [0, 0],
            )
            .await;
            return;
        }
    };
    attach_ws_pump(
        client,
        box_id,
        execution_id,
        stream,
        // exec() creates the session it attaches to, so it is always writable;
        // read-only is only reachable through attach().
        Some(stdin_rx),
        stdout_tx,
        stderr_tx,
        result_tx,
    )
    .await;
}

/// Pump stdin/stdout/stderr/control over a WebSocket attach. On transient
/// disconnects (watchdog timeout, close frame, stream error) the pump probes
/// the server's view of the execution; if the exec is still running it
/// reconnects within `WS_RECONNECT_BUDGET` (aligned with the runner's
/// Phase-4-reaper grace period) before falling back to an error result. If
/// the exec finished during the disconnect it reconnects once more to fetch
/// the output the runner buffered, and only then reports.
///
/// stdin is forwarded inline via `tokio::select!` instead of a separate
/// spawned task so the WS sink can be replaced on each reconnect without
/// losing buffered stdin bytes.
#[allow(clippy::too_many_arguments)]
async fn attach_ws_pump(
    client: &ApiClient,
    box_id: &str,
    execution_id: &str,
    initial_stream: WsStream,
    // `None` for a read-only attach: there is no writer, so no channel exists.
    mut stdin_rx: Option<mpsc::UnboundedReceiver<Vec<u8>>>,
    stdout_tx: mpsc::UnboundedSender<String>,
    stderr_tx: mpsc::UnboundedSender<String>,
    result_tx: mpsc::UnboundedSender<BoxliteResult<ExecResult>>,
) {
    use futures::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::Message;

    // One source of truth for read-only, so the query and the stdin gates below
    // cannot drift from whether a channel actually exists.
    let wire_stdin = stdin_rx.is_some();

    // The query rides every reconnect: a replacement socket opened without it
    // would be writable, and the server's refusal only binds the socket it was
    // asked for.
    let path = format!(
        "/boxes/{}/executions/{}/attach{}",
        box_id,
        execution_id,
        if wire_stdin { "" } else { "?stdin=0" }
    );

    // State persisted across reconnects:
    //
    // - `last_error_message` surfaces the most recent server-reported text
    //   error if we end up emitting a fallback ExecResult.
    // - `user_closed_stdin` remembers whether the SDK consumer dropped its
    //   stdin sender. On reconnect we immediately send `stdin_eof` on the
    //   fresh sink so the new server-side attach gets the same signal.
    let mut last_error_message: Option<String> = None;
    let mut user_closed_stdin = false;
    let mut reconnect_budget = WS_RECONNECT_BUDGET;
    // Set when the status probe found a terminal exec and its output-fetch
    // socket was accepted. If that socket then drops before Exit, this result
    // is the authoritative exit code; probing again can only lose it.
    let mut terminal_fetch: Option<ExecResult> = None;
    // Set when a status probe finds the exec finished: the probe's own
    // diagnostic must reach the caller even when the exit frame, not the
    // probe, ends up supplying the exit code.
    let mut pending_error_message: Option<String> = None;
    // Progress across the whole call, for the logs.
    let mut delivered = [0usize; 2];
    let mut disconnect_count: u32 = 0;
    let mut reconnect_attempts: u32 = 0;
    let mut reconnect_successes: u32 = 0;

    let mut current_stream = Some(initial_stream);

    'session: loop {
        let stream = match current_stream.take() {
            Some(s) => s,
            None => unreachable!("stream populated at top of loop"),
        };

        // This connection's record and how it ended. Both live outside the
        // block below because they are read after the connection is gone.
        let mut stats = WsConnStats {
            connected_at: Some(Instant::now()),
            ..Default::default()
        };
        let mut kind = DisconnectKind::FirstFrameTimeout;
        let mut cause = String::new();

        {
            let (mut sink, mut read) = stream.split();

            // Client keepalive for this connection. `interval`'s first tick
            // fires at once, so the client Pings the moment it is connected
            // and the server's Pong is normally the first frame back. A
            // command that prints nothing for minutes is therefore never
            // mistaken for a dead connection; the short first-frame window
            // only fires when nothing at all answers.
            let mut ping_interval = tokio::time::interval(WS_CLIENT_PING_INTERVAL);
            ping_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

            // If the user closed stdin during a previous attach, propagate the
            // EOF to this fresh server-side handler immediately. Best-effort.
            if wire_stdin && user_closed_stdin {
                match bounded_ws_send(
                    &mut sink,
                    tokio::time::Instant::now() + WS_FIRST_FRAME_TIMEOUT,
                    Message::Text(r#"{"type":"stdin_eof"}"#.to_string()),
                )
                .await
                {
                    BoundedWsSend::Sent => {}
                    BoundedWsSend::TimedOut => {
                        kind = DisconnectKind::StdinWriteFailed;
                        cause = "stdin EOF write timed out; closing socket instead of reusing it"
                            .to_string();
                    }
                    BoundedWsSend::Failed => {
                        kind = DisconnectKind::StdinWriteFailed;
                        cause = "stdin EOF write failed (sink closed)".to_string();
                    }
                }
            }

            // When the connection counts as silent: `WS_FIRST_FRAME_TIMEOUT`
            // after connecting, then `WS_WATCHDOG` after every frame. It is
            // an absolute instant, pushed out only by a frame from the
            // server — the keepalive tick below restarts this loop, and a
            // per-iteration timeout would let every tick push the deadline
            // out and the window never close.
            let mut idle_deadline = tokio::time::Instant::now() + WS_FIRST_FRAME_TIMEOUT;

            // Inner pump loop. Reads from WS and forwards stdin from the
            // SDK-side channel. Sets `kind` and `cause` and breaks when the WS
            // becomes unusable; returns immediately from the function on a
            // clean Exit frame.
            loop {
                // A pre-loop write already poisoned this socket. Do not select
                // another branch on it; leave through the same close/drop path.
                if !cause.is_empty() {
                    break;
                }
                tokio::select! {
                    // Forward stdin bytes from the SDK consumer to the WS sink.
                    // Disabled once we've observed stdin EOF — the WS reader is
                    // still running so we keep waiting for the exit frame.
                    stdin_msg = async { stdin_rx.as_mut().expect("guarded by wire_stdin").recv().await },
                        if wire_stdin && !user_closed_stdin => {
                        match stdin_msg {
                            Some(bytes) => {
                                match bounded_ws_send(&mut sink, idle_deadline, Message::Binary(bytes))
                                    .await
                                {
                                    BoundedWsSend::Sent => {}
                                    BoundedWsSend::TimedOut => {
                                        kind = DisconnectKind::StdinWriteFailed;
                                        cause = "stdin write timed out; closing socket instead of reusing it".to_string();
                                        break;
                                    }
                                    BoundedWsSend::Failed => {
                                        kind = DisconnectKind::StdinWriteFailed;
                                        cause = "stdin write failed (sink closed)".to_string();
                                        break;
                                    }
                                }
                            }
                            None => {
                                // SDK consumer dropped the stdin sender.
                                user_closed_stdin = true;
                                match bounded_ws_send(
                                    &mut sink,
                                    idle_deadline,
                                    Message::Text(r#"{"type":"stdin_eof"}"#.to_string()),
                                )
                                .await
                                {
                                    BoundedWsSend::Sent => {}
                                    BoundedWsSend::TimedOut => {
                                        kind = DisconnectKind::StdinWriteFailed;
                                        cause = "stdin EOF write timed out; closing socket instead of reusing it".to_string();
                                        break;
                                    }
                                    BoundedWsSend::Failed => {
                                        kind = DisconnectKind::StdinWriteFailed;
                                        cause = "stdin EOF write failed (sink closed)".to_string();
                                        break;
                                    }
                                }
                                // Continue reading — server still owes us an exit frame.
                            }
                        }
                    }
                    // Client keepalive on a fixed cadence, starting with the
                    // connect itself, so an idle connection keeps bidirectional
                    // traffic flowing and our watchdog is fed by the returned
                    // Pong, even if an intermediary swallows the server's own
                    // pings.
                    _ = ping_interval.tick() => {
                        match bounded_ws_send(&mut sink, idle_deadline, Message::Ping(Vec::new()))
                            .await
                        {
                            BoundedWsSend::Sent => {
                                stats.pings_sent += 1;
                                stats.last_ping_at = Some(Instant::now());
                            }
                            BoundedWsSend::TimedOut => {
                                kind = DisconnectKind::WriteError;
                                cause = "keepalive ping write timed out; closing socket instead of reusing it".to_string();
                                break;
                            }
                            BoundedWsSend::Failed => {
                                kind = DisconnectKind::WriteError;
                                cause = "keepalive ping write failed (sink closed)".to_string();
                                break;
                            }
                        }
                    }
                    next = tokio::time::timeout_at(idle_deadline, read.next()) => {
                        let frame = match next {
                            Err(_) => {
                                // No frame yet on this connection: the
                                // window that closed is the first-frame one.
                                if stats.frames_received > 0 {
                                    kind = DisconnectKind::IdleTimeout;
                                    cause = "no WS traffic for watchdog interval (likely connection idle timeout or proxy cut)".to_string();
                                } else {
                                    kind = DisconnectKind::FirstFrameTimeout;
                                    cause = "first-frame watchdog: no WS frame after connecting (not even a pong to our ping)".to_string();
                                }
                                break;
                            }
                            Ok(None) => {
                                kind = DisconnectKind::Eof;
                                cause = last_error_message.clone().unwrap_or_else(|| {
                                    "WS stream ended before exit frame (likely connection idle timeout or proxy cut)".to_string()
                                });
                                break;
                            }
                            Ok(Some(Err(e))) => {
                                kind = DisconnectKind::ReadError;
                                cause = format!("WS stream read error: {}", e);
                                break;
                            }
                            Ok(Some(Ok(msg))) => msg,
                        };

                        // Server is talking — from now on the steady-state
                        // idle watchdog applies, restarted by each frame.
                        idle_deadline = tokio::time::Instant::now() + WS_WATCHDOG;
                        stats.frames_received += 1;
                        stats.last_frame_at = Some(Instant::now());

                        tracing::trace!(
                            kind = match &frame {
                                Message::Binary(_) => "binary",
                                Message::Text(_) => "text",
                                Message::Close(_) => "close",
                                Message::Ping(_) => "ping",
                                Message::Pong(_) => "pong",
                                Message::Frame(_) => "raw",
                            },
                            len = frame.len(),
                            "WS attach: frame received",
                        );

                        match frame {
                            Message::Binary(bytes) => {
                                if let Some((channel, payload)) = bytes.split_first() {
                                    let text = String::from_utf8_lossy(payload).into_owned();
                                    match *channel {
                                        0x01 => {
                                            tracing::trace!(len = text.len(), "WS attach: stdout frame");
                                            delivered[0] += text.len();
                                            stats.stdout_bytes += text.len();
                                            let _ = stdout_tx.send(text);
                                        }
                                        0x02 => {
                                            tracing::trace!(len = text.len(), "WS attach: stderr frame");
                                            delivered[1] += text.len();
                                            stats.stderr_bytes += text.len();
                                            let _ = stderr_tx.send(text);
                                        }
                                        other => {
                                            tracing::warn!(channel = other, "WS attach: unknown channel prefix");
                                        }
                                    }
                                    stats.first_data_seen = true;
                                }
                            }
                            Message::Text(text) => match parse_control_frame(&text) {
                                ControlFrame::Exit { exit_code } => {
                                    stats.exit_seen = true;
                                    tracing::debug!(exit_code, "WS attach: exit control frame");
                                    let _ = result_tx.send(Ok(ExecResult {
                                        exit_code,
                                        error_message: pending_error_message.take(),
                                    }));
                                    return;
                                }
                                ControlFrame::Error { message } => {
                                    tracing::warn!(message = %message, "WS attach: server-reported error");
                                    stats.server_error = Some(message.clone());
                                    last_error_message = Some(message);
                                }
                                ControlFrame::Unknown => {
                                    tracing::warn!(text = %text, "WS attach: unrecognized text frame");
                                }
                            },
                            Message::Close(close) => {
                                kind = DisconnectKind::ServerClose;
                                cause = last_error_message.clone().unwrap_or_else(|| {
                                    let (code, reason) = match &close {
                                        Some(frame) => (u16::from(frame.code), frame.reason.to_string()),
                                        None => (0, String::new()),
                                    };
                                    format!("WS closed by server (status {code}, reason {reason:?}) before exit frame")
                                });
                                break;
                            }
                            // Pings are auto-replied by tungstenite; pongs/frames just reset the watchdog.
                            Message::Ping(_) => stats.server_pings_received += 1,
                            Message::Pong(_) => {
                                stats.pongs_received += 1;
                                if let Some(sent) = stats.last_ping_at {
                                    stats.last_rtt_ms = Some(sent.elapsed().as_millis());
                                }
                            }
                            Message::Frame(_) => {}
                        }
                    }
                }
            }

            // Close the old connection before probing or reconnecting. The
            // runner allows one attach per exec and only notices a silent
            // client when its own pings go unanswered for 45 seconds; a
            // client that kept the old socket open was therefore refused
            // with 409 on its first reconnect and spent most of its budget
            // waiting for that slot. Our Close frame is a data frame, so a
            // proxy that forwards bytes passes it on, and the runner tears
            // the session down in milliseconds. The bound only keeps a stuck
            // socket from delaying the reconnect.
            let _ = tokio::time::timeout(WS_CLOSE_FRAME_TIMEOUT, sink.close()).await;
            // Leaving this block drops both halves, releasing the socket.
        }

        disconnect_count += 1;
        log_disconnect(
            client,
            box_id,
            execution_id,
            &stats,
            kind,
            &cause,
            disconnect_count,
            reconnect_budget,
        );

        // We disconnected without seeing an Exit frame. Probe the server to
        // distinguish "exec really finished" from "transient WS drop".
        if let Some(result) = terminal_fetch.take() {
            // This was the one socket sent to fetch the terminal result's
            // output, and it dropped before Exit. Do not probe or reopen:
            // the exit code is already authoritative, and the output may be
            // partial.
            let _ = result_tx.send(Ok(ExecResult {
                exit_code: result.exit_code,
                error_message: Some(join_error_messages(
                    result.error_message,
                    format!(
                        "execution finished while the connection was down; remaining output may be incomplete (connection lost while fetching: {cause})"
                    ),
                )),
            }));
            return;
        }

        match probe_execution_status(client, box_id, execution_id).await {
            ProbeResult::Refused(error) => {
                let _ = result_tx.send(Err(error));
                return;
            }
            ProbeResult::Terminal(result) => {
                pending_error_message = result.error_message.clone();
                // The exec finished while the connection was down. The runner
                // keeps a finished exec for five minutes and replays its
                // buffered output to whoever attaches, so one reconnect —
                // now, without backoff — gets the caller the tail of the
                // output and the exit frame instead of a bare exit code.
                match client.connect_ws(&path).await {
                    Ok(new_stream) => {
                        reconnect_attempts += 1;
                        reconnect_successes += 1;
                        tracing::info!(
                            box_id,
                            execution_id,
                            attempt = reconnect_attempts,
                            prior_cause_kind = kind.as_str(),
                            fetched_finished_exec = true,
                            "WS attach reconnected"
                        );
                        current_stream = Some(new_stream);
                        terminal_fetch = Some(result);
                        continue 'session;
                    }
                    Err(error @ BoxliteError::InsufficientBalance(_)) => {
                        let _ = result_tx.send(Err(error));
                        return;
                    }
                    Err(e) => {
                        tracing::warn!(
                            box_id,
                            execution_id,
                            error = %e,
                            probe_exit_code = result.exit_code,
                            stdout_bytes = delivered[0],
                            stderr_bytes = delivered[1],
                            "WS attach: exec finished during the disconnect and its remaining output could not be fetched"
                        );
                        let _ = result_tx.send(Ok(ExecResult {
                            exit_code: result.exit_code,
                            error_message: Some(join_error_messages(
                                result.error_message,
                                format!(
                                    "execution finished while the connection was down; its remaining output was not fetched (reconnect failed: {e})"
                                ),
                            )),
                        }));
                        return;
                    }
                }
            }
            ProbeResult::Gone => {
                // Box/exec is definitively gone — fail fast, no reconnect.
                emit_or_fallback(client, box_id, execution_id, &result_tx, &cause, delivered).await;
                return;
            }
            ProbeResult::StillRunning | ProbeResult::Unavailable => {
                // Try to reconnect within the remaining budget.
            }
        }

        // Reconnect attempt loop with exponential backoff.
        let mut backoff = WS_RECONNECT_BACKOFF_INITIAL;
        let mut attempt = 0u32;
        let reconnect_start = Instant::now();
        loop {
            if reconnect_budget.is_zero() {
                tracing::warn!(
                    box_id,
                    execution_id,
                    cause = %cause,
                    attempts = reconnect_attempts,
                    successes = reconnect_successes,
                    stdout_bytes = delivered[0],
                    stderr_bytes = delivered[1],
                    "WS attach reconnect budget exhausted"
                );
                emit_or_fallback(client, box_id, execution_id, &result_tx, &cause, delivered).await;
                return;
            }

            let sleep_for = backoff.min(reconnect_budget);
            tokio::time::sleep(sleep_for).await;
            reconnect_budget = reconnect_budget.saturating_sub(sleep_for);

            attempt += 1;
            reconnect_attempts += 1;
            match client.connect_ws(&path).await {
                Ok(new_stream) => {
                    reconnect_successes += 1;
                    tracing::info!(
                        box_id,
                        execution_id,
                        attempt,
                        reconnect_after_ms = reconnect_start.elapsed().as_millis() as u64,
                        prior_cause_kind = kind.as_str(),
                        prior_cause = %cause,
                        "WS attach reconnected"
                    );
                    current_stream = Some(new_stream);
                    continue 'session;
                }
                Err(error @ BoxliteError::InsufficientBalance(_)) => {
                    let _ = result_tx.send(Err(error));
                    return;
                }
                Err(e) => {
                    tracing::warn!(
                        box_id,
                        execution_id,
                        attempt,
                        error = %e,
                        prior_cause_kind = kind.as_str(),
                        "WS attach reconnect failed; will retry"
                    );
                    backoff = (backoff * 2).min(WS_RECONNECT_BACKOFF_MAX);
                }
            }
        }
    }
}

/// How the read loop of one WS connection ended without an exit frame. A
/// fixed set, so `cause_kind` in the disconnect log can be counted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DisconnectKind {
    /// No frame at all within `WS_FIRST_FRAME_TIMEOUT` of connecting — not
    /// even the Pong answering the Ping sent on connect.
    FirstFrameTimeout,
    /// No frame within `WS_WATCHDOG` after the connection had been live.
    IdleTimeout,
    /// The server sent a WebSocket Close frame.
    ServerClose,
    /// The stream ended: the peer dropped the socket without a Close frame.
    Eof,
    /// Reading from the stream returned an error.
    ReadError,
    /// Writing our keepalive Ping returned an error.
    WriteError,
    /// Writing stdin bytes returned an error.
    StdinWriteFailed,
}

impl DisconnectKind {
    fn as_str(self) -> &'static str {
        match self {
            DisconnectKind::FirstFrameTimeout => "first_frame_timeout",
            DisconnectKind::IdleTimeout => "idle_timeout",
            DisconnectKind::ServerClose => "server_close",
            DisconnectKind::Eof => "eof",
            DisconnectKind::ReadError => "read_error",
            DisconnectKind::WriteError => "write_error",
            DisconnectKind::StdinWriteFailed => "stdin_write_failed",
        }
    }
}

/// What one WS connection carried. Only byte counts and counters — never
/// output, stdin, headers or the request URL.
#[derive(Default)]
struct WsConnStats {
    connected_at: Option<Instant>,
    last_frame_at: Option<Instant>,
    last_ping_at: Option<Instant>,
    last_rtt_ms: Option<u128>,
    pings_sent: u64,
    pongs_received: u64,
    server_pings_received: u64,
    frames_received: u64,
    stdout_bytes: usize,
    stderr_bytes: usize,
    first_data_seen: bool,
    exit_seen: bool,
    /// The last `error` text frame the server sent on this connection, if
    /// any: it is the server's own explanation and belongs next to the
    /// transport cause.
    server_error: Option<String>,
}

/// One line per disconnect, at WARN: it is the record that tells a client
/// whose network cut it (heartbeats fine, then a read error) from one whose
/// server failed it (pings unanswered, or a Close frame with a status), and
/// it is what the runner's own session-end line is matched against.
#[allow(clippy::too_many_arguments)]
fn log_disconnect(
    client: &ApiClient,
    box_id: &str,
    execution_id: &str,
    stats: &WsConnStats,
    kind: DisconnectKind,
    cause: &str,
    disconnect_index: u32,
    reconnect_budget: std::time::Duration,
) {
    let ms_since = |t: Option<Instant>| t.map(|t| t.elapsed().as_millis() as u64);
    tracing::warn!(
        box_id,
        execution_id,
        sdk_version = crate::VERSION,
        server = %client.server_authority(),
        cause_kind = kind.as_str(),
        cause = %cause,
        server_error = stats.server_error.as_deref().unwrap_or(""),
        connected_for_ms = ms_since(stats.connected_at),
        since_last_frame_ms = ms_since(stats.last_frame_at),
        pings_sent = stats.pings_sent,
        pongs_received = stats.pongs_received,
        server_pings_received = stats.server_pings_received,
        last_ping_rtt_ms = stats.last_rtt_ms.map(|v| v as u64).unwrap_or(0),
        frames_received = stats.frames_received,
        stdout_bytes = stats.stdout_bytes,
        stderr_bytes = stats.stderr_bytes,
        first_data_seen = stats.first_data_seen,
        exit_seen = stats.exit_seen,
        disconnect_index,
        reconnect_budget_ms = reconnect_budget.as_millis() as u64,
        "WS attach: connection lost without an exit frame"
    );
}

/// Join the server's diagnostic for a finished exec with the SDK's own note
/// about what was not delivered, keeping both when both exist.
fn join_error_messages(server: Option<String>, sdk: String) -> String {
    match server {
        Some(server) if !server.is_empty() => format!("{sdk}; server said: {server}"),
        _ => sdk,
    }
}

/// Outcome of probing `/executions/{id}` after a WS disconnect.
enum ProbeResult {
    Refused(BoxliteError),
    /// Server reported a terminal status (`completed`/`killed`/`timed_out`).
    /// The pump should emit this `ExecResult` and stop reconnecting.
    Terminal(ExecResult),
    /// Server reports the exec is still active. Pump should attempt reconnect.
    StillRunning,
    /// Probe failed (timeout, network, etc.). Pump retries reconnect anyway —
    /// the API might be temporarily unavailable but the runner could recover.
    Unavailable,
    /// Server authoritatively says the box/exec does not exist (HTTP 404).
    /// Reconnecting is pointless — there is nothing to reattach to. The
    /// pump must fail fast instead of burning the reconnect budget.
    Gone,
}

/// Probe the server's view of an execution. Mirrors the legacy
/// [`emit_or_fallback`] status query but returns a structured result so the
/// pump can decide whether to reconnect.
async fn probe_execution_status(
    client: &ApiClient,
    box_id: &str,
    execution_id: &str,
) -> ProbeResult {
    let status_path = format!("/boxes/{}/executions/{}", box_id, execution_id);
    let status_probe = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        client.get::<ExecutionStatusResponse>(&status_path),
    );
    match status_probe.await {
        Ok(Ok(info)) => match info.status.as_str() {
            "completed" | "killed" | "timed_out" => ProbeResult::Terminal(ExecResult {
                exit_code: info.exit_code.unwrap_or(-1),
                error_message: info.error_message,
            }),
            _ => ProbeResult::StillRunning,
        },
        // A definitive 404 means the box or exec genuinely does not
        // exist — distinct from a transient probe failure. Don't loop
        // the reconnect budget against something that isn't there.
        Ok(Err(BoxliteError::NotFound(_))) => ProbeResult::Gone,
        Ok(Err(error @ BoxliteError::InsufficientBalance(_))) => ProbeResult::Refused(error),
        _ => ProbeResult::Unavailable,
    }
}

/// Decoded form of a Server→Client text-JSON frame.
enum ControlFrame {
    Exit { exit_code: i32 },
    Error { message: String },
    Unknown,
}

fn parse_control_frame(text: &str) -> ControlFrame {
    let Ok(value) = serde_json::from_str::<serde_json::Value>(text) else {
        return ControlFrame::Unknown;
    };
    match value.get("type").and_then(|v| v.as_str()) {
        Some("exit") => {
            let exit_code = value
                .get("exit_code")
                .and_then(|v| v.as_i64())
                .unwrap_or(-1) as i32;
            ControlFrame::Exit { exit_code }
        }
        Some("error") => {
            let message = value
                .get("message")
                .and_then(|v| v.as_str())
                .unwrap_or("server reported error without message")
                .to_string();
            ControlFrame::Error { message }
        }
        _ => ControlFrame::Unknown,
    }
}

/// Emit a final `ExecResult` when the WS path terminated without an `exit`
/// frame. Tries the `GET /executions/{id}` status endpoint first so callers
/// observe the real exit code on a silent connection drop; falls back to a
/// synthesized error if the status query is unavailable or still running.
/// `delivered` is the stdout/stderr byte count the caller did receive, so
/// the log says how much of the output is missing.
async fn emit_or_fallback(
    client: &ApiClient,
    box_id: &str,
    execution_id: &str,
    result_tx: &mpsc::UnboundedSender<BoxliteResult<ExecResult>>,
    cause: &str,
    delivered: [usize; 2],
) {
    tracing::warn!(
        box_id,
        execution_id,
        cause = %cause,
        stdout_bytes = delivered[0],
        stderr_bytes = delivered[1],
        "WS attach: giving up on the stream — recovering the exit code from the status probe (remaining stdout/stderr not delivered)"
    );
    let status_path = format!("/boxes/{}/executions/{}", box_id, execution_id);
    let status_probe = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        client.get::<ExecutionStatusResponse>(&status_path),
    );
    let status = status_probe.await;
    if let Ok(Err(error @ BoxliteError::InsufficientBalance(_))) = status {
        let _ = result_tx.send(Err(error));
        return;
    }
    if let Ok(Ok(info)) = status {
        tracing::warn!(
            box_id,
            execution_id,
            server_status = %info.status,
            exit_code = ?info.exit_code,
            "WS attach: status probe answered after the stream was given up"
        );
        match info.status.as_str() {
            "completed" | "killed" | "timed_out" => {
                // The exec finished server-side, but we only reach
                // emit_or_fallback when the output stream failed (never
                // connected, or dropped and couldn't reconnect), so stdout/
                // stderr were not delivered to the caller. Surface the cause as
                // an error_message rather than reporting a clean exit: a caller
                // otherwise can't tell "command produced no output" from "we
                // lost the output". The real exit code is still preserved.
                let _ = result_tx.send(Ok(ExecResult {
                    exit_code: info.exit_code.unwrap_or(-1),
                    error_message: Some(cause.to_string()),
                }));
                return;
            }
            _ => {
                // Server says the exec is still running — surface the
                // synthesized cause so the caller sees the disconnect.
            }
        }
    }
    let _ = result_tx.send(Ok(ExecResult {
        exit_code: -1,
        error_message: Some(cause.to_string()),
    }));
}

// ============================================================================
// Metrics Conversion
// ============================================================================

/// Convert REST box metrics response to core BoxMetrics.
fn box_metrics_from_response(resp: &BoxMetricsResponse) -> BoxMetrics {
    let (
        total_create_ms,
        guest_boot_ms,
        fs_setup_ms,
        img_prepare_ms,
        guest_rootfs_ms,
        box_config_ms,
        box_spawn_ms,
        container_init_ms,
    ) = if let Some(ref timing) = resp.boot_timing {
        (
            timing.total_create_ms.map(|v| v as u128),
            timing.guest_boot_ms.map(|v| v as u128),
            timing.filesystem_setup_ms.map(|v| v as u128),
            timing.image_prepare_ms.map(|v| v as u128),
            timing.guest_rootfs_ms.map(|v| v as u128),
            timing.box_config_ms.map(|v| v as u128),
            timing.box_spawn_ms.map(|v| v as u128),
            timing.container_init_ms.map(|v| v as u128),
        )
    } else {
        (None, None, None, None, None, None, None, None)
    };

    BoxMetrics {
        commands_executed_total: resp.commands_executed_total,
        exec_errors_total: resp.exec_errors_total,
        bytes_sent_total: resp.bytes_sent_total,
        bytes_received_total: resp.bytes_received_total,
        total_create_duration_ms: total_create_ms,
        guest_boot_duration_ms: guest_boot_ms,
        cpu_percent: resp.cpu_percent,
        memory_bytes: resp.memory_bytes,
        memory_total_bytes: resp.memory_total_bytes,
        disk_used_bytes: resp.disk_used_bytes,
        disk_total_bytes: resp.disk_total_bytes,
        network_bytes_sent: resp.network_bytes_sent,
        network_bytes_received: resp.network_bytes_received,
        network_tcp_connections: resp.network_tcp_connections,
        network_tcp_errors: resp.network_tcp_errors,
        stage_filesystem_setup_ms: fs_setup_ms,
        stage_image_prepare_ms: img_prepare_ms,
        stage_guest_rootfs_ms: guest_rootfs_ms,
        stage_box_config_ms: box_config_ms,
        stage_box_spawn_ms: box_spawn_ms,
        stage_container_init_ms: container_init_ms,
    }
}

#[cfg(test)]
mod tests {
    //! Tests for the WebSocket attach pump.
    //!
    //! Each test stands up an in-process TCP listener bound to an ephemeral
    //! port. Per-connection routing inspects the first request line so the
    //! same listener handles both the WS upgrade (`/attach`) and the HTTP
    //! status fallback (`GET /executions/{id}`).

    use super::*;
    use crate::rest::client::ApiClient;
    use crate::rest::options::BoxliteRestOptions;
    use crate::telemetry::{Sdk, usage::Usage};
    use futures::{SinkExt, StreamExt};
    use std::pin::Pin;
    use std::sync::Arc;
    use std::time::{Duration, Instant};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream};
    use tokio::sync::Mutex;
    use tokio_tungstenite::tungstenite::Message;
    use tokio_tungstenite::tungstenite::handshake::server::{
        ErrorResponse as HandshakeErrorResponse, Request as HandshakeRequest,
        Response as HandshakeResponse,
    };
    use tokio_tungstenite::tungstenite::http::{HeaderName, HeaderValue};

    #[tokio::test]
    async fn full_checkpoint_export_is_rejected_before_http() {
        use futures::FutureExt;

        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let remote = rest_box_for(listener.local_addr().unwrap().port(), "checkpoint-box");
        let error = remote
            .export_box(ExportOptions::full(), Path::new("unused.boxlite"))
            .now_or_never()
            .expect("full checkpoint rejection must not wait for HTTP")
            .unwrap_err();
        assert!(matches!(error, BoxliteError::Unsupported(message)
            if message == "full memory checkpoint export is not supported over REST export"));
        assert!(listener.accept().now_or_never().is_none());
    }

    /// A tunnel target as SDK callers write it.
    const LOCAL_3000: &str = "127.0.0.1:3000";

    /// Pull the path out of an HTTP request line (`GET /v1/... HTTP/1.1`).
    fn request_path(head: &str) -> Option<String> {
        head.lines()
            .next()?
            .split_whitespace()
            .nth(1)
            .map(str::to_string)
    }

    /// Recorded behavior of the in-process test server.
    #[derive(Default)]
    struct ServerState {
        /// Binary frames the server received from the client (stdin bytes).
        received_stdin: Vec<Vec<u8>>,
        /// Whether `GET /executions/{id}` was hit and what we replied with.
        status_calls: u32,
        /// Request-line paths the client asked for, in order.
        requested_paths: Vec<String>,
        /// Text (control) frames the server received from the client.
        received_text: Vec<String>,
        /// Headers to add to the WS handshake response — how the real
        /// server hands back the main session's execution id.
        ws_response_headers: Vec<(String, String)>,
        /// When set, reject the WS upgrade with this HTTP status instead of
        /// completing it — models the server refusing a reattach (404 reaped,
        /// 409 already-attached).
        reject_upgrade_status: Option<u16>,
        /// `run_multi_server` only: apply `reject_upgrade_status` from this
        /// connection index on (earlier upgrades complete).
        reject_upgrade_from: Option<usize>,
        /// Ordered observations the test server makes: accepts, rejects,
        /// status probes, and what a handler saw on its connection.
        events: Vec<String>,
        /// Pings the handlers saw from the client.
        client_pings: u32,
        /// S3: how long the client waited between the status probe's answer
        /// and its reconnect.
        reconnect_waited_ms: Option<u64>,
    }

    /// Shorthand for the `Arc<Mutex<...>>` shared between server and client.
    type SharedState = Arc<Mutex<ServerState>>;

    #[tokio::test]
    async fn outbound_invalid_updates_fail_before_rest_dispatch() {
        use crate::runtime::options::OutboundNetworkConfig;
        let handle = crate::litebox::NetworkHandle::new(
            Arc::new(rest_box_for(1, "policy-box")),
            &Default::default(),
        );
        for policy in [
            OutboundNetworkConfig {
                allow_net: vec![format!("example.org{}", " ".repeat(65536))],
                ..Default::default()
            },
            OutboundNetworkConfig {
                deny_net: Some(vec!["example.com:0".into()]),
                ..Default::default()
            },
            OutboundNetworkConfig {
                allow_net: vec!["example.com:65536".into()],
                ..Default::default()
            },
        ] {
            assert!(matches!(
                handle.update_outbound(policy).await,
                Err(BoxliteError::InvalidArgument(_))
            ));
        }
    }

    #[tokio::test]
    async fn network_policy_updates_send_directional_puts_and_preserve_errors() {
        use crate::{InboundNetworkConfig, NetworkMode, OutboundNetworkConfig};
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            let mut requests = Vec::new();
            for status in [200, 200, 200, 200, 400] {
                let (mut stream, _) = listener.accept().await.unwrap();
                // Read exactly through the header so no body bytes get discarded.
                let mut header = Vec::new();
                while !header.ends_with(b"\r\n\r\n") {
                    header.push(stream.read_u8().await.unwrap());
                }
                let header = String::from_utf8(header).unwrap();
                assert!(
                    header
                        .lines()
                        .any(|line| line.eq_ignore_ascii_case("content-type: application/json"))
                );
                let length: usize = header
                    .lines()
                    .find_map(|line| {
                        line.to_ascii_lowercase()
                            .strip_prefix("content-length:")
                            .map(|value| value.trim().parse().unwrap())
                    })
                    .unwrap();
                let mut body = vec![0; length];
                stream.read_exact(&mut body).await.unwrap();
                requests.push((
                    header.lines().next().unwrap().to_owned(),
                    serde_json::from_slice::<serde_json::Value>(&body).unwrap(),
                ));
                let response = if status == 200 {
                    "{}"
                } else {
                    r#"{"error":{"message":"old backend","type":"UnsupportedError","code":"unsupported"}}"#
                };
                stream.write_all(format!("HTTP/1.1 {status} Result\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{response}", response.len()).as_bytes()).await.unwrap();
            }
            requests
        });
        let handle = crate::litebox::NetworkHandle::new(
            Arc::new(rest_box_for(port, "policy-box")),
            &Default::default(),
        );
        handle
            .update_inbound(InboundNetworkConfig {
                mode: NetworkMode::Enabled,
                allow_net: vec![],
            })
            .await
            .unwrap();
        handle
            .update_outbound(OutboundNetworkConfig {
                deny_net: None,
                mode: NetworkMode::Enabled,
                allow_net: vec!["example.com".into()],
            })
            .await
            .unwrap();
        for deny_net in [vec!["example.com:443".to_string()], vec![]] {
            handle
                .update_outbound(OutboundNetworkConfig {
                    deny_net: Some(deny_net),
                    ..Default::default()
                })
                .await
                .unwrap();
        }
        let error = handle
            .update_outbound(OutboundNetworkConfig::default())
            .await
            .unwrap_err();
        assert!(matches!(error, BoxliteError::Unsupported(_)));
        let requests = server.await.unwrap();
        assert_eq!(
            requests[0].0,
            "PUT /v1/boxes/policy-box/network/inbound HTTP/1.1"
        );
        assert_eq!(
            requests[0].1,
            serde_json::json!({"mode":"enabled","allow_net":[]})
        );
        assert_eq!(
            requests[1].0,
            "PUT /v1/boxes/policy-box/network/outbound HTTP/1.1"
        );
        assert_eq!(
            requests[1].1,
            serde_json::json!({"mode":"enabled","allow_net":["example.com"]})
        );
        assert_eq!(
            requests[4].1,
            serde_json::json!({"mode":"enabled","allow_net":[]})
        );
        assert_eq!(
            requests[2].1["deny_net"],
            serde_json::json!(["example.com:443"])
        );
        assert_eq!(requests[3].1["deny_net"], serde_json::json!([]));
        for request in &requests[2..=3] {
            assert_eq!(request.0, requests[1].0);
        }
    }

    /// Read the first HTTP request line + headers off a freshly accepted TCP
    /// stream. Returns the raw bytes consumed (so the WS upgrade can resume
    /// from where we left off if needed) and a parsed view of the request.
    async fn read_request_head(stream: &mut TcpStream) -> Vec<u8> {
        let mut buf = Vec::with_capacity(1024);
        let mut tmp = [0u8; 512];
        loop {
            let n = match stream.read(&mut tmp).await {
                Ok(0) => break,
                Ok(n) => n,
                Err(_) => break,
            };
            buf.extend_from_slice(&tmp[..n]);
            if buf.windows(4).any(|w| w == b"\r\n\r\n") {
                break;
            }
            if buf.len() > 16 * 1024 {
                break;
            }
        }
        buf
    }

    /// Build an `ApiClient` pointed at `127.0.0.1:{port}`.
    fn client_for(port: u16) -> ApiClient {
        let opts = BoxliteRestOptions::new(format!("http://127.0.0.1:{}", port));
        ApiClient::new(&opts).expect("ApiClient::new")
    }

    /// A `RestBox` for `box_id`, pointed at the in-process server. The
    /// `BoxInfo` comes out of the production wire decoder rather than a
    /// hand-rolled literal.
    fn rest_box_for(port: u16, box_id: &str) -> RestBox {
        let body = format!(
            r#"{{"box_id":"{box_id}","name":null,"status":"running",
                 "created_at":"2026-07-14T00:00:00Z",
                 "updated_at":"2026-07-14T00:00:00Z",
                 "pid":null,"image":"alpine:latest","cpus":1,"memory_mib":512}}"#
        );
        let resp: BoxResponse = serde_json::from_str(&body).expect("BoxResponse");
        RestBox::new(client_for(port), resp.to_box_info().expect("to_box_info"))
    }

    #[tokio::test]
    async fn exec_wait_preserves_insufficient_balance_on_attach_after_creation() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            assert!(
                String::from_utf8_lossy(&read_request_head(&mut stream).await)
                    .starts_with("POST /v1/boxes/box-1/exec ")
            );
            write_status_response(&mut stream, r#"{"execution_id":"exec-1"}"#).await;
            let (mut stream, _) = listener.accept().await.unwrap();
            assert!(
                String::from_utf8_lossy(&read_request_head(&mut stream).await)
                    .starts_with("GET /v1/boxes/box-1/executions/exec-1/attach ")
            );
            stream.write_all(b"HTTP/1.1 403 Forbidden\r\nX-BoxLite-Error-Code: insufficient_balance\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await.unwrap();
        });
        let sandbox = rest_box_for(port, "box-1");
        let execution = sandbox.exec(BoxCommand::new("true")).await.unwrap();
        for _ in 0..2 {
            let result = tokio::time::timeout(Duration::from_secs(3), execution.wait())
                .await
                .unwrap();
            assert!(
                matches!(result, Err(BoxliteError::InsufficientBalance(message)) if message == "Insufficient balance. Top up your organization to continue.")
            );
        }
        server.await.unwrap();
    }

    #[tokio::test]
    async fn recovered_wait_does_not_invent_an_exit_on_status_failure() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            // The by-id endpoint is the first request: a running status is
            // what hands back the handle.
            let (mut stream, _) = listener.accept().await.unwrap();
            let request = read_request_head(&mut stream).await;
            assert!(
                String::from_utf8_lossy(&request)
                    .starts_with("GET /v1/boxes/box-1/executions/exec-1 ")
            );
            write_status_response(
                &mut stream,
                r#"{"execution_id":"exec-1","status":"running"}"#,
            )
            .await;

            // The poller retries a failing status endpoint five times, then
            // stops without inventing an exit.
            let body = r#"{"error":{"message":"guest unavailable","type":"NetworkError","code":"unavailable"}}"#;
            for _ in 0..5 {
                let (mut stream, _) = listener.accept().await.unwrap();
                let request = read_request_head(&mut stream).await;
                assert!(
                    String::from_utf8_lossy(&request)
                        .starts_with("GET /v1/boxes/box-1/executions/exec-1 ")
                );
                stream.write_all(format!("HTTP/1.1 503 Service Unavailable\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).as_bytes()).await.unwrap();
            }
        });
        let sandbox = rest_box_for(port, "box-1");
        let execution = sandbox.get_execution("exec-1").await.unwrap();
        let outcome = tokio::time::timeout(std::time::Duration::from_secs(5), execution.wait())
            .await
            .expect("status retries must finish inside the deadline");
        server.await.unwrap();
        let error = outcome.expect_err("a failed observation is not a process exit");
        assert!(
            error.to_string().contains("no longer observable"),
            "observation failure should be explicit, got: {error}"
        );
    }

    /// Existence is decided by the by-id endpoint, not by the inventory.
    #[tokio::test]
    async fn recovered_get_execution_uses_the_by_id_endpoint() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let request = read_request_head(&mut stream).await;
            assert!(
                String::from_utf8_lossy(&request)
                    .starts_with("GET /v1/boxes/box-1/executions/exec-1 "),
                "the client must ask for the id, not the inventory"
            );
            write_status_response(
                &mut stream,
                r#"{"execution_id":"exec-1","status":"completed","exit_code":7}"#,
            )
            .await;
        });
        let sandbox = rest_box_for(port, "box-1");

        let execution = sandbox.get_execution("exec-1").await.unwrap();
        let result = execution.wait().await.unwrap();

        server.await.unwrap();
        assert_eq!(result.exit_code, 7);
    }

    /// A definitive by-id 404 is the client's NotFound; there is no list
    /// pre-check to disagree with it.
    #[tokio::test]
    async fn recovered_get_execution_maps_by_id_404_to_not_found() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let request = read_request_head(&mut stream).await;
            assert!(
                String::from_utf8_lossy(&request)
                    .starts_with("GET /v1/boxes/box-1/executions/missing ")
            );
            let body = r#"{"error":{"message":"execution not found","type":"NotFoundError","code":"not_found"}}"#;
            stream.write_all(format!("HTTP/1.1 404 Not Found\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).as_bytes()).await.unwrap();
        });
        let sandbox = rest_box_for(port, "box-1");

        let error = match sandbox.get_execution("missing").await {
            Ok(_) => panic!("a by-id 404 must not produce an execution handle"),
            Err(error) => error,
        };

        server.await.unwrap();
        assert!(
            matches!(error, BoxliteError::NotFound(_)),
            "expected NotFound, got: {error:?}"
        );
    }

    /// Send a minimal HTTP/1.1 200 OK with a JSON body.
    async fn write_status_response(stream: &mut TcpStream, body: &str) {
        let resp = format!(
            "HTTP/1.1 200 OK\r\n\
             Content-Type: application/json\r\n\
             Content-Length: {}\r\n\
             Connection: close\r\n\r\n{}",
            body.len(),
            body
        );
        let _ = stream.write_all(resp.as_bytes()).await;
        let _ = stream.shutdown().await;
    }

    /// Complete the close handshake so unread client pings cannot turn the
    /// server's final frames into a TCP reset.
    async fn close_ws(ws: &mut tokio_tungstenite::WebSocketStream<ChainedStream>) {
        let _ = ws.close(None).await;
        let _ = tokio::time::timeout(Duration::from_secs(1), async {
            while let Some(Ok(frame)) = ws.next().await {
                if matches!(frame, Message::Close(_)) {
                    break;
                }
            }
        })
        .await;
    }

    /// Stream wrapper that replays a buffered prefix before delegating to the
    /// underlying TcpStream. Lets us peek at the HTTP request line for
    /// routing while still letting `accept_async` re-parse it.
    struct ChainedStream {
        head: Vec<u8>,
        head_pos: usize,
        inner: TcpStream,
    }

    impl tokio::io::AsyncRead for ChainedStream {
        fn poll_read(
            mut self: std::pin::Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
            buf: &mut tokio::io::ReadBuf<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            if self.head_pos < self.head.len() {
                let remaining = &self.head[self.head_pos..];
                let take = remaining.len().min(buf.remaining());
                buf.put_slice(&remaining[..take]);
                self.head_pos += take;
                return std::task::Poll::Ready(Ok(()));
            }
            std::pin::Pin::new(&mut self.inner).poll_read(cx, buf)
        }
    }

    impl tokio::io::AsyncWrite for ChainedStream {
        fn poll_write(
            mut self: std::pin::Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
            buf: &[u8],
        ) -> std::task::Poll<Result<usize, std::io::Error>> {
            std::pin::Pin::new(&mut self.inner).poll_write(cx, buf)
        }

        fn poll_flush(
            mut self: std::pin::Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Result<(), std::io::Error>> {
            std::pin::Pin::new(&mut self.inner).poll_flush(cx)
        }

        fn poll_shutdown(
            mut self: std::pin::Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Result<(), std::io::Error>> {
            std::pin::Pin::new(&mut self.inner).poll_shutdown(cx)
        }
    }

    /// Install the WS server: peek the head, route by Upgrade header, run
    /// the per-connection handler. Subsequent connections (after the WS
    /// upgrade is consumed) reply with `status_body` if provided so the
    /// `attach_ws` status fallback path can be exercised end-to-end.
    ///
    /// The handler is spawned rather than awaited, so status probes are
    /// answered while a WS session is still open — as a real server would,
    /// and as the client's disconnect recovery assumes. The loop runs until
    /// the listener is dropped (`server.abort()` from the test) — never
    /// `return`s on its own — so probes that arrive AFTER the WS connection
    /// closes still get answered too.
    // The handshake callback's Err type is tungstenite's `ErrorResponse`
    // (a full http::Response); its size is not ours to shrink.
    #[allow(clippy::result_large_err)]
    async fn run_server<F, Fut>(
        listener: TcpListener,
        state: SharedState,
        status_body: Option<String>,
        ws_handler: F,
    ) where
        F: FnOnce(tokio_tungstenite::WebSocketStream<ChainedStream>, SharedState) -> Fut
            + Send
            + 'static,
        Fut: std::future::Future<Output = ()> + Send + 'static,
    {
        let mut ws_handler = Some(ws_handler);
        loop {
            let (mut stream, _) = match listener.accept().await {
                Ok(p) => p,
                Err(_) => return,
            };
            let head = read_request_head(&mut stream).await;
            let head_str = String::from_utf8_lossy(&head);
            if let Some(path) = request_path(&head_str) {
                state.lock().await.requested_paths.push(path);
            }
            let is_upgrade = head_str.to_ascii_lowercase().contains("upgrade: websocket");
            if is_upgrade {
                if let Some(handler) = ws_handler.take() {
                    let chained = ChainedStream {
                        head,
                        head_pos: 0,
                        inner: stream,
                    };
                    let extra_headers = state.lock().await.ws_response_headers.clone();
                    let reject_status = state.lock().await.reject_upgrade_status;
                    let with_headers = |_req: &HandshakeRequest, mut resp: HandshakeResponse| {
                        if let Some(code) = reject_status {
                            let err: HandshakeErrorResponse =
                                tokio_tungstenite::tungstenite::http::Response::builder()
                                    .status(code)
                                    .body(Some(format!("upgrade rejected with {code}")))
                                    .expect("error response");
                            return Err(err);
                        }
                        for (name, value) in extra_headers {
                            resp.headers_mut().insert(
                                HeaderName::from_bytes(name.as_bytes()).expect("header name"),
                                HeaderValue::from_str(&value).expect("header value"),
                            );
                        }
                        Ok(resp)
                    };
                    match tokio_tungstenite::accept_hdr_async(chained, with_headers).await {
                        Ok(ws) => {
                            tokio::spawn(handler(ws, state.clone()));
                        }
                        Err(_) => continue,
                    }
                }
                // Already handled the upgrade once; subsequent ones close.
            } else if let Some(ref body) = status_body {
                let mut s = state.lock().await;
                s.status_calls += 1;
                drop(s);
                write_status_response(&mut stream, body).await;
            } else {
                let _ = stream.shutdown().await;
            }
        }
    }

    #[tokio::test]
    async fn info_fetches_current_remote_metadata() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let state: SharedState = Arc::new(Mutex::new(ServerState::default()));
        let state_clone = state.clone();
        let body = r#"{"box_id":"box1","name":null,"status":"stopped",
                       "created_at":"2026-07-14T00:00:00Z",
                       "updated_at":"2026-07-15T00:00:00Z",
                       "pid":null,"image":"alpine:latest","cpus":1,"memory_mib":512}"#
            .to_string();
        let server = tokio::spawn(async move {
            run_server(listener, state_clone, Some(body), |_ws, _state| async {}).await;
        });
        let rest_box = rest_box_for(port, "box1");

        let info = rest_box.info().await.expect("fetch box info");

        assert_eq!(info.status, crate::BoxStatus::Stopped);
        assert_eq!(
            state.lock().await.requested_paths,
            vec!["/v1/boxes/box1".to_string()]
        );
        server.abort();
    }

    /// A download whose connection dies mid-body is a transport fault, not a
    /// client bug — `copy_out` must classify it as such so a caller can retry
    /// instead of filing one.
    #[tokio::test]
    async fn copy_out_reports_a_truncated_download_as_network() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut head = Vec::new();
            while !head.ends_with(b"\r\n\r\n") {
                head.push(socket.read_u8().await.unwrap());
            }
            // Promise 4 KiB of tar, deliver two bytes, then hang up.
            socket
                .write_all(
                    b"HTTP/1.1 200 OK\r\n\
                      Content-Type: application/x-tar\r\n\
                      Content-Length: 4096\r\n\
                      Connection: close\r\n\r\nhi",
                )
                .await
                .unwrap();
        });

        let rest_box = rest_box_for(port, "box1");
        let host_dst = std::env::temp_dir().join("boxlite-copy-out-truncated");

        let error = rest_box
            .copy_out("/tmp/archive", &host_dst, CopyOptions::default())
            .await
            .expect_err("a truncated download must fail");

        assert!(
            matches!(&error, BoxliteError::Network(_)),
            "a severed download must classify as transport, got {error:?}"
        );
        server.await.unwrap();
    }

    /// A single-file source whose destination is an existing directory lands
    /// *inside* it (Unix cp semantics), not at the directory path.
    #[tokio::test]
    async fn copy_out_places_single_file_inside_existing_directory() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();

        // A single-file tar: one regular entry "file.txt".
        let mut tar_bytes = Vec::new();
        {
            let mut builder = tar::Builder::new(&mut tar_bytes);
            let content = b"inside-dir\n";
            let mut header = tar::Header::new_gnu();
            header.set_size(content.len() as u64);
            header.set_mode(0o644);
            header.set_cksum();
            builder
                .append_data(&mut header, "file.txt", &content[..])
                .unwrap();
            builder.finish().unwrap();
        }

        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut head = Vec::new();
            while !head.ends_with(b"\r\n\r\n") {
                head.push(socket.read_u8().await.unwrap());
            }
            socket
                .write_all(
                    format!(
                        "HTTP/1.1 200 OK\r\n\
                         Content-Type: application/x-tar\r\n\
                         Content-Length: {}\r\n\
                         Connection: close\r\n\r\n",
                        tar_bytes.len()
                    )
                    .as_bytes(),
                )
                .await
                .unwrap();
            socket.write_all(&tar_bytes).await.unwrap();
        });

        let rest_box = rest_box_for(port, "box1");
        let dir = tempfile::tempdir().unwrap();

        rest_box
            .copy_out("/tmp/file.txt", dir.path(), CopyOptions::default())
            .await
            .expect("copy_out into existing directory");

        let landed = dir.path().join("file.txt");
        assert_eq!(
            std::fs::read_to_string(&landed).unwrap(),
            "inside-dir\n",
            "single file must land inside the destination directory"
        );
        server.await.unwrap();
    }

    /// POL-593 on a hosted box: a directory copied out to a missing
    /// destination becomes it, as `docker cp` lands it, rather than nesting
    /// under its own name. The response carries no shape header: the
    /// archive's first entry decides.
    #[tokio::test]
    async fn copy_out_lands_a_directory_as_a_missing_destination() {
        let tmp = tempfile::tempdir().unwrap();
        let tree = tmp.path().join("tree");
        std::fs::create_dir(&tree).unwrap();
        std::fs::write(tree.join("a.txt"), "a").unwrap();
        // The archive a guest sends for `/root/tree`.
        let pack = boxlite_shared::tar::PackContext {
            follow_symlinks: false,
            include_parent: true,
        };
        let tar = boxlite_shared::tar::pack_stream(tree, pack).await.unwrap();
        let tar_bytes: Vec<u8> = tar.map(Result::unwrap).concat().await;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut head = Vec::new();
            while !head.ends_with(b"\r\n\r\n") {
                head.push(socket.read_u8().await.unwrap());
            }
            let response = format!(
                "HTTP/1.1 200 OK\r\n\
                 Content-Type: application/x-tar\r\n\
                 Content-Length: {}\r\n\
                 Connection: close\r\n\r\n",
                tar_bytes.len()
            );
            socket.write_all(response.as_bytes()).await.unwrap();
            socket.write_all(&tar_bytes).await.unwrap();
        });

        let dest = tmp.path().join("out");
        rest_box_for(port, "box1")
            .copy_out("/root/tree", &dest, CopyOptions::default())
            .await
            .expect("copy_out to a missing destination");

        assert_eq!(std::fs::read_to_string(dest.join("a.txt")).unwrap(), "a");
        assert!(!dest.join("tree").exists(), "the directory must not nest");
        server.await.unwrap();
    }

    /// A copy-out of `SRC/.` — docker's spelling for "the contents, not the
    /// directory" — has to reach the server *as* `SRC/.`: the server's portal
    /// reads the trailing dot off the raw path, so a client that normalized it
    /// away would turn every contents-only copy into a nested one.
    #[tokio::test]
    async fn a_contents_only_source_reaches_the_wire_with_its_trailing_dot() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut head = Vec::new();
            while !head.ends_with(b"\r\n\r\n") {
                head.push(socket.read_u8().await.unwrap());
            }
            socket
                .write_all(
                    b"HTTP/1.1 404 Not Found\r\n\
                      Content-Type: application/json\r\n\
                      Content-Length: 2\r\n\
                      Connection: close\r\n\r\n{}",
                )
                .await
                .unwrap();
            String::from_utf8_lossy(&head)
                .lines()
                .next()
                .unwrap_or_default()
                .to_string()
        });

        let dir = tempfile::tempdir().unwrap();
        let _ = rest_box_for(port, "box1")
            .copy_out("/src/.", dir.path(), CopyOptions::default())
            .await;

        let request_line = server.await.unwrap();
        assert!(
            request_line.starts_with("GET ")
                && request_line.contains("/boxes/box1/files?path=%2Fsrc%2F. "),
            "the trailing dot must survive url-encoding: {request_line}"
        );
    }

    /// A destination with a trailing slash names a directory even when it
    /// does not exist yet: a single-file source must land *inside* it, not
    /// fail to unpack at the directory-designated path.
    #[tokio::test]
    async fn copy_out_trailing_slash_forces_directory_mode() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();

        // A single-file tar: one regular entry "file.txt".
        let mut tar_bytes = Vec::new();
        {
            let mut builder = tar::Builder::new(&mut tar_bytes);
            let content = b"trailing-slash\n";
            let mut header = tar::Header::new_gnu();
            header.set_size(content.len() as u64);
            header.set_mode(0o644);
            header.set_cksum();
            builder
                .append_data(&mut header, "file.txt", &content[..])
                .unwrap();
            builder.finish().unwrap();
        }

        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut head = Vec::new();
            while !head.ends_with(b"\r\n\r\n") {
                head.push(socket.read_u8().await.unwrap());
            }
            socket
                .write_all(
                    format!(
                        "HTTP/1.1 200 OK\r\n\
                         Content-Type: application/x-tar\r\n\
                         Content-Length: {}\r\n\
                         Connection: close\r\n\r\n",
                        tar_bytes.len()
                    )
                    .as_bytes(),
                )
                .await
                .unwrap();
            socket.write_all(&tar_bytes).await.unwrap();
        });

        let rest_box = rest_box_for(port, "box1");
        let dir = tempfile::tempdir().unwrap();

        // The trailing slash makes this a directory even though it does not
        // exist yet (mkdir_parents creates it).
        let dest_with_slash =
            std::path::PathBuf::from(format!("{}/", dir.path().join("newdir").display()));
        rest_box
            .copy_out("/tmp/file.txt", &dest_with_slash, CopyOptions::default())
            .await
            .expect("copy_out with trailing-slash destination");

        let landed = dir.path().join("newdir").join("file.txt");
        assert_eq!(
            std::fs::read_to_string(&landed).unwrap(),
            "trailing-slash\n",
            "single file must land inside the trailing-slash directory"
        );
        server.await.unwrap();
    }

    #[tokio::test]
    async fn info_rejects_a_mismatched_remote_box_id() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let state: SharedState = Arc::new(Mutex::new(ServerState::default()));
        let state_clone = state.clone();
        let body = r#"{"box_id":"box2","name":null,"status":"stopped",
                       "created_at":"2026-07-14T00:00:00Z",
                       "updated_at":"2026-07-15T00:00:00Z",
                       "pid":null,"image":"alpine:latest","cpus":1,"memory_mib":512}"#
            .to_string();
        let server = tokio::spawn(async move {
            run_server(listener, state_clone, Some(body), |_ws, _state| async {}).await;
        });
        let rest_box = rest_box_for(port, "box1");

        let error = rest_box.info().await.expect_err("reject mismatched box id");

        assert!(
            error
                .to_string()
                .contains("box2 does not match handle box1")
        );
        assert_eq!(rest_box.id().as_str(), "box1");
        assert_eq!(rest_box.box_id_str(), "box1");
        assert_eq!(
            state.lock().await.requested_paths,
            vec!["/v1/boxes/box1".to_string()]
        );
        server.abort();
    }

    // ─── ws_clean_exit_emits_result ───────────────────────────────────────
    //
    // Server sends one stdout binary frame, one exit text frame, then
    // closes. Client must observe `ExecResult { exit_code: 7 }`, the
    // stdout payload, and stdin bytes must round-trip back as binary.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn ws_clean_exit_emits_result() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let state: SharedState = Arc::new(Mutex::new(ServerState::default()));
        let state_clone = state.clone();
        let server = tokio::spawn(async move {
            run_server(listener, state_clone, None, |mut ws, state| async move {
                // Drain at least one stdin frame BEFORE sending exit so the
                // assertion below has something to observe — without this
                // ordering the client may abort its stdin pump before the
                // bytes traverse the WS.
                if let Some(Ok(Message::Binary(b))) = ws.next().await {
                    let mut s = state.lock().await;
                    s.received_stdin.push(b);
                }
                ws.send(Message::Binary(vec![0x01, b'h', b'i']))
                    .await
                    .unwrap();
                ws.send(Message::Text(r#"{"type":"exit","exit_code":7}"#.into()))
                    .await
                    .unwrap();
                close_ws(&mut ws).await;
            })
            .await;
        });

        let client = client_for(port);
        let (stdout_tx, mut stdout_rx) = mpsc::unbounded_channel::<String>();
        let (stderr_tx, _stderr_rx) = mpsc::unbounded_channel::<String>();
        let (stdin_tx, stdin_rx) = mpsc::unbounded_channel::<Vec<u8>>();
        let (result_tx, mut result_rx) = mpsc::unbounded_channel::<BoxliteResult<ExecResult>>();

        // Push stdin before the pump runs; it'll be drained as soon as
        // the WS connection is up.
        stdin_tx.send(b"hello".to_vec()).unwrap();

        let attach = tokio::spawn(async move {
            attach_ws(
                &client, "box1", "exec1", stdin_rx, stdout_tx, stderr_tx, result_tx,
            )
            .await;
        });

        let res = tokio::time::timeout(Duration::from_secs(3), result_rx.recv())
            .await
            .expect("result channel timed out")
            .expect("result channel closed without value")
            .expect("execution result");
        assert_eq!(res.exit_code, 7, "unexpected attach result: {res:?}");
        assert!(res.error_message.is_none());

        let out = tokio::time::timeout(Duration::from_secs(1), stdout_rx.recv())
            .await
            .expect("stdout timed out")
            .expect("stdout channel closed");
        assert_eq!(out, "hi");

        attach.await.unwrap();
        let s = state.lock().await;
        assert!(
            s.received_stdin.iter().any(|b| b == b"hello"),
            "server never observed stdin payload; got {:?}",
            s.received_stdin
        );
        drop(s);
        server.abort();
    }

    // ─── ws_close_without_exit_falls_back_to_status ──────────────────────
    //
    // Server sends one stdout frame, then closes WITHOUT an exit frame.
    // The client must hit `GET /executions/{id}` and surface the real exit
    // code (42) from that response — never a generic "stream closed" error.
    // Since the exec finished during the disconnect, the client first makes
    // one reconnect to fetch the buffered output; this server takes a
    // single upgrade, so that attempt fails and the result must say so
    // while still carrying the probed exit code.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn ws_close_without_exit_falls_back_to_status() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let state: SharedState = Arc::new(Mutex::new(ServerState::default()));
        let status_body =
            r#"{"execution_id":"exec1","status":"completed","exit_code":42}"#.to_string();
        let state_clone = state.clone();
        let server = tokio::spawn(async move {
            run_server(
                listener,
                state_clone,
                Some(status_body),
                |mut ws, _state| async move {
                    ws.send(Message::Binary(vec![0x01, b'x'])).await.unwrap();
                    close_ws(&mut ws).await;
                },
            )
            .await;
        });

        let client = client_for(port);
        let (stdout_tx, _stdout_rx) = mpsc::unbounded_channel::<String>();
        let (stderr_tx, _stderr_rx) = mpsc::unbounded_channel::<String>();
        let (_stdin_tx, stdin_rx) = mpsc::unbounded_channel::<Vec<u8>>();
        let (result_tx, mut result_rx) = mpsc::unbounded_channel::<BoxliteResult<ExecResult>>();

        let attach = tokio::spawn(async move {
            attach_ws(
                &client, "box1", "exec1", stdin_rx, stdout_tx, stderr_tx, result_tx,
            )
            .await;
        });

        let res = tokio::time::timeout(Duration::from_secs(3), result_rx.recv())
            .await
            .expect("result channel timed out")
            .expect("result channel closed without value")
            .expect("execution result");
        assert_eq!(
            res.exit_code, 42,
            "expected status fallback to surface real exit code"
        );
        let msg = res
            .error_message
            .expect("the output after the close was not fetched; the caller must be told");
        assert!(
            msg.contains("output was not fetched"),
            "unexpected diagnostic: {msg:?}"
        );

        attach.await.unwrap();
        let s = state.lock().await;
        assert!(
            s.status_calls >= 1,
            "status fallback endpoint was never called"
        );
        let attaches = s
            .requested_paths
            .iter()
            .filter(|p| p.contains("/attach"))
            .count();
        assert_eq!(
            attaches, 2,
            "one reconnect to fetch the output of the finished exec"
        );
        drop(s);
        server.abort();
    }

    // ─── ws_watchdog_fires_when_idle ─────────────────────────────────────
    //
    // Server accepts the upgrade and then goes silent. The cfg(test)
    // override keeps WS_WATCHDOG short (~300 ms) so this test finishes
    // promptly. The emitted ExecResult must name the watchdog as cause —
    // otherwise we've regressed the silent-stall protection.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn ws_watchdog_fires_when_idle() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let state: SharedState = Arc::new(Mutex::new(ServerState::default()));
        let state_clone = state.clone();
        let server = tokio::spawn(async move {
            run_server(listener, state_clone, None, |ws, _state| async move {
                // Hold the connection open without sending anything.
                // Wait long enough for the client watchdog to fire and
                // close the WS from its side.
                let _kept_alive = ws;
                tokio::time::sleep(Duration::from_secs(2)).await;
            })
            .await;
        });

        let client = client_for(port);
        let (stdout_tx, _stdout_rx) = mpsc::unbounded_channel::<String>();
        let (stderr_tx, _stderr_rx) = mpsc::unbounded_channel::<String>();
        let (_stdin_tx, stdin_rx) = mpsc::unbounded_channel::<Vec<u8>>();
        let (result_tx, mut result_rx) = mpsc::unbounded_channel::<BoxliteResult<ExecResult>>();

        let attach = tokio::spawn(async move {
            attach_ws(
                &client, "box1", "exec1", stdin_rx, stdout_tx, stderr_tx, result_tx,
            )
            .await;
        });

        let res = tokio::time::timeout(Duration::from_secs(3), result_rx.recv())
            .await
            .expect("watchdog never fired")
            .expect("result channel closed without value")
            .expect("execution result");
        assert_eq!(res.exit_code, -1);
        let msg = res.error_message.expect("expected diagnostic message");
        assert!(msg.contains("watchdog"), "unexpected diagnostic: {:?}", msg);

        attach.await.unwrap();
        server.abort();
    }

    // ─── attach_streams_main_session_over_container_route ─────────────────
    //
    // `boxlite run IMAGE COMMAND` against a REST runtime attaches to the
    // box's MAIN session — COMMAND *is* the container init now (docker
    // semantics), so `run` calls RestBox::attach(), not exec(). Before
    // this existed the REST backend inherited the trait's `Unsupported`
    // default and `run` failed outright against `--url` / a stored profile.
    //
    // The attach must address the container route (exec-attach cannot
    // reach init: the client has no id for it), adopt the execution id the
    // server hands back on the upgrade, and stream init's output and exit code.
    /// A read-only attach must survive a dropped socket still read-only.
    ///
    /// Its stdin sender is dropped by construction, which the pump used to read
    /// as the consumer closing stdin — so it announced `stdin_eof`, and the
    /// reconnect rebuilt the URL without the query, giving that EOF a writable
    /// socket to land on.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn read_only_attach_stays_read_only_across_a_reconnect() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let state: SharedState = Arc::new(Mutex::new(ServerState::default()));
        state.lock().await.ws_response_headers = vec![(
            "x-boxlite-execution-id".to_string(),
            "container-1".to_string(),
        )];

        let state_clone = state.clone();
        let server = tokio::spawn(async move {
            run_server(listener, state_clone, None, |mut ws, state| async move {
                // Record whatever the pump volunteers, then drop the socket so
                // it has to reconnect.
                let _ = tokio::time::timeout(Duration::from_millis(300), async {
                    while let Some(Ok(msg)) = ws.next().await {
                        if let Message::Text(text) = msg {
                            state.lock().await.received_text.push(text.to_string());
                        }
                    }
                })
                .await;
                close_ws(&mut ws).await;
            })
            .await;
        });

        let rest_box = rest_box_for(port, "box1");
        let _execution = tokio::time::timeout(
            Duration::from_secs(3),
            rest_box.attach(AttachOptions::main().read_only()),
        )
        .await
        .expect("attach timed out")
        .expect("a read-only attach must connect");

        let deadline = std::time::Instant::now() + Duration::from_secs(8);
        loop {
            let seen = state
                .lock()
                .await
                .requested_paths
                .iter()
                .filter(|p| p.contains("/attach"))
                .count();
            if seen >= 2 || std::time::Instant::now() > deadline {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }

        let seen = state.lock().await;
        let attaches: Vec<&String> = seen
            .requested_paths
            .iter()
            .filter(|p| p.contains("/attach"))
            .collect();
        assert!(
            attaches.len() >= 2,
            "the pump must reconnect after the drop; saw {attaches:?}"
        );
        for path in &attaches {
            assert!(
                path.contains("stdin=0"),
                "every attach of a read-only session must carry the query, got {path:?}"
            );
        }
        assert!(
            seen.received_text.is_empty(),
            "a read-only attach has no stdin to close and must never announce one, got {:?}",
            seen.received_text
        );

        server.abort();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn attach_streams_main_session_over_container_route() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let state: SharedState = Arc::new(Mutex::new(ServerState::default()));
        state.lock().await.ws_response_headers = vec![(
            "x-boxlite-execution-id".to_string(),
            "container-1".to_string(),
        )];

        let state_clone = state.clone();
        let server = tokio::spawn(async move {
            run_server(listener, state_clone, None, |mut ws, _state| async move {
                ws.send(Message::Binary(vec![0x01, b'h', b'i']))
                    .await
                    .unwrap();
                ws.send(Message::Text(r#"{"type":"exit","exit_code":7}"#.into()))
                    .await
                    .unwrap();
                close_ws(&mut ws).await;
            })
            .await;
        });

        let rest_box = rest_box_for(port, "box1");
        let mut execution = tokio::time::timeout(
            Duration::from_secs(3),
            rest_box.attach(AttachOptions::main()),
        )
        .await
        .expect("attach timed out")
        .expect("the REST backend must support attaching to the main command session");

        assert_eq!(
            execution.id(),
            "container-1",
            "the main session must adopt the execution id the server assigned on the upgrade",
        );

        let mut stdout = execution.stdout().expect("stdout stream");
        let line = tokio::time::timeout(Duration::from_secs(3), stdout.next())
            .await
            .expect("stdout timed out")
            .expect("stdout closed without data");
        assert_eq!(line, "hi", "init's output must reach the caller");

        let result = tokio::time::timeout(Duration::from_secs(3), execution.wait())
            .await
            .expect("wait timed out")
            .expect("wait");
        assert_eq!(
            result.exit_code, 7,
            "init's exit code must propagate (it becomes `run`'s exit code)",
        );

        let recorded = state.lock().await;
        assert_eq!(
            recorded.requested_paths,
            vec!["/v1/boxes/box1/attach".to_string()],
            "attach must address the container-attach route",
        );
        drop(recorded);
        server.abort();
    }

    // ─── attach_some_id_reattaches_over_the_exec_route ────────────────────
    //
    // `attach(Some(id))` folds in what used to be `attach_exec`: reattaching to
    // an already-running exec after a transport drop. It must address the
    // *exec*-attach route (not the container route), keep the id the caller
    // named — there is no upgrade header to adopt, because the caller owns the
    // id — and stream the session's output.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn attach_some_id_reattaches_over_the_exec_route() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let state: SharedState = Arc::new(Mutex::new(ServerState::default()));

        let state_clone = state.clone();
        let server = tokio::spawn(async move {
            run_server(listener, state_clone, None, |mut ws, _state| async move {
                ws.send(Message::Binary(vec![0x01, b'o', b'k']))
                    .await
                    .unwrap();
                ws.send(Message::Text(r#"{"type":"exit","exit_code":0}"#.into()))
                    .await
                    .unwrap();
                close_ws(&mut ws).await;
            })
            .await;
        });

        let rest_box = rest_box_for(port, "box1");
        let mut execution = tokio::time::timeout(
            Duration::from_secs(3),
            rest_box.attach(AttachOptions::execution("exec-9")),
        )
        .await
        .expect("attach timed out")
        .expect("the REST backend must support reattaching to an exec by id");

        assert_eq!(
            execution.id(),
            "exec-9",
            "a reattach keeps the exec id the caller named, not one from a header",
        );

        let mut stdout = execution.stdout().expect("stdout stream");
        let line = tokio::time::timeout(Duration::from_secs(3), stdout.next())
            .await
            .expect("stdout timed out")
            .expect("stdout closed without data");
        assert_eq!(
            line, "ok",
            "the reattached session's output must reach the caller",
        );

        let recorded = state.lock().await;
        assert_eq!(
            recorded.requested_paths,
            vec!["/v1/boxes/box1/executions/exec-9/attach".to_string()],
            "reattach must address the exec-attach route, not the container route",
        );
        drop(recorded);
        server.abort();
    }

    // ─── attach_none_without_session_header_is_unsupported ────────────────
    //
    // The main session's id is not nameable by the client — the server hands it
    // back on the upgrade header. A server that upgrades without it (one that
    // predates container-attach) must surface as `Unsupported`, not a silent
    // `Execution` wired to an empty id.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn attach_none_without_session_header_is_unsupported() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        // `ws_response_headers` left empty: the server upgrades but names no id.
        let state: SharedState = Arc::new(Mutex::new(ServerState::default()));

        let state_clone = state.clone();
        let server = tokio::spawn(async move {
            run_server(listener, state_clone, None, |ws, _state| async move {
                // Keep the socket open long enough for the client to inspect the
                // handshake response; it rejects on the missing header, not a frame.
                let _hold = ws;
                tokio::time::sleep(Duration::from_millis(200)).await;
            })
            .await;
        });

        let rest_box = rest_box_for(port, "box1");
        let err = match tokio::time::timeout(
            Duration::from_secs(3),
            rest_box.attach(AttachOptions::main()),
        )
        .await
        {
            Ok(Ok(_)) => {
                panic!("attach(None) must fail when the server names no main session id")
            }
            Ok(Err(e)) => e,
            Err(_) => panic!("attach timed out"),
        };
        assert!(
            matches!(err, BoxliteError::Unsupported(_)),
            "a missing session-id header must surface as Unsupported, got: {err:?}",
        );
        server.abort();
    }

    // ─── attach_some_id_maps_reaped_and_conflict_to_typed_errors ──────────
    //
    // Reattaching to an exec the server has reaped (404) must surface as
    // `SessionReaped`, and one another client already holds (409) as
    // `AlreadyExists` — the two outcomes the SDK's reconnect logic branches on.
    // The rejection rides the WS *upgrade*, so it lands at the caller's await,
    // not in a later `wait()`.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn attach_some_id_maps_reaped_and_conflict_to_typed_errors() {
        for (status, expect_reaped) in [(404u16, true), (409u16, false)] {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            let state: SharedState = Arc::new(Mutex::new(ServerState::default()));
            state.lock().await.reject_upgrade_status = Some(status);

            let state_clone = state.clone();
            let server = tokio::spawn(async move {
                run_server(listener, state_clone, None, |ws, _state| async move {
                    let _ = ws; // never reached: the upgrade itself is rejected
                })
                .await;
            });

            let rest_box = rest_box_for(port, "box1");
            let err = match tokio::time::timeout(
                Duration::from_secs(3),
                rest_box.attach(AttachOptions::execution("exec-x")),
            )
            .await
            {
                Ok(Ok(_)) => {
                    panic!("a rejected upgrade ({status}) must not yield an Execution")
                }
                Ok(Err(e)) => e,
                Err(_) => panic!("attach timed out"),
            };

            if expect_reaped {
                assert!(
                    matches!(err, BoxliteError::SessionReaped(_)),
                    "a 404 reattach must map to SessionReaped, got: {err:?}",
                );
            } else {
                assert!(
                    matches!(err, BoxliteError::AlreadyExists(_)),
                    "a 409 reattach must map to AlreadyExists, got: {err:?}",
                );
            }
            server.abort();
        }
    }

    // ─── ws_client_keepalive_pings_idle_session ──────────────────────────
    //
    // Regression for the idle-disconnect bug (POL-120). The client must send
    // its OWN periodic WS Ping so an idle interactive exec keeps
    // bidirectional traffic — otherwise an intermediary that silently drops
    // the server's keepalive pings lets the client `WS_WATCHDOG` trip on a
    // perfectly healthy connection.
    //
    // The server sends one stdout frame, then stays quiet and waits for the
    // client's Ping (tungstenite surfaces it here while auto-replying the
    // Pong), signalling a oneshot when it arrives. Without the client
    // keepalive that Ping never comes, the oneshot never fires, and the
    // assertion pinpoints the missing keepalive.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn ws_client_keepalive_pings_idle_session() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let state: SharedState = Arc::new(Mutex::new(ServerState::default()));

        // Fires when the server observes the client's first keepalive Ping.
        let (ping_tx, ping_rx) = tokio::sync::oneshot::channel::<()>();

        let server = tokio::spawn(async move {
            run_server(listener, state, None, move |mut ws, _state| async move {
                let mut ping_tx = Some(ping_tx);
                // One stdout frame, as an interactive session produces
                // before going idle.
                ws.send(Message::Binary(vec![0x01, b'o', b'k']))
                    .await
                    .unwrap();
                // Stay quiet and wait for the client's keepalive Ping.
                while let Some(Ok(frame)) = ws.next().await {
                    if let Message::Ping(_) = frame {
                        if let Some(tx) = ping_tx.take() {
                            let _ = tx.send(());
                        }
                        let _ = ws
                            .send(Message::Text(r#"{"type":"exit","exit_code":0}"#.into()))
                            .await;
                        close_ws(&mut ws).await;
                        return;
                    }
                }
            })
            .await;
        });

        let client = client_for(port);
        let (stdout_tx, _stdout_rx) = mpsc::unbounded_channel::<String>();
        let (stderr_tx, _stderr_rx) = mpsc::unbounded_channel::<String>();
        let (_stdin_tx, stdin_rx) = mpsc::unbounded_channel::<Vec<u8>>();
        let (result_tx, _result_rx) = mpsc::unbounded_channel::<BoxliteResult<ExecResult>>();

        let attach = tokio::spawn(async move {
            attach_ws(
                &client, "box1", "exec1", stdin_rx, stdout_tx, stderr_tx, result_tx,
            )
            .await;
        });

        // The established session is idle, so only a client-initiated Ping can
        // keep it alive end-to-end. 3s is well above the test ping interval
        // (100ms) and watchdog (300ms): a healthy client pings comfortably
        // inside it, while a client that never pings leaves the oneshot unfired.
        let pinged = tokio::time::timeout(Duration::from_secs(3), ping_rx).await;
        assert!(
            matches!(pinged, Ok(Ok(()))),
            "client sent no keepalive WS ping on the idle session (waited 3s, got {:?})",
            pinged,
        );

        attach.abort();
        server.abort();
    }

    // ─── reconnect behaviour after a silent start (BUI-2129) ─────────────
    //
    // Three timings used to collide: the client gave a connection 10 s to
    // show a first frame, the runner's first ping came at 15 s, and the
    // client only pinged itself after a first frame. Any command that printed
    // nothing for 10 s was therefore declared dead on a healthy connection,
    // and because the old socket was never closed before reconnecting, the
    // runner's single attach slot was still held — the first reconnect got a
    // 409 and the output arrived a minute late, or not at all.

    /// A server that answers every upgrade (one handler per connection,
    /// indexed from 0) and every status probe with `status_body`. Records
    /// `accept N` and `reject N` events in order; a handler records what it
    /// observes itself. Used where one connection is not enough.
    type MultiWsHandler = Arc<
        dyn Fn(
                usize,
                tokio_tungstenite::WebSocketStream<ChainedStream>,
                SharedState,
            ) -> Pin<Box<dyn std::future::Future<Output = ()> + Send>>
            + Send
            + Sync,
    >;

    /// Wrap a per-connection handler for `run_multi_server`.
    fn ws_handler<F>(f: F) -> MultiWsHandler
    where
        F: Fn(
                usize,
                tokio_tungstenite::WebSocketStream<ChainedStream>,
                SharedState,
            ) -> Pin<Box<dyn std::future::Future<Output = ()> + Send>>
            + Send
            + Sync
            + 'static,
    {
        Arc::new(f)
    }

    async fn run_multi_server(
        listener: TcpListener,
        state: SharedState,
        status_body: Option<String>,
        ws_handler: MultiWsHandler,
    ) {
        let mut index = 0usize;
        loop {
            let (mut stream, _) = match listener.accept().await {
                Ok(p) => p,
                Err(_) => return,
            };
            let head = read_request_head(&mut stream).await;
            let head_str = String::from_utf8_lossy(&head);
            if let Some(path) = request_path(&head_str) {
                state.lock().await.requested_paths.push(path);
            }
            let is_upgrade = head_str.to_ascii_lowercase().contains("upgrade: websocket");
            if !is_upgrade {
                if let Some(ref body) = status_body {
                    let mut s = state.lock().await;
                    s.status_calls += 1;
                    s.events.push("status probe".to_string());
                    drop(s);
                    write_status_response(&mut stream, body).await;
                } else {
                    let _ = stream.shutdown().await;
                }
                continue;
            }
            let reject = {
                let s = state.lock().await;
                s.reject_upgrade_status
                    .filter(|_| index >= s.reject_upgrade_from.unwrap_or(0))
            };
            let chained = ChainedStream {
                head,
                head_pos: 0,
                inner: stream,
            };
            #[allow(clippy::result_large_err)]
            let with_headers = |_req: &HandshakeRequest, resp: HandshakeResponse| {
                if let Some(code) = reject {
                    let err: HandshakeErrorResponse =
                        tokio_tungstenite::tungstenite::http::Response::builder()
                            .status(code)
                            .body(Some(format!("upgrade rejected with {code}")))
                            .expect("error response");
                    return Err(err);
                }
                Ok(resp)
            };
            match tokio_tungstenite::accept_hdr_async(chained, with_headers).await {
                Ok(ws) => {
                    state.lock().await.events.push(format!("accept {index}"));
                    let handler = ws_handler.clone();
                    let st = state.clone();
                    let i = index;
                    index += 1;
                    tokio::spawn(async move { handler(i, ws, st).await });
                }
                Err(_) => {
                    state.lock().await.events.push(format!("reject {index}"));
                    index += 1;
                }
            }
        }
    }

    /// S1: a command that prints nothing is not a dead connection. The
    /// server never sends a data frame; it only answers the client's Ping
    /// with a Pong (tungstenite does that while `next()` runs). The client
    /// must Ping first, must stay on the one connection for far longer than
    /// the first-frame window, and must still take the exit frame.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn ws_pings_on_connect_so_a_silent_start_is_not_a_timeout() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let state: SharedState = Arc::new(Mutex::new(ServerState::default()));

        // Three times the test first-frame window, all of it without a
        // single data frame from the server.
        let silent_for = WS_FIRST_FRAME_TIMEOUT * 3;
        let state_clone = state.clone();
        let server = tokio::spawn(async move {
            run_multi_server(
                listener,
                state_clone,
                None,
                ws_handler(move |idx, mut ws, state| {
                    Box::pin(async move {
                        if idx != 0 {
                            // A reconnect would land here: hand back the exit
                            // so the test can report it through its assertions.
                            let _ = ws
                                .send(Message::Text(r#"{"type":"exit","exit_code":0}"#.into()))
                                .await;
                            close_ws(&mut ws).await;
                            return;
                        }
                        let silent = tokio::time::sleep(silent_for);
                        tokio::pin!(silent);
                        loop {
                            tokio::select! {
                                _ = &mut silent => break,
                                frame = ws.next() => match frame {
                                    Some(Ok(Message::Ping(_))) => {
                                        state.lock().await.client_pings += 1;
                                    }
                                    Some(Ok(_)) => {}
                                    _ => return,
                                },
                            }
                        }
                        let _ = ws
                            .send(Message::Text(r#"{"type":"exit","exit_code":0}"#.into()))
                            .await;
                        close_ws(&mut ws).await;
                    })
                }),
            )
            .await;
        });

        let client = client_for(port);
        let (stdout_tx, _stdout_rx) = mpsc::unbounded_channel::<String>();
        let (stderr_tx, _stderr_rx) = mpsc::unbounded_channel::<String>();
        let (_stdin_tx, stdin_rx) = mpsc::unbounded_channel::<Vec<u8>>();
        let (result_tx, mut result_rx) = mpsc::unbounded_channel::<BoxliteResult<ExecResult>>();

        let attach = tokio::spawn(async move {
            attach_ws(
                &client, "box1", "exec1", stdin_rx, stdout_tx, stderr_tx, result_tx,
            )
            .await;
        });

        // Wait past the window in which the old client would have given up,
        // then check it is still on its first connection.
        tokio::time::sleep(WS_FIRST_FRAME_TIMEOUT * 2).await;
        {
            let s = state.lock().await;
            assert!(
                s.client_pings >= 1,
                "the client must ping on connect; saw {} pings",
                s.client_pings
            );
            let attaches: Vec<&String> = s
                .requested_paths
                .iter()
                .filter(|p| p.contains("/attach"))
                .collect();
            assert_eq!(
                attaches.len(),
                1,
                "a silent start must not be treated as a dead connection; requests so far: {:?}",
                s.requested_paths
            );
            assert_eq!(s.status_calls, 0, "no disconnect, so no status probe");
        }
        assert!(
            result_rx.try_recv().is_err(),
            "no result before the exit frame"
        );

        let res = tokio::time::timeout(Duration::from_secs(3), result_rx.recv())
            .await
            .expect("exit frame timed out")
            .expect("result channel closed without value")
            .expect("execution result");
        assert_eq!(res.exit_code, 0);
        assert!(res.error_message.is_none());

        attach.await.unwrap();
        let s = state.lock().await;
        assert_eq!(
            s.requested_paths
                .iter()
                .filter(|p| p.contains("/attach"))
                .count(),
            1,
            "the whole session must have stayed on one connection"
        );
        drop(s);
        server.abort();
    }

    /// S2: once the client gives a connection up, it closes it — Close
    /// frame, then the socket — before it probes the status or reconnects.
    ///
    /// The server holds the first socket raw (no pong, so the client's
    /// first-frame window is what ends the connection) and watches two
    /// things at once: EOF on that socket, and a new connection on the
    /// listener. The old socket must reach EOF first; the old client opened
    /// the new connection while still holding it, which is what made the
    /// runner answer 409.
    #[tokio::test]
    async fn ws_closes_the_old_connection_before_reconnecting() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let state: SharedState = Arc::new(Mutex::new(ServerState::default()));
        let status_body = r#"{"execution_id":"exec1","status":"running"}"#.to_string();

        let state_clone = state.clone();
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let head = read_request_head(&mut stream).await;
            if let Some(path) = request_path(&String::from_utf8_lossy(&head)) {
                state_clone.lock().await.requested_paths.push(path);
            }
            let chained = ChainedStream {
                head,
                head_pos: 0,
                inner: stream,
            };
            let mut ws = tokio_tungstenite::accept_async(chained).await.unwrap();
            // Nothing is ever answered on this socket: read it raw, so the
            // client's Ping gets no Pong and its first-frame window is what
            // ends the connection.
            let old = ws.get_mut();
            let mut buf = [0u8; 1024];
            let mut events = Vec::new();
            // Cleared once EOF was seen, so the dead socket stops being
            // polled and the listener gets the task's attention.
            let mut old_open = true;
            loop {
                tokio::select! {
                    // Prefer the EOF when both are ready: the question is
                    // whether the old socket is already closed by the time
                    // the next connection arrives.
                    biased;
                    r = old.read(&mut buf), if old_open => {
                        match r {
                            Ok(0) | Err(_) => {
                                old_open = false;
                                events.push("old socket closed by client".to_string());
                            }
                            Ok(_) => continue,
                        }
                    }
                    Ok((mut stream, _)) = listener.accept() => {
                        let head = read_request_head(&mut stream).await;
                        let head_str = String::from_utf8_lossy(&head);
                        if let Some(path) = request_path(&head_str) {
                            state_clone.lock().await.requested_paths.push(path);
                        }
                        if head_str.to_ascii_lowercase().contains("upgrade: websocket") {
                            events.push("new connection accepted".to_string());
                            let chained = ChainedStream {
                                head,
                                head_pos: 0,
                                inner: stream,
                            };
                            let mut ws = tokio_tungstenite::accept_async(chained).await.unwrap();
                            ws.send(Message::Binary(vec![0x01, b'o', b'k'])).await.unwrap();
                            ws.send(Message::Text(r#"{"type":"exit","exit_code":0}"#.into())).await.unwrap();
                            close_ws(&mut ws).await;
                            break;
                        }
                        events.push("status probe".to_string());
                        write_status_response(&mut stream, &status_body).await;
                    }
                }
            }
            state_clone.lock().await.events = events;
        });

        let client = client_for(port);
        let (stdout_tx, mut stdout_rx) = mpsc::unbounded_channel::<String>();
        let (stderr_tx, _stderr_rx) = mpsc::unbounded_channel::<String>();
        let (_stdin_tx, stdin_rx) = mpsc::unbounded_channel::<Vec<u8>>();
        let (result_tx, mut result_rx) = mpsc::unbounded_channel::<BoxliteResult<ExecResult>>();

        let attach = tokio::spawn(async move {
            attach_ws(
                &client, "box1", "exec1", stdin_rx, stdout_tx, stderr_tx, result_tx,
            )
            .await;
        });

        let res = tokio::time::timeout(Duration::from_secs(5), result_rx.recv())
            .await
            .expect("reconnect timed out")
            .expect("result channel closed without value")
            .expect("execution result");
        assert_eq!(res.exit_code, 0);
        let out = tokio::time::timeout(Duration::from_secs(1), stdout_rx.recv())
            .await
            .expect("stdout timed out")
            .expect("stdout channel closed");
        assert_eq!(out, "ok");
        attach.await.unwrap();
        server.await.unwrap();

        let s = state.lock().await;
        assert_eq!(
            s.events,
            vec![
                "old socket closed by client".to_string(),
                "status probe".to_string(),
                "new connection accepted".to_string(),
            ],
            "the old connection must be closed before the probe and the reconnect"
        );
        assert_eq!(
            s.requested_paths,
            vec![
                "/v1/boxes/box1/executions/exec1/attach".to_string(),
                "/v1/boxes/box1/executions/exec1".to_string(),
                "/v1/boxes/box1/executions/exec1/attach".to_string(),
            ],
            "attach, one status probe, one reconnect — in that order"
        );
    }

    /// S3: the first reconnect waits the configured initial backoff and no
    /// longer. Measured from the status probe's answer, since the probe is
    /// what precedes the wait.
    #[tokio::test]
    async fn ws_first_reconnect_waits_the_configured_initial_backoff() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let state: SharedState = Arc::new(Mutex::new(ServerState::default()));
        let status_body = r#"{"execution_id":"exec1","status":"running"}"#.to_string();

        let state_clone = state.clone();
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let head = read_request_head(&mut stream).await;
            let chained = ChainedStream {
                head,
                head_pos: 0,
                inner: stream,
            };
            let ws = tokio_tungstenite::accept_async(chained).await.unwrap();
            // Drop the socket without a Close frame: the client disconnects
            // on its own terms, with a fresh budget.
            drop(ws);
            let mut probed_at = None;
            loop {
                let (mut stream, _) = listener.accept().await.unwrap();
                let head = read_request_head(&mut stream).await;
                let head_str = String::from_utf8_lossy(&head);
                if let Some(path) = request_path(&head_str) {
                    state_clone.lock().await.requested_paths.push(path);
                }
                if head_str.to_ascii_lowercase().contains("upgrade: websocket") {
                    let reconnected_at = Instant::now();
                    let mut s = state_clone.lock().await;
                    s.reconnect_waited_ms = Some(
                        reconnected_at
                            .duration_since(probed_at.expect("status probe first"))
                            .as_millis() as u64,
                    );
                    drop(s);
                    let chained = ChainedStream {
                        head,
                        head_pos: 0,
                        inner: stream,
                    };
                    let mut ws = tokio_tungstenite::accept_async(chained).await.unwrap();
                    ws.send(Message::Text(r#"{"type":"exit","exit_code":0}"#.into()))
                        .await
                        .unwrap();
                    close_ws(&mut ws).await;
                    break;
                }
                write_status_response(&mut stream, &status_body).await;
                probed_at = Some(Instant::now());
            }
        });

        let client = client_for(port);
        let (stdout_tx, _stdout_rx) = mpsc::unbounded_channel::<String>();
        let (stderr_tx, _stderr_rx) = mpsc::unbounded_channel::<String>();
        let (_stdin_tx, stdin_rx) = mpsc::unbounded_channel::<Vec<u8>>();
        let (result_tx, mut result_rx) = mpsc::unbounded_channel::<BoxliteResult<ExecResult>>();

        let attach = tokio::spawn(async move {
            attach_ws(
                &client, "box1", "exec1", stdin_rx, stdout_tx, stderr_tx, result_tx,
            )
            .await;
        });

        let res = tokio::time::timeout(Duration::from_secs(5), result_rx.recv())
            .await
            .expect("reconnect timed out")
            .expect("result channel closed without value")
            .expect("execution result");
        assert_eq!(res.exit_code, 0);
        attach.await.unwrap();
        server.await.unwrap();

        let waited = state.lock().await.reconnect_waited_ms.expect("measured");
        let configured = WS_RECONNECT_BACKOFF_INITIAL.as_millis() as u64;
        assert!(
            waited >= configured,
            "the first reconnect came after {waited} ms, before the {configured} ms backoff"
        );
        assert!(
            waited < configured + 1_000,
            "the first reconnect came after {waited} ms, far past the {configured} ms backoff"
        );
    }

    /// S4: the exec finished while the connection was down. The runner keeps
    /// a finished exec and replays its buffered output to the next attach,
    /// so the client reconnects once, immediately, and gets the remaining
    /// output and the exit frame instead of a bare exit code.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn ws_fetches_the_output_of_an_exec_that_finished_during_a_disconnect() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let state: SharedState = Arc::new(Mutex::new(ServerState::default()));
        let status_body =
            r#"{"execution_id":"exec1","status":"completed","exit_code":5}"#.to_string();

        let state_clone = state.clone();
        let server = tokio::spawn(async move {
            run_multi_server(
                listener,
                state_clone,
                Some(status_body),
                ws_handler(|idx, mut ws, _state| {
                    Box::pin(async move {
                        match idx {
                            0 => {
                                ws.send(Message::Binary(vec![
                                    0x01, b'b', b'e', b'f', b'o', b'r', b'e',
                                ]))
                                .await
                                .unwrap();
                                // The network drops the socket: no Close frame.
                                drop(ws);
                            }
                            _ => {
                                // The runner's replay of what it buffered, then
                                // the exit frame.
                                ws.send(Message::Binary(vec![0x01, b'a', b'f', b't', b'e', b'r']))
                                    .await
                                    .unwrap();
                                ws.send(Message::Text(r#"{"type":"exit","exit_code":5}"#.into()))
                                    .await
                                    .unwrap();
                                close_ws(&mut ws).await;
                            }
                        }
                    })
                }),
            )
            .await;
        });

        let client = client_for(port);
        let (stdout_tx, mut stdout_rx) = mpsc::unbounded_channel::<String>();
        let (stderr_tx, _stderr_rx) = mpsc::unbounded_channel::<String>();
        let (_stdin_tx, stdin_rx) = mpsc::unbounded_channel::<Vec<u8>>();
        let (result_tx, mut result_rx) = mpsc::unbounded_channel::<BoxliteResult<ExecResult>>();

        let attach = tokio::spawn(async move {
            attach_ws(
                &client, "box1", "exec1", stdin_rx, stdout_tx, stderr_tx, result_tx,
            )
            .await;
        });

        let res = tokio::time::timeout(Duration::from_secs(5), result_rx.recv())
            .await
            .expect("result timed out")
            .expect("result channel closed without value")
            .expect("execution result");
        assert_eq!(res.exit_code, 5);
        assert!(
            res.error_message.is_none(),
            "a finished exec whose output was fetched is a clean result; got {:?}",
            res.error_message
        );
        let mut lines = Vec::new();
        while let Ok(line) = tokio::time::timeout(Duration::from_secs(1), stdout_rx.recv()).await {
            lines.push(line.expect("stdout closed"));
            if lines.len() == 2 {
                break;
            }
        }
        assert_eq!(lines, vec!["before".to_string(), "after".to_string()]);

        attach.await.unwrap();
        let s = state.lock().await;
        let attaches: Vec<&String> = s
            .requested_paths
            .iter()
            .filter(|p| p.contains("/attach"))
            .collect();
        assert_eq!(
            attaches.len(),
            2,
            "one reconnect to fetch the output; requests: {:?}",
            s.requested_paths
        );
        assert_eq!(
            s.status_calls, 1,
            "one status probe between the two attaches"
        );
        drop(s);
        server.abort();
    }

    /// S4: the exec finished during the disconnect and the fetch fails —
    /// here the runner refuses the reconnect with 409. The caller gets the
    /// probed exit code and a message that says the output is incomplete,
    /// and the server's own diagnostic is kept alongside it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn ws_reports_output_not_fetched_when_the_reconnect_to_a_finished_exec_fails() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let state: SharedState = Arc::new(Mutex::new(ServerState::default()));
        {
            let mut s = state.lock().await;
            s.reject_upgrade_status = Some(409);
            s.reject_upgrade_from = Some(1);
        }
        let status_body = r#"{"execution_id":"exec1","status":"killed","exit_code":137,
                             "error_message":"killed by SIGKILL"}"#
            .to_string();

        let state_clone = state.clone();
        let server = tokio::spawn(async move {
            run_multi_server(
                listener,
                state_clone,
                Some(status_body),
                ws_handler(|idx, mut ws, _state| {
                    Box::pin(async move {
                        if idx != 0 {
                            return;
                        }
                        ws.send(Message::Binary(vec![
                            0x01, b'b', b'e', b'f', b'o', b'r', b'e',
                        ]))
                        .await
                        .unwrap();
                        drop(ws);
                    })
                }),
            )
            .await;
        });

        let client = client_for(port);
        let (stdout_tx, _stdout_rx) = mpsc::unbounded_channel::<String>();
        let (stderr_tx, _stderr_rx) = mpsc::unbounded_channel::<String>();
        let (_stdin_tx, stdin_rx) = mpsc::unbounded_channel::<Vec<u8>>();
        let (result_tx, mut result_rx) = mpsc::unbounded_channel::<BoxliteResult<ExecResult>>();

        let attach = tokio::spawn(async move {
            attach_ws(
                &client, "box1", "exec1", stdin_rx, stdout_tx, stderr_tx, result_tx,
            )
            .await;
        });

        let res = tokio::time::timeout(Duration::from_secs(5), result_rx.recv())
            .await
            .expect("result timed out")
            .expect("result channel closed without value")
            .expect("execution result");
        assert_eq!(res.exit_code, 137, "the probed exit code is kept");
        let msg = res
            .error_message
            .expect("the caller must be told the output is incomplete");
        assert!(
            msg.contains("output was not fetched"),
            "the message must say the output is incomplete; got {msg:?}"
        );
        assert!(
            msg.contains("reconnect failed"),
            "the message must carry the reconnect failure; got {msg:?}"
        );
        assert!(
            msg.contains("killed by SIGKILL"),
            "the server's diagnostic must survive; got {msg:?}"
        );

        attach.await.unwrap();
        let s = state.lock().await;
        let attaches = s
            .requested_paths
            .iter()
            .filter(|p| p.contains("/attach"))
            .count();
        assert_eq!(
            attaches, 2,
            "one fetch attempt, refused with 409; requests: {:?}",
            s.requested_paths
        );
        assert_eq!(
            s.events,
            vec![
                "accept 0".to_string(),
                "status probe".to_string(),
                "reject 1".to_string()
            ]
        );
        drop(s);
        server.abort();
    }

    /// A terminal result already recovered from the status probe must not be
    /// thrown away when the socket opened to fetch its output drops again.
    /// That failure is the end of the one output fetch, not a reason to probe
    /// and reconnect forever.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn ws_keeps_terminal_result_when_the_output_fetch_socket_drops() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let state: SharedState = Arc::new(Mutex::new(ServerState::default()));
        let status_body =
            r#"{"execution_id":"exec1","status":"completed","exit_code":5}"#.to_string();

        let state_clone = state.clone();
        let server = tokio::spawn(async move {
            run_multi_server(
                listener,
                state_clone,
                Some(status_body),
                ws_handler(|idx, mut ws, _state| {
                    Box::pin(async move {
                        match idx {
                            0 => {
                                ws.send(Message::Binary(vec![0x01, b'b', b'e', b'f']))
                                    .await
                                    .unwrap();
                                drop(ws);
                            }
                            // The first fetch starts successfully, but drops after
                            // delivering output and before its Exit frame.
                            _ => {
                                ws.send(Message::Binary(vec![0x01, b'a', b'f', b't']))
                                    .await
                                    .unwrap();
                                drop(ws);
                            }
                        }
                    })
                }),
            )
            .await;
        });

        let client = client_for(port);
        let (stdout_tx, mut stdout_rx) = mpsc::unbounded_channel::<String>();
        let (stderr_tx, _stderr_rx) = mpsc::unbounded_channel::<String>();
        let (_stdin_tx, stdin_rx) = mpsc::unbounded_channel::<Vec<u8>>();
        let (result_tx, mut result_rx) = mpsc::unbounded_channel::<BoxliteResult<ExecResult>>();

        let attach = tokio::spawn(async move {
            attach_ws(
                &client, "box1", "exec1", stdin_rx, stdout_tx, stderr_tx, result_tx,
            )
            .await;
        });

        let res = tokio::time::timeout(Duration::from_secs(3), result_rx.recv())
            .await
            .expect("the known terminal result must end the output fetch")
            .expect("result channel closed without value")
            .expect("execution result");
        assert_eq!(
            res.exit_code, 5,
            "the probed exit code must survive the fetch drop"
        );
        let msg = res
            .error_message
            .expect("the caller must be told the fetched output may be incomplete");
        assert!(
            msg.contains("output may be incomplete"),
            "unexpected diagnostic: {msg:?}"
        );

        attach.await.unwrap();
        let mut lines = Vec::new();
        while let Ok(line) =
            tokio::time::timeout(Duration::from_millis(100), stdout_rx.recv()).await
        {
            lines.push(line.expect("stdout closed"));
            if lines.len() == 2 {
                break;
            }
        }
        assert_eq!(lines, vec!["bef".to_string(), "aft".to_string()]);

        let s = state.lock().await;
        let attaches = s
            .requested_paths
            .iter()
            .filter(|p| p.contains("/attach"))
            .count();
        assert_eq!(
            attaches, 2,
            "one fetch socket after the original attach; requests: {:?}",
            s.requested_paths
        );
        assert_eq!(
            s.status_calls, 1,
            "a dropped fetch socket must not trigger another status probe; events: {:?}",
            s.events
        );
        drop(s);
        server.abort();
    }

    /// A WebSocket send can stall on a full TCP send buffer even while the
    /// peer still holds the socket open. The pump must bound such a send by
    /// its absolute connection deadline instead of blocking the read watchdog
    /// inside the selected branch.
    #[tokio::test]
    async fn bounded_ws_send_times_out_a_pending_flush() {
        use futures::Sink;
        use std::task::{Context, Poll};

        struct PendingFlush;

        impl Sink<Message> for PendingFlush {
            type Error = tokio_tungstenite::tungstenite::Error;

            fn poll_ready(
                self: std::pin::Pin<&mut Self>,
                _cx: &mut Context<'_>,
            ) -> Poll<Result<(), Self::Error>> {
                Poll::Ready(Ok(()))
            }

            fn start_send(
                self: std::pin::Pin<&mut Self>,
                _item: Message,
            ) -> Result<(), Self::Error> {
                Ok(())
            }

            fn poll_flush(
                self: std::pin::Pin<&mut Self>,
                _cx: &mut Context<'_>,
            ) -> Poll<Result<(), Self::Error>> {
                Poll::Pending
            }

            fn poll_close(
                self: std::pin::Pin<&mut Self>,
                _cx: &mut Context<'_>,
            ) -> Poll<Result<(), Self::Error>> {
                Poll::Ready(Ok(()))
            }
        }

        let mut sink = PendingFlush;
        let deadline = tokio::time::Instant::now() + Duration::from_millis(50);
        let outcome = bounded_ws_send(&mut sink, deadline, Message::Ping(Vec::new())).await;
        assert!(
            matches!(outcome, BoundedWsSend::TimedOut),
            "a pending flush must time out, got {outcome:?}"
        );
    }

    // ─── ws_text_error_frame_logs_but_continues ──────────────────────────
    //
    // An informational `error` text frame must NOT terminate the
    // connection. Only the subsequent `exit` frame does. This guards
    // against treating a recoverable signal-rejection as a terminal error.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn ws_text_error_frame_logs_but_continues() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let state: SharedState = Arc::new(Mutex::new(ServerState::default()));
        let state_clone = state.clone();
        let server = tokio::spawn(async move {
            run_server(listener, state_clone, None, |mut ws, _state| async move {
                ws.send(Message::Text(
                    r#"{"type":"error","message":"signal not allowed"}"#.into(),
                ))
                .await
                .unwrap();
                ws.send(Message::Text(r#"{"type":"exit","exit_code":0}"#.into()))
                    .await
                    .unwrap();
                close_ws(&mut ws).await;
            })
            .await;
        });

        let client = client_for(port);
        let (stdout_tx, _stdout_rx) = mpsc::unbounded_channel::<String>();
        let (stderr_tx, _stderr_rx) = mpsc::unbounded_channel::<String>();
        let (_stdin_tx, stdin_rx) = mpsc::unbounded_channel::<Vec<u8>>();
        let (result_tx, mut result_rx) = mpsc::unbounded_channel::<BoxliteResult<ExecResult>>();

        let attach = tokio::spawn(async move {
            attach_ws(
                &client, "box1", "exec1", stdin_rx, stdout_tx, stderr_tx, result_tx,
            )
            .await;
        });

        let res = tokio::time::timeout(Duration::from_secs(3), result_rx.recv())
            .await
            .expect("result channel timed out")
            .expect("result channel closed without value")
            .expect("execution result");
        assert_eq!(
            res.exit_code, 0,
            "informational error frame must not terminate the attach"
        );
        assert!(res.error_message.is_none());

        attach.await.unwrap();
        server.abort();
    }

    /// Answer `requests` requests with the error envelope the server really
    /// emits for a refused copy: `Unsupported` → HTTP 400, `code:
    /// "unsupported"`.
    ///
    /// The request is drained before replying because `copy_into` sends a tar
    /// body — answering mid-upload gives the client a transport error instead
    /// of the status under test.
    async fn serve_refusal_envelope(listener: TcpListener, requests: usize) {
        const REFUSAL: &str = concat!(
            r#"{"error":{"type":"UnsupportedError","code":"unsupported","message":"#,
            r#""/tmp/x is under the container's '/tmp' mount, which file transfer cannot reach"}}"#
        );

        for _ in 0..requests {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut head = Vec::new();
            while !head.ends_with(b"\r\n\r\n") {
                head.push(stream.read_u8().await.unwrap());
            }
            let head_str = String::from_utf8_lossy(&head);
            let content_length = head_str
                .to_lowercase()
                .lines()
                .find_map(|line| {
                    line.strip_prefix("content-length:")
                        .and_then(|value| value.trim().parse::<usize>().ok())
                })
                .unwrap_or(0);
            let mut body = vec![0u8; content_length];
            stream.read_exact(&mut body).await.unwrap();

            let resp = if head_str.starts_with("GET /v1/config ") {
                "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".into()
            } else {
                format!(
                    "HTTP/1.1 400 Bad Request\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    REFUSAL.len(),
                    REFUSAL
                )
            };
            let _ = stream.write_all(resp.as_bytes()).await;
            let _ = stream.shutdown().await;
        }
    }

    /// A refusal the server states plainly must not reach the caller as a
    /// server fault.
    ///
    /// Every other REST call decodes a failed response through `ApiClient`,
    /// which reconstructs the `BoxliteError` the server named. `copy_into` and
    /// `copy_out` read the body themselves and flattened all of it to
    /// `Internal` — a 500 for a 400 the caller caused. A mount-shadowed path is
    /// the case that makes it matter: it is a routine outcome now, all three
    /// SDKs document it as a refusal, and `Internal` is exactly what
    /// `map_tonic_err` was fixed to stop producing for it on the FFI backend.
    #[tokio::test]
    async fn a_refused_copy_keeps_the_servers_error_class() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(serve_refusal_envelope(listener, 3));

        let bx = rest_box_for(port, "box1");
        let tmp = tempfile::tempdir().unwrap();

        let out_err = bx
            .copy_out(
                "/tmp/x",
                &tmp.path().join("out.txt"),
                CopyOptions::default(),
            )
            .await
            .expect_err("a 400 refusal must not read as success");
        assert!(
            matches!(out_err, BoxliteError::Unsupported(_)),
            "copy_out flattened the refusal: {out_err:?}"
        );
        assert!(
            out_err.to_string().contains("'/tmp' mount"),
            "the refusal text must survive: {out_err}"
        );

        let src = tmp.path().join("payload.txt");
        std::fs::write(&src, b"payload").unwrap();
        let in_err = bx
            .copy_into(&src, "/tmp/x", CopyOptions::default())
            .await
            .expect_err("a 400 refusal must not read as success");
        assert!(
            matches!(in_err, BoxliteError::Unsupported(_)),
            "copy_into flattened the refusal: {in_err:?}"
        );

        server.await.unwrap();
    }

    /// `connect()` opens the tunnel `tunnel()` prepared: one `POST
    /// /network/tunnel` per tunnel, not a second one for the connection.
    #[tokio::test]
    async fn connect_reuses_the_prepared_rest_tunnel() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let posts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let server_posts = posts.clone();
        tokio::spawn(async move {
            loop {
                let (mut socket, _) = listener.accept().await.unwrap();
                let posts = server_posts.clone();
                tokio::spawn(async move {
                    let head = String::from_utf8(read_request_head(&mut socket).await).unwrap();
                    if head.starts_with("POST") {
                        posts.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        let body = format!(r#"{{"uri":"http://127.0.0.1:{port}"}}"#);
                        let reply = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        );
                        socket.write_all(reply.as_bytes()).await.unwrap();
                    } else {
                        socket
                            .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
                            .await
                            .unwrap();
                        let (mut reader, mut writer) = socket.split();
                        let _ = tokio::io::copy(&mut reader, &mut writer).await;
                    }
                });
            }
        });

        let network = crate::litebox::NetworkHandle::new(
            Arc::new(rest_box_for(port, "tun-box")),
            &Default::default(),
        );
        let tunnel = network
            .tunnel(LOCAL_3000.parse().unwrap(), TunnelOptions::default())
            .await
            .unwrap();
        assert_eq!(
            tunnel.uri(),
            Some(format!("http://127.0.0.1:{port}").as_str())
        );

        let mut connection = tunnel.connect().await.unwrap();
        connection.write_all(b"ping").await.unwrap();
        let mut echoed = [0; 4];
        connection.read_exact(&mut echoed).await.unwrap();
        assert_eq!(&echoed, b"ping");
        assert_eq!(posts.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    /// `isPublic` is a new optional field: omitted or left at its default it
    /// must not appear, so the prepare request matches the one older servers
    /// already accept; only a private request carries it.
    #[tokio::test]
    async fn tunnel_prepare_sends_is_public_only_when_private() {
        for (options, expected_body) in [
            (None, ""),
            (Some(TunnelOptions { is_public: true }), ""),
            (
                Some(TunnelOptions { is_public: false }),
                r#"{"isPublic":false}"#,
            ),
        ] {
            let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
            let port = listener.local_addr().unwrap().port();
            let server = tokio::spawn(async move {
                loop {
                    let (mut socket, _) = listener.accept().await.unwrap();
                    let mut head = Vec::new();
                    while !head.ends_with(b"\r\n\r\n") {
                        head.push(socket.read_u8().await.unwrap());
                    }
                    let head = String::from_utf8(head).unwrap();
                    if head.starts_with("GET /v1/config ") {
                        let body = r#"{"capabilities":{"private_tunnels_enabled":true}}"#;
                        socket.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).as_bytes()).await.unwrap();
                        continue;
                    }
                    let length = head
                        .lines()
                        .find_map(|line| {
                            line.to_lowercase()
                                .strip_prefix("content-length: ")
                                .and_then(|value| value.parse::<usize>().ok())
                        })
                        .unwrap_or(0);
                    let mut body = vec![0; length];
                    socket.read_exact(&mut body).await.unwrap();
                    let body = String::from_utf8(body).unwrap();
                    let reply = if body.contains(r#""isPublic":false"#) {
                        r#"{"uri":"http://127.0.0.1:9","isPublic":false,"token":"blt_new"}"#
                    } else {
                        r#"{"uri":"http://127.0.0.1:9","isPublic":true,"token":null}"#
                    };
                    socket.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}", reply.len()).as_bytes()).await.unwrap();
                    return (head, body);
                }
            });
            let network = crate::litebox::NetworkHandle::new(
                Arc::new(rest_box_for(port, "box1")),
                &Default::default(),
            );
            network
                .tunnel(LOCAL_3000.parse().unwrap(), options.unwrap_or_default())
                .await
                .unwrap();
            let (head, body) = server.await.unwrap();
            assert!(
                head.starts_with("POST /v1/boxes/box1/network/tunnel?port=3000 "),
                "{head}"
            );
            assert_eq!(body, expected_body, "{options:?}");
        }
    }

    #[tokio::test]
    async fn private_tunnel_forward_does_not_restore_revoked_declarations() {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let posts = Arc::new(AtomicUsize::new(0));
        let active = Arc::new(AtomicBool::new(false));
        let server_posts = posts.clone();
        let server_active = active.clone();
        let server = tokio::spawn(async move {
            loop {
                let (mut socket, _) = listener.accept().await.unwrap();
                let posts = server_posts.clone();
                let active = server_active.clone();
                tokio::spawn(async move {
                    let mut head = Vec::new();
                    while !head.ends_with(b"\r\n\r\n") {
                        head.push(socket.read_u8().await.unwrap());
                    }
                    let head = String::from_utf8(head).unwrap();
                    if head.starts_with("GET /v1/config ") {
                        let body = r#"{"capabilities":{"private_tunnels_enabled":true}}"#;
                        socket.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).as_bytes()).await.unwrap();
                    } else if head.starts_with("POST ") {
                        let length = head
                            .lines()
                            .find_map(|line| {
                                line.to_lowercase()
                                    .strip_prefix("content-length: ")
                                    .and_then(|s| s.parse::<usize>().ok())
                            })
                            .unwrap();
                        let mut payload = vec![0; length];
                        socket.read_exact(&mut payload).await.unwrap();
                        assert_eq!(
                            serde_json::from_slice::<serde_json::Value>(&payload).unwrap()["isPublic"],
                            false
                        );
                        posts.fetch_add(1, Ordering::SeqCst);
                        active.store(true, Ordering::SeqCst);
                        let body = format!(
                            r#"{{"uri":"http://127.0.0.1:{port}","isPublic":false,"token":"blt_created_token"}}"#
                        );
                        socket.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).as_bytes()).await.unwrap();
                    } else if head.starts_with("DELETE ") {
                        active.store(false, Ordering::SeqCst);
                        socket
                            .write_all(b"HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n")
                            .await
                            .unwrap();
                    } else {
                        assert!(
                            head.to_lowercase()
                                .contains("x-boxlite-authorization: bearer owner-key")
                        );
                        if !active.load(Ordering::SeqCst) {
                            socket.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await.unwrap();
                            return;
                        }
                        socket
                            .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
                            .await
                            .unwrap();
                        let (mut reader, mut writer) = socket.split();
                        let _ = tokio::io::copy(&mut reader, &mut writer).await;
                    }
                });
            }
        });
        let mut rest_box = rest_box_for(port, "tun-box");
        rest_box.client = ApiClient::new(
            &BoxliteRestOptions::new(format!("http://127.0.0.1:{port}")).with_api_key("owner-key"),
        )
        .unwrap();
        let network = crate::litebox::NetworkHandle::new(Arc::new(rest_box), &Default::default());
        let tunnel = network
            .tunnel(
                LOCAL_3000.parse().unwrap(),
                TunnelOptions { is_public: false },
            )
            .await
            .unwrap();
        assert!(!tunnel.is_public());
        assert_eq!(tunnel.token(), Some("blt_created_token"));
        let forwarder = tunnel
            .forward(crate::SocketAddress::Tcp("127.0.0.1:0".parse().unwrap()))
            .await
            .unwrap();
        let crate::SocketAddress::Tcp(address) = forwarder.local_addr() else {
            panic!("expected TCP")
        };
        for _ in 0..2 {
            let mut socket = tokio::net::TcpStream::connect(address).await.unwrap();
            socket.write_all(b"ping").await.unwrap();
            let mut echoed = [0; 4];
            socket.read_exact(&mut echoed).await.unwrap();
            assert_eq!(&echoed, b"ping");
        }
        network.revoke_tunnel(3000).await.unwrap();
        let mut socket = tokio::net::TcpStream::connect(address).await.unwrap();
        let mut byte = [0];
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(3), socket.read(&mut byte))
                .await
                .unwrap()
                .unwrap(),
            0
        );
        assert_eq!(posts.load(Ordering::SeqCst), 1);
        assert!(!active.load(Ordering::SeqCst));
        forwarder.close().await.unwrap();
        network
            .tunnel(
                LOCAL_3000.parse().unwrap(),
                TunnelOptions { is_public: false },
            )
            .await
            .unwrap();
        assert_eq!(posts.load(Ordering::SeqCst), 2);
        server.abort();
    }

    /// Serve one request with `reply`, handing back its request head.
    fn serve_once(listener: TcpListener, reply: &'static str) -> tokio::task::JoinHandle<String> {
        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let head = String::from_utf8(read_request_head(&mut socket).await).unwrap();
            socket.write_all(reply.as_bytes()).await.unwrap();
            head
        })
    }

    const SYNC_EXEC_CONFIG: &str = r#"{"capabilities":{"sync_exec_enabled":true}}"#;
    const SYNC_EXEC_RESULT: &str = r#"{"exit_code":0,"stdout":"","stderr":"","stdout_truncated":false,"stderr_truncated":false}"#;

    async fn serve_sync_exec_config(listener: &TcpListener, config: &str) {
        let (mut socket, _) = listener.accept().await.unwrap();
        let head = read_request_head(&mut socket).await;
        assert!(
            head.starts_with(b"GET /v1/config HTTP/1.1\r\n"),
            "expected the config request first, got {}",
            String::from_utf8_lossy(&head),
        );
        write_status_response(&mut socket, config).await;
    }

    async fn serve_sync_exec_once(
        listener: TcpListener,
        status: u16,
        response: &'static str,
    ) -> serde_json::Value {
        serve_sync_exec_config(&listener, SYNC_EXEC_CONFIG).await;
        let (mut socket, _) = listener.accept().await.unwrap();
        serve_sync_exec_request(&mut socket, status, response).await
    }

    async fn serve_sync_exec_request(
        socket: &mut TcpStream,
        status: u16,
        response: &str,
    ) -> serde_json::Value {
        let read = read_request_head(socket).await;
        let end = read.windows(4).position(|w| w == b"\r\n\r\n").unwrap() + 4;
        let head = String::from_utf8_lossy(&read[..end]).to_ascii_lowercase();
        assert!(head.starts_with("post /v1/boxes/sync-box/exec http/1.1\r\n"));
        assert!(!head.contains("upgrade:"));
        let length: usize = head
            .lines()
            .find_map(|line| line.strip_prefix("content-length:"))
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        let mut body = read[end..].to_vec();
        let received = body.len();
        body.resize(length, 0);
        socket.read_exact(&mut body[received..]).await.unwrap();
        socket.write_all(format!(
            "HTTP/1.1 {status} Result\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{response}",
            response.len(),
        ).as_bytes()).await.unwrap();
        serde_json::from_slice(&body).unwrap()
    }

    #[tokio::test]
    async fn sync_exec_posts_json_and_decodes_the_result_without_websocket() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let bx = rest_box_for(listener.local_addr().unwrap().port(), "sync-box");
        let server = tokio::spawn(serve_sync_exec_once(
            listener,
            200,
            r#"{"exit_code":7,"stdout":"out","stderr":"err","stdout_truncated":true,"stderr_truncated":false,"error_message":"diagnostic"}"#,
        ));
        let cmd = BoxCommand::new("echo")
            .arg("hi")
            .env("K", "V")
            .working_dir("/tmp")
            .timeout(Duration::from_millis(1500));
        assert_eq!(
            bx.run_sync(cmd, Some(2048)).await.unwrap(),
            SyncExecResult {
                exit_code: 7,
                stdout: "out".into(),
                stderr: "err".into(),
                stdout_truncated: true,
                stderr_truncated: false,
                error_message: Some("diagnostic".into()),
            }
        );
        assert_eq!(
            server.await.unwrap(),
            serde_json::json!({
                "command": "echo", "args": ["hi"], "env": {"K": "V"},
                "working_dir": "/tmp", "timeout_seconds": 1.5,
                "tty": false, "sync": true, "max_output_bytes": 2048,
            })
        );
    }

    #[tokio::test]
    async fn sync_command_run_returns_the_finished_result() {
        for (limit, expected) in [
            (
                None,
                serde_json::json!({"command": "ls", "tty": false, "sync": true}),
            ),
            (
                Some(4096),
                serde_json::json!({
                    "command": "ls", "tty": false, "sync": true, "max_output_bytes": 4096,
                }),
            ),
        ] {
            let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
            let bx = Arc::new(rest_box_for(
                listener.local_addr().unwrap().port(),
                "sync-box",
            ));
            let home = tempfile::tempdir().unwrap();
            let usage = Usage::test(home.path(), Sdk::Rust);
            let litebox = crate::LiteBox::new(bx.clone(), bx.clone(), bx).with_usage(&usage);
            let server = tokio::spawn(serve_sync_exec_once(listener, 200, SYNC_EXEC_RESULT));
            let mut command = BoxCommand::new("ls").sync();
            if let Some(limit) = limit {
                command = command.max_output_bytes(limit);
            }
            let result: SyncExecResult = command.run(&litebox).await.unwrap();
            assert_eq!(result.exit_code, 0);
            assert_eq!(server.await.unwrap(), expected);
            assert_eq!(usage.recorded_count("opt.exec.sync"), 1);
            assert_eq!(usage.recorded_count("opt.exec.async"), 0);
            assert_eq!(
                usage.recorded_count("opt.exec.output_limit"),
                u64::from(limit.is_some())
            );
        }
    }

    #[tokio::test]
    async fn litebox_exec_returns_a_live_execution_for_a_plain_command() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let bx = Arc::new(rest_box_for(
            listener.local_addr().unwrap().port(),
            "sync-box",
        ));
        let litebox = crate::LiteBox::new(bx.clone(), bx.clone(), bx);
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            serve_sync_exec_request(&mut socket, 201, r#"{"execution_id":"exec-1"}"#).await
        });
        // The parameter type is concrete, so callers may rely on inference.
        struct List;
        impl From<List> for BoxCommand {
            fn from(_: List) -> Self {
                BoxCommand::new("ls")
            }
        }
        let execution: Execution = litebox.exec(List.into()).await.unwrap();
        assert_eq!(execution.id(), "exec-1");
        assert_eq!(
            server.await.unwrap(),
            serde_json::json!({"command": "ls", "tty": false})
        );
    }

    #[tokio::test]
    async fn sync_exec_requires_server_advertisement() {
        for config in [
            r#"{"capabilities":{}}"#,
            "{}",
            r#"{"capabilities":{"sync_exec_enabled":false}}"#,
        ] {
            let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
            let bx = rest_box_for(listener.local_addr().unwrap().port(), "sync-box");
            let (result, posts) = tokio::time::timeout(Duration::from_secs(5), async {
                let exec = bx.run_sync(BoxCommand::new("true"), None);
                tokio::pin!(exec);
                tokio::select! {
                    (mut socket, _) = async {
                        serve_sync_exec_config(&listener, config).await;
                        // Config closes its socket, so any POST needs a new connection.
                        listener.accept().await.unwrap()
                    } => {
                        serve_sync_exec_request(&mut socket, 200, SYNC_EXEC_RESULT).await;
                        (exec.await, 1)
                    }
                    result = &mut exec => (result, 0),
                }
            })
            .await
            .unwrap();
            assert_eq!(posts, 0, "config: {config}");
            assert!(
                matches!(result, Err(BoxliteError::Unsupported(_))),
                "config: {config}, result: {result:?}"
            );
        }
    }

    #[tokio::test]
    async fn sync_exec_caches_config_and_reuses_the_connection_across_request_timeouts() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let bx = rest_box_for(listener.local_addr().unwrap().port(), "sync-box");
        let server = tokio::spawn(async move {
            // Expect exactly one GET /v1/config followed by two POSTs on the same socket.
            serve_sync_exec_config(&listener, SYNC_EXEC_CONFIG).await;
            let (mut socket, _) = listener.accept().await.unwrap();
            for seconds in [300, 1] {
                let request = serve_sync_exec_request(&mut socket, 200, SYNC_EXEC_RESULT).await;
                assert_eq!(
                    request["timeout_seconds"].as_f64(),
                    Some(f64::from(seconds))
                );
            }
        });
        let result = tokio::time::timeout(Duration::from_secs(5), async {
            for seconds in [300, 1] {
                let cmd = BoxCommand::new("true").timeout(Duration::from_secs(seconds));
                assert_eq!(bx.run_sync(cmd, None).await.unwrap().exit_code, 0);
            }
            server.await.unwrap();
        })
        .await;
        result.expect(
            "both exec requests must complete on the same connection after one config request",
        );
    }

    #[tokio::test]
    async fn sync_exec_request_times_out_without_a_response() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let client = client_for(listener.local_addr().unwrap().port());
        let mut body = ExecRequest::from_command(&BoxCommand::new("true"));
        body.sync = true;
        let request =
            client.post_sync_exec("/boxes/sync-box/exec", &body, Duration::from_millis(50));
        let stub = async {
            let (mut socket, _) = listener.accept().await.unwrap();
            let head = read_request_head(&mut socket).await;
            assert!(head.starts_with(b"POST /v1/boxes/sync-box/exec HTTP/1.1\r\n"));
            // Keep the socket open without replying until the client returns.
            socket
        };
        let (result, _socket) = tokio::time::timeout(Duration::from_secs(2), async {
            tokio::join!(request, stub)
        })
        .await
        .expect("the request timeout should fire before the test deadline");
        assert!(
            matches!(&result, Err(BoxliteError::Network(msg)) if msg.starts_with("timed out")),
            "expected a network timeout, got {result:?}"
        );
    }

    #[tokio::test]
    async fn sync_exec_maps_http_408() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let bx = rest_box_for(listener.local_addr().unwrap().port(), "sync-box");
        let server = tokio::spawn(serve_sync_exec_once(
            listener,
            408,
            r#"{"error":{"message":"execution timed out","type":"TimeoutError","code":"timeout"}}"#,
        ));
        assert!(matches!(bx.run_sync(BoxCommand::new("true"), None).await,
            Err(BoxliteError::Internal(msg)) if msg == "server timed out: execution timed out"));
        assert_eq!(
            server.await.unwrap(),
            serde_json::json!({"command": "true", "tty": false, "sync": true})
        );
    }

    #[tokio::test]
    async fn sync_exec_checks_live_user_capability_before_each_named_exec() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let bx = rest_box_for(listener.local_addr().unwrap().port(), "sync-box");
        let server = tokio::spawn(async move {
            for config in [
                r#"{"capabilities":{"sync_exec_enabled":true,"exec_user_enabled":true}}"#,
                r#"{"capabilities":{"sync_exec_enabled":true,"exec_user_enabled":false}}"#,
                r#"{"capabilities":{"sync_exec_enabled":true,"exec_user_enabled":true}}"#,
            ] {
                serve_sync_exec_config(&listener, config).await;
            }
            let (mut socket, _) = listener.accept().await.unwrap();
            serve_sync_exec_request(&mut socket, 200, SYNC_EXEC_RESULT).await
        });
        tokio::time::timeout(Duration::from_secs(5), async {
            let cmd = BoxCommand::new("id").user("1000:1000");
            assert!(matches!(bx.run_sync(cmd.clone(), None).await,
                Err(BoxliteError::Unsupported(msg)) if msg.contains("per-exec user")));
            assert_eq!(bx.run_sync(cmd, None).await.unwrap().exit_code, 0);
            let request = server.await.unwrap();
            assert_eq!(request["user"], "1000:1000");
            assert_eq!(request["sync"], true);
        })
        .await
        .expect("expected cached sync support and a live user capability check per exec");
    }

    #[tokio::test]
    async fn sync_exec_reports_unexpected_created_response() {
        for (body, execution_id) in [
            (r#"{"execution_id":"exec-123"}"#, Some("exec-123")),
            ("{}", None),
        ] {
            let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
            let bx = rest_box_for(listener.local_addr().unwrap().port(), "sync-box");
            let server = tokio::spawn(serve_sync_exec_once(listener, 201, body));
            let err = bx
                .run_sync(BoxCommand::new("true"), None)
                .await
                .unwrap_err();
            let message = err.to_string();
            assert!(message.contains("201 Created"), "{message}");
            assert!(
                message.contains("started an asynchronous execution"),
                "{message}"
            );
            assert!(message.contains("do not blindly retry"), "{message}");
            if let Some(execution_id) = execution_id {
                assert!(message.contains(execution_id), "{message}");
            }
            assert_eq!(server.await.unwrap()["sync"], true);
        }
    }

    #[tokio::test]
    async fn sync_exec_rejects_tty_before_connecting() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let bx = rest_box_for(listener.local_addr().unwrap().port(), "sync-box");
        let result = tokio::time::timeout(
            Duration::from_secs(1),
            bx.run_sync(BoxCommand::new("true").tty(true), None),
        )
        .await
        .unwrap();
        let Err(BoxliteError::InvalidArgument(message)) = result else {
            panic!("expected an invalid argument");
        };
        assert_eq!(message, "sync exec does not support tty");
    }

    /// `revoke_tunnel()` withdraws exactly the port `tunnel()` would open:
    /// one `DELETE /network/tunnel` naming it, and a 204 is success.
    #[tokio::test]
    async fn revoke_tunnel_deletes_the_port_declaration() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = serve_once(
            listener,
            "HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n",
        );

        let network = crate::litebox::NetworkHandle::new(
            Arc::new(rest_box_for(port, "tun-box")),
            &Default::default(),
        );
        network.revoke_tunnel(3000).await.unwrap();

        let head = tokio::time::timeout(std::time::Duration::from_secs(5), server)
            .await
            .expect("revoke_tunnel sent no request")
            .unwrap()
            .to_lowercase();
        assert!(
            head.starts_with("delete /v1/boxes/tun-box/network/tunnel?port=3000 http/1.1"),
            "unexpected request line: {head}"
        );
    }

    /// A box the server does not know is an error, not a silent success.
    #[tokio::test]
    async fn revoke_tunnel_reports_a_missing_box() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = serve_once(
            listener,
            "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
        );

        let network = crate::litebox::NetworkHandle::new(
            Arc::new(rest_box_for(port, "gone-box")),
            &Default::default(),
        );
        let err = network
            .revoke_tunnel(3000)
            .await
            .expect_err("a 404 must not read as a revoked port");

        assert!(matches!(err, BoxliteError::NotFound(_)), "{err:?}");
        server.await.unwrap();
    }

    async fn serve_resize_reply(
        listener: TcpListener,
        status: u16,
        content_type: &'static str,
        body: &'static str,
    ) {
        let (mut socket, _) = listener.accept().await.unwrap();
        let read = read_request_head(&mut socket).await;
        let end = read.windows(4).position(|w| w == b"\r\n\r\n").unwrap() + 4;
        let head = String::from_utf8_lossy(&read[..end]).to_ascii_lowercase();
        assert!(
            head.starts_with("post /v1/boxes/resize-box/resize http/1.1\r\n"),
            "unexpected resize request: {head}"
        );
        let length: usize = head
            .lines()
            .find_map(|line| line.strip_prefix("content-length:"))
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        let mut req_body = read[end..].to_vec();
        let received = req_body.len();
        req_body.resize(length, 0);
        socket.read_exact(&mut req_body[received..]).await.unwrap();
        socket
            .write_all(
                format!(
                    "HTTP/1.1 {status} Reply\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len(),
                )
                .as_bytes(),
            )
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn resize_preserves_structured_501_error_message() {
        let cases = [
            (
                r#"{"statusCode":501,"message":"CPU resize requires Native Linux x86_64 (code=13)","code":"unsupported"}"#,
                "CPU resize requires Native Linux x86_64 (code=13)",
            ),
            (
                r#"{"error":{"message":"resize requires the native Linux VMM","type":"UnsupportedError","code":"unsupported"}}"#,
                "resize requires the native Linux VMM",
            ),
            (
                r#"{"statusCode":501,"error":"Not Implemented","message":"CPU resize requires Native Linux x86_64"}"#,
                "CPU resize requires Native Linux x86_64",
            ),
        ];

        for (body, expected) in cases {
            let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
            let bx = rest_box_for(listener.local_addr().unwrap().port(), "resize-box");
            let server = tokio::spawn(serve_resize_reply(listener, 501, "application/json", body));
            let err = bx
                .resize(crate::ResizeOptions {
                    cpus: Some(2.0),
                    ..Default::default()
                })
                .await
                .unwrap_err();
            server.await.unwrap();
            match err {
                BoxliteError::Unsupported(msg) => assert_eq!(msg, expected),
                other => panic!("expected Unsupported({expected:?}), got {other:?}"),
            }
        }
    }

    #[tokio::test]
    async fn resize_falls_back_on_unstructured_501_and_unrouted_404() {
        let fallback_cases = [
            (501, "text/plain", ""),
            (501, "text/plain", "Not Implemented"),
            (
                501,
                "application/json",
                r#"{"code":"unsupported","message":"   "}"#,
            ),
            (404, "text/plain", ""),
            (
                404,
                "application/json",
                r#"{"statusCode":404,"message":"Cannot POST /v1/boxes/resize-box/resize","error":"Not Found"}"#,
            ),
        ];

        for (status, content_type, body) in fallback_cases {
            let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
            let bx = rest_box_for(listener.local_addr().unwrap().port(), "resize-box");
            let server = tokio::spawn(serve_resize_reply(listener, status, content_type, body));
            let err = bx
                .resize(crate::ResizeOptions {
                    cpus: Some(2.0),
                    ..Default::default()
                })
                .await
                .unwrap_err();
            server.await.unwrap();
            match err {
                BoxliteError::Unsupported(msg) => {
                    assert_eq!(msg, "server does not support box resize")
                }
                other => panic!("expected Unsupported fallback for HTTP {status}, got {other:?}"),
            }
        }

        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let bx = rest_box_for(listener.local_addr().unwrap().port(), "resize-box");
        let server = tokio::spawn(serve_resize_reply(
            listener,
            404,
            "application/json",
            r#"{"code":"not_found","message":"box resize-box not found"}"#,
        ));
        let err = bx
            .resize(crate::ResizeOptions {
                cpus: Some(2.0),
                ..Default::default()
            })
            .await
            .unwrap_err();
        server.await.unwrap();
        match err {
            BoxliteError::NotFound(msg) => assert_eq!(msg, "box resize-box not found"),
            other => panic!("expected NotFound for structured 404, got {other:?}"),
        }
    }

    mod agents;
}
