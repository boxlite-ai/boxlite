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
| `Key::Credential` | API string scoped by environment and key digest. A verified home-organisation identity, including administrators, is valid until key expiry or 120 seconds from the primary query, whichever comes first. Local cache hits preserve this deadline |
| `Key::Route(org, region, id)` | API hash scoped by environment, organisation, region and exact Box ID. `BoxRoute` binds a running instance to its Runner and committed allocation for up to 10 seconds |
| `Key::BoxLimits` | API string scoped by environment and organisation. Caches administrator limits for up to 30 seconds |
| ResourceReservation | API hold hash in the selected host slot |
| BoxLifecycle | API PostgreSQL row keyed by Box with unique (org_id, operation_id) |
| RunnerResult | Runner SQLite receipt with original encoded business bytes |

Use `Key::name` with a separate environment identifier, `HashRecord` for
typed fields, and `Key::kind` and `ttl_ms` for storage policy. Keep a
pending operation until reconciled. The prototype retains resolved operations
for 24 hours.

Credential and Box route invalidation leave a marker in the same key.
The API [checks the previous value or generation](../../api/src/store/fill.lua)
before filling a miss. A marker alone cannot authorise a request. Readers
must check the absolute expiry in each record, including after failover.
Runner registration and ledger identity are checked separately on every
dispatch; the Box route carries no network address.

### Native dispatch and Redis records

Use `dispatch` on both RPC connections and `redis::native` for the three
Runner hashes. The prototype has its own messages and hash records. Only
the registration carries the persistent `boot_seq`; all three hashes bind
the same `runner_process_id`, a non-nil UUID in lowercase hyphenated form.
A new process needs a higher counter to register a restart. Equal
counters only admit a retry from the same process with the same identity.

`RunnerInfo::adopt` checks a fresh sample against the registered process
and requires `sampled_through <= applied_through`. The API must supply the
complete index of outstanding estimates by acceptance sequence and persist
the updated index, registration and ledger together. A repeat cannot
extend the route. An expired route requires identity verification.

Only Create carries a hold. Start uses the existing instance specification
and disk. The API accounts for CPU and memory; Runner tracks disk retention
and reports the actual released resources. Autoscaler checks the adopted
sequence and event position. Host overhead and reserved capacity have CPU
and memory fields only. Disk usage includes system files, and startup
estimates have zero disk bytes. Native Runner does not report
`orphan_candidates` yet. The Redis reader ignores any value retained from
an earlier writer; retirement still requires independent inventory checks.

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

Native dispatch retains `ConfirmResult` at tag 3 and adds `ConfirmResults`
at tag 9. A batch contains 1–128 items for the same Runner process and
at most 32 KiB of encoded request payload. Each outcome corresponds to the
input at the same index, including duplicates. Check the echoed process
and outcome count before accepting any result. Result confirmation allows
payload cleanup only. Capacity advances through a separate contiguous ACK.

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
