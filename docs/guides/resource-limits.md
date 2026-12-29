# Resource limits and tuning

Configure and optimize box resource usage.

## Cloud sandbox sizes

For organizations using the default quotas, an effective subscription unlocks
16 vCPU / 32 GiB memory / 100 GiB disk per Box. Without a subscription, the
limits remain 4 vCPU / 8 GiB / 10 GiB. All subscription plans qualify, including
managed plans. Administrator-defined quota exceptions remain in effect.

| Dashboard size | vCPU | Memory | Disk with subscription | Disk without subscription |
| --- | --- | --- | --- | --- |
| Small | 1 | 1 GiB | 10 GiB | 10 GiB |
| Medium | 2 | 4 GiB | 20 GiB | 10 GiB |
| Large | 4 | 8 GiB | 50 GiB | 10 GiB |
| Custom maximum | 16 subscribed / 4 otherwise | 32 GiB subscribed / 8 GiB otherwise | 100 GiB | 10 GiB |

The organization list (`GET /organizations`) returns stored quotas and membership
metadata without looking up subscription grants. For effective creation limits,
use the individual organization endpoint (`GET /organizations/{organizationId}`).

The Dashboard preloads effective limits for the selected organization. Opening
the creation dialog reuses that result and refreshes it in the background;
while open and in the foreground, it checks again every 10 seconds. Returning
to the page or changing a subscription also triggers a refresh. Other
organizations and the membership list are not refreshed by these lookups.

Size controls and Create remain usable throughout. Confirmed limits appear
beside Custom fields. Presets adapt when limits change: Medium restricted to
10 GiB becomes 20 GiB when the subscription grant arrives. Custom retains entered
values unless a confirmed limit requires reducing them; other form input stays
intact. A failed refresh keeps last known limits and shows an inline notice.
Before any result is available, the dialog submits the selected resources
without applying stored membership quotas and leaves validation to the server.
Quota reads have a 10-second timeout and do not show loading or error toasts.
REST and SDK creation requests are independently
checked by the server; over-limit requests return HTTP 400.
Cloud uses the organization's effective per-Box quotas for creation and growth.
For example, a 32-core grant allows a request for 24 cores on Native. The
bundled libkrun kernel supports only 16 vCPUs even with the same grant.
`memory_mib` uses binary MiB; disk uses GiB despite the historical `disk_size_gb` name.

Canceling renewal retains the higher limits until the paid period ends. Payment
grace also retains them; suspended subscription entitlements or expiry restore
the default creation limits. Effective limits are cached for 30 seconds across
API instances; reads do not extend this lifetime. Subscription upgrades and
withdrawals can therefore take about 30 seconds to reach the API. An open
dialog can add up to one 10-second polling interval plus network latency before
showing the result; failures or a backgrounded page can delay it further.
Reopening the dialog or reloading the browser does not bypass the server cache. Concurrent lookups for one organization share a
request within each API process. If no valid cache entry exists and the billing
service cannot verify a grant, the default limits apply. Existing Boxes keep
their resources and may be restarted.
Available runner capacity still determines whether an allowed request can run.

### Exact Cloud memory allocations

Cloud preserves whole-MiB requests from 128 MiB through the organization's limit.
For example, `memory_mib=300` creates a 300 MiB Box and returns `memory_mib=300`.
The internal API and Runner carry this allocation as `300 / 1024 = 0.29296875` GiB.
Omitting memory retains the existing default; fractional MiB requests are rejected.
Restart, recovery, and checkpoints retain the exact allocation.
Fractional-GiB requests bypass integer-GiB warm pools and their miss cache.

The database's nullable integer `box.memory_mib` is authoritative.
Legacy `box.mem` remains an integer GiB ceiling for compatibility.
The migration backfills existing rows with `mem * 1024`; readers use that fallback
for null rows and checkpoints written by previous versions.
Memory range filters, quotas, admin byte counts, and usage periods use the exact allocation.

Billing event and open-allocation responses round memory GiB half-up to six decimal places,
the precision Commerce stores. Allocations in 0.125 GiB steps are sent unchanged:

| Requested memory | Exact GiB in the ledger | Billing `mem` string |
| --- | --- | --- |
| 128 MiB | 0.125 | `"0.125"` |
| 640 MiB | 0.625 | `"0.625"` |
| 1536 MiB | 1.5 | `"1.5"` |
| 300 MiB | 0.29296875 | `"0.292969"` |

Trailing zeros are omitted. Event identity uses the exact source quantity, so
allocations that round to the same billing value retain distinct event keys.
Existing queued billing payloads and historical usage periods are not rewritten.

For rollout, pause fractional-memory admissions until all Runners, API instances,
and metering workers support this contract. Upgrade Runners first, run the
pre-deploy migration, then replace every API and metering worker before enabling admissions.
The migration uses a five-second lock timeout; retry during a quiet window if it fails.
Rollback refuses to drop the column while Boxes or retained checkpoints contain
allocations that differ from their legacy GiB values. Reverting application binaries
also requires disabling fractional admissions and resolving those allocations first.

## CPU configuration

Set the CPU allocation with `cpus`; the default remains one virtual CPU.

```python
options = boxlite.BoxOptions(image="alpine:latest", cpus=1.5)
box = await runtime.create(options)
print((await box.info()).cpus)  # 1.5; the guest sees 2 vCPUs
```

| Input | Guest vCPUs | Requested Linux host CPU bandwidth |
| --- | --- | --- |
| Omitted/null | 1 | 1 CPU |
| `2` or `2.0` | 2 | 2 CPUs |
| `0.5` | 1 | Half a CPU |
| `1.5` | 2 | 1.5 CPUs |

Fractional allocations round up only the guest topology; information queries retain the requested value.
They do not reserve physical cores or guarantee latency.
macOS supports integer allocations and uses the guest vCPU count to size them.

**Range:** Start at `0.125` in increments of `0.001`. Native supports up to
64 vCPUs and the bundled libkrun kernel supports up to 16.
Zero, negatives, non-finite values, and excessive precision are rejected.
A custom kernel may allow up to `255`; the derived integer topology must fit the kernel's existing CPU ceiling.
Existing boxes created above the bundled kernel's ceiling still load and start with the existing warning.

### Host CPU quotas on Linux

The Linux jailer tries to apply one cgroup v2 CPU budget to the shim, its vCPU and device threads, and its network work from guest startup onward.
The period is 100 ms. For example, `cpus=0.125` sets `cpu.max` to `12500 100000`, and `cpus=1.5` sets it to `150000 100000`.

Parallel work can exhaust the budget early and wait for the next period. Boot and device I/O also use this budget, so small allocations can hit existing timeouts.

| Condition | Behavior |
| --- | --- |
| Fractional CPUs | Require Linux and an enabled jailer on the execution host. The guest sees `ceil(cpus)` vCPUs. |
| Jailer disabled | Default and integer allocations skip the host quota. Fractional allocations are rejected. |
| Host enforcement | Requires a writable cgroup v2 CPU controller and successful membership. Rootless users need CPU delegation. |
| Quota write failure | The runtime logs an error and continues startup without the requested host quota. |
| Runtime logs | `CPU quota written` records a successful write. `Process joined cgroup` records successful placement by `clone3`. The runtime does not read back the quota. |
| Local macOS execution | Fractional values return `Unsupported` |
| macOS REST client | Can request fractional CPUs from a supporting Linux server; the client needs no local cgroup support |
| Existing host limits | A tighter `max_cpu_time` quota still applies; its cumulative `RLIMIT_CPU` behavior is unchanged |
| Information queries | Return configured `cpus`, not CPU usage, reserved capacity, or proof of enforcement |

CPU configuration is immutable after creation.
Restart, reconnect, disk snapshot restore, clone, and archive import retain it.
Disk-only `restore_from_archive` retains the destination Box's CPU configuration.

After option and security compatibility checks, `get_or_create` keeps an existing named Box's saved `cpus` for integer, fractional, and omitted requests.
Local runtimes also check CPU support on their execution host.
For example, an existing `cpus=2` Box stays at `2` when requested with `cpus=0.5`, and returns `created=false`.
The requested allocation applies only when creating a new Box; `create` still rejects duplicate names.

| Interface | Creation | Query |
| --- | --- | --- |
| Rust | `cpus: Some(0.5)` | `BoxInfo.cpus: f64` |
| Python | `BoxOptions(cpus=0.5)` or `SimpleBox(cpus=0.5)` | `BoxInfo.cpus` |
| Node | `{ cpus: 0.5 }` | `JsBoxInfo.cpus` |
| Go | `WithCPUs(0.5)` | `BoxInfo.CPUs: float64` |
| C | `boxlite_options_set_cpus(opts, 0.5)` | `CBoxInfo.cpus: double` |
| CLI | `boxlite create --cpus 0.5 alpine` | `boxlite inspect` → `Cpus` |
| REST/serve | `{"image":"alpine","cpus":0.5}` | Box response `cpus` |

REST clients validate CPU values independently of the client OS and send `cpus` directly in `POST /boxes`, without a CPU-specific `/config` request.
The server checks its execution host before running the Box.
Integer values serialize as integer JSON for compatibility with strict older servers.
A successful fractional create must return exactly the requested allocation.
Missing, rounded, or changed values produce an `Unsupported` error containing the created Box ID; inspect or remove that Box before retrying.
The SDK never retries creation by rounding or dropping the value; ordinary HTTP failures retain their original error classification.
Other features may still use `/config`.
After a plan downgrade, existing Boxes can keep or reduce allocations above the new quota.
The dashboard's Custom CPU input accepts three decimal places and adjusts by `0.1`; invalid input blocks creation.
Older Cloud servers may reject fractional values.

**Compatibility (breaking change):** `Box.cpus` responses may contain fractions that older integer-only clients cannot decode, including in list responses.
Follow the [client migration steps](../reference/README.md#unreleased-fractional-cpu-allocation-breaking-change) before creating fractional Boxes in shared environments.

C CPU parameters and `CBoxInfo.cpus` now use `double`; rebuild C and Go consumers against the matching header and library.
The Simple C API retains its documented `cpus=0` default sentinel; explicit options use the shared positive-value validation.
Go information/list calls obtain CPUs from the existing callback without supplementary per-Box requests.

Persistence stores numeric `cpus`; calculations normalize it to integer millicpu.
Main-branch integer data remains readable, but experimental non-null `cpu_limit` or `cpu_limit_millicpu` records are rejected rather than silently converted.
Fractional CPU archives require at least version 6; integer exports use the lowest version required by the box configuration.
Disk-only import supports versions 1–7 and rejects unsupported or newer archive formats; see [Box archive formats](../concepts/storage.md#box-archive-formats).
Downgrading a local database containing fractional CPUs is unsupported.

Monitor consumption with `box.metrics().cpu_time_ms`.
Run `make test:fractional-cpus:acceptance` on a KVM host with CPU controller delegation to check topology, aggregate throttling, and lifecycle preservation.

## Memory management

**Set Memory Limit:**

```python
boxlite.BoxOptions(
    memory_mib=1024,  # 1 GB
)
```

**Range:** 128 to 65536 MiB (64 GiB)

**Default:** 1024 MiB

**Behavior:**
- Hard limit (box killed if exceeded)
- Minimum 128 MiB required

**Monitor Usage:**

```python
metrics = await box.metrics()
memory_mb = metrics.memory_usage_bytes / (1024**2)
print(f"Memory: {memory_mb:.2f} MB")
```

**Out of Memory:**
- Box process is killed
- Check stderr for OOM messages
- Increase `memory_mib` if needed

## Host cgroup setup (Linux)

The jailer applies host limits to a separate cgroup for each Box. It caches
successful cgroup v2 controller delegation in-process, keyed by the parent
cgroup path, so later launches under the same parent skip the delegation check.

If creating a child cgroup or writing a controller file returns `ENOENT` (not
found), the jailer refreshes delegation and retries once. During cgroup setup, if
an `ENOENT` or concurrent delegation change occurs while applying a Box's
limits, the jailer replays all configured limits for that Box once so any
earlier limits reset by the kernel are preserved. Concurrent callers that observed
the same stale entry can share the refresh.

Other write errors do not trigger a retry. A failure to replace a stale Box cgroup still blocks startup.

Jailer preparation uses a lightweight `SandboxContext` containing launch
metadata such as resource limits. It does not build the filesystem or Unix
socket policy. The jailer builds that policy once when constructing the launch
command, after socket paths are prepared and writable files are created.

## Limits visible inside the container

Runtimes such as the JDK and Go read their CPU and memory budget from cgroup v2 files.
The guest writes the box size to the container's cgroup, so these files show it:

| File | Value | Example: `cpus=2, memory_mib=3072` |
| --- | --- | --- |
| `/sys/fs/cgroup/cpu.max` | `cpus` × 100000 over a 100000 µs period, lowered by a tighter `max_cpu_time` | `200000 100000` |
| `/sys/fs/cgroup/memory.max` | Active VM memory in bytes (`memory_mib` at boot, updated when online memory resize completes or restores on restart) | `3221225472` |
| `/sys/fs/cgroup/pids.max` | No limit | `max` |

Unset `cpus` and `memory_mib` show the VM defaults of 1 CPU and 1024 MiB.
The VM size already enforces these limits. `memory.max` matches the active VM memory total (`memory_mib` at boot, updated automatically after an online resize converges or when a completed resize target is restored on restart), so the guest
kernel's OOM killer normally acts first.

| Container | Cgroup view |
| --- | --- |
| Default | A private cgroup namespace with a read-only cgroup2 mount. Any user can read the files; nobody, including container root, can change them. `/proc/self/cgroup` shows `0::/`. |
| `privileged` | The writable guest cgroup tree, which `dockerd` needs. The limits sit under the container's own cgroup, `/sys/fs/cgroup$(cut -d: -f3- /proc/self/cgroup)`. Cgroups that `dockerd` creates are outside them. |

A guest older than this feature ignores the limits, and `/sys/fs/cgroup` shows the guest root
cgroup, which has none of these files.

## Disk configuration

Every box has a container disk, a copy-on-write QCOW2 image that is never smaller than the image.
`disk_size_gb` sets a larger size:

```python
boxlite.BoxOptions(
    disk_size_gb=None  # Image size (default)
)

boxlite.BoxOptions(
    disk_size_gb=20  # At least 20 GB
)
```

The disk lives as long as the box. By default the box is removed when it stops; set
`auto_delete=0` to keep the box, and its disk, after stop.

The Rust API can [grow a running native Linux box's root disk](../reference/rust/README.md#online-disk-growth) to at most 1024 GiB.
The shim's configured or inherited `RLIMIT_FSIZE` soft limit can restrict growth.

Restarts reuse the existing QCOW2 image, and clones and exports preserve its virtual capacity in their copies.
Clone options and export manifests carry the last saved resize target, falling back to the creation option if none was saved.

If ext4 growth fails after the disk grows, retry the same target with `resize` once the box is running, including after a restart.
The retry saves the target after filesystem growth succeeds.

**I/O Monitoring:**
- Currently not exposed in metrics
- Future feature

## Scaling multiple boxes

**Resource Pooling:**

```python
import asyncio
import boxlite

async def run_box(box_id):
    async with boxlite.SimpleBox(
        image="python:slim",
        cpus=1,
        memory_mib=512,
    ) as box:
        result = await box.exec("python", "-c", f"print('Box {box_id}')")
        return result.stdout

async def main():
    # Run 10 boxes concurrently
    tasks = [run_box(i) for i in range(10)]
    results = await asyncio.gather(*tasks)

    for i, result in enumerate(results):
        print(f"Box {i}: {result}")

asyncio.run(main())
```

**Concurrency Limits:**
- Limited by host resources (CPU, memory)
- Each box: minimum 128 MiB + overhead
- Monitor with `(await runtime.metrics()).active_boxes`

**Best Practices:**
- Use asyncio for concurrent execution
- Configure appropriate resource limits
- Monitor metrics to avoid oversubscription
