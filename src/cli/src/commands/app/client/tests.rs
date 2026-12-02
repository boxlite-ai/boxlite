use std::sync::{Arc, Mutex};

use axum::{Router, body::Bytes, http::HeaderMap};
use reqwest::{Body, Client, Method, StatusCode};
use tokio::net::TcpListener;

use super::send;

type Requests = Arc<Mutex<Vec<(Method, HeaderMap, Bytes)>>>;

/// Return each failure in sequence, then accept subsequent requests.
async fn platform(failures: &'static [u16]) -> (String, Requests) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/deployments", listener.local_addr().unwrap());
    let requests = Requests::default();
    let received = requests.clone();
    let app = Router::new().fallback(move |method: Method, headers: HeaderMap, body: Bytes| {
        let mut received = received.lock().unwrap();
        let code = failures.get(received.len()).copied().unwrap_or(200);
        let status = StatusCode::from_u16(code).unwrap();
        received.push((method, headers, body));
        async move { (status, [("retry-after", "0")]) }
    });
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (url, requests)
}

#[tokio::test]
async fn gateway_failures_retry_get_and_replay_keyed_post() {
    let client = Client::new();
    let (url, get_requests) = platform(&[502, 503, 504]).await;
    let response = send(client.get(url)).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(get_requests.lock().unwrap().len(), 4);

    let (url, post_requests) = platform(&[502, 503, 504]).await;
    let post = client
        .post(url)
        .header("idempotency-key", "release-42")
        .body("release");
    assert_eq!(send(post).await.unwrap().status(), StatusCode::OK);
    let requests = post_requests.lock().unwrap();
    assert_eq!(requests.len(), 4);
    for (method, headers, body) in requests.iter() {
        assert_eq!(method, Method::POST);
        assert_eq!(headers["idempotency-key"], "release-42");
        assert_eq!(body.as_ref(), b"release");
    }
}

#[tokio::test]
async fn unkeyed_post_retries_rate_limits_but_returns_gateway_errors() {
    let client = Client::new();
    let (url, requests) = platform(&[429]).await;
    let response = send(client.post(url)).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(requests.lock().unwrap().len(), 2);

    let (url, requests) = platform(&[503]).await;
    let error = send(client.post(url)).await.unwrap_err();
    assert!(error.to_string().contains("503"));
    assert_eq!(requests.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn streaming_body_is_sent_once_even_when_rate_limited() {
    let (url, requests) = platform(&[429]).await;
    let stream = futures::stream::iter([Ok::<_, std::io::Error>("archive")]);
    let post = Client::new().post(url).body(Body::wrap_stream(stream));
    assert!(send(post).await.unwrap_err().to_string().contains("429"));
    let received = requests.lock().unwrap();
    assert_eq!(received.len(), 1);
    assert_eq!(received[0].2.as_ref(), b"archive");
}

#[tokio::test]
async fn returns_last_failure_after_three_retries() {
    let (url, requests) = platform(&[502, 503, 504, 429]).await;
    let error = send(Client::new().get(url)).await.unwrap_err();
    assert!(error.to_string().contains("429"));
    assert_eq!(requests.lock().unwrap().len(), 4);
}
