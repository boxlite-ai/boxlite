# Private control-plane infrastructure

The six Python Pulumi projects each own a separate `dev`, `stage` and `prod` stack.
Use the `cp-infra` workflow on the private management runner. The workflow
verifies its source tree and holds the same environment lock as `cp-deploy`.
`make cp-release-test` only uses local substitutes for cloud resources.

To check the provider SDK types and asynchronous outputs for every stack
locally, install `requirements.txt` in a separate virtual environment and
run `PYTHONPATH=src/apps python3 -B src/apps/infra/tests/sdk.py` from the
repository root. This uses an in-process monitor and synthetic project data.

## Provisioning boundary

* Use one isolated GCP project per environment. Enable Compute, IAM, IAM
  Credentials, Container, DNS, Cloud Monitoring, Cloud Quotas, Service
  Networking, Network Connectivity, Memorystore, AlloyDB, Secret Manager,
  Cloud Storage, OS Config, Filestore and Billing Budgets APIs. Allocate
  non-overlapping address space for the primary, pod, service, PSC, NFS,
  control-plane and private services ranges. The stack files currently target
  `us-east5`. Review capacity, snapshot retention and budgets before applying.
* Install the Pulumi CLI, the packages in `requirements.txt`, gcloud and
  `gke-gcloud-auth-plugin` on the management runner. Provide an encrypted
  Pulumi backend and a restricted `PULUMI_ACCESS_TOKEN`. Set
  `CP_PULUMI_ORG`, `CP_GCP_PROJECT`, `CP_REGION`, `CP_BILLING_ACCOUNT`,
  `CP_RELEASE_BUCKET`, `CP_CLICKHOUSE_IMAGE` (digest pinned),
  `CP_SYSTEM_IMAGE` and `CP_DATA_IMAGE` (immutable GCE paths).
* Federate the runner through `CP_WIF` to `CP_INFRA_IDENTITY`. Limit its
  impersonation permission to the project's six `cp-<env>-<module>` service
  accounts. Grant each account read access to its dependencies, its own
  resource management permissions and the billing permissions for budget
  alerts. The GKE and observability identities need private cluster access
  and Kubernetes authorization for the resources they own. Ensure management
  runners can route to the private GKE endpoint even during bootstrap.
* Pre-create the `cp-<env>-release` service account and restrict Kubernetes
  deployment rights to the environment namespace and required workloads.
  The image project administrator must grant template creation and VM launch
  principals access to the qualified system and data images. Keep the release
  bucket write-once for each manifest and package path. Use versioned image
  and template names and forbid external reuse of `next-<plan>-NNNN` names.
  GCE accepts a VM name on deletion, so exclusive ownership matters even
  with immediate instance ID verification.
* Keep `CP_STATE_ROOT` private and shared between management runners, with
  advisory locks and atomic rename. Set `CP_SCALER_URL` and `CP_SCALER_TOKEN`.
  Admin traffic is private. Run clients in authorized `cp-release` or
  `cp-ops` pods in the same namespace, restrict who can set those labels,
  and protect the channel with a trusted network or authenticated tunnel.

## Initial deployment and recovery

On a verified empty environment, provision the initialization ticket described
in `deploy/release/entry.py` and use `component=all`, `action=apply` and
`{"bootstrap":true}`. Only missing stacks are initialized. Every apply creates
a fresh preview, checks the proposed operations and uses the saved plan in
a temporary private directory. A standalone preview needs existing stack
references. Changes requiring deletion, replacement, adoption or VM
management are blocked for separate review.

The network runs first. GKE, AlloyDB, Valkey and Runner infrastructure may then
run concurrently. Observability also requires GKE. After an interruption,
repeat the identical request, release ID and source revision. The local failure
receipt records successful branches. Recovery rereads their outputs before
previewing the remaining work. A regular single-module change reads its
upstream outputs and reports downstream projects for separate evaluation.

The initial PostgreSQL password is generated in the AlloyDB stack and stored
in `cp-<env>-postgres` in Secret Manager. Restrict bootstrap access to database
administrators. Supply separate migration and runtime credentials through
the release environment and Kubernetes secret provisioning. Provide
`cp-api`, `cp-api-tls`, `cp-autoscaler` and `cp-hyperdx` in `cp-<env>`.
The observability stack creates `cp-clickhouse`. Do not export credentials
in stack outputs, release options, VM metadata or instance startup scripts.

## Checks before enabling scale-out

Local tests exercise mocked provider calls, scope checks, preview rejection
and interrupted initialization. The following checks need an authorized
isolated environment.

1. Check actual IAM grants, billing alert destinations, PSC endpoint type,
   bootstrap accounts, GKE pod scheduling, Lease access and a second preview
   with no changes. Ensure the controller can only read/update its own Lease
   and list pods in the namespace. Check live renewal fields survive apply.
2. Verify private DNS and load balancer health from the Runner subnet.
   API TLS must cover `api.<env>.internal:8443` and clients must trust its CA.
   Verify Envoy on 6379, OTLP HTTP on 4318 and reverse Runner RPC on the
   configured firewall port. Confirm GKE selectors, network policies,
   Filestore access, NAT capacity and actual rollback behavior.
3. Qualify every machine/zone with both Hyperdisk Balanced images, KVM,
   OS Config and the attached Runner identity. Confirm template semantics
   and actual resource usage through readback, including retained disks.
   Check project-wide CPU, regional instances, CPU families, capacity,
   primary IP availability, VPC and zonal IOPS/throughput. See the
   [Compute Engine quota definitions](https://cloud.google.com/compute/resource-usage)
   and [Cloud Monitoring metrics](https://cloud.google.com/monitoring/api/metrics_gcp_c).
   Confirm the exact family and location labels and sample latency in the
   target project. Missing, stale or ambiguous usage blocks admission, even
   on a cold pool. Establish reliable quota observations before enabling it.
4. Check backup restores and ClickHouse disk attachment, retention and
   credential rotation. Collector table creation settings only affect new
   tables. Schedule an explicit migration for existing retention policies.
