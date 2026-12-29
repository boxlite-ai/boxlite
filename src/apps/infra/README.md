# Private control-plane infrastructure

Each Python Pulumi project declares its environments in `Pulumi.<env>.yaml`.
The runner discovers those files and validates their dependencies in `run.py`.
A deployment is scoped to one environment. Stack counts can vary by environment.
Use the `cp-infra` workflow on the private management runner. The workflow
verifies its source tree and holds the same environment lock as `cp-deploy`.
`make cp-release-test` only uses local substitutes for cloud resources.

## Approved operations in ultra

The management host and the private Actions runner use the same `cpctrl`
package. Both need the approved checkout, shared state mount, and private
network. The examples below request read-only plans. They require live
credentials and are outside the local test suite.

```sh
cpctrl --env ultra --region us-east5 plan gke resize --node-limit 3
cpctrl --env ultra --region us-east5 plan alloydb resize --cpus 4
cpctrl --env ultra --region us-east5 plan valkey scale --replicas 2
cpctrl --env ultra --region us-east5 plan clickhouse resize --cpu 2 --memory 4Gi
```

The ultra GKE pool uses 3–4 nodes across the entire region. The lower
bound is `nodeMinimum`. A resize changes only the upper bound, `nodeLimit`.

Size changes must already appear in the reviewed `Pulumi.ultra.yaml` for
that module. This keeps the next deployment from silently undoing a change.
The tool checks both the committed declaration and the actual Pulumi diff.
Unrelated edits, resource adoption, deletion, replacement and missing input
evidence stop the update. Only existing resources can be resized.

| Module | Request | Stack setting |
| --- | --- | --- |
| GKE | resize | `nodeLimit` or `machineType` |
| AlloyDB | resize or scale | `cpus` or `readNodes` with an existing read pool |
| Valkey | scale | `shards` or `replicas` |
| ClickHouse | resize | `cpu` and `memory` in observability. Storage growth requires an expandable storage class. The current static claim blocks it. |

For a new stack the first plan lists missing stacks and fingerprints
existing dependencies. An authorized bootstrap with the matching
`initializing.json` ticket only initializes those missing stack records.
Plan resource changes separately, upstream first. Every apply rechecks
the stack name, summary, resource URNs and digest of old and new inputs
before using the saved plan. Keep Pulumi history and stack export available
to the recovery role. An ambiguous apply requires its matching request ID
in successful backend history, no pending operations and a clean refreshed
preview. Missing evidence keeps the change unresolved.

The recovery role can request the following operations.

* AlloyDB `failover` requires a regional primary with one healthy standby
  in another zone. Ultra defaults to zonal and returns `NO_STANDBY`.
  Enabling HA requires a separately reviewed `availabilityType` change.
  Supply `CP_DATABASE_URL` for a TLS probe user with access to
  `cp_migrations` and the WAL flush position. The probe checks the old
  writer's demotion, new writer, WAL continuity and migration fingerprints.
  Application-level commit reconciliation remains separate.
* Valkey `simulate-maintenance` requires discovery endpoint access,
  `redis-cli`, appropriate `REDISCLI_AUTH`, and Envoy access. The probe
  compares slot coverage and primary IDs, service version and a two-hour
  diagnostic marker with its remaining TTL. A maintenance receipt alone
  cannot certify failover or application ledger consistency.
* ClickHouse `recover` exercises a controlled single-pod restart with a
  healthy baseline. It checks the sole volume writer and issues a
  UID-bound eviction through the disruption policy. Verification requires
  a replacement pod with the same controller, claim, image and persistent
  table identities. It never force-deletes a pod or detaches a disk.
  Check historical data and ingestion separately.

To check the provider SDK types and asynchronous outputs for every stack
locally, install `requirements.txt` in a separate virtual environment and
run `PYTHONPATH=src/apps python3 -B src/apps/infra/tests/sdk.py` from the
repository root. This uses an in-process monitor and synthetic project data.

## Ultra in the shared project

`ultra` requires a protected `CP_ULTRA_PROJECT` matching `CP_GCP_PROJECT` and its own GitHub environment. The VPC,
subnet, private DNS zone, GKE cluster and namespace use the name `ultra`.
Pulumi stack names follow `<org>/cp-<module>/ultra`. The provider uses
`ultra-<module>@${CP_ULTRA_PROJECT}.iam.gserviceaccount.com` for each
module. The release workflow must bind its own identity and backend state.
Review and authorize costs, IAM and network allocation before any cloud run.

* Use `CP_INFRA_IDENTITY=ultra-infra@${CP_ULTRA_PROJECT}.iam.gserviceaccount.com`
  with separate workload identity federation and a dedicated state volume.
  Limit impersonation to the ultra module identities. The CLI checks the
  expected identity string. Verify effective grants and WIF claims separately.
  The trusted infra runner must have access only to the relevant Pulumi stacks
  and read-only access to required upstream outputs.
* Ultra never creates project IAM grants, custom IAM roles or billing policies.
  Pre-provision the `ultra-nodes` and `ultra-runner` service accounts. Scope
  node pulls to the image repository, VM service account attachment to
  `ultra-runner`, and Runner reads to the dedicated release bucket and
  required secret versions. Only grant access to the `ultra-mock-runner`
  secret for the test channel. Grant snapshot access only to the dedicated
  `ultra-${CP_ULTRA_PROJECT}-snapshots` bucket after provisioning.
* Verify actual resource restrictions on the module, Autoscaler and release
  identities. Reserve the namespace and service account subjects across any
  clusters using the same workload identity pool. Scope deployment access
  to the ultra namespace and the necessary cluster resources. Test denial on
  isolated fixtures before enabling mutation. Leave any unconfined operation
  disabled, especially VM deletion, disk resize and OS Config assignment.
  Resource names and labels alone cannot prevent a project-wide grant.
* Before enabling the network, inventory shared project ranges and reserve
  the proposed `10.110` through `10.114` ranges, GKE `172.16.1.0/28`, and
  private services allocation. Reject overlap or insufficient headroom.
  Check shared quotas and other pending requests. Set a separate spend
  ceiling externally and account for unlabelled resources. The provider adds
  `boxlite-stage=ultra` to resources supporting default labels. A project-wide
  billing alert would include other environments.
* Use a dedicated `ultra-*` bucket and image names in the shared project.
  The `ultra-mock-*` bucket requires `ultra-mock-*` system and data images.
  Pin actual image IDs in the candidate. Keep test and production channels
  separate. The template name is `ultra-runner-<templateVersion>`.
* For a first authorized, empty deployment with the initialization ticket
  described below, choose `component=runner-infra`, `action=apply` and
  `{"bootstrap":true}`. Only `network` and `runner-infra` are in scope.
  The network includes NAT, PSC and private service networking. The Runner
  stack creates a template and a protected snapshot bucket. This step creates
  no Runner VMs. Review costs for retained infrastructure separately.
* A partial bootstrap reuses validated nonempty prerequisite stacks without
  applying changes to them. It initializes missing stacks in the selected
  dependency graph. Do not choose `all` unless every declared module is intended.
  A normal single-module update reads its dependencies without provisioning
  them. Preview requires initialized stacks and never initializes them.
  On interruption retry the identical operation. Completed outputs are checked
  against the local failure receipt before any new stack initialization.

## Provisioning boundary

* Keep existing environment assignments unchanged. The ultra boundary in
  the shared project is described above. Enable Compute, IAM, IAM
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
  impersonation permission to the applicable `cp-<env>-<module>` service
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

For full initialization on a verified empty environment, provision the ticket described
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
