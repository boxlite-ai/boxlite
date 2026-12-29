# Commerce for native ultra integration tests

The ultra GKE stack exports `mock_commerce=true` when `cp:mockCommerce` is
enabled. The release engine then starts one Python sidecar in each native
ultra API Pod. It reuses the pinned API image and reads `server.py` from a
content-addressed immutable ConfigMap. Only the Pod can reach its loopback
listener. There is no Service, DNS record, independent database or billing
connection. The API's ordinary request authentication remains enabled.

## Before deploying the API

Supply two fields in the existing `ultra-api` Kubernetes Secret.

| Field | Value |
| --- | --- |
| `CP_COMMERCE_ORGANIZATION_ID` | Lowercase hyphenated UUID from the isolated test organization |
| `CP_COMMERCE_TOKEN` | Independent random URL-safe bearer, 32–128 characters without padding |

Keep both fields out of release manifests, Git and logs. Use a different
credential for API clients. The renderer assigns both Commerce URLs to
`http://127.0.0.1:17880`. Reserve that port for the sidecar. The API uses its
normal authenticated [Commerce client](../../crates/clients/commerce/README.md).
The sidecar has no access to the API's database credential or private TLS
volume.

The static plan permits 100,000 Boxes for one organization, with limits of
8 vCPU, 32 GiB of memory and 100 GiB of disk per Box. Match the test
organization's database limits to those values. A non-default administrator
limit takes precedence over the plan. Changes to the test plan or credentials
require an API rollout. A grant does not reserve any compute capacity.

The mock reports a positive balance. It validates each complete allocation
snapshot and logs its timestamp and count. For closed usage periods it logs
aggregate counts and event keys and recognizes the last 100,000 distinct
events in each sidecar process. A restart or routing through a different API
Pod can produce duplicate records. Use the event key when comparing logs.
These tests do not establish billing correctness or durable delivery across
replicas.

To switch to the real provider, first drain test usage and retire the test
identity. Disable the stack switch, supply both real HTTPS URLs and a
separate provider token in `ultra-api`, then redeploy and verify the plan.
Do not send synthetic usage to the live provider.

## Local verification

`make cp-release-test` covers loopback requests, authentication, resource
bounds, replay, full snapshots, isolation and manifest rendering.

An optional smoke test exercises the Linux API executable. Prepare it in a
new directory outside Git with an independently verified API digest and
OpenSSL 3 available. The directory contains disposable private keys.

```sh
python3 -IB src/apps/deploy/commerce/tests/smoke.py prepare "$WORK" "$API_BIN" "$API_SHA256"
```

Run the following in an isolated, disposable Linux x86_64 guest with that
directory mounted privately. Use a non-root user with access to local Docker
and sudo. Install Python 3.11+, curl and util-linux. Preload the same
`postgres:16.9-alpine` and `valkey/valkey:9.1.0` images as the local suite.

```sh
bash "$WORK/smoke.sh"
```

The script puts the four processes in a network namespace with only
loopback. The temporary mount namespace provides the API's TLS directory.
The test loads five migrations and disposable account fixtures, seeds a
negative balance and one closed usage period, and verifies the provider
clears the balance, acknowledges usage and accepts an empty snapshot.
A 9-vCPU request must receive 429. A 1-vCPU request must pass Commerce
and reach the scheduler's 503 `no_capacity` response because the namespace
has no Runner. The script stops its temporary containers on exit. Remove
the private work directory and disposable guest afterwards.
