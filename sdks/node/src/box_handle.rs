use std::sync::Arc;

use boxlite::{
    BoxCommand, BoxResources, BoxliteError, CloneOptions, ExportOptions, LiteBox, ResizeOptions,
};
use napi::bindgen_prelude::*;
use napi_derive::napi;

#[napi(object)]
#[derive(Clone, Debug, Default)]
pub struct JsResizeOptions {
    pub cpus: Option<f64>,
    #[napi(js_name = "memoryMib")]
    pub memory_mib: Option<u32>,
    #[napi(js_name = "diskSizeGb")]
    pub disk_size_gb: Option<i64>,
}

#[napi(object)]
#[derive(Clone, Debug)]
pub struct JsBoxResources {
    #[napi(js_name = "diskSizeGb")]
    pub disk_size_gb: i64,
    #[napi(js_name = "memoryMib")]
    pub memory_mib: Option<u32>,
    #[napi(js_name = "requestedMemoryMib")]
    pub requested_memory_mib: Option<u32>,
    #[napi(js_name = "pluggedHotplugMemoryMib")]
    pub plugged_hotplug_memory_mib: Option<u32>,
    #[napi(js_name = "pendingMemoryMib")]
    pub pending_memory_mib: Option<u32>,
    pub cpus: Option<f64>,
    #[napi(js_name = "maxCpus")]
    pub max_cpus: u32,
}

impl From<BoxResources> for JsBoxResources {
    fn from(res: BoxResources) -> Self {
        Self {
            disk_size_gb: i64::try_from(res.disk_size_gb).unwrap_or(i64::MAX),
            memory_mib: res.memory_mib,
            requested_memory_mib: res.requested_memory_mib,
            plugged_hotplug_memory_mib: res.plugged_hotplug_memory_mib,
            pending_memory_mib: res.pending_memory_mib,
            cpus: res.cpus.map(|c| c.cores()),
            max_cpus: u32::from(res.max_cpus),
        }
    }
}

use crate::copy::{JsCopyOptions, into_copy_options};
use crate::exec::{JsExecution, JsSyncExecResult};
use crate::info::JsBoxInfo;
use crate::metrics::JsBoxMetrics;
use crate::mounts::JsMountHandle;
use crate::network::JsNetworkHandle;
use crate::snapshot_options::{JsCloneOptions, JsExportOptions};
use crate::snapshots::JsSnapshotHandle;
use crate::ssh::JsSshHandle;
use crate::util::map_err;

fn build_box_command(
    command: String,
    args: Option<Vec<String>>,
    env: Option<Vec<Vec<String>>>,
    tty: bool,
    user: Option<String>,
    timeout_secs: Option<f64>,
    working_dir: Option<String>,
) -> Result<BoxCommand> {
    let mut cmd = BoxCommand::new(command);
    cmd = cmd.args(args.unwrap_or_default());

    if let Some(env_vars) = env {
        for env_var in env_vars {
            if env_var.len() == 2 {
                cmd = cmd.env(env_var[0].clone(), env_var[1].clone());
            }
        }
    }

    if tty {
        cmd = cmd.tty(true);
    }

    if let Some(user) = user {
        cmd = cmd.user(user);
    }

    if let Some(secs) = timeout_secs {
        cmd = cmd.timeout_seconds(secs).map_err(map_err)?;
    }

    if let Some(dir) = working_dir {
        cmd = cmd.working_dir(dir);
    }

    Ok(cmd)
}

fn parse_max_output_bytes(value: Option<f64>) -> Result<Option<usize>> {
    let Some(v) = value else {
        return Ok(None);
    };
    if !v.is_finite() || v.fract() != 0.0 || v < 0.0 || v > usize::MAX as f64 {
        return Err(map_err(BoxliteError::InvalidArgument(
            "max_output_bytes must be a finite non-negative integer".to_string(),
        )));
    }
    Ok(Some(v as usize))
}

/// Box handle for interacting with a running container.
///
/// Provides methods to execute commands, get status, and stop the box.
/// Each box runs in an isolated VM with its own rootfs and resources.
#[napi]
pub struct JsBox {
    pub(crate) handle: Arc<LiteBox>,
}

#[napi]
impl JsBox {
    /// Get the agent namespace without starting the Box.
    #[napi(getter)]
    pub fn agents(&self) -> crate::agents::JsAgents {
        crate::agents::JsAgents::from_core(self.handle.agents())
    }

    /// Get the box's unique identifier (ULID).
    #[napi(getter)]
    pub fn id(&self) -> String {
        self.handle.id().to_string()
    }

    /// Get the box's user-defined name (if set).
    #[napi(getter)]
    pub fn name(&self) -> Option<String> {
        self.handle.name().map(|s| s.to_string())
    }

    /// Get box metadata.
    #[napi]
    pub async fn info(&self) -> Result<JsBoxInfo> {
        let info = self.handle.info().await.map_err(map_err)?;
        Ok(JsBoxInfo::from(info))
    }

    /// Resize CPU, memory, and/or root disk (or query current resources).
    #[napi]
    pub async fn resize(&self, options: Option<JsResizeOptions>) -> Result<JsBoxResources> {
        let opts = match options {
            Some(opts) => {
                let disk_size_gb = match opts.disk_size_gb {
                    Some(v) if v < 0 => {
                        return Err(map_err(BoxliteError::InvalidArgument(
                            "diskSizeGb must be a non-negative integer".into(),
                        )));
                    }
                    Some(v) => Some(v as u64),
                    None => None,
                };
                ResizeOptions {
                    cpus: opts.cpus,
                    memory_mib: opts.memory_mib,
                    disk_size_gb,
                }
            }
            None => ResizeOptions::default(),
        };
        let res = self.handle.resize(opts).await.map_err(map_err)?;
        Ok(JsBoxResources::from(res))
    }

    /// Get the live execution namespace without starting the box.
    ///
    /// Usage: `await box.executions().list()`, `await box.executions().get(id)`.
    #[napi]
    pub fn executions(&self) -> crate::executions::JsExecutions {
        crate::executions::JsExecutions {
            handle: Arc::clone(&self.handle),
        }
    }

    /// Execute a command inside the box.
    ///
    /// # Arguments
    /// * `command` - Command to execute (path or name)
    /// * `args` - Command arguments (optional)
    /// * `env` - Environment variables as array of [key, value] tuples (optional)
    /// * `tty` - Enable TTY mode for interactive programs (optional, default: false)
    /// * `user` - Run as specified user (optional)
    /// * `timeoutSecs` - Execution timeout in seconds (optional)
    /// * `workingDir` - Working directory inside the container (optional)
    #[napi]
    #[allow(clippy::too_many_arguments)]
    pub async fn exec(
        &self,
        command: String,
        args: Option<Vec<String>>,
        env: Option<Vec<Vec<String>>>,
        tty: Option<bool>,
        user: Option<String>,
        timeout_secs: Option<f64>,
        working_dir: Option<String>,
    ) -> Result<JsExecution> {
        let handle = Arc::clone(&self.handle);
        let cmd = build_box_command(
            command,
            args,
            env,
            tty.unwrap_or(false),
            user,
            timeout_secs,
            working_dir,
        )?;

        let execution = handle.exec(cmd).await.map_err(map_err)?;

        Ok(JsExecution {
            execution: Arc::new(tokio::sync::Mutex::new(execution)),
        })
    }

    /// Execute a command synchronously inside the box and return collected output.
    ///
    /// # Arguments
    /// * `command` - Command to execute (path or name)
    /// * `args` - Command arguments (optional)
    /// * `env` - Environment variables as array of [key, value] tuples (optional)
    /// * `user` - Run as specified user (optional)
    /// * `timeoutSecs` - Execution timeout in seconds (optional)
    /// * `workingDir` - Working directory inside the container (optional)
    /// * `maxOutputBytes` - Maximum bytes to capture for stdout/stderr (optional)
    #[napi(js_name = "execSync")]
    #[allow(clippy::too_many_arguments)]
    pub async fn exec_sync(
        &self,
        command: String,
        args: Option<Vec<String>>,
        env: Option<Vec<Vec<String>>>,
        user: Option<String>,
        timeout_secs: Option<f64>,
        working_dir: Option<String>,
        max_output_bytes: Option<f64>,
    ) -> Result<JsSyncExecResult> {
        let limit = parse_max_output_bytes(max_output_bytes)?;
        let cmd = build_box_command(command, args, env, false, user, timeout_secs, working_dir)?;
        let handle = Arc::clone(&self.handle);

        let result = match limit {
            Some(max_bytes) => handle.exec_sync_with_limit(cmd, max_bytes).await,
            None => handle.exec_sync(cmd).await,
        }
        .map_err(map_err)?;

        Ok(JsSyncExecResult::from(result))
    }

    /// Get the snapshot handle for this box.
    #[napi(getter)]
    pub fn snapshot(&self) -> JsSnapshotHandle {
        JsSnapshotHandle {
            handle: Arc::clone(&self.handle),
        }
    }

    /// Get the SSH control handle for this box.
    ///
    /// Creating the handle never starts the VM; only `configure` may start it.
    #[napi(getter)]
    pub fn ssh(&self) -> JsSshHandle {
        JsSshHandle::from(self.handle.as_ref())
    }

    /// Get runtime directory mounts without starting the box.
    #[napi(getter)]
    pub fn mount(&self) -> JsMountHandle {
        JsMountHandle(self.handle.mount())
    }

    /// Get the network handle for this box.
    #[napi(getter)]
    pub fn network(&self) -> JsNetworkHandle {
        JsNetworkHandle {
            handle: Arc::clone(&self.handle),
        }
    }

    /// Clone this box, creating a new box with copied disks.
    #[napi(js_name = "cloneBox")]
    pub async fn clone_box(
        &self,
        options: Option<JsCloneOptions>,
        name: Option<String>,
    ) -> Result<JsBox> {
        let handle = Arc::clone(&self.handle);
        let opts: CloneOptions = options.map(Into::into).unwrap_or_default();
        let cloned = handle.clone_box(opts, name).await.map_err(map_err)?;
        Ok(JsBox {
            handle: Arc::new(cloned),
        })
    }

    /// Export this box as a portable `.boxlite` archive.
    #[napi]
    pub async fn export(&self, dest: String, options: Option<JsExportOptions>) -> Result<String> {
        let handle = Arc::clone(&self.handle);
        let opts: ExportOptions = options.map(Into::into).unwrap_or_default();
        let archive = handle
            .export(opts, std::path::Path::new(&dest))
            .await
            .map_err(map_err)?;
        Ok(archive.path().to_string_lossy().to_string())
    }

    /// Start or restart a stopped box.
    #[napi]
    pub async fn start(&self) -> Result<()> {
        self.handle.start().await.map_err(map_err)
    }

    /// Stop the box (preserves state for restart).
    #[napi]
    pub async fn stop(&self) -> Result<()> {
        self.handle.stop().await.map_err(map_err)
    }

    /// Get box metrics.
    #[napi]
    pub async fn metrics(&self) -> Result<JsBoxMetrics> {
        let metrics = self.handle.metrics().await.map_err(map_err)?;
        Ok(JsBoxMetrics::from(metrics))
    }

    /// Copy files from host into the box's container rootfs.
    #[napi(js_name = "copyIn")]
    pub async fn copy_in(
        &self,
        host_path: String,
        container_dest: String,
        options: Option<JsCopyOptions>,
    ) -> Result<()> {
        let opts = into_copy_options(options);

        self.handle
            .copy_into(std::path::Path::new(&host_path), &container_dest, opts)
            .await
            .map_err(map_err)
    }

    /// Copy files from the box's container rootfs to host.
    #[napi(js_name = "copyOut")]
    pub async fn copy_out(
        &self,
        container_src: String,
        host_dest: String,
        options: Option<JsCopyOptions>,
    ) -> Result<()> {
        let opts = into_copy_options(options);

        self.handle
            .copy_out(&container_src, std::path::Path::new(&host_dest), opts)
            .await
            .map_err(map_err)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_max_output_bytes_accepts_none_and_valid_integers() {
        assert_eq!(parse_max_output_bytes(None).unwrap(), None);
        assert_eq!(parse_max_output_bytes(Some(0.0)).unwrap(), Some(0));
        assert_eq!(parse_max_output_bytes(Some(1024.0)).unwrap(), Some(1024));
        assert_eq!(
            parse_max_output_bytes(Some(10_485_760.0)).unwrap(),
            Some(10_485_760)
        );
    }

    #[test]
    fn parse_max_output_bytes_rejects_invalid_numbers() {
        for invalid in [-1.0, 1.5, f64::NAN, f64::INFINITY, f64::NEG_INFINITY, 1e30] {
            let err = parse_max_output_bytes(Some(invalid)).unwrap_err();
            assert!(
                err.reason.contains("invalid argument"),
                "expected InvalidArgument for {invalid}, got: {}",
                err.reason
            );
        }
    }

    #[test]
    fn build_box_command_rejects_invalid_timeout() {
        let err = build_box_command(
            "echo".to_string(),
            None,
            None,
            false,
            None,
            Some(-1.0),
            None,
        )
        .unwrap_err();
        assert!(err.reason.contains("invalid argument"));
    }
}
