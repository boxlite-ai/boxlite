# Private ultra management VM

## Look up a Create trace from macOS

Use [ck-trace.sh](../scripts/ck-trace.sh) from the repo root with Bash,
gcloud, gke-gcloud-auth-plugin, kubectl, jq, nc and OpenSSH. Obtain the
project, management zone and independent SSH ED25519 SHA256 fingerprint
from the private connection card. Use a personal Google login, the matching
active project and an existing verified OS Login key and known host from
your first IAP connection. No release credentials are required.

```bash
read -rp 'Project > ' CP_ULTRA_PROJECT
read -rp 'Management zone > ' ZONE
read -rp 'Approved SSH fingerprint (SHA256:...) > ' HOST_KEY
export CP_ULTRA_PROJECT ZONE HOST_KEY
bash src/apps/deploy/scripts/ck-trace.sh
```

Paste the 32-character lowercase `x-trace-id` from the Create response.
The script uses a private temporary kubeconfig, forwards only the private
GKE API via IAP and verifies its certificate. It uses port 19443 locally
(set CK_TUNNEL_PORT to another free port in 10000–59999 if needed).
It needs Pod get and existing exec access on ultra/clickhouse-0.
If the check says no, stop and request read-only access from the operator.
Never self-grant exec or secret access for this. A project IAM role alone
does not establish query access.

The TSV covers up to 300 spans in the last seven days. The elapsed_ms
for api.create includes api.runner_rpc, which includes runner.operation.
Check the parent IDs before comparing retries. Zero rows can mean an
unsampled, unexported or expired trace. The tunnel closes on exit.

## Query ClickHouse with cpctrl

The operator commands require matching management and Mac bundles, the
private connection profile from [the release guide](../README.md), and
separate reader access. No Docker, GKE exec, Kubernetes Secret access or
release permissions are required for a query. Use a personal OS Login
session. The management launcher verifies its VM and the Linux login UID
on each request. Queries do not take the release lock.

```sh
cpctrl ck query 'SELECT ServiceName, count() FROM otel.otel_traces WHERE Timestamp >= now() - INTERVAL 5 MINUTE GROUP BY ServiceName'
cpctrl ck query --file timing.sql
cpctrl --output json ck query --file - < timing.sql
cpctrl ck shell
```

Use one statement per request. In the shell, end a line with a semicolon
or enter `\g` on its own line. Use `\r` to clear pending input and `\q`
to exit. Each statement uses a new connection. The file option accepts
UTF-8 regular files relative to the caller's directory. Prefer files or
stdin for sensitive filters. Inline SQL can appear in local shell history.
Keep credentials out of SQL and protect query exports.

The server accepts arbitrary read queries within its grants, including
joins, subqueries and window functions. Leave the default JSONCompact
format in SQL. Text output has tab-separated names and values, with the
query ID and elapsed time on stderr. JSON output contains columns and
rows. Standard cpctrl redaction applies. The 64 KiB input limit, 5,000
rows, 2 MiB response, 256 MiB server memory and ten-second server time
budget are designed for interactive diagnosis. Restrict the time window
before increasing the result size. A failed or cancelled query is never
automatically retried.

### Enable the reader on native ultra only

Disabled by default. Prepare offline on a trusted admin machine. Protect
the output directory outside Git. Supply the verified VM private source
address, numeric VM ID and individual POSIX login UIDs. The helper
generates a fresh password, a 90-day TLS server certificate and a new
immutable Secret manifest. It makes no cloud changes.

```sh
make cp-ck-prepare CP_CK_ARGS="--output $NEW_PRIVATE_DIRECTORY --source $MANAGER_IP --instance $INSTANCE_ID --uid $FIRST_UID --uid $SECOND_UID"
```

1. In an approved change window, verify the target cluster, take the
   usual backup and create the generated `secret.json` in ultra using an
   administrator. The Pod mounts this Secret. Keep the separate
   `manager.json` off Kubernetes and never give either file to operators.
2. Set `cp:ckReader` to true and `cp:ckReaderSecret` to the generated
   name in the private ultra observability stack. Preview the change.
   The existing ClickHouse StatefulSet will restart its single Pod.
   Confirm the original volume, existing ingress rules and a single
   additional TCP 8443 rule for the management host /32. Check that the
   private route and VPC firewall already permit this flow and preserve
   the source IP. Resolve any missing network permissions separately.
   No public endpoint or automatic project IAM grant is provisioned.
3. Inspect the Ready clickhouse-0 Pod and set the manager file's `ip`
   to its verified private IPv4 address. On the management VM install
   this file as `/etc/boxlite-ck.json`, owner root, group cpctrl, mode
   0640. The client validates the certificate against the dedicated CA
   and service name. Recheck and refresh this address after a Pod
   replacement. A stale IP or certificate must fail closed.
4. For a query-only operator, permit only the exact sudo invocation
   `sudo -n -u cpctrl -H /usr/local/bin/cpctrl --output json ck serve`.
   The sudoers command specification must match the executable and
   arguments exactly. Keep the launcher root-owned. Do not grant shell
   access as cpctrl. The SQL travels on SSH stdin. Verify a scoped query,
   denial on an ungranted table, and rejection for an unlisted UID.
5. The manager writes query ID, operator UID, SQL digest, time, row
   count and outcome to
   `/var/lib/boxlite-management/home/ck-audit.jsonl`. Restrict and rotate
   this file. Revoke a reader by removing the UID and corresponding
   launcher permission. Rotate certificates and credentials with a new
   versioned Secret before expiry. To disable access, remove the
   manager file first and revert the opt-in stack configuration in an
   approved window. Verify recovery and telemetry ingestion before
   retiring the old material.

Only the logs, traces and five metric tables in otel receive explicit
SELECT grants. No writer credentials are used. The reader can see data
across the authorized tables, so grant it only to approved telemetry
operators. No tenant-level filtering is applied.

Run `make cp-ck-test` with a local Docker engine to exercise the generated
profile, TLS verification, SQL capabilities and denied actions against
the ClickHouse version pinned by the local integration stack.

## Prepare the management host

This procedure uses one Ubuntu 24.04 x86_64 `e2-standard-2` with an attached
`ultra-management` service account, a 20 GB boot disk and an 80 GB work disk.
It has no public address or Rust toolchain and lives outside the six Pulumi stacks.
Existing `e2-small` hosts with a single boot disk remain valid for deployment
and cleanup under their original receipts. They cannot run the pack job.
The original workstation owns the network until the VM returns a teardown
receipt. Keep the original workstation's private state and credentials
there throughout the operation.

Use only the approved deployment checkout and a private, interactive
terminal with shell tracing disabled. Never put private values in CI logs,
the repository or VM startup metadata. Both Python scripts preview by
default. Adding `--apply` authorizes a real operation.

## Prepare the VM

1. Use the IAM launcher on the Mac to create a new network-only generation
   with `cpctrl env create ultra --module network`. Use a native release
   bucket and omit the mock rehearsal ticket. Verify NAT, Private Google
   Access, available address space, tool download access, and ownership of
   the generation. Keep the generation UUID as `GENERATION`.
2. Configure `CP_ULTRA_PROJECT`, `ZONE` in the supported region, and
   `CP_MANAGEMENT_OPERATOR` with a single authorized OS Login administrator
   email. Use a pinned Ubuntu public image name and numeric ID from an
   independently approved image inventory. Ensure the host Python patch
   matches the CI build. Reserve the name `ultra-management`.
3. Verify that the preexisting ultra infra and release accounts have only
   the intended permissions. The optional delegate step grants the new VM
   identity token creation on these two accounts. Treat the OS Login
   administrator and anyone able to change VM metadata as having those same
   rights. Do not run this step unless that access is authorized. Check
   inherited IAM and firewall policies separately.

Run each step separately after approval. The access step grants instance
OS Admin Login and [IAP SSH](https://cloud.google.com/iap/docs/using-tcp-forwarding)
for this VM IP and TCP port 22. The operator step grants service-account use
on this one identity before instance attachment. The scripts do not edit
project IAM. The operator still needs their own GCE inventory permissions.

```bash
manager() {
    python3 -IB src/apps/deploy/management/host.py "$@" --zone "$ZONE" --generation "$GENERATION"
}
manager identity --apply
manager operator --apply
manager create --image "$UBUNTU_IMAGE" --image-id "$UBUNTU_ID" --apply
manager verify --apply
manager access --apply
manager delegate --apply
```

Requests and resource identities are recorded in
`~/.boxlite-cpctrl/management`. On an error or timeout, stop. Reconcile
the private receipt against provider operations, individual resource IDs,
IAM bindings and the network generation before any further changes.
An ambiguous insert or delete is blocked on a second invocation. Partial
provisioning, lost receipts or partial teardown need operator reconciliation.
Do not reset state or retry by resource name.

If installation fails on a verified, fully provisioned VM **before**
`export-network`, obtain teardown approval, remove delegation if granted,
then run `manager abort-before-handoff --apply` and
`manager remove-identity --apply`. The abort command shares the Mac's
environment lock and checks the original idle, network-only generation.
It refuses every exported network, even if the import failed.

## Install the approved build

Obtain the management artifact for the tested commit through the protected
workflow or from private storage on the workstation. Use an independently
verified `CP_MANAGEMENT_SHA256`, never just the checksum inside the artifact.
Check the asset directory contains only the approved `management.json`,
`cpctrl.tar.gz`, `cp-scaler` and optional checksum. Get the Linux x64
Pulumi CLI SHA-256 for the exact SDK version in `ops.json` from an independent
[Pulumi release](https://www.pulumi.com/docs/install/versions/).
The example uses a freshly downloaded directory called `cp-management`.

```bash
gcloud compute scp --project="$CP_ULTRA_PROJECT" --zone="$ZONE" --tunnel-through-iap \
  --recurse cp-management src/apps/deploy/management/{install,pack}.py ultra-management:~/
gcloud compute ssh ultra-management --project="$CP_ULTRA_PROJECT" --zone="$ZONE" --tunnel-through-iap
```

On the VM, verify both scripts against your trusted checkout. Set
`PACK_SCRIPT_SHA256` to the independently verified digest of `pack.py`.
Omit `--pack-sha256` on legacy hosts. Use the full
commit SHA. Allow outbound HTTPS to Ubuntu, the Google Cloud SDK repository,
PyPI and Pulumi's CLI and provider downloads. The installer runs after
`cloud-init`, installs the signed packages and exact SDK versions, and
verifies the isolated launch before publishing the symlink. For shared
publishing include `--disk-ids "$BOOT_ID" "$WORK_ID"` with the numeric
IDs checked during provisioning.

```bash
cloud-init status --wait
sudo /usr/bin/python3 -IB install.py --source "$HOME/cp-management" \
  --commit "$COMMIT" --sha256 "$CP_MANAGEMENT_SHA256" \
  --pack-sha256 "$PACK_SCRIPT_SHA256" \
  --pulumi-sha256 "$PULUMI_SHA256" --bucket "$CP_RELEASE_BUCKET" --apply
sudo -n -u cpctrl -H /usr/local/bin/cpctrl --help
```

For an attached, idle shared host use the current manifest digest in
`--upgrade-from` in place of `--pulumi-sha256`. Supply both disk IDs and
the verified pack script. Check for unresolved operations first. The
installer holds the exclusive host lock, checks the handoff, both launcher
targets and the existing bucket, and requires unchanged SDK versions.
It copies the private region configuration and reuses the installed
Python and Pulumi directories. Keep their original release directory.
Check both links after a switch or interruption. To revert an idle host,
restore both links to the original verified launcher under the same
exclusive `pack.lock`. Recreate plans with the installed tool.

Before deploying components, provision private configuration files with
owner `root:cpctrl` and mode `0640`. The region config belongs at
`/opt/boxlite-management/<manifest-sha256>/apps/infra/.mstage.config.json`.
The optional `/etc/boxlite-management.json` accepts only a JSON mapping
of the names in `install.py`'s `ALLOWED` to strings, including independent
read, operations and release tokens. Provide only the required values.
No personal cloud credentials belong on the machine.

## Share the release launcher

Each operator connects over IAP using their own OS Login account. Before
granting access, record the association between the operator and their
POSIX UID in a private access register. Grant only the approved operators
permission to run the root-owned launcher as the `cpctrl` user. Keep the
launcher, package, private configuration and sudo policy under administrator
control. A shared login, a shell as `cpctrl` or an editable launcher would
defeat attribution. Administrators with unrestricted sudo remain trusted.

Run these checks in the SSH session. The UID printed by both commands
must match and must identify the person who logged in.

```bash
id -u
cat /proc/self/loginuid
operate() { sudo -n -u cpctrl -H /usr/local/bin/cpctrl --output json "$@"; }
operate operation get "$REQUEST_ID"
```

Use an existing request ID for the last command. The launcher reads the
kernel audit UID after sudo. An unset, root or shared service login fails
closed. Resolve missing audit login records with the host administrator.
Changing shell variables cannot establish an operator identity.

Everyone uses the same generation, environment lock and private state
directory. The person who planned a release must apply it. If interrupted,
check the original request before resuming. A second authorized operator
can resume an existing intent with the original plan, digest and reason
while it still owns the environment. Keep the request ID for handoff.
The engine records the planner UID, executing UID, phase, component, action,
tag and manifest digest in the private audit record. Check the final receipt
for the outcome. An attempt alone does not prove success.

### Publishing from another workstation

The management VM owns the attached generation and the delivery journal.
Each publisher uses a personal Google login, an individual OS Login session
and the same verified tool archive as the VM. The workstation can check a
generation without importing a Pulumi checkpoint or a host creation receipt.
Only the original network owner can return the network or remove the VM.

Before packing, check the VM and both numeric disk IDs against the approved
inventory. Use `operate env publisher ultra` to verify the attached generation
and network. Compare the returned generation, instance, zone, commit and
archive digest with the release inputs. Use `--management-zone "$ZONE"`
with direct publication to repeat the check over strict IAP SSH.
Keep the original receipt path for initial provisioning before handoff.

## Offline disk assembly

Use the approved tool bundle for the entire operation. The workstation
can select a [compatible business commit](../README.md#publish-one-component-without-disk-assembly).
The offline job uses the Runner commit in the verified inputs. The workstation
rechecks that commit and all pack hashes before publication. For a package-only
Runner update, skip disk assembly and keep the current management generation.
Finish or recover any active publication before switching generations.
The Mac retains the operator credentials. The VM runs `cpctrl release pack`
as the separate `cppack` user inside an isolated network namespace. The job
has no access to the metadata service, managed configuration or deployment
state. It uses guestfish with software emulation. A host lock excludes
concurrent deployment while each packing operation runs.

For an attached generation, obtain `VM_ID` from `operate env publisher ultra`
and verify the two disk IDs against GCE. Before handoff only, use
`manager verify --apply` and the VM ID from the provisioning receipt.
Pack attempts are logged with the audit login UID and job ID in
`/var/lib/boxlite-management/pack-audit.jsonl`. Check the job receipt for
the result.

After approval, run the following on the Mac. Use a fresh private directory
for `INPUT`. Place the clean raw disk at `base.raw`, the reviewed manual
release spec at `spec.json`, the verified programs under `services/`, the
five runtime files and inventory under `runtime/`, and **only** the five
public trust files under `trust/`. The release bucket must match the one
selected at installation. Do not send credential files or private keys.

The work disk keeps the clean Runner host base keyed by `base_raw_sha256`.
Keep the original with the maintainer for cache misses. On a cache hit,
operators using direct job transfer only need the [private profile and CI files](../README.md#automatic-inputs-for-an-existing-ultra-pool).
The builder verifies the cached bytes and
installs into a separate copy. A new base digest requires a full upload.
This cache contains no guest Box images or per-host credentials.

```bash
set -euo pipefail
umask 077
test -n "$VM_ID"
JOB_UUID=$(uuidgen | tr '[:upper:]' '[:lower:]')
pack_remote() {
    gcloud compute ssh ultra-management --project="$CP_ULTRA_PROJECT" --zone="$ZONE" \
      --tunnel-through-iap --strict-host-key-checking=yes \
      --command="sudo -n /usr/local/bin/cp-pack-job $GENERATION $VM_ID $*" \
      -- -T -o BatchMode=yes -o ForwardAgent=no -o "HostKeyAlias=compute.$VM_ID"
}
# First use only, after separately verifying the new 80 GB work disk.
# pack_remote prepare initializes its ext4 filesystem.
printf '%s\n' "$TAG" > "$INPUT/version.txt"
BASE_SHA=$(jq -er '.base_raw_sha256 | select(test("^[a-f0-9]{64}$"))' "$INPUT/spec.json")
HIT=$(pack_remote cached "$BASE_SHA" | jq -er '.cached | select(type == "boolean") | tostring')
PACK_INPUTS=(version.txt spec.json)
if [[ "$HIT" == false ]]; then
    test "$(shasum -a 256 "$INPUT/base.raw" | cut -d' ' -f1)" = "$BASE_SHA"
    PACK_INPUTS+=(base.raw)
fi
COPYFILE_DISABLE=1 tar -czf - -C "$INPUT" "${PACK_INPUTS[@]}" \
  services/{cp-api,cp-runner,autoscaler-next} \
  runtime/{runtime.json,boxlite-shim,boxlite-guest,vmlinux,guest-mke2fs,guest-resize2fs} \
  trust/{trust.json,trust.pub,trust.sig,rpc-ca.crt,https-ca.crt} | pack_remote upload "$JOB_UUID"
pack_remote run "$JOB_UUID" > "$PRIVATE/$JOB_UUID.json"
PACK_SHA256=$(jq -er '.sha256 | select(test("^[a-f0-9]{64}$"))' "$PRIVATE/$JOB_UUID.json")
```

### Direct transfer for a release reusing a verified data image

For an attached generation use `--pack-job "$JOB_UUID" --management-generation "$GENERATION"
--management-zone "$ZONE"
--pack-sha256 "$PACK_SHA256"` with `cpctrl --env ultra release publish`
on the Mac. Run with `--preflight` first. The original host key must already
be trusted. Preflight reads the small assembly receipt over IAP and checks
the commit, inputs and digest. The live invocation reserves a fresh version
and opens one create-only session for the specific system archive.

After assembly a separate transfer runs as `cpctrl` and receives the session
over SSH stdin. It checks the local archive, uploads once, and uses the
release identity's existing bucket read access to hash the exact generation.
The Mac checks the returned job, generation and digests before submitting the
image import. Keep session URLs out of logs. If a reply is lost, inspect the
original private receipts and object before taking further action.

### Workstation transfer

For a new data disk or a host without direct transfer, download the pack
before starting a publication.

```bash
PACKED="$PRIVATE/$JOB_UUID"
mkdir -m 700 "$PACKED"
pack_remote download "$JOB_UUID" | tar -xf - -C "$PACKED"
test "$(shasum -a 256 "$PACKED/pack.json" | cut -d' ' -f1)" = "$PACK_SHA256"
```

Pass `--packed-dir "$PACKED" --pack-sha256 "$PACK_SHA256"` to the Mac
publisher with the original inputs. Verify the publication before running
`pack_remote clean "$JOB_UUID"`. Never rerun a job with the same UUID after
an interrupted upload or failed assembly. A completed job permits another
download. Inspect the existing receipt before retrying an unknown cloud write.
Cleaning a job preserves verified bases on the private work disk. If the
cache probe fails, stop and check the installed packer and work disk.

## Transfer and return the network

On the Mac, preserve both receipt files in a private directory. Do not
forward a partial or unknown command result. The wrapper supplies
`--managed-ultra` automatically. Start with two workers on this small VM
and monitor memory before increasing concurrency.

```bash
umask 077
remote_cpctrl() {
    gcloud compute ssh ultra-management --project="$CP_ULTRA_PROJECT" --zone="$ZONE" \
      --tunnel-through-iap --command="sudo -n -u cpctrl -H /usr/local/bin/cpctrl --output json $1" -- -T
}
cpctrl --output json env export-network ultra --zone "$ZONE" > attached.json
remote_cpctrl 'env import-network ultra' < attached.json
remote_cpctrl 'env create ultra --jobs 2'
```

After **explicit teardown approval** and removal of all Runner VMs, save
the audit evidence and back up any required data before deleting the boot
and work disks. The command checks both numeric disk IDs and the retained handoff against the original network
owner's receipt. Remove delegation if previously granted. Deleting the
instance and dedicated identity also retires their resource-scoped grants.
Verify no residual grants, instances, disks or firewall rules remain.

```bash
remote_cpctrl 'env destroy ultra --keep-network --jobs 2' > retained.json
manager undelegate --apply
manager delete --apply < retained.json
manager remove-identity --apply
cpctrl env reclaim-network ultra < retained.json
cpctrl env destroy ultra
```

## Native release on the management VM

Push builds of the development branch run the control-plane checks first.
The management job has read-only repository access and needs no cloud
credentials. For manual integration, use the
[standalone publisher](../README.md#manual-native-publication-for-ultra)
on the Mac with [offline disk assembly](#offline-disk-assembly) or a
dedicated Linux publisher, then pass the verified version and checksum to
the management host. The following GitHub settings apply only to automated builds.

Use the [protected ultra tag workflow](../../ci/README.md#native-ultra-tag-builds)
to build a native candidate from the tested branch tip. The workflow fixes
`ultra_native=true` and `ultra_mock=false` and uses the private Linux builder.
Provide `CP_ULTRA_PROJECT`, `CP_ULTRA_BUILDER`, `CP_ULTRA_WIF`,
`CP_ULTRA_BUILD_SPEC`, `CP_ULTRA_RELEASE_BUCKET`, `CP_BASE_RAW` and
`CP_NATIVE_RUNTIME_DIR` as protected environment secrets in `cp-build`.
See [native build inputs](../README.md#native-runner-inputs). Omit
`programs.api` to build the Linux API from the same checkout as Runner.

Supply the pinned system and data image paths in `CP_SYSTEM_IMAGE` and
`CP_DATA_IMAGE` before provisioning runner-infra. Match the template version,
private artifact bucket and API dispatch port to the candidate. Check both
numeric image IDs against GCE. Start the region in observe mode with
`testScaleIn` disabled. Check both [dispatch ports and mutual TLS
identities](../README.md#native-dispatch) before enabling traffic.
Provide the private HTTPS CA under key `ca.crt` of
Secret `ultra-api-ca` and at `CP_API_CA_FILE` on the management host.
Provision the dedicated API and Autoscaler secrets, the API TLS certificate,
database and telemetry credentials separately. The management host uses
`CP_SCALER_READ_TOKEN`, `CP_SCALER_OPS_TOKEN` and
`CP_SCALER_RELEASE_TOKEN` over ephemeral Kubernetes port forwards. No
external listener or persistent tunnel is needed.

Follow the [initialization sequence](../README.md#environment-selection-and-recovery).
Check the [full native candidate](../README.md#native-rollout) before
the first component and again before binding. An API-only build, a
single-component build (including migrations) or an unknown candidate
cannot initialize or bind a pool.

Confirm the attached generation, six ready stacks, approved scope and
no completed initialization. Retain one release UUID, candidate tag and
manifest digest throughout initialization. Give every component its own
request ID.

Review and authorize each plan, then check its ID, digest and result
before proceeding.

1. In the VM's private terminal, bring up observability and check the
   Collector. Use the reviewed plan's own ID and digest for each apply.

   ```bash
   operate() { sudo -n -u cpctrl -H /usr/local/bin/cpctrl --output json "$@"; }
   operate plan otel-collector deploy --tag "$TAG" --sha256 "$MANIFEST_SHA256" \
     --release-id "$RELEASE_ID" --options '{"bootstrap":true}'
   operate apply "$OTEL_PLAN_ID" --digest "$OTEL_PLAN_SHA256" --reason "initial ultra telemetry"
   ```

2. Require OTLP logs, traces and metrics to each return HTTP 200 with
   no rejection or partial error. Only then plan the primary migration.

   ```bash
   operate plan migrate deploy --tag "$TAG" --sha256 "$MANIFEST_SHA256" \
     --release-id "$RELEASE_ID" --options '{"bootstrap":true}'
   operate apply "$DB_PLAN_ID" --digest "$DB_PLAN_SHA256" --reason "initial ultra migration"
   ```

3. Check the entire candidate SQL set in sorted filename order, including
   both `0005` files, `0006` and `0007` in this eight-file checkout.
   Verify raw-byte SHA-256 values, pool initialization, ledger readback and
   commit on the selected primary with enrollment enabled or disabled.
   Deploy Envoy and verify both write and cross-entry read directions.
4. Verify an empty directory and no active configuration. Deploy `regions`
   with `bootstrap`, `expected_version` zero and a positive `config_version`.
   Check the immutable snapshot, active configuration and directory readback.
5. Start API and both Autoscaler replicas in observe mode. Check the
   loaded settings on every Pod. Stop if any receipt is missing, belongs
   to a different request or cannot establish the order.

#### Verify the first binding

Recheck the full candidate and [empty pool conditions](../README.md#native-rollout),
including active control, verified inventory, empty open-plan snapshot
and empty stable pointer. Plan and authorize `runner bind` separately
with the same pins and empty options.

Before applying, check the request ID, release UUID and expected revision
against the approved plan. The [managed ticket check](../release/lifecycle.py)
compares the candidate tag and digest during binding. Verify the release
UUID independently.

On a verified bind, the [release engine](../release/engine.py) marks
the generation initialized before writing the receipt. Check the receipt
against the original request and release. Confirm that the revision
increased by one and read back both stable pointer fields.

Recovery can find matching pointers without proving the revision change.
Stop if evidence is incomplete. Require separate approval for a higher
configuration version.

#### Recover an operation or plan the next release

An interrupted operation retains its request ID, plan and digest. Inspect
it with `operation get` before using `resume`. Never repeat a write probe,
migration or binding solely to replace a lost receipt.

Use individual plans for later deploy, scale, resize or rollback actions.
Roll back a finalized Runner version by deploying the previous verified
binary through a new rollout. Never roll back database schema automatically.

### Check workload access before enabling capacity changes

Run `operate env test ultra --check scaler-iam` separately. It checks
effective permissions from both live Autoscaler Pods via a fixed read-only
diagnostic, using the management operator's narrowly scoped Kubernetes
exec access. No bearer token is returned. The selected service account
must be `ultra/autoscaler-next` with GKE Workload Identity. Inspect the
service account UID and grant only reviewed IAM bindings to that UID.
The management identity and the node identity are separate.

The diagnostic lists missing project, subnet, image, template, artifact
and Runner identity permissions. It flags broad instance control, disk
resize, act-as and policy write access. The ultra rehearsal checks every
discovered host and retained data disk up to four hosts. Empty pools,
larger inventories, replica disagreement and changes to the workload or
inventory during verification block the check. Rerun after commissioning
the first controlled host. Check permissions on future hosts separately.
Validate IAM conditions independently before enabling writes. Keep
the pool in observe mode whenever shared-project isolation is uncertain.
Neither this command nor the installer grants project-level permissions.
Real retirement still requires the controller's complete API, heartbeat,
ledger, stop ownership and VM evidence.

### Delegate one Native Runner insert to an authorized publisher

Use this path only for an initialized ultra generation attached to this
management VM. Keep the same verified
`cpctrl.tar.gz` on both machines and the same private `CP_RELEASE_BUCKET`.
Install the workstation IAM launcher with the reviewed `ultra_probe` build
from that commit. The launcher pins the probe digest. Verify the management
SSH host key separately before using strict host key checking over IAP.

* The personal Google identity needs IAP, OS Login, the fixed management
  launcher via sudo and approved GCE inventory, insert, Runner service
  account attachment, artifact read and label permissions. No personal
  access token is copied to the management VM or cluster.
* The managed release identity needs the existing network, Stack and GKE
  read path. Its database probe must read `pool_control` and `scaling_plan`
  on the primary over TLS. The Autoscaler workload needs quota, inventory,
  operation and artifact reads. It creates the plan and independently
  verifies the insert, host registration and binary.
* Deploy the Native Autoscaler with `{"native_delivery":"mac"}`. Verify
  both replicas before activating `scale_out` with an approved regional
  configuration. Keep `testScaleIn` off. Only qualified `n4-standard-32`
  placements in us-east5 with 100/640 GiB Hyperdisks and a pool limit
  of at most four are accepted. Observe mode cannot issue new inserts.

On the publisher's Mac, use both identifiers from one live Autoscaler create
plan. The management host checks the current pool pointer, deployment,
leader and generation while holding the environment lock.

```sh
cpctrl env deliver ultra --plan-id "$PLAN_ID" --request-id "$REQUEST_ID" \
  --management-zone "$ZONE" --management-generation "$GENERATION"
```

The network owner can omit both management arguments when using the original
delegated generation. Before granting one insert the VM records the plan,
request, batch digest, adapter fingerprint and submitting UID under the
environment lock. A second publisher can use the same IDs to reconcile a
claimed insert. The adapter checks the operation and exact VM before labeling.
An unconfirmed claim without a matching operation stays unresolved. Never
clear a claim to retry. A verified delivery covers the VM, labels and both disk
identities. Wait for controller confirmation of registration and
readiness before using the capacity. The mock retirement command rejects
Native hosts.

## Manage individual operator roles

Use the matching operator bundle, an existing personal OS Login account
and a separately authorized administrator. Only trusted access
administrators can run the exact root launcher
`sudo -n /usr/local/bin/cpctrl access-admin`. Do not delegate root access
to publishers or readers. No command here grants Google IAM, IAP, OS Login,
Kubernetes RBAC, service account delegation or business API permissions.

Obtain the intended operator's POSIX name and numeric UID independently.
Check their mapping against OS Login. Review the default preview before
adding `--apply` to the exact same command.

```bash
cpctrl access list
cpctrl access grant "$LOGIN_NAME" --uid "$LOGIN_UID" --role telemetry-reader
cpctrl access grant "$LOGIN_NAME" --uid "$LOGIN_UID" --role publisher
cpctrl access revoke "$LOGIN_NAME" --uid "$LOGIN_UID" --role telemetry-reader
```

Only select approved roles. The reader role requires the existing private
reader configuration. Publisher rules use sudo 1.9.10 or later and permit
the scoped operator view and component release commands. Reviewed plans
retain the original UID requirements and shared environment lock. Local
rule changes are audited. The list does not enumerate inherited permissions.
External grants are never removed. For an incomplete change or UNKNOWN,
inspect the current state and audit before reconciling the original action.

### Recover a changed ClickHouse Pod address

After the Pod is Ready, the administrator can look up its private address
over IAP with their personal GKE access. Verify the preview first.

```bash
cpctrl access refresh-ck
cpctrl access refresh-ck --apply
```

The management host validates TLS before persisting the address. To enable
automatic discovery on subsequent queries, preview with `--auto` and repeat
with `--auto --apply`. This requires preexisting management identity access
to the ultra cluster description and get on the named clickhouse-0 Pod.
When automatic discovery cannot establish the endpoint, no SQL is sent.
The standard refresh without --auto restores the verified fixed address.
