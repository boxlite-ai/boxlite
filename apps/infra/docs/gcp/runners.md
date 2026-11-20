## TL;DR

GCP observes the first runner for five minutes, then updates each zone’s remaining runners in parallel through OS Config.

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

## Runner placement

Set `deploy.runners.runnerZone` to a zone in the stage region to select where new runner slots are created.
Existing slots keep the zone recorded for their VM or data disk, including a retry after disk creation.
Without this setting, new slots use the stage zone (or the region's `-a` default).

For example, adding a third runner with `runnerZone=asia-southeast1-c` preserves the first two runners in `asia-southeast1-b`.
Use a full `api+runner` preview and verify that only the new slot gets a new VM and disk before applying.

## Zonal rollout policies

mdeploy groups OS Config assignments by rollout order and zone:

| Assignment | Hosts | Rollout |
| --- | --- | --- |
| `<app>-<stage>-runner-binary` | First runner | One host, 300-second observation window |
| `<app>-<stage>-runner-binary-fleet` | Remaining runners in each zone | 100% parallel, no additional observation window |

Each fleet zone has its own assignment with Pulumi logical name `RunnerBinaryFleet-<zone>`.
Run a full `api+runner` deployment to migrate stacks with the old `RunnerBinaryFleet` name.
The assignment in its recorded zone adopts that name as an alias, preserving its GCP identity.

If a zone has no remaining fleet runners, its assignment is removed. Other zones keep their logical names.
Pulumi waits for the canary and then each fleet assignment in order.

A single-runner stage has only the first assignment. For four runners, the configured observation time
falls from four five-minute windows to one; agent execution and reporting still take additional time.

Each assignment has a 40-minute create/update timeout, covering convergence and observation, including
the initial migration from a whole-fleet assignment. This is an upper bound, not an added wait:
completed operations proceed immediately. Deletion keeps the provider's default timeout.

Each assignment carries binary (or `runner-enrolled-binary` when Secret Server host enrollment is enabled), NFS client package, and unit-environment policies. When `BOXLITE_RUNNER_ENV` sets `"KRUN_USE_THP":"1"`, `configure-thp` runs before `converge-unit-environment` in the same ordered resource group (`runner-unit-env`, or `runner-enrolled-binary` alongside `swap-binary`) so `KRUN_USE_THP=1` is not applied if host THP fails; when `KRUN_USE_THP` is unset, removed, or not `"1"`, `converge-unit-environment` (and `swap-binary` when enrolled) runs before `configure-thp` so THP opt-out, unrelated environment updates, and the enrolled binary swap can finish on the current host even if host THP fails afterward. Because `configure-thp` still attempts convergence in the same policy (`runner-unit-env`, or `runner-enrolled-binary`), its failure still leaves that policy non-compliant on that host: during `runner:update`, that non-compliance stops progression at the canary at its 900-second deadline (even when the canary's binary swap finished) without submitting `<app>-<stage>-runner-binary-fleet` until the canary's THP failure is repaired and `runner:update` is retried.

`mdeploy` waits for assignment operations. Before retiring GCS access, it also requires each host to report a compliant binary policy at a fresh revision after boot publication. Inspect the remaining policy reports after deployment as described below.

An update converges
the API address, volume backend, registry proxy host, host THP (`enabled=madvise`, `defrag=defer`) and `nfs-common`; the package policy also covers
existing hosts whose startup script predates Filestore, without requiring SSH or a boot-script rerun.
`runner:update` preserves existing package, enrollment, and environment policies (`runner-nfs-client` and `runner-unit-env`, as well as `configure-thp` and `converge-unit-environment` inside `runner-enrolled-binary`) but cannot add new policies or resources to an older assignment; run
mdeploy first to add `runner-nfs-client` or `configure-thp`. New hosts install the same package and THP configuration from their boot script.
To enable `KRUN_USE_THP` on a stage's runners, inspect the stage's current `BOXLITE_RUNNER_ENV` JSON object in `mstage` and add or update `"KRUN_USE_THP":"1"` while preserving all existing keys (such as `BOXLITE_EXPERIMENTAL`): `BOXLITE_RUNNER_ENV` replaces the entire managed runner environment map, so do not overwrite an existing map with a single-key `BOXLITE_RUNNER_ENV='{"KRUN_USE_THP":"1"}'` assignment. Existing hosts retain their disks, image
caches and local box state; machine-type and boot-image/startup changes do not resize or replace them.
New hosts use the current [runner sizing settings](../configuration.md#runner-sizing).

Before writing any policy, `runner:update` checks that every runner is running and has the correct stage label.
It inventories assignments across the region to detect policies left behind by missing VMs.

Runner labels must be unique after normalization, and every zonal assignment must select its exact stage and runners.

The command uses the same Pulumi stack as mdeploy to update the canary first, then each fleet assignment in order.
For each rollout it waits up to 900 seconds for every targeted host to report every policy as `COMPLIANT` at the updated revision.
A failed update, non-compliant policy, missing report or stale revision stops progression.

For explicit rollbacks and releases involving a GCS grant, the confirmation policy checks GCE startup before validating or installing the binary. It waits up to ten minutes for the startup service to start and finish, without holding the installation lock.

An idle service can report success before it runs. Confirmation requires a successful result and a positive `ExecMainExitTimestampMonotonic` for this boot. A failed or unreadable service leaves the host unconfirmed.

```text
GCE startup   pending → running → successful exit
OS Config     wait outside lock ────────────────→ take lock → verify or install → confirm
              failure or timeout ───────────────→ stop confirmation and keep the grant
```

Ordinary releases and explicit rollbacks check the serving version and release digests under the installation lock. Even when the installation record matches the disk file, both policy phases hash the executable of the systemd MainPID and recheck the PID and health response.

Two builds can report the same version. If the process still runs the previous build, validation requests enforcement. Enforcement replaces it and verifies the restarted executable against the selected archive before reporting success.

Every GCP boot refreshes the gcsfuse keyring without prompting. A failed conversion leaves the installed keyring intact.

Boot verifies the archive, extracts it beside the installed executable and checks the staged file. Failed extraction leaves the executable and its records untouched. After successful extraction, boot clears the previous OCI digest and renames the candidate into place under the installation lock.

A release writes the installed version and executable SHA-256, then publishes the manifest digest, archive digest and executable SHA-256 together in `.oci-digest`. A staged build leaves the release digest absent.

If the digest write fails, boot stops. Explicit rollback waits for successful startup and then fetches the selected release when its digest is missing. The host must verify the release and publish its digest before reporting success.

For a serving Runner, a missing or inconsistent record triggers verification against the selected archive. This includes a digest record without an executable hash. A matching version alone cannot distinguish two builds.

An enrolled host repairing a damaged record for the selected release checks that the running executable and installed file share an inode before rewriting the record. When the installed bytes match the verified archive but the stable process runs different bytes, enforcement uses that same download to replace the process. An unreadable executable or changing MainPID leaves the host unconfirmed.

A running service with a missing unit file blocks even an ordinary release. Before startup confirmation, OS Config can defer installation to a new VM's boot script.

Disk-only confirmation requires an existing service unit, an inactive and disabled service, and matching installation and release records. A missing unit, unknown service state or inconsistent record leaves that host unconfirmed. The batch timeout lists the outstanding hosts.

Before the canary, a manual release reads the kernel URL, SHA-256 and health port from each assignment’s binary policy. The validation and enforcement scripts must agree on a recognized kernel configuration. An additional reference to a managed kernel setting outside its generated block stops the command and names the assignment. For example, a second `KERNEL_HEALTH` assignment can change the validator’s effective port.

A manual release also checks the recorded startup installer for every VM. An unrecognized or locally modified installer stops the rollout and names the VM. Use a standard `mdeploy --components runner` deployment to publish a recognized installer after reviewing the pending configuration.

After the final batch, the stack changes only the artifact installer in each VM’s startup metadata. For example, a host deployed with `KRUN_USE_THP=0` retains that setting even if the stage store already requests `1`. Direct console edits and older tools can bypass the stack lock.

An explicit rollback or a release that retains, restores or retires a GCS grant starts a second OS Config rollout after boot publication. Each batch must report compliance at the new assignment revision before the command returns success. A canary that reinstalls the old version during a reboot must converge again.

Both `runner:update` and `mdeploy` keep `RunnerArtifactsRead` while any batch awaits confirmation. A VM may have fetched its previous startup script before the metadata update and still need to download the build.

```text
Publish release boot scripts → confirm canary → confirm fleet → remove unused grant
```

If any batch retains `runner-opencode`, `runner:update` keeps or restores the grant so OS Config can repair OpenCode from the staged archive. Otherwise, retiring the grant takes one extra Pulumi update scoped to that grant.

An intervening stack update or a changed live policy revision stops cleanup. Check the current rollout before retrying.

Allow time for the extra canary and fleet rollouts, including up to 900 seconds per batch waiting for host reports after its assignment update. If confirmation fails, the boot target may already have changed. Retry the command with the intended release. Ordinary releases without a grant keep a single rollout.

Repair a canary THP failure before retrying, even if the binary swap finished.
The command refuses `--host`, and the next mdeploy reasserts the checkout's policy target.
Both paths verify binary checksums and readiness.

Already-converged hosts need no restart. Release downgrades require the explicit `--allow-downgrade` update command.
The installer records the version and SHA-256 of the installed executable.

If a healthy enrolled Runner has a missing or stale record, OS Config verifies the pinned OCI release or checksummed
commit archive and compares its executable with the serving systemd process before writing the record.

This refresh leaves the process running. If an enrolled Runner cannot serve its health endpoint,
OS Config can install a strictly newer release when the recorded hash matches the binary on disk. A host with missing or stale
installation evidence must recover its health endpoint or receive an explicit operator update.

IAP/OS Login remains available for authorized administration, but normal updates do not require per-user SSH.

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
data-disk prefix in the zones occupied by the runner fleet.
The attachment is fixed at creation too: a host that existed before its disk does not get it attached,
and that disk stays unattached, and billed, until the host is destroyed and recreated; a `--replace`
would carry the ignored attachment over.

Runner-only and combined deployments check each retained VM before writing stack configuration and again under the Pulumi stack lock. Pulumi records the requested attachments in `inputs.attachedDisks` and the provider's last observation in `outputs.attachedDisks`. Each populated list must contain exactly one `boxlite-data` entry pointing to the expected project, VM zone and slot disk.

If either list is absent or empty, mdeploy warns and keeps that VM's startup script and any artifact read grant it uses. OS Config still updates the running service, and VMs with verified disks receive the candidate script. A conflicting or unreadable record on either side blocks deployment even if the other list is missing.

```text
VM 2 mount    boxlite-data → …/disks/<app>-<stage>-runner-data-2-replacement
Resize target               …/disks/<app>-<stage>-runner-data-2
                             ↑ different disks → stop publication
```

Both a project-relative disk ID and its full Compute v1 HTTPS selfLink identify the same resource. A missing or mismatched source blocks preview and deployment, even if the original disk still exists.

On a warning, verify the filesystem backing `/var/lib/boxlite` before relying on automatic growth. The resize target can name an unattached disk. Preserve any existing data when migrating to a dedicated disk.

After a manual disk change, refresh and verify both records. [The provider bridge](https://github.com/pulumi/pulumi-terraform-bridge/blob/v3.138.0/pkg/tfbridge/schema.go#L2028-L2037) refreshes existing input keys and can leave a missing key absent.

Deployment never reattaches a disk. Once both records match, the next rollout updates the script normally.

API-only deployments leave storage untouched. Manual `runner:update` preserves the recorded storage setup when replacing the installer.

### Legacy hosts without the attached data disk

A host created before its data disk existed keeps box state on its root filesystem. The boot script
that attaches and mounts the disk is fixed at creation, so a later deploy does not attach it. The OS policy
still converges the disk environment onto such a host.

The runner nonetheless advertises no `dataDiskRef` while the device is absent or carries another
filesystem. Expansion therefore skips the host.

A `size_drift` outcome on the `runner_disk_expansion_total` counter points at such a host. A WARN
naming a reported capacity that "does not match device size" says the same. Both mean an older
runner binary without the gate is running there; upgrade it first.

Two recovery paths:

1. **Recreate the host.** Drain its boxes, unprotect and delete the instance in Pulumi, and redeploy.
   The new host boots with the current script, which attaches, formats and mounts its own disk.
2. **Migrate in place.** The disk is already provisioned and billed. Attach it, then move the state:

   ```bash
   # Drain the host's boxes through the control plane first, then:
   gcloud compute instances attach-disk <host> \
     --disk=<app>-<stage>-runner-data-<n> --device-name=boxlite-data --zone=<zone>
   # On the host:
   sudo systemctl stop boxlite-runner
   sudo mkfs.ext4 -m 0 /dev/disk/by-id/google-boxlite-data   # only if the disk is blank
   sudo mkdir -p /mnt/data-migrate
   sudo mount /dev/disk/by-id/google-boxlite-data /mnt/data-migrate
   sudo rsync -a /var/lib/boxlite/ /mnt/data-migrate/
   sudo rm -rf /var/lib/boxlite/*
   sudo umount /mnt/data-migrate
   echo '/dev/disk/by-id/google-boxlite-data /var/lib/boxlite ext4 discard,defaults,nofail 0 2' \
     | sudo tee -a /etc/fstab
   sudo mount /var/lib/boxlite
   sudo systemctl start boxlite-runner
   ```

   After the mount, the next healthcheck advertises the identity and expansion resumes.

## Verify and recover

After mdeploy, inspect the canary in its zone and the fleet assignment in each zone containing other runners.
For each assignment, check the binary and unit-environment policy reports using its own location.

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

Source: [GCP runner provider](../../mdeploy/stack/providers/gcp/runners.ts),
[operator updater](../../mdeploy/src/runner-update.ts).
