use crate::cli::GlobalFlags;
use crate::terminal::StreamManager;
use boxlite::AttachOptions;
use clap::Args;

#[derive(Args, Debug)]
pub struct AttachArgs {
    /// Box ID or name
    pub target_box: String,
    /// Execution ID from `boxlite top`
    pub execution_id: String,
    /// Attach without sending stdin
    #[arg(long)]
    pub no_stdin: bool,
}

pub async fn execute(args: AttachArgs, global: &GlobalFlags) -> anyhow::Result<i32> {
    let rt = global.create_runtime()?;
    let bx = rt
        .get(&args.target_box)
        .await?
        .ok_or_else(|| anyhow::anyhow!("No such box: {}", args.target_box))?;
    let info = bx
        .executions()
        .list()
        .await?
        .into_iter()
        .find(|item| item.execution_id == args.execution_id && item.status == "running")
        .ok_or_else(|| anyhow::anyhow!("No such execution: {}", args.execution_id))?;
    let options = AttachOptions::execution(&args.execution_id);
    let options = if args.no_stdin {
        options.read_only()
    } else {
        options
    };
    let mut handle = bx.attach(options).await?;
    let code = StreamManager::new(&mut handle, !args.no_stdin, info.tty)
        .start()
        .await?;
    let _ = rt.shutdown(None).await;
    Ok(crate::util::to_shell_exit_code(code))
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{Json, Router, http::StatusCode, routing::get};
    use std::sync::{Arc, Mutex};

    const BOX_ID: &str = "01HJK4TNRPQSXYZ8WM6NCVT9R6";

    /// A REST server whose only session is `exec-1`, listed with `status`.
    async fn inventory_server(
        status: &'static str,
    ) -> (String, Arc<Mutex<Vec<String>>>, tokio::task::JoinHandle<()>) {
        let requests = Arc::new(Mutex::new(Vec::new()));
        let recorded = Arc::clone(&requests);
        let app = Router::new()
            .route(
                "/v1/boxes/{id}",
                get(|| async {
                    Json(serde_json::json!({
                        "box_id": BOX_ID, "name": "stub", "status": "running",
                        "created_at": "2026-01-01T00:00:00Z", "updated_at": "2026-01-01T00:00:00Z",
                        "pid": null, "image": "alpine:latest", "cpus": 1, "memory_mib": 512,
                        "auto_stop": 0, "auto_delete": 0, "auto_resume": true,
                    }))
                }),
            )
            .route(
                "/v1/boxes/{id}/executions",
                get(move || async move {
                    Json(serde_json::json!({"executions": [{
                        "execution_id": "exec-1", "argv": ["sh"], "started_at": 1,
                        "tty": false, "is_main_session": false, "status": status,
                    }]}))
                }),
            )
            .route(
                "/v1/boxes/{id}/executions/{exec_id}/attach",
                get(|| async { StatusCode::NOT_FOUND }),
            )
            .layer(axum::middleware::from_fn(
                move |request: axum::extract::Request, next: axum::middleware::Next| {
                    recorded
                        .lock()
                        .unwrap()
                        .push(request.uri().path().to_string());
                    async move { next.run(request).await }
                },
            ));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        (format!("http://{address}"), requests, server)
    }

    async fn attach_error(status: &'static str) -> (anyhow::Error, Vec<String>) {
        let (url, requests, server) = inventory_server(status).await;
        let home = tempfile::TempDir::new().unwrap();
        let global = GlobalFlags {
            debug: false,
            home: Some(home.path().to_path_buf()),
            registry: vec![],
            config: None,
            url: Some(url),
            profile: None,
            context_source: None,
            selected_context: None,
            path_prefix: None,
            experimental_features: Default::default(),
        };
        let args = AttachArgs {
            target_box: BOX_ID.to_string(),
            execution_id: "exec-1".to_string(),
            no_stdin: true,
        };
        let error = execute(args, &global)
            .await
            .expect_err("the stub server cannot attach");
        server.abort();
        (error, requests.lock().unwrap().clone())
    }

    #[tokio::test]
    async fn attach_admits_only_listed_running_executions() {
        let (error, requests) = attach_error("completed").await;
        assert!(
            error.to_string().contains("No such execution: exec-1"),
            "completed entry: {error}"
        );
        assert!(
            requests.iter().all(|path| !path.ends_with("/attach")),
            "completed entry: {requests:?}"
        );

        let (error, requests) = attach_error("running").await;
        assert!(
            !error.to_string().contains("No such execution"),
            "running entry: {error}"
        );
        assert!(
            requests.iter().any(|path| path.ends_with("/attach")),
            "running entry: {requests:?}"
        );
    }
}
