# Outbound contract examples

`contract-v1.json` supplies shared inputs for the [outbound implementation contract](../../../docs/contributing/architecture/outbound-contract.md).

- `policy_cases` checks the local Rust and gvproxy input grammars, including optional denies and invalid ports.
- `address_cases` exercises actual prefix and port matches, including IPv4-mapped IPv6.
- `connection_cases` separates the pre-NAT policy address, approved literal connection address, hostname, port, and protocol.
- `mode_transition_cases` requires ordinary forwarding and registered DNS endpoints to remain blocked during mode transitions and NIC failures; pending or uncertain transitions cannot acknowledge success.

Exercise the examples through the production parser or forwarding path.
The [replacement contract](../../../docs/contributing/architecture/outbound-contract.md#ordinary-replacement)
describes application and persistence tests.
