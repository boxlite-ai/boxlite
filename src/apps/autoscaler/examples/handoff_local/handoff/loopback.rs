//! The only Cloud implementation in this example owns its loopback listener.
//! There is no endpoint override, credential lookup or external fallback.
use super::{Cloud, Order, Result};
use cp_common::{error::Kind, telemetry::Stage};
use cp_http::Client;
use http_body_util::{BodyExt, Full, Limited};
use hyper::{
    Method, Request, Response,
    body::{Bytes, Incoming},
    server::conn::http1,
    service::service_fn,
};
use hyper_util::rt::TokioIo;
use std::{
    io,
    sync::{Arc, Mutex},
};
use tokio::{net::TcpListener, task::JoinHandle};

#[derive(Default)]
struct History {
    submissions: Vec<Order>,
    lookups: Vec<String>,
}

pub(super) struct Local {
    client: Client,
    history: Arc<Mutex<History>>,
    task: JoinHandle<()>,
}

impl Drop for Local {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl Local {
    pub(super) async fn start(drop_reply: bool) -> Result<Self> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let client = Client::local(
            &format!("http://{}", listener.local_addr()?),
            Default::default(),
        )?;
        let history = Arc::new(Mutex::new(History::default()));
        let state = history.clone();
        let task = tokio::spawn(async move {
            while let Ok((socket, _)) = listener.accept().await {
                let server = service_fn(|request| respond(request, state.clone(), drop_reply));
                // Returning an error after recording a POST closes the socket
                // before the client sees any response headers.
                let _ = http1::Builder::new()
                    .serve_connection(TokioIo::new(socket), server)
                    .await;
            }
        });
        Ok(Self {
            client,
            history,
            task,
        })
    }

    pub(super) async fn finish(self, order: &Order, dropped: bool) -> Result<()> {
        self.client.close().await?;
        let history = self.history.lock().unwrap();
        assert_eq!(history.submissions, std::slice::from_ref(order));
        assert_eq!(history.lookups.len(), usize::from(dropped));
        if dropped {
            assert_eq!(history.lookups[0], order.request_id);
        }
        Ok(())
    }
}

impl Cloud for Local {
    async fn submit(&self, order: &Order) -> Result<Option<Order>> {
        let body = serde_json::to_vec(order)?;
        let sent = self
            .client
            .send(
                Method::POST,
                &["requests", &order.request_id],
                &[],
                Some((body.into(), "application/json")),
                Stage::Scale,
            )
            .await;
        let outcome = match sent {
            Ok(response) => response.json::<Order>().await,
            Err(err) => Err(err),
        };
        match outcome {
            Ok(receipt) => Ok(Some(receipt)),
            Err(err) if err.kind() == Kind::UnknownWrite => Ok(None),
            Err(err) => Err(err.into()),
        }
    }

    async fn lookup(&self, request_id: &str) -> Result<Option<Order>> {
        Ok(self
            .client
            .get(&["requests", request_id])
            .await?
            .json()
            .await?)
    }
}

async fn respond(
    request: Request<Incoming>,
    state: Arc<Mutex<History>>,
    drop_reply: bool,
) -> io::Result<Response<Full<Bytes>>> {
    let (parts, body) = request.into_parts();
    let id = parts
        .uri
        .path()
        .strip_prefix("/requests/")
        .ok_or_else(|| io::Error::other("path"))?;
    let bytes = Limited::new(body, 8192)
        .collect()
        .await
        .map_err(io::Error::other)?
        .to_bytes();
    let mut history = state.lock().unwrap();
    let receipt = match parts.method {
        Method::POST => {
            let order: Order = serde_json::from_slice(&bytes)?;
            if order.request_id != id {
                return Err(io::Error::other("request ID mismatch"));
            }
            history.submissions.push(order.clone());
            if drop_reply {
                return Err(io::Error::other("simulated response loss"));
            }
            Some(order)
        }
        Method::GET => {
            history.lookups.push(id.to_owned());
            history
                .submissions
                .iter()
                .find(|r| r.request_id == id)
                .cloned()
        }
        _ => return Err(io::Error::other("method")),
    };
    Ok(Response::new(Full::new(
        serde_json::to_vec(&receipt)?.into(),
    )))
}
