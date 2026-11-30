## TL;DR

GCP observes the first runner for five minutes, then updates the remaining runners in parallel through OS Config.

# GCP runner operations

[Cloud guide](README.md) · [Infrastructure index](../../README.md)

Use the shared [artifact build/promotion](../runners.md#build-and-promote),
[release update](../runners.md#upgrade-or-roll-back-a-release) and [scaling](../runners.md#scale-out) commands.
Development binaries live in the stage's GCS artifact bucket.

## Rollout behavior

Runner VMs carry `boxlite-stage=<stage>` alongside their logical `boxlite-runner` label.
Every OS Config inclusion entry requires both labels, so dev and stage can share a project
and zone without selecting each other's runners. For example, a stage canary requires
`boxlite-stage=stage` AND `boxlite-runner=default`; the dev canary uses `boxlite-stage=dev`.
Separate inclusion entries are ORed, so the stage label must stay inside every runner entry.
These labels isolate policy targeting, not IAM permissions or other applications using the same stage name.

For existing shared-project hosts, narrow every dev/stage Runner assignment before adding stage labels
to VMs. Wait for each new narrowed revision to finish rollout and become the baseline, then add the
correct stage label while preserving existing labels. Changing labels is an in-place operation;
it does not replace VMs or disks. Preserve policy scripts, target versions and rollout settings.
Do not run an older deployment during or after migration: it can restore the unscoped selectors.
Inspect both environments afterward; narrowing selectors does not undo earlier wrong-environment execution.

mdeploy splits the fleet into two disjoint OS Config assignments:

| Assignment | Hosts | Rollout |
| --- | --- | --- |
| `<app>-<stage>-runner-binary` | First runner | One host, 300-second observation window |
| `<app>-<stage>-runner-binary-fleet` | All remaining runners | 100% parallel, no additional observation window |

Pulumi waits for the first assignment's rollout before starting the second, and waits for both to finish.
A single-runner stage has only the first assignment. For four runners, the configured observation time
falls from four five-minute windows to one; agent execution and reporting still take additional time.

Each assignment has a 40-minute create/update timeout, covering convergence and observation, including
the initial migration from a whole-fleet assignment. This is an upper bound, not an added wait:
completed operations proceed immediately. Deletion keeps the provider's default timeout.

Each assignment carries a binary policy and an NFS client package policy. Secret Server enrollment uses the `runner-enrolled-binary` policy. Both binary policies converge the managed environment, including the Cloud network scope, before swapping the binary.

Environment convergence remains pending after a failed restart. The next policy run retries activation before reporting compliance.

When `BOXLITE_RUNNER_ENV` sets `"KRUN_USE_THP":"1"`, the same group configures host THP before applying the environment. With THP opt-out, the environment and binary can converge before the host THP check. That check still governs the policy's compliance report.

The package policy installs `nfs-common` on existing hosts. It covers hosts whose startup script predates Filestore. New hosts use the current [runner sizing settings](../configuration.md#runner-sizing).

To enable THP, set `"KRUN_USE_THP":"1"` in the stage's `BOXLITE_RUNNER_ENV` JSON while preserving its other keys. This setting replaces the entire managed environment map.

Existing hosts retain their disks, image caches and local Box state. Machine type, boot image and startup script changes apply at creation.

`runner:update` checks exact stage and Runner selectors and requires the ordered Cloud scope resource in each assignment. Run `mdeploy` first to install or migrate the assignments. `runner:update` preserves the deployed environment, enrollment and package resources while changing the binary target.

`runner:update` waits up to 900 seconds for each targeted policy to report the updated revision as compliant. A failed update, missing report, stale revision or failed THP check stops progression before the fleet assignment. `mdeploy` waits for the assignment rollout operation, so inspect its compliance reports separately.

The first Runner must be running and Runner labels must be unique after normalization. The next `mdeploy` reasserts the checkout's policy target. Release downgrades require `--allow-downgrade`.

Both paths verify binary checksums and readiness. A healthy enrolled Runner can refresh a missing version record after OS Config verifies the installed executable against the serving process. An enrolled Runner with a failed health endpoint can advance through OS Config when the recorded executable hash matches and the target is strictly newer.

Normal updates use OS Config. IAP and OS Login remain available for authorized administration.

For an existing deployment, run mdeploy once to narrow the original assignment to the first runner and
create the fleet assignment. `runner:update` refuses the old whole-fleet layout before changing either
assignment. If an earlier rollout is still in progress, let it finish or investigate it before retrying.
The five-minute window controls rollout pacing; it does not continuously test box creation or tunnel health.

## Data disk

Each host gets its own Hyperdisk Balanced disk, `<app>-<stage>-runner-data[-N]`, attached as `boxlite-data`:
200 GiB by default, with optional `deploy.runners.dataDiskGb` selecting its capacity at creation.
Performance stays at 3,600 IOPS and 290 MiB/s (240 MiB/s on `small`, the n4-standard-4 limit). Box state lives on it:
the boot script formats a blank disk once and mounts it at `/var/lib/boxlite` with `nofail`, so `rootDiskGb`
sizes only the boot disk. The runner unit requires that mount: a host whose disk does not mount still boots
and stays reachable, with the runner stopped: `systemctl status var-lib-boxlite.mount` says why, or
`/var/log/runner-setup.log` when the boot script refused a disk that was missing, not blank, or would hide data.
A deploy sets size and performance only at creation and never
changes them back, so grow the disk online; the disk is protected, so a deploy that would replace it fails.
Each host's unit environment names its own disk — `GCP_PROJECT_ID`, `GCP_ZONE` and `RUNNER_DATA_DISK_NAME`, converged by
the same OS policy as the rest of the unit environment, each host reading its own row of the fleet table — which is what the
control plane reads to grow the disk online without a deploy. The resize grant is the API's alone, bounded to this stage's
data-disk prefix in this zone.
The attachment is fixed at creation too: a host that existed before its disk does not get it attached,
and that disk stays unattached, and billed, until the host is destroyed and recreated; a `--replace`
would carry the ignored attachment over.

## Cloud network scope

The GCP stack derives guest egress protection from deployed resources. It uses
the Runner, Cloud Run egress and managed proxy subnets, plus the GKE secondary
ranges and the allocated private service range.

Boot and the in-place OS policy write the stage and scope to the Runner
environment. The Runner sends the scope to gvproxy at launch and verifies
detached backends before reporting readiness.

```mermaid
flowchart LR
  network["GCP network resources"] --> deploy["Runner boot or OS Config"]
  deploy --> env["Runner environment"]
  env --> runtime["Runner Runtime"]
  runtime --> gvproxy["gvproxy in the shim"]
  gvproxy --> filter["TCP, UDP and DNS checks"]
```

Use the existing control-plane draining operation before changing a live pool's
network scope. Confirm old forwarding has stopped on every affected host before
changing its network reachability. After an interrupted rollout or rollback,
keep placement paused until the hosts are serving the intended Runner build
with its matching network scope.

```mermaid
sequenceDiagram
  participant Operator
  participant API as Control plane
  participant Fleet as Affected Runners
  participant Deploy as mdeploy
  Operator->>API: Pause placement
  Operator->>Fleet: Drain and check forwarding has stopped
  alt Old forwarding stopped
    Operator->>Deploy: Apply the matching scope and binary
    Deploy->>Fleet: Write the scope before starting the candidate
    Fleet->>Fleet: Verify scope and detached backends
    alt Candidate verified
      Operator->>API: Reopen placement
    else Rollout interrupted or candidate unverified
      Operator->>API: Keep placement paused
    end
  else Stop unconfirmed
    Operator->>API: Keep placement paused
  end
```

Check the candidate with a real Box on GCP. Verify permitted TCP, UDP and DNS
traffic and confirm a protected destination receives no traffic even when the
Box allow rule matches. The private gvproxy `GET /network/cloud-scope` endpoint
reports the applied deployment scope for the specific Box.

### Qualify a dual-stack pool

Set `deploy.runners.externalIpv6` to `true` for a GCP stage that supports external
IPv6. The deploy configures the shared subnet and Runner NIC for dual-stack,
and adds the assigned subnet prefix to the Runner's trusted network scope.
The existing private IPv4 NIC and Cloud NAT path continue to serve IPv4.

The Runtime checks the Linux route and its selected source before preparing a
dual-stack Box. Gvproxy verifies the route in the forwarding process and binds
native TCP and UDP sockets to that Runner NIC and source. It also blocks guest
connections to the managed IPv6 subnet, alongside the existing IPv4 protection.

Keep placement on the verified release floor. Check an allowed IPv6 endpoint,
a denied endpoint and the same policy after restart from a real GCP Box.

Without an IPv6 declaration or a matching live route, the Runner can still
prepare IPv4 policies. A saved dual-stack Box requires its original Guest link
and matching host route when it starts or is adopted.

### Qualify managed checkpoint capture and restore

Enable checkpoint storage for v2 Runners. Each qualified Runner lease carries
its GCP project, zone, numeric instance ID and work-disk IDs in
`protected_checkpoint_identity`.

For a Box created with a complete outbound policy, the Runner can retain its
creation journal for retries after the Box is ready. An authorized managed
checkpoint can capture that Box once it is stopped and the Runtime confirms
the requested snapshot matches its committed policy.

Drain affected Runners before rollback. Their existing claims can settle
under the original lease, while pending jobs wait for an eligible owner.

For a permanently unavailable Runner, record completed instance and disk
deletions in `protected_checkpoint_retirement`. Retirement and lease revocation
are ordered with checkpoint work, and the API rechecks lease expiry before
publishing a receipt. The API matches each deletion to the enrollment and
verifies object removal for failed captures and uploads.

The API performs object deletion outside the claim transaction and rechecks
the retired writer and archive identity before clearing the hold.

The API rotates eligible checkpoint work between Runner attempts. Failed cleanup
continues to hold the affected artifact until disposal is confirmed.

Storage attempts have up to 30 minutes for copy work and one minute for
cleanup. Started native work holds its operation lock through completion.

Record versions and live results from the isolated GCP pool before rollout.
See the [acceptance matrix](../../../e2e/network-coverage.md#gcp-complete-outbound-acceptance).

## Verify and recover

Inspect both assignments (only the first for a single-runner stage), including the binary policy and its
unit-environment resource after mdeploy:

```bash
gcloud compute os-config os-policy-assignment-reports list \
  --project=<project> --location=<zone> --assignment-id=<assignment-name>
gcloud compute os-config os-policy-assignment-reports describe <assignment-name> \
  --project=<project> --location=<zone> --instance=<runner-name> --format=json
```

Then perform the shared [registration, identity and box checks](../runners.md#verify-and-recover).
If convergence fails, inspect the host's OS Config result and service logs before retrying.
After a deployment timeout, check the assignment's current rollout state and reports: the cloud
operation may complete after Pulumi stops waiting, while the dependent fleet update remains pending.
A compliant policy alone does not prove box creation or tunnel health.

A GitHub Actions Apply retry reads reports for the current assignment revisions.
Missing or stale reports keep the current assignment.

When a current report confirms noncompliance, Apply acquires a new Cloud fence.
It drains every Runner in the affected batch before writing a new assignment.

A permission error stops qualification and identifies the required report-read
permission.

If an unfinished rollout still owns a fence, recover its existing assignment
and verify its reports before requesting a new rollout. When the new fence is
recorded and the assignment write is interrupted, Apply resumes that fenced write.

Preview and Apply check the power state of existing Pulumi-managed Runner slots.
A `TERMINATED` slot and its disks remain managed even if `RUNNERS` is smaller.

Apply disables scheduling on stopped slots and deploys and verifies the release on the remaining slots.
Apply stops before changing the stack if `RUNNERS` would omit a slot whose power state is not confirmed stopped.
The primary Runner must be running to serve as the release canary.

Runner-only Apply can reuse assignments from a full Apply with the same stopped slots.
Changing which slots belong to an assignment requires a full Apply.

To return a stopped slot to service, include it in `RUNNERS`, start it and run Apply.
Confirm it has qualified for the deployed version before re-enabling scheduling.

Source: [GCP runner provider](../../mdeploy/stack/providers/gcp/runners.ts),
[operator updater](../../mdeploy/src/runner-update.ts).
