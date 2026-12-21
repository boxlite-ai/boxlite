# Audit consumer

This private consumer writes one versioned audit fact per Cloud Logging request.
It owns no telemetry or billing stream. Run `make cp-test CRATE=cp-audit` at
the repository root. The tests use real HTTP and Pub/Sub clients against ephemeral
loopback listeners and supply synthetic credentials. They exercise rejection,
malformed replies, redelivery, payload filtering and broker acknowledgement.
They require no Google Cloud account.

## Integration

Construct one `cp_audit::Client::google(project, config, credentials)` for the
consumer process. Supply a cached access token through the `cp_http::Credentials`
callback. Refresh the token outside the worker. The client reuses the HTTP pool,
request timeout and in-flight limit. For local protocol tests, inject a
loopback pool through `Client::new`.

Pull from a dedicated audit subscription. Pass the Pub/Sub client and each
delivery to `client.consume(&broker, delivery).await`. Stop pulling before
draining in-flight work, then call `client.close().await` and close the broker.
No code here discovers default cloud credentials.

The consumer matches the broker event ID against the decoded envelope. It
projects categorical actions and outcomes into JSON. Organisation and operation
IDs are SHA-256 digests. The only verbatim identifier is the server-issued event
ID. The prototype accepts UUIDs and the fixture format `event-<digits>`. The
consumer rejects unsupported categories and IDs without acknowledging them.
Configure dead-letter handling for permanently invalid deliveries.

## Confirmation and recovery

The [entries.write API](https://cloud.google.com/logging/docs/reference/v2/rest/v2/entries/write)
receives a single entry with partial success and dry run disabled. A complete
HTTP 200 response with an empty body or empty JSON object allows the consumer
to acknowledge the message. A failed or uncertain write leaves the delivery
unacknowledged. Allow its lease to expire and let Pub/Sub redeliver it. An
acknowledgement failure also propagates to the caller.

The original occurrence timestamp and `insertId` stay fixed across deliveries.
[Cloud Logging duplicate handling](https://cloud.google.com/logging/docs/reference/v2/rest/v2/LogEntry)
applies to query results. Exports can contain duplicates. Downstream importers
must deduplicate by stable event ID. Managed IAM, retention, export behavior
and actual cloud writes are outside the local test.
