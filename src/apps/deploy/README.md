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
