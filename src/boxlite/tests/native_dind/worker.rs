//! One isolated runtime per local Docker acceptance scene.
use anyhow::{Context, Result, bail, ensure};
use boxlite::experimental::custom_kernel::{self, KernelFormat, KernelOptions};
use boxlite::experimental::{ExperimentalFeature, RuntimeBuilder, native_vmm};
use boxlite::runtime::options::{BoxliteOptions, NetworkSpec, RootfsSpec};
use boxlite::{BoxCommand, BoxOptions, BoxStatus, LiteBox};
use futures::{Stream, StreamExt};
use serde_json::{Value, json};
use std::io::BufRead;
use std::path::PathBuf;
use std::time::Duration;

const NAME: &str = "native-dind";

fn options(request: &Value) -> Result<BoxOptions> {
    let mut options = BoxOptions {
        rootfs: RootfsSpec::Image(request["image"].as_str().context("image")?.into()),
        cpus: Some(2.0),
        memory_mib: Some(2048),
        disk_size_gb: Some(10),
        inbound_network: NetworkSpec::default(),
        env: vec![("DOCKER_TLS_CERTDIR".into(), String::new())],
        entrypoint: Some(vec!["sh".into(), "-c".into()]),
        cmd: Some(vec!["exec tail -f /dev/null".into()]),
        auto_delete: Some(0),
        auto_stop: Some(0),
        detach: true,
        ..Default::default()
    };
    if let Some(proxy) = request["download_proxy"].as_str() {
        for key in ["HTTP_PROXY", "HTTPS_PROXY", "http_proxy", "https_proxy"] {
            options.env.push((key.into(), proxy.into()));
        }
        for key in ["NO_PROXY", "no_proxy"] {
            options.env.push((key.into(), "localhost,127.0.0.1".into()));
        }
    }
    options.advanced.set_privileged(true);
    native_vmm::configure(&mut options);
    custom_kernel::configure(
        &mut options,
        KernelOptions::new(std::env::var_os("VMM_KERNEL").context("VMM_KERNEL")?)
            .with_format(KernelFormat::Elf),
    );
    Ok(options)
}

async fn drain(mut stream: impl Stream<Item = String> + Unpin) -> String {
    let mut text = String::new();
    while let Some(chunk) = stream.next().await {
        text.push_str(&chunk);
    }
    text
}

async fn execute(bx: &LiteBox, request: &Value) -> Result<Value> {
    let command = request["command"].as_str().context("command")?;
    let timeout = request["timeout"].as_u64().context("timeout")?;
    let mut exec = bx
        .exec(
            BoxCommand::new("sh")
                .args(["-c", &format!("set -eu; {command}")])
                .timeout(Duration::from_secs(timeout)),
        )
        .await?;
    let stdout = exec.stdout().context("stdout")?;
    let stderr = exec.stderr().context("stderr")?;
    let (stdout, stderr) = tokio::join!(drain(stdout), drain(stderr));
    let code = exec.wait().await?.exit_code;
    Ok(json!({"code": code, "stdout": stdout, "stderr": stderr}))
}

struct Worker {
    runtime: boxlite::BoxliteRuntime,
    current: Option<LiteBox>,
    home: PathBuf,
}

impl Worker {
    async fn stop(&mut self) -> Result<()> {
        let bx = match self.current.take() {
            Some(bx) => Some(bx),
            None => self.runtime.get(NAME).await?,
        };
        if let Some(bx) = bx {
            if bx.info().await?.status.is_active() {
                bx.stop().await?;
            }
            let status = bx.info().await?.status;
            ensure!(
                matches!(
                    status,
                    BoxStatus::Stopped | BoxStatus::Configured | BoxStatus::Failed
                ),
                "unexpected cleanup status {status:?}"
            );
        }
        Ok(())
    }

    async fn dispatch(&mut self, request: &Value) -> Result<Value> {
        match request["operation"].as_str() {
            Some("identity") => Ok(json!({
                "host_os": "Linux",
                "host_arch": std::env::consts::ARCH,
                "pid": std::process::id(),
                "home": self.home,
            })),
            Some("create") => {
                ensure!(self.current.is_none(), "Box already created");
                let bx = self
                    .runtime
                    .create(options(request)?, Some(NAME.into()))
                    .await?;
                let bx = self.current.insert(bx);
                bx.start().await?;
                Ok(json!({"box":bx.id().as_str()}))
            }
            Some("exec" | "remove") => {
                let bx = self.current.as_ref().context("missing Box")?;
                ensure!(request["box"] == bx.id().as_str(), "wrong Box");
                if request["operation"] == "exec" {
                    return execute(bx, request).await;
                }
                self.runtime.remove(bx.id().as_str(), true).await?;
                self.current = None;
                Ok(Value::Null)
            }
            Some("close") => {
                self.stop().await?;
                Ok(json!({"stopped":true}))
            }
            _ => bail!("unsupported Docker operation"),
        }
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    ensure!(
        cfg!(all(target_os = "linux", target_arch = "x86_64")),
        "Native Docker acceptance requires Linux x86_64"
    );
    let home = PathBuf::from(std::env::args_os().nth(1).context("home")?);
    let runtime = RuntimeBuilder::new(BoxliteOptions {
        home_dir: home.clone(),
        ..Default::default()
    })
    .enable(ExperimentalFeature::CustomKernel)
    .enable(ExperimentalFeature::NativeVmm)
    .build()?;
    let mut worker = Worker {
        runtime,
        current: None,
        home,
    };
    for line in std::io::stdin().lock().lines() {
        let req: Value = serde_json::from_str(&line?)?;
        let response = match worker.dispatch(&req).await {
            Ok(result) => json!({"id":req["id"],"result":result}),
            Err(err) => json!({"id":req["id"],"error":format!("{err:#}")}),
        };
        println!("{response}");
        if req["operation"] == "close" {
            return Ok(());
        }
    }
    worker.stop().await
}

#[cfg(all(test, target_os = "linux", target_arch = "x86_64"))]
#[tokio::test]
async fn close_preserves_a_failed_start() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let home = dir.path().join("home");
    let runtime = boxlite::BoxliteRuntime::new(BoxliteOptions {
        home_dir: home.clone(),
        ..Default::default()
    })?;
    let options = BoxOptions {
        rootfs: RootfsSpec::RootfsPath(dir.path().join("missing").display().to_string()),
        auto_delete: Some(0),
        ..Default::default()
    };
    let bx = runtime.create(options, Some(NAME.into())).await?;
    bx.start()
        .await
        .expect_err("missing rootfs must prevent boot");
    assert_eq!(bx.info().await?.status, boxlite::BoxStatus::Failed);

    let mut worker = Worker {
        runtime,
        current: Some(bx),
        home,
    };
    worker.stop().await?;
    // Recovery looks up the persisted Box after the original handle is gone.
    worker.stop().await?;
    assert_eq!(
        worker.runtime.get_info(NAME).await?.unwrap().status,
        boxlite::BoxStatus::Failed
    );
    Ok(())
}
