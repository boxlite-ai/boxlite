# API audit publication

Create one `cp_api::audit::PendingAudit` for each admission decision or request
result. A permission denial can originate entirely in the API. A successful
creation becomes a fact after the primary commit. Hand the event to a worker
that owns a shared `cp_pubsub::Client`. The HTTP handler does not wait for
Cloud Logging or a subscription acknowledgement.

```rust
use cp_api::audit::{Action, Outcome, PendingAudit};

let mut pending = PendingAudit::new(topic, org_id, operation_id, Action::Admission, Outcome::Denied)?;
let result = pending.publish(&broker).await;
if pending.receipt().is_none() {
    retry_queue.push_back(pending);
}
result?;
```

Use server-verified identifiers. Action and outcome are enums. The producer
accepts no command, token, request body or free-form failure reason. The v1
business event contains organization and operation IDs, so restrict access
to the topic. Debug output reveals only confirmation state.

A failed or cancelled attempt leaves the original UUID, timestamp and bytes
available for retry. Reuse the same pending value with bounded backoff.
A broker receipt stops publication for that fact. Publishing a confirmed
value again skips the network. The pending value lives in memory. Recovery
after process failure before publication still requires durable storage.

The [audit consumer](../consumers/audit/README.md) pulls independently.
It hashes both identifiers and uses the event UUID as Cloud Logging
`insertId`. Only a confirmed log write permits acknowledgement. Neither
confirmation advances Runner capacity or deletes startup results.

## Local checks

Run `make cp-test CRATE=cp-integration-tests CP_TEST_ARGS='--test audit'` for the HTTP
retry test. With the [local environment](../local/README.md) running,
`make cp-integration CP_GROUP=api` exercises the official Pub/Sub emulator
and a loopback Cloud Logging server. The first write returns 503. Allow at
least ten seconds for the lease to expire and the original event to return.
The test publishes once and checks identical log entries on redelivery.
