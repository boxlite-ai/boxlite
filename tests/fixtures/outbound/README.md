# Outbound contract examples

`contract-v1.json` supplies shared inputs for the [outbound implementation contract](../../../docs/contributing/architecture/outbound-contract.md).

- `policy_cases` describes the current strict mode/allowlist boundary; unsupported extensions remain rejected until their owning feature enables them.
- `connection_cases` separates the pre-NAT policy address, approved literal connection address, hostname, port, and protocol.
- `mode_transition_cases` requires ordinary forwarding and registered DNS endpoints to remain blocked during mode transitions and NIC failures; pending or uncertain transitions cannot acknowledge success.

Exercise the examples through the production parser or forwarding path.
The [replacement contract](../../../docs/contributing/architecture/outbound-contract.md#ordinary-replacement)
describes application and persistence tests.
