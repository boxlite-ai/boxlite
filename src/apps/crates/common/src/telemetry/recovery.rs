//! A failed batch must not prevent delivery after the sink returns.
use super::*;
use bytes::Bytes;
use http_body_util::{BodyExt, Full};
use hyper::{Request, Response, body::Incoming, server::conn::http1, service::service_fn};
use hyper_util::rt::TokioIo;

#[tokio::test]
async fn export_resumes_after_unavailable_sink() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let seen = Arc::new(AtomicU64::new(0));
    let attempts = seen.clone();
    // No response until all three signals have reached the receiver.
    let barrier = Arc::new(tokio::sync::Barrier::new(3));
    let sink = tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let attempts = attempts.clone();
            let barrier = barrier.clone();
            let service = service_fn(move |req: Request<Incoming>| {
                let attempts = attempts.clone();
                let barrier = barrier.clone();
                async move {
                    let _ = req.collect().await?;
                    let n = attempts.fetch_add(1, Ordering::Relaxed);
                    if n < 3 {
                        barrier.wait().await;
                    }
                    Ok::<_, hyper::Error>(
                        Response::builder()
                            .status(if n < 3 { 503 } else { 200 })
                            .body(Full::new(Bytes::from_static(b"{}")))
                            .unwrap(),
                    )
                }
            });
            tokio::spawn(http1::Builder::new().serve_connection(TokioIo::new(stream), service));
        }
    });
    let (tel, worker) = Telemetry::init(Service::Runner, &url, 1000, 2).unwrap();
    tel.start(Stage::Start, None).finish(Outcome::Error);
    tokio::time::timeout(Duration::from_secs(5), async {
        while tel.stats().failed_exports < 3 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    tel.start(Stage::Start, None).finish(Outcome::Ok);
    worker.shutdown(Duration::from_secs(5)).await.unwrap();
    assert_eq!(seen.load(Ordering::Relaxed), 6);
    assert_eq!(
        tel.stats(),
        Stats {
            failed_exports: 3,
            dropped: 0
        }
    );
    sink.abort();
}
