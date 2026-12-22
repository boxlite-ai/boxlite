#[path = "../../crates/clients/http/tests/support/mod.rs"]
mod support;

use cp_api::audit::{Action, Outcome, PendingAudit};
use cp_common::{error::Kind, telemetry::Stage};
use cp_contracts::events::{BusinessEvent, Fact};
use cp_http::{Client as Http, Config};
use cp_pubsub::{Client as PubSub, Delivery};
use reqwest::Method;
use serde_json::{Value, json};
use std::{
    net::SocketAddr,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};
use support::{Server, reply};
use uuid::Uuid;

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;
const PROJECT: &str = "cp-local";

#[tokio::test]
async fn ambiguous_publication_keeps_the_original_event_until_receipt() -> Result<()> {
    let calls = Arc::new(AtomicUsize::new(0));
    let seen = calls.clone();
    let mut server = Server::start(move |_| match seen.fetch_add(1, Ordering::SeqCst) {
        0 => reply(503, "private-upstream-error"),
        1 => reply(200, r#"{"messageIds":[]}"#),
        _ => reply(200, r#"{"messageIds":["broker-receipt"]}"#),
    })
    .await;
    let broker = PubSub::new(
        Http::local(&server.url, Config::default())?,
        PROJECT,
        Default::default(),
    )?;
    let mut event = PendingAudit::new(
        "audit",
        "private-org",
        "private-op",
        Action::Create,
        Outcome::Succeeded,
    )?;
    assert!(!format!("{event:?}").contains("private"));
    let id = event.event_id().to_owned();
    for _ in 0..2 {
        let error = event.publish(&broker).await.unwrap_err();
        assert_eq!(error.kind(), Kind::UnknownWrite);
        assert!(!format!("{error:?}").contains("private"));
        assert_eq!(event.receipt(), None);
    }
    event.publish(&broker).await?;
    event.publish(&broker).await?;
    assert_eq!(event.receipt(), Some("broker-receipt"));
    assert_eq!(calls.load(Ordering::SeqCst), 3);
    let first = server.next().await.1;
    assert_eq!(first.uri(), "/v1/projects/cp-local/topics/audit:publish");
    assert_eq!(server.next().await.1.body(), first.body());
    assert_eq!(server.next().await.1.body(), first.body());
    let sent: Value = serde_json::from_slice(first.body())?;
    assert_eq!(sent["messages"][0]["attributes"]["event_id"], id);
    broker.close().await?;
    Ok(())
}

async fn pull(broker: &PubSub, subscription: &str) -> Result<Delivery> {
    Ok(tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            let mut deliveries = broker.pull(subscription).await?;
            if let Some(item) = deliveries.pop() {
                assert!(deliveries.is_empty());
                return Ok::<_, cp_common::error::Error>(item);
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await??)
}

#[tokio::test]
#[ignore = "requires isolated official Pub/Sub emulator"]
async fn published_denial_is_redelivered_until_cloud_logging_confirms() -> Result<()> {
    let host: SocketAddr = std::env::var("PUBSUB_EMULATOR_HOST")?.parse()?;
    assert!(host.ip().is_loopback() && host.port() > 0);
    let http = Http::local(
        &format!("http://{host}"),
        Config {
            request: Duration::from_secs(25),
            ..Default::default()
        },
    )?;
    let unique = Uuid::new_v4();
    let topic = format!("audit-{unique}");
    let subscription = format!("logging-{unique}");
    let topic_path = ["v1", "projects", PROJECT, "topics", &topic];
    let sub_path = ["v1", "projects", PROJECT, "subscriptions", &subscription];
    let create =
        json!({"topic":format!("projects/{PROJECT}/topics/{topic}"),"ackDeadlineSeconds":10});
    for (path, body) in [
        (&topic_path, "{}".to_string()),
        (&sub_path, create.to_string()),
    ] {
        let _: Value = http
            .send(
                Method::PUT,
                path,
                &[],
                Some((body.into(), "application/json")),
                Stage::Http,
            )
            .await?
            .json()
            .await?;
    }
    let broker = PubSub::new(http.clone(), PROJECT, Default::default())?;
    let mut event = PendingAudit::new(
        &topic,
        "private-org",
        "private-op",
        Action::Admission,
        Outcome::Denied,
    )?;
    event.publish(&broker).await?;
    let receipt = event.receipt().ok_or("missing broker receipt")?.to_owned();

    let writes = AtomicUsize::new(0);
    let mut server = Server::start(move |_| {
        if writes.fetch_add(1, Ordering::SeqCst) == 0 {
            reply(503, "uncertain")
        } else {
            reply(200, "{}")
        }
    })
    .await;
    let logger = cp_audit::Client::new(Http::local(&server.url, Config::default())?, PROJECT)?;
    let first = pull(&broker, &subscription).await?;
    assert_eq!(first.message.event_id, event.event_id());
    let bytes = first.message.data.clone();
    let decoded = BusinessEvent::decode(&bytes)?;
    assert_eq!(decoded.event_id, event.event_id());
    assert_eq!(
        decoded.fact,
        Fact::Audit {
            action: "admission".into(),
            outcome: "denied".into()
        }
    );
    let error = logger.consume(&broker, first).await.unwrap_err();
    assert_eq!(error.kind(), Kind::UnknownWrite);
    assert_eq!(event.receipt(), Some(receipt.as_str()));
    // No republish or explicit NACK. The first lease must expire naturally.
    let retry = pull(&broker, &subscription).await?;
    assert_eq!(retry.message.event_id, event.event_id());
    assert_eq!(retry.message.data, bytes);
    logger.consume(&broker, retry).await?;
    let request = server.next().await.1;
    assert_eq!(request.uri(), "/v2/entries:write");
    assert_eq!(request.body(), server.next().await.1.body());
    assert!(!std::str::from_utf8(request.body())?.contains("private"));
    let payload: Value = serde_json::from_slice(request.body())?;
    assert_eq!(payload["entries"][0]["insertId"], event.event_id());
    assert_eq!(payload["entries"][0]["jsonPayload"]["outcome"], "denied");
    for path in [&sub_path, &topic_path] {
        http.send(Method::DELETE, path, &[], None, Stage::Http)
            .await?;
    }
    logger.close().await?;
    broker.close().await?;
    Ok(())
}
