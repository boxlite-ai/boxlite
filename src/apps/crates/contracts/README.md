# Shared control-plane contracts

This crate contains data, validation, samples and wire adapters. It opens no
connections. Start with [samples](src/samples.rs) for a synthetic region,
healthy and unavailable hosts, a queue and its quota grant.

| Object | Writer and storage |
| --- | --- |
| RunnerInfo | API registration hash |
| RunnerSnapshot | Runner heartbeat and sample hash |
| RunnerLedger | API capacity hash with contiguous event progress |
| CreateOperation | API operation hash in the quota slice |
| OrganizationQuota | API combines Commerce entitlement, slice and queue counters |
| ResourceReservation | API hold hash in the selected host slot |
| BoxLifecycle | API PostgreSQL row keyed by Box with unique (org_id, operation_id) |
| RunnerResult | Runner SQLite receipt with original encoded business bytes |

Use `Key::name` with a separate environment identifier, `HashRecord` for
typed fields, and `Key::kind` and `ttl_ms` for storage policy. Keep a
pending operation until reconciled. The prototype retains resolved operations
for 24 hours. Route and Commerce cache lifetimes are provisional.
Times ending in `_ms` are milliseconds. Resource vectors use millicores,
MiB and bytes. Reject integers beyond exact Lua precision in hashes.
Missing samples cannot authorize a create or scale-in.

Host identity, ledger generation and capacity stream generation advance
independently. An ACK proves admission. Only verified contiguous capacity
events advance CapacityAck. Only a verified primary commit permits a 201.
Replay preserves the original result bytes even when a new RPC request
ID is assigned. In `dispatch`, `OperationProgress.result` exposes the
encoded bytes from the journal. Use `decode_result()` for a typed view.
The wire field remains a length-delimited `ExecutionResult` at tag 2,
including when the progress is nested in a duplicate receipt.

## Compatibility

Run `make cp-compat`. The [v1 fixtures](tests/fixtures/v1) pin field
numbers, reserved positions, enums, binary requests and replies, operation
identity and resource encodings. Archived JSON envelopes are historical fixtures only. Keep old samples and add a
new directory for an incompatible experiment. Preserve unknown optional
fields on replay and reject unsupported required capabilities.

The outer Call, Reply, Item, Event and Method assignments, event payloads
and length-prefixed operation hash are local interoperability proposals.
Confirm these candidates before independent releases. Do not interpret
these fixtures as proof of compatibility with a deployed peer.

The [v2 fixtures](tests/fixtures/v2) add optional inventory request and
page fields to the existing wire format. Their tags, cursor and page shape
are prototype proposals. Run `make cp-peers` to check the prior client and
Runner against this version. The API also maintains an internal hash of
uncovered estimates in the same slot as the Runner ledger. Only the API
updates that index. A missing index on a lagging ledger blocks adoption.
