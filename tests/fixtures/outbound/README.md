# Outbound contract examples

`contract-v1.json` supplies shared inputs for the [outbound implementation contract](../../../docs/contributing/architecture/outbound-contract.md).

- `policy_cases` checks how gvproxy validates allow and deny rules, including port limits.
- `address_cases` checks prefix and port matching, including IPv4-mapped IPv6 addresses.
- `connection_cases` separates the pre-NAT policy address, approved literal connection address, hostname, port, and protocol.
- `mode_transition_cases` requires ordinary forwarding and registered DNS endpoints to remain blocked during mode transitions and NIC failures; pending or uncertain transitions cannot acknowledge success.

Exercise the examples through the production parser or forwarding path.
The [replacement contract](../../../docs/contributing/architecture/outbound-contract.md#ordinary-replacement)
describes application and persistence tests.

[`proxy-contract-v1.json`](proxy-contract-v1.json) supplies address cases for [managed proxy routes](../../../docs/contributing/architecture/outbound-contract.md#managed-proxy-routes).
Each row changes an endpoint, target, translated address or protected subnet.
The expected `dials` count measures connections attempted before proxy authentication.
