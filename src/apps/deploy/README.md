# Next-pool releases

Run `make cp-release-test` from the repository root for offline rehearsals.
The Actions jobs below are for private, separately authorized environments.
Build and release have different identities. Pushes and pull requests run
checks without deploying an environment.

## Candidate

Dispatch `control-plane.yml` on a protected branch with an existing release
tag at the selected commit. For incremental builds supply the previous tag
and the SHA-256 of the original manifest bytes. The checks gate the reusable
`cp-build.yml` job. Prepare an isolated Linux x86_64 runner labelled
`cp-build` with Rust, Make, protoc, Python 3.12, gh, gcloud, Docker Buildx,
GNU tar, guestfish and e2fsprogs. Configure the Artifact Registry credential
helper and scope the federated `CP_BUILDER` identity and `CP_WIF` to the
artifact project. Restrict the `cp-build` environment to trusted workflows.

`CP_BUILD_SPEC` is the path to a private JSON document on that runner.
`CP_BASE_RAW` points at the qualified clean system disk, with systemd,
the GCE guest and OS Config agents, bash, curl, tar, flock, Python 3,
e2fsprogs, trusted private CA and runtime prerequisites. The disk must have
no stage credentials or service addresses. The build specification uses the following keys.

| Key | Value |
| --- | --- |
| `registry`, `bucket`, `image_project` | Artifact Registry repository, immutable release bucket and image project |
| `base_raw_sha256`, `template_version` | Exact disk checksum and compatible launch template version |
| `data_image` | Optional verified ext4 image with `path` and numeric string `id`. Omit to build it. |
| `upstream_images` | Digest-pinned references for `envoy`, `otel-collector` and `hyperdx` |
| `runner` | Existing legacy fields including `archive` and `manifest` SHA-256 digests |
| `programs` | For services without a binary target, entries keyed by component with `file`, `commit` and `sha256` for qualified Linux executables |
| `runtime`, `compatibility` | Pinned runtime dependencies and compatibility metadata including `minimum` |

CI packages the same executable that it injects into the disk, then reads
it back with guestfish. Keep all referenced packages, manifests and images
for unresolved plans and rollback. Candidate publication never updates a
stable pool pointer. The Runner registration path must invoke
`cp_runner::registration::identify` at startup and supply the digest on
every registration. The service owner must validate the measured digest
against trusted registration evidence.

## Environment selection and recovery

Use a private Linux runner labelled `cp-infra` or `cp-release`, plus
`cp-ENV`. Protect each GitHub environment and assign a separate federated
service identity. Install the [infrastructure prerequisites](../infra/README.md)
and the [Runner tools](release/ROLLOUT.md), kubectl with the selected cluster
context, Redis CLI 7+ and psql 16+. The jobs build cp-scaler from the selected
source. Provision `CP_GCP_PROJECT`, `CP_REGION`, `CP_PULUMI_ORG`,
`CP_WIF`, `CP_SCALER_URL`, `PULUMI_ACCESS_TOKEN`, `CP_SCALER_TOKEN`
and an absolute `CP_STATE_ROOT` shared across both runner groups. The
release job also uses `CP_RELEASE_IDENTITY`, `CP_DATABASE_URL`,
`CP_MSTAGE_JSON` and the private API and Valkey settings. Supply secrets
through the protected environment. Never put credentials in job options.

Both workflows use the same `cp-core-ENV` concurrency group. The runner
persists the owner, original request and results on restricted storage with
flock, fsync and atomic rename. Use canonical UUIDs. Retry unchanged inputs
with the original request ID. Recovery actions such as rollback use a new
request ID under the same release ID. Inspect the existing receipt before
retrying a disconnected job. Never delete ownership evidence to clear a
pause. Preview is read-only and independent of the writer lock.

1. For a verified empty environment, provision a protected
   `ENV/initializing.json` in the state root containing only
   `environment` and `release_id`. Keep that release ID through bootstrap,
   using a distinct request UUID per component. The ticket and
   `{"bootstrap":true}` authorize explicit initialization before Autoscaler
   is online. An unavailable status probe alone cannot authorize bootstrap.
2. Use `cp-infra.yml` to preview a module or apply the selected scope.
   Review dependency outputs. The runtime rejects destructive previews.
   Supply private credentials for the API, Autoscaler, ClickHouse and
   HyperDX, TLS material and database access before starting consumers.
3. Use `cp-deploy.yml` with the candidate tag and exact manifest SHA-256.
   Run `migrate`, deploy Envoy and observability, and publish `regions` with
   `{"bootstrap":true,"expected_version":0,"config_version":1}`. Start
   in observe mode. See [sample settings](jobs/mstage.example.json).
   Deploy API and Autoscaler and verify the configuration on every replica.
4. Remove the bootstrap ticket. The first online release seals initialization.
   Use Runner action `bind` to initialize an empty pool. Once startup evidence
   is complete, publish a higher version to enable the selected mode.
   For configuration rollback set `previous_version`, `expected_version`
   and a strictly higher `config_version`. Database migrations are forward only.
5. Deploy services individually using immutable images. To revert a service
   select the previous candidate and matching configuration source. For
   Runner upgrades use the [rolling procedure](release/ROLLOUT.md).
   Keep the roster, release state and prior pointer until every instance
   has been verified and admission is restored.

## Isolated ultra tests

The shared project is `boxlite-dev-project`. The environment, writer
concurrency group, runner environment label, GKE cluster, namespace, VPC
and subnet are all named `ultra`. Use the normal `cp-release` or `cp-infra`
role label alongside `ultra`. The corresponding federated identities are
`ultra-release` and `ultra-infra` in that project. Provision them with
access to the approved resources only. An ultra build uses the
`ultra-build` environment, runner label and service account. Each identity
needs a private runner and a separately reviewed workload identity binding.

For test doubles, select `ultra_mock` in the manual CI dispatch, use a
`mock-*` tag, and omit the previous candidate and prebuilt data disk.
Set the build spec bucket and registry to dedicated `ultra-mock-*`
resources. Point `CP_RELEASE_BUCKET` on both deploy jobs at the same
bucket. CI compiles the API and Runner from the integration test crate,
embeds the mock version, and publishes the manifest to GCS without
attaching it to a GitHub release. Runner images and the API and Autoscaler
registry references are scoped to the mock channel. A release cannot
replace another channel's API or Autoscaler. Retire test workloads and
remove test credentials under a separate change before switching channels.

Use [the ultra example](jobs/mstage.ultra.example.json) for
`CP_MSTAGE_JSON`. It disables creation, caps the mock pool at four and
starts in observe mode. Add at most one VM per step, after the previous
delivery is ready for 15 seconds and no request is unresolved. Keep the
next step disabled if identity, quota or funding is uncertain. Replace
example evidence before enabling writes.
Only the ultra mock bucket permits `testScaleIn: true`. Omit it for
ordinary windows. Deploy dependencies on demand. Migration reads only
AlloyDB, Envoy reads GKE and Valkey, and region publication reads GKE,
network, runner-infra and observability. The API and Autoscaler jobs read
GKE and the current pool ConfigMap.

The mock API requires `{"replicas":1}` and the following namespace secrets.

| Secret | Contents |
| --- | --- |
| `ultra-api-tls` | TLS certificate and key for `api.ultra.internal` |
| `ultra-api-ca` | Private CA bundle as `ca.crt` |
| `ultra-mock-api` | `CP_MOCK_TOKEN`, comma-separated Runner digests including `sha256:` in `CP_MOCK_DIGESTS`, optional approved raw hashes in `CP_MOCK_MANIFESTS` |
| `ultra-mock-autoscaler` | Autoscaler runtime settings, including `CP_API_TOKEN` matching the mock token |

The TLS proxy serves API traffic on 8443. Port 8080 exposes only readiness,
health and configuration version. Trust this CA on the private release
runner. Provide the same CA and token in Secret Manager under
`ultra-mock-runner` as JSON fields `ca` and `token`. The token uses
32–256 URL-safe letters, digits, hyphens or underscores. Grant only the
ultra Runner identity read access to this secret and its mock packages.
Set the standard API, Envoy and OTLP metadata URLs to their ultra private
origins even for the single-host test. The mock process retries API
registration while the endpoint is unavailable.

### R5 single-host rehearsal

Before any live controller or business workload, prepare one approved,
empty mock v1 VM and its retained data disk in the isolated network.
Use the normal five Runner labels, including the exact numeric
`boxlite-host` ID. Require `boxlite-channel=mock` on each test VM. The VM name must match `ultra-next-PLAN-NNNN`. Record
both numeric disk IDs, boot first. This job neither creates nor deletes
VMs and never changes a stable pointer.

Dispatch `cp-deploy.yml` with component `runner`, environment `ultra`,
action `mock-smoke`, the mock v2 tag and its manifest digest. Provide
canonical release and request UUIDs. The options object includes
`bootstrap: true`, `instance_id`, `plan_id`, `zone`, `disk_ids` (two
strings), `previous_tag` and `previous_sha256`. A trusted operator must
first store a restricted `CP_STATE_ROOT/ultra/mock-smoke.json` approval
with the following fields.

* `request` is the entire dispatch object, including `options` as an object.
* `isolated_empty_host` is true only after checking that no workload,
  other policy or live controller can use the VM.
* `expires_at` is an explicit Unix timestamp within four hours.

The job checks the exact inventory, private network, service account and
both source images. A validation-only OS policy measures the v1 process
before the upgrade. The v2 and rollback policies check the running
executable via `/proc` and require compliance for the exact revision.
The job waits at least 300 seconds after first verifying v2 and confirms
policy removal before each transition. Review
`CP_STATE_ROOT/ultra/RELEASE_UUID/mock-smoke.json` and the request receipt.
For a lost response, retry the same request to reconcile the recorded
assignment. Missing evidence blocks progress. Investigate unresolved
assignments before authorizing cleanup of the test host and data disk.
This rehearsal covers OS Config transport and process identity only.
The [full rollout](release/ROLLOUT.md) still requires registered hosts,
admission fencing, state reconciliation and pointer verification.
