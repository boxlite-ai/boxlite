//! Exercise the real token read, tunnel handshake and session registry without a VM.
use super::*;
use crate::litebox::{
    BoxCommand, BoxConnection, BoxTunnel, CopyOptions, ExecResult, ExecStdout, Execution, LiteBox,
    SshConfig, SshStatus, SyncExecResult, TunnelOptions,
};
use crate::metrics::BoxMetrics;
use crate::runtime::backend::ExecBackend;
use crate::runtime::options::{BoxArchive, CloneOptions, ExportOptions};
use crate::runtime::types::BoxInfo;
use std::{any::Any, net::SocketAddr, path::Path};
use tokio::{net::UnixStream, sync::mpsc};

struct Guest {
    id: BoxID,
    token: String,
    sockets: mpsc::UnboundedSender<UnixStream>,
}

fn guest(token: String) -> (Agents, mpsc::UnboundedReceiver<UnixStream>) {
    let (sockets, rx) = mpsc::unbounded_channel();
    let guest = Arc::new(Guest {
        id: crate::BoxIDMint::mint(),
        token,
        sockets,
    });
    (Agents::new(guest.clone(), guest, &Default::default()), rx)
}

#[async_trait]
impl BoxNetworkBackend for Guest {
    async fn tunnel(&self, target: SocketAddr, _: TunnelOptions) -> BoxliteResult<BoxTunnel> {
        assert_eq!(
            target,
            format!("{}:47098", crate::net::constants::GUEST_IP)
                .parse::<SocketAddr>()
                .unwrap()
        );
        let sockets = self.sockets.clone();
        Ok(BoxTunnel::new(None, move || {
            let sockets = sockets.clone();
            async move {
                let (client, server) = UnixStream::pair()?;
                sockets.send(server).unwrap();
                Ok(BoxConnection::new(client))
            }
        }))
    }
}

struct TokenRead;
#[async_trait]
impl ExecBackend for TokenRead {
    async fn signal(&mut self, _: &str, _: i32) -> BoxliteResult<()> {
        unreachable!()
    }
    async fn resize_tty(&mut self, _: &str, _: u32, _: u32, _: u32, _: u32) -> BoxliteResult<()> {
        unreachable!()
    }
}

#[async_trait]
impl BoxBackend for Guest {
    fn as_any_arc(self: Arc<Self>) -> Arc<dyn Any + Send + Sync> {
        self
    }
    fn id(&self) -> &BoxID {
        &self.id
    }
    fn name(&self) -> Option<&str> {
        None
    }
    async fn info(&self) -> BoxliteResult<BoxInfo> {
        let now = chrono::Utc::now();
        Ok(BoxInfo {
            id: self.id.clone(),
            name: None,
            status: crate::BoxStatus::Running,
            created_at: now,
            last_updated: now,
            pid: None,
            image: "debian".into(),
            cpus: 1.,
            memory_mib: 1024,
            disk_size_gb: None,
            network_rate_limit: None,
            privileged: None,
            vmm: None,
            network: None,
            labels: Default::default(),
            auto_stop: 0,
            auto_delete: 0,
            auto_resume: false,
            health_status: Default::default(),
            exit_code: None,
            started_at: None,
            last_activity_at: None,
            resolved_image: None,
        })
    }
    async fn exec(&self, command: BoxCommand) -> BoxliteResult<Execution> {
        assert_eq!(command.command, "sh");
        assert!(command.args[1].contains("boxlite.token"));
        let (output, rx) = mpsc::unbounded_channel();
        output.send(self.token.clone()).unwrap();
        let (result, exit) = mpsc::unbounded_channel();
        result
            .send(ExecResult {
                exit_code: 0,
                error_message: None,
            })
            .unwrap();
        Ok(Execution::new(
            "token".into(),
            Box::new(TokenRead),
            exit,
            None,
            Some(ExecStdout::new(rx)),
            None,
        ))
    }
    async fn start(&self, _: Option<crate::litebox::state::BootLimits>) -> BoxliteResult<()> {
        unreachable!()
    }
    async fn stop(&self) -> BoxliteResult<()> {
        unreachable!()
    }
    async fn run_sync(&self, _: BoxCommand, _: Option<usize>) -> BoxliteResult<SyncExecResult> {
        unreachable!()
    }
    async fn list_executions(&self) -> BoxliteResult<Vec<crate::ExecutionInfo>> {
        unreachable!()
    }
    async fn get_execution(&self, _: &str) -> BoxliteResult<Execution> {
        unreachable!()
    }
    async fn metrics(&self) -> BoxliteResult<BoxMetrics> {
        unreachable!()
    }
    async fn copy_into(&self, _: &Path, _: &str, _: CopyOptions) -> BoxliteResult<()> {
        unreachable!()
    }
    async fn copy_out(&self, _: &str, _: &Path, _: CopyOptions) -> BoxliteResult<()> {
        unreachable!()
    }
    async fn copy_in_stream(
        self: Arc<Self>,
        _: boxlite_shared::BoxByteStream,
        _: String,
        _: CopyOptions,
    ) -> BoxliteResult<()> {
        unreachable!()
    }
    async fn copy_out_stream(
        self: Arc<Self>,
        _: String,
        _: CopyOptions,
    ) -> BoxliteResult<boxlite_shared::BoxByteStream> {
        unreachable!()
    }
    async fn clone_box(&self, _: CloneOptions, _: Option<String>) -> BoxliteResult<LiteBox> {
        unreachable!()
    }
    async fn clone_boxes(
        &self,
        _: CloneOptions,
        _: usize,
        _: Vec<String>,
    ) -> BoxliteResult<Vec<LiteBox>> {
        unreachable!()
    }
    async fn export_box(&self, _: ExportOptions, _: &Path) -> BoxliteResult<BoxArchive> {
        unreachable!()
    }
    async fn ssh_configure(&self, _: SshConfig) -> BoxliteResult<SshStatus> {
        unreachable!()
    }
    async fn ssh_status(&self) -> BoxliteResult<SshStatus> {
        unreachable!()
    }
    async fn ssh_disable(&self) -> BoxliteResult<SshStatus> {
        unreachable!()
    }
}

async fn accept(rx: &mut mpsc::UnboundedReceiver<UnixStream>) -> WebSocketStream<UnixStream> {
    #[allow(clippy::result_large_err)]
    let mut ws = tokio_tungstenite::accept_hdr_async(
        rx.recv().await.unwrap(),
        |req: &tokio_tungstenite::tungstenite::handshake::server::Request, response| {
            assert_eq!(
                req.headers()["authorization"].to_str().unwrap(),
                format!("Bearer {}", "a".repeat(64))
            );
            Ok(response)
        },
    )
    .await
    .unwrap();
    let init = receive(&mut ws, "initialize").await;
    write(&mut ws, json!({"id":init["id"],"result":{}})).await;
    receive(&mut ws, "initialized").await;
    ws
}

#[tokio::test]
async fn invalid_tokens_never_open_a_tunnel() {
    for token in [String::new(), "a".repeat(63), "g".repeat(64)] {
        let (agents, mut rx) = guest(token);
        let err = attach(&agents, None, &Default::default())
            .await
            .unwrap_err();
        assert!(err.to_string().contains("invalid service token"));
        assert!(rx.try_recv().is_err());
    }
}

#[tokio::test]
async fn session_reuse_is_scoped_to_the_box_and_disconnect_requires_lookup() {
    let (agents, mut rx) = guest("a".repeat(64));
    let options = AgentCreateOptions::default();
    let create = async {
        let mut ws = accept(&mut rx).await;
        let start = receive(&mut ws, "thread/start").await;
        assert_eq!(start["params"]["sandbox"], "danger-full-access");
        write(
            &mut ws,
            json!({"id":start["id"],"result":{"thread":{"id":THREAD},"model":"selected"}}),
        )
        .await;
        ws
    };
    let (new, ws) = tokio::join!(attach(&agents, None, &options), create);
    let agent = new.unwrap();
    assert_eq!(agent.id(), AGENT);
    assert_eq!(agent.implementation(), "codex");
    assert_eq!(agent.config().unwrap().model.as_deref(), Some("selected"));
    assert!(
        agent
            .capabilities()
            .unwrap()
            .operations
            .contains(&"turn.steer".to_string())
    );
    let same = attach(&agents, Some(AGENT), &options).await.unwrap();
    assert!(Arc::ptr_eq(&same.backend, &agent.backend));
    assert!(rx.try_recv().is_err());

    let (other, mut other_rx) = guest("a".repeat(64));
    let reject = async {
        let mut ws = accept(&mut other_rx).await;
        let read = receive(&mut ws, "thread/read").await;
        assert_eq!(read["params"]["threadId"], THREAD);
        write(
            &mut ws,
            json!({"id":read["id"],"error":{"message":format!("thread not loaded: {THREAD}")}}),
        )
        .await;
    };
    let (missing, ()) = tokio::join!(attach(&other, Some(AGENT), &options), reject);
    assert!(matches!(missing, Err(BoxliteError::NotFound(_))));

    let mut events = agent.events(Default::default()).await.unwrap();
    drop(ws);
    assert!(events.next().await.unwrap().is_err());
    let resume = async {
        let mut ws = accept(&mut rx).await;
        let read = receive(&mut ws, "thread/read").await;
        assert_eq!(read["params"]["includeTurns"], false);
        write(
            &mut ws,
            json!({"id":read["id"],"result":{"thread":{"id":THREAD}}}),
        )
        .await;
        let resume = receive(&mut ws, "thread/resume").await;
        assert_eq!(resume["params"]["sandbox"], "danger-full-access");
        write(&mut ws,json!({"id":resume["id"],"result":{"thread":{"id":THREAD,"turns":[{"id":"busy","status":"inProgress"}]}}})).await;
        let read = receive(&mut ws, "thread/read").await;
        write(&mut ws,json!({"id":read["id"],"result":{"thread":{"id":THREAD,"turns":[{"id":"busy","status":"completed","items":[]}]}}})).await;
        let start = receive(&mut ws, "turn/start").await;
        write(
            &mut ws,
            json!({"id":start["id"],"result":{"turn":{"id":"new","status":"inProgress"}}}),
        )
        .await;
    };
    let consumer = async {
        let recovered = attach(&agents, Some(AGENT), &options).await.unwrap();
        assert!(!Arc::ptr_eq(&agent.backend, &recovered.backend));
        let turn = recovered.send("next", Default::default()).await.unwrap();
        assert_eq!(turn.state().unwrap().id, "new");
    };
    tokio::join!(consumer, resume);
}

#[tokio::test]
async fn disconnected_agents_do_not_consume_the_connection_budget() {
    let mut retained = Vec::new();
    for _ in 0..=MAX_CONNECTIONS {
        let (agents, mut rx) = guest("a".repeat(64));
        let options = AgentCreateOptions::default();
        let serve = async {
            let mut socket = accept(&mut rx).await;
            let start = receive(&mut socket, "thread/start").await;
            write(
                &mut socket,
                json!({"id":start["id"],"result":{"thread":{"id":THREAD}}}),
            )
            .await;
            socket
        };
        let connect = async {
            attach(&agents, None, &options)
                .await
                .expect("disconnected agents consumed connection budget")
        };
        let (agent, socket) = tokio::join!(connect, serve);
        let mut events = agent.events(Default::default()).await.unwrap();
        drop(socket);
        assert!(events.next().await.unwrap().is_err());
        retained.push(agent);
    }
}

#[tokio::test]
async fn stalled_read_closes_the_stream_and_get_reconnects() {
    let (agents, mut rx) = guest("a".repeat(64));
    let options = AgentCreateOptions::default();
    let start = async {
        let mut socket = accept(&mut rx).await;
        let request = receive(&mut socket, "thread/start").await;
        write(
            &mut socket,
            json!({"id":request["id"],"result":{"thread":{"id":THREAD}}}),
        )
        .await;
        socket
    };
    let (agent, mut socket) = tokio::join!(attach(&agents, None, &options), start);
    let agent = agent.unwrap();
    let mut events = agent.events(Default::default()).await.unwrap();
    let stall = async {
        receive(&mut socket, "thread/read").await;
        tokio::time::pause();
        tokio::time::advance(Duration::from_secs(31)).await;
    };
    let (result, _) = tokio::join!(agent.get_turn("pending"), stall);
    assert!(result.unwrap_err().to_string().contains("timed out"));
    let lost = tokio::time::timeout(Duration::from_secs(1), events.next())
        .await
        .expect("stalled connection kept the stream alive");
    assert!(lost.unwrap().is_err());
    tokio::time::resume();
    let reopen = async {
        let mut ws = accept(&mut rx).await;
        let read = receive(&mut ws, "thread/read").await;
        assert_eq!(read["params"]["threadId"], THREAD);
        write(
            &mut ws,
            json!({"id":read["id"],"result":{"thread":{"id":THREAD}}}),
        )
        .await;
    };
    let (fresh, ()) = tokio::join!(attach(&agents, Some(AGENT), &options), reopen);
    assert!(!Arc::ptr_eq(&agent.backend, &fresh.unwrap().backend));
}
