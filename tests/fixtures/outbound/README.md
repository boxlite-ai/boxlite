# Outbound contract examples

`contract-v1.json` supplies shared inputs for the [outbound implementation contract](../../../docs/contributing/architecture/outbound-contract.md).

- `policy_cases` describes the current strict mode/allowlist boundary; unsupported extensions remain rejected until their owning feature enables them.
- `connection_cases` separates the pre-NAT policy address, approved literal connection address, hostname, port, and protocol.
- `mode_transition_cases` requires ordinary forwarding and registered DNS endpoints to remain blocked during mode transitions and NIC failures; pending or uncertain transitions cannot acknowledge success.
- `replacement_cases` describes the revision protocol's required outcomes, including conflicts, acknowledgement uncertainty, conditional restoration, and crashes.

These are fixture inputs and expected outcomes, not an implementation or capability advertisement.

Consume them through each production parser, forwarding path, or replacement operation rather than testing values constructed solely inside a test.

[`proxy-contract-v1.json`](proxy-contract-v1.json) exercises the [managed proxy connector](../../../docs/contributing/architecture/outbound-contract.md#managed-proxy-routes).
Each row changes the proxy endpoint, pre-NAT policy address, connection address or protected subnet independently.

`dials` counts attempts to open the proxy socket. A denied address must fail before the connector sends credentials.

`bootstrap-v1.json` is a minimal shim launch message with a disabled network and a private restored revision.
The Runtime launch encoder, shim parser, and gvproxy startup encoder consume it to verify metadata propagation while keeping the existing public configuration shapes.
Its paths are example values; live integration tests use temporary directories they own.
