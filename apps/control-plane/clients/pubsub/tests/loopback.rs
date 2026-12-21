#[path = "../../http/tests/support/mod.rs"]
mod support;
use cp_common::error::Kind;
use cp_http::{Client as Http, Config};
use cp_pubsub::{Batch, Client, Message};
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};
use support::{Server, reply};

#[tokio::test]
async fn partial_publication_and_independent_consumer_ack() {
    let batch_no = AtomicUsize::new(0);
    let mut server=Server::start(move |request|{
        let path=request.uri().path();
        if path.ends_with(":publish") {
            return match batch_no.fetch_add(1,Ordering::SeqCst) {
                0=>reply(200,r#"{"messageIds":["a","b"]}"#),
                1=>reply(503,"offline"),
                _=>reply(200,r#"{"messageIds":[]}"#),
            };
        }
        if path.ends_with(":pull") {
            return reply(200,r#"{"receivedMessages":[{"ackId":"receipt","message":{"attributes":{"event_id":"id0"},"data":"YQ=="}}]}"#);
        }
        reply(200,"{}")
    }).await;
    let client = Client::new(
        Http::authenticated(
            &server.url,
            Config::default(),
            Arc::new(|| Ok("test".into())),
        )
        .unwrap(),
        "cp-project",
        Batch {
            max_messages: 2,
            ..Batch::default()
        },
    )
    .unwrap();
    let data = (0..5)
        .map(|i| Message {
            event_id: format!("id{i}"),
            data: vec![b'a'],
        })
        .collect::<Vec<_>>();
    let results = client.publish("events", &data).await;
    assert_eq!(results.len(), 5);
    assert_eq!(results[1].as_ref().unwrap(), "b");
    for receipt in &results[2..] {
        assert_eq!(receipt.as_ref().unwrap_err().kind(), Kind::UnknownWrite);
    }
    for first in [0, 2, 4] {
        let request = server.next().await.1;
        assert_eq!(request.headers()["authorization"], "Bearer test");
        assert_eq!(
            request.uri().path(),
            "/v1/projects/cp-project/topics/events:publish"
        );
        let body: serde_json::Value = serde_json::from_slice(request.body()).unwrap();
        assert_eq!(
            body["messages"][0]["attributes"]["event_id"],
            format!("id{first}")
        );
        assert_eq!(body["messages"][0]["data"], "YQ==");
    }
    let item = client.pull("audit").await.unwrap().pop().unwrap();
    assert_eq!(item.message.data, b"a");
    client.retry(item).await.unwrap();
    assert!(server.next().await.1.uri().path().ends_with(":pull"));
    let request = server.next().await.1;
    assert!(request.uri().path().ends_with(":modifyAckDeadline"));
    let body: serde_json::Value = serde_json::from_slice(request.body()).unwrap();
    assert_eq!(body["ackDeadlineSeconds"], 0);
    let item = client.pull("audit").await.unwrap().pop().unwrap();
    assert_eq!(item.message.event_id, "id0");
    client.ack(item).await.unwrap();
    assert!(server.next().await.1.uri().path().ends_with(":pull"));
    assert!(server.next().await.1.uri().path().ends_with(":acknowledge"));
    client.close().await.unwrap();
    assert_eq!(
        client.pull("audit").await.unwrap_err().kind(),
        Kind::Rejected
    );
}
