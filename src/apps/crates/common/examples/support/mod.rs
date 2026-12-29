use http_body_util::{BodyExt, Full, Limited};
use hyper::{
    Request, Response,
    body::{Bytes, Incoming},
    server::conn::http1,
    service::service_fn,
};
use hyper_util::rt::TokioIo;
use serde_json::Value;
use std::{convert::Infallible, env, net::SocketAddr};
use tokio::{net::TcpListener, sync::mpsc};

pub type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

pub async fn receive(listener: TcpListener, tx: mpsc::Sender<Value>) {
    while let Ok((stream, _)) = listener.accept().await {
        let tx = tx.clone();
        tokio::spawn(async move {
            let service = service_fn(move |req: Request<Incoming>| {
                let tx = tx.clone();
                async move {
                    let mut response = Response::new(Full::new(Bytes::from_static(b"{}")));
                    let data = Limited::new(req.into_body(), 1024 * 1024).collect().await;
                    let body = data
                        .ok()
                        .and_then(|v| serde_json::from_slice(&v.to_bytes()).ok());
                    if body.is_none_or(|payload| tx.try_send(payload).is_err()) {
                        *response.status_mut() = hyper::StatusCode::BAD_REQUEST;
                    }
                    response.headers_mut().insert(
                        "content-type",
                        hyper::header::HeaderValue::from_static("application/json"),
                    );
                    Ok::<_, Infallible>(response)
                }
            });
            let _ = http1::Builder::new()
                .serve_connection(TokioIo::new(stream), service)
                .await;
        });
    }
}

pub fn gather(body: &Value, field: &str, out: &mut Vec<Value>) {
    match body {
        Value::Object(map) => {
            for (key, v) in map {
                if key == field {
                    out.extend(v.as_array().unwrap().iter().cloned());
                } else {
                    gather(v, field, out);
                }
            }
        }
        Value::Array(items) => {
            for v in items {
                gather(v, field, out);
            }
        }
        _ => {}
    }
}

pub fn local_endpoint(url: &str) -> Result<()> {
    let parsed = reqwest::Url::parse(url)?;
    if parsed.scheme() != "http" || parsed.host_str() != Some("127.0.0.1") {
        return Err("only loopback OTLP endpoints accepted".into());
    }
    Ok(())
}

pub async fn sink() -> Result<(String, mpsc::Receiver<Value>, tokio::task::JoinHandle<()>)> {
    let external = env::var("CP_OTLP_URL").ok();
    let addr: SocketAddr = if external.is_some() {
        format!("0.0.0.0:{}", env::var("CP_OTLP_SINK_PORT")?.parse::<u16>()?).parse()?
    } else {
        "127.0.0.1:0".parse()?
    };
    let listener = TcpListener::bind(addr).await?;
    let endpoint = external.unwrap_or(format!("http://{}", listener.local_addr()?));
    local_endpoint(&endpoint)?;
    let (tx, rx) = mpsc::channel(64);
    let receiver = tokio::spawn(receive(listener, tx));

    Ok((endpoint, rx, receiver))
}
