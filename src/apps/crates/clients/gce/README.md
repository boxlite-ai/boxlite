# Runner instance verification

Construct one `Cloud::new(timeout)` per process. It uses fixed Google JSON Web
Key Set, metadata and Compute Engine endpoints, disables redirects and system
proxies, and bounds response sizes. `Cloud::loopback(port)` is for local test
servers only. Production binaries must never obtain the endpoint from a caller.

- `verify_issuance` accepts a full GCE instance identity token. Construct the
  expected audience independently from the dedicated Autoscaler HTTPS URI,
  canonical request ID and SHA-256 digest of the DER certificate request. The
  guest has not yet bound its data disk. Both disk attachments still have to
  belong to the signed instance's project and zone.
- `inspect` verifies the API registration audience, authenticated Runner ID,
  advertised private address and port, disk UUID syntax and image digest. The
  API still verifies persistent disk identity, admission and process state.
- Both paths return live instance evidence. The caller must match it to the
  authorized creation batch, current instance incarnation and retirement
  status before signing a certificate or admitting work. A valid GCE token
  alone does not grant either permission.

Run `make cp-test CRATE=cp-gce` for loopback verification and
`make cp-local-check` for registration against the isolated data services.
