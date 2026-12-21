# Formal VMM selection API (`vmm`)

**Status:** Implemented

## TL;DR

Promote VMM selection (`libkrun` or `native`) to a formal local-only `vmm` option across Rust, CLI, Python, Node/TS, Go, and C while removing `ExperimentalFeature::NativeVmm` completely, keeping REST/OpenAPI untouched, and preserving `libkrun` as the default.

## Problem

BoxLite supports two local VMM backends: `libkrun` (the default) and `native` (`boxlite-vmm`).
Previously, VMM selection lived behind `ExperimentalFeature::NativeVmm` (`src/boxlite/src/experimental.rs`) and a Rust-only `#[doc(hidden)]` field `AdvancedBoxOptions.engine` (`src/boxlite/src/runtime/advanced_options.rs`).

This caused five concrete gaps:

- **No cross-surface local entry point**: CLI (`create`/`run`), Python, Node/TS, Go, and C had no API to select a VMM.
- **Explicit default blocked**: `require_for_options` checked `options.advanced.engine.is_some()`, so even explicit `Some(VmmKind::Libkrun)` failed without `ExperimentalFeature::NativeVmm`.
- **Redundant experimental gate on mounts**: Runtime directory mounts (`boxlite mount`) already enforce `EngineCapabilities.hot_mounts`, Linux x86_64 platform checks, and `CAP_SYS_ADMIN` restrictions, making `ExperimentalFeature::NativeVmm` redundant once VMM selection is formal.
- **Serde casing mismatch**: `VmmKind` (`src/boxlite/src/vmm/mod.rs`) serialized in PascalCase (`"Libkrun"`, `"Native"`), while `FromStr`, `as_checkpoint_engine_id`, and every other BoxLite wire enum (`MountType`, `NetworkMode`, `RegistryTransport`, `CheckpointKind`) use lowercase.
- **No metadata visibility**: `BoxInfo` (`src/boxlite/src/runtime/types.rs`) and `boxlite inspect` did not report which VMM owns a local box, even though `BoxConfig.engine_kind` persists it.

## Scope

### Goals

- Expose formal local-only VMM selection (`vmm`: `libkrun` or `native`, default preserved as `libkrun`) across all six local surfaces: Rust, CLI, Python, Node/TS, Go, and C.
- Completely remove `ExperimentalFeature::NativeVmm` (`"native-vmm"`) and `boxlite::experimental::native_vmm`; only `custom-kernel` and `nested-virtualization` remain in `ExperimentalFeature` / `BOXLITE_EXPERIMENTAL`.
- Expose the persisted VMM on `BoxInfo.vmm` and `boxlite inspect` (`Vmm`) for local boxes (`None` / unknown over REST).
- Preserve storage compatibility with existing persisted boxes (`advanced.engine` JSON key and PascalCase `"Libkrun"` / `"Native"` values), `.boxlite` archives, and existing stable contracts (`engine_unavailable` error code, `memory_checkpoint.engine`, `BoxConfig.engine_kind`).
- Keep `openapi/box.openapi.yaml`, `apps/api`, `openapi/reference-server`, and `boxlite serve` create/box schemas unchanged; `RestRuntime` rejects `advanced.vmm` just like `advanced.kernel`.

### Hard constraints

- Omitting `vmm` keeps `libkrun` as default and omits `vmm` from serialized JSON manifests (`skip_serializing_if = "Option::is_none"`).
- Existing persisted SQLite `box_config` rows and `.boxlite` archives containing `{"advanced":{"engine":"Native"}}` or PascalCase `"Libkrun"` / `"Native"` deserialize cleanly via `#[serde(alias = "engine")]` and per-variant serde aliases without migration.
- Existing stable contracts — `engine_unavailable` (OpenAPI/SDK error code), `memory_checkpoint.engine` (archive manifest field), and `BoxConfig.engine_kind` (persisted SQLite field) — remain unchanged.
- VMM choice is immutable after box creation; local `get_or_create` refuses cross-VMM reuse, and `--checkpoint` creation refuses any explicit `vmm` override.
- `RestRuntime` rejects `advanced.vmm.is_some()` with `BoxliteError::Unsupported("vmm selection (advanced.vmm) is only supported by the local runtime")`, and untrusted REST archive imports continue rejecting `advanced.vmm`.

### Non-goals

- Exposing `vmm` in REST, OpenAPI (`openapi/box.openapi.yaml`), `apps/api`, `openapi/reference-server`, or `boxlite serve`. Future cloud VMM rollout is operator-controlled inside `apps/runner` via the Go SDK (`advanced.SetVmm(...)`) without changing the public HTTP contract.
- Bundling a default kernel for `native` (selecting `advanced.kernel` continues to require `ExperimentalFeature::CustomKernel`).
- Exposing unimplemented `VmmKind::Firecracker` on public CLI or SDK surfaces.
- Changing the default VMM from `libkrun` to `native`.

### Acceptance

- All six local surfaces (Rust, CLI, Python, Node/TS, Go, C) accept `"libkrun"`, `"native"`, or omitted/default, and reject unknown values with `InvalidArgument` (`InvalidArgumentError` in Python; `Unsupported` for Rust `VmmKind::Firecracker`).
- `BOXLITE_EXPERIMENTAL` and `ExperimentalFeature` contain only `custom-kernel` and `nested-virtualization`; `boxlite mount` is visible and relies directly on engine `hot_mounts` and security checks.
- `openapi/` and `apps/api/` have zero diff against `main`; `RestRuntime::create` and `RestRuntime::get_or_create` reject `advanced.vmm.is_some()` with `Unsupported`; REST `BoxInfo.vmm` is `None` (`undefined` / `""` / `NULL`).
- Local `BoxInfo.vmm` and `boxlite inspect` (`Vmm`) report the box's VMM; legacy `"engine"` keys and PascalCase records deserialize cleanly.

## Related work and lessons

We evaluated **28 projects** across three categories against primary documentation. No single cross-industry flag name exists because container tools use `runtime` while VM managers split across `vm-type`, `provider`, `driver`, and `platform`. However, mature implementations strongly converge on two rules: **per-instance create-time selection persisted with the instance** for local VMMs, and **operator-opaque VMM selection (no public HTTP knob)** for cloud sandbox APIs.

### Categorized competitor inventory (28 projects)

| Category | Project | Selector? | Exact API definition (CLI / Config / REST / SDK) | Values, default & scope | Primary source |
|---|---|---|---|---|---|
| Container / OCI | **Docker** | Yes | CLI `docker run/create --runtime=<name>`; REST `POST /containers/create` `HostConfig.Runtime: string`; inspect `.HostConfig.Runtime`; `daemon.json` `default-runtime` & `runtimes` | Daemon-registered strings (`runc`, `crun`, `runsc`, `io.containerd.kata.v2`, `nvidia`); empty/omitted = daemon default; per-container, persisted | [CLI run](https://docs.docker.com/reference/cli/docker/container/run/), [Engine API](https://docs.docker.com/reference/api/engine/version/v1.57/), [Runtimes](https://docs.docker.com/engine/daemon/alternative-runtimes/) |
| Container / OCI | **Podman** | Yes | CLI `podman run/create --runtime=<name\|path>`; `containers.conf` `[engine] runtime` | OCI binary name or absolute path (`crun`, `runc`); default host-configured; per-container, persisted | [podman-run(1)](https://docs.podman.io/en/latest/markdown/podman-run.1.html) |
| Container / OCI | **containerd** | Yes | CLI `ctr --runtime <plugin> run`; `config.toml` `default_runtime_name` & `[plugins.*.containerd.runtimes.<name>] runtime_type` | Shim v2 plugin IDs (`io.containerd.runc.v2`, `io.containerd.kata.v2`); per-container on `ctr`, handler-mapped on CRI | [Runtime v2](https://github.com/containerd/containerd/blob/main/core/runtime/v2/README.md), [CRI config](https://github.com/containerd/containerd/blob/main/docs/cri/config.md), [config.toml](https://github.com/containerd/containerd/blob/main/docs/man/containerd-config.toml.5.md) |
| Container / OCI | **CRI-O** | Yes (operator) | `crio.conf` `[crio.runtime] default_runtime` & `[crio.runtime.runtimes.<name>] runtime_type`, `runtime_path` | `runtime_type`: `"oci"` (default) or `"vm"` (shimv2 such as Kata); operator-configured, selected via K8s `RuntimeClass` | [crio.conf(5)](https://github.com/cri-o/cri-o/blob/main/docs/crio.conf.5.md) |
| Container / OCI | **Kubernetes** | Yes (indirect) | Pod manifest `spec.runtimeClassName: string` → cluster object `node.k8s.io/v1 RuntimeClass.handler` | Cluster-defined class names (`kata`, `gvisor`); omitted = node default runtime; per-Pod, immutable | [RuntimeClass](https://kubernetes.io/docs/concepts/containers/runtime-class/) |
| Local / Desktop VM | **Lima** | Yes | CLI `limactl start --vm-type=<type>`; instance YAML `vmType: <type>` | `qemu`, `vz`, `krunkit`, `wsl2`; platform default (`vz` on modern macOS, `qemu` on Linux); per-instance, immutable after creation | [vmType](https://lima-vm.io/docs/config/vmtype/), [krunkit](https://lima-vm.io/docs/config/vmtype/krunkit/) |
| Local / Desktop VM | **Colima** | Yes | CLI `colima start --vm-type=<type>`; `~/.colima/<profile>/colima.yaml` `vmType` | `qemu`, `vz`, `krunkit`; per-profile VM, immutable for existing profile | [Colima README](https://github.com/abiosoft/colima), [FAQ](https://github.com/abiosoft/colima/blob/main/docs/FAQ.md) |
| Local / Desktop VM | **Podman Machine** | Yes | Env `CONTAINERS_MACHINE_PROVIDER=<provider>`; `containers.conf` `[machine] provider = "..."` | `libkrun`, `applehv`, `qemu`, `wsl`, `hyperv`; OS default; host/machine-level (shared across containers in that VM) | [podman-machine(1)](https://docs.podman.io/en/latest/markdown/podman-machine.1.html), [machine-init(1)](https://docs.podman.io/en/latest/markdown/podman-machine-init.1.html) |
| Local / Desktop VM | **Rancher Desktop** | Yes | CLI `rdctl set/start --virtual-machine.type <type>`; JSON settings `virtualMachine.type` | `qemu` (default), `vz` (macOS Virtualization.framework); single desktop VM setting, requires VM restart | [rdctl reference](https://docs.rancherdesktop.io/references/rdctl-command-reference/) |
| Local / Desktop VM | **Finch** | Yes | Config file `~/.finch/finch.yaml` `vmType: <type>` | `vz` (modern macOS default), `qemu`; single desktop VM setting, applied on `finch vm stop`/`start` or re-init | [Finch repo](https://github.com/runfinch/finch), [Finch docs](https://runfinch.com/docs/) |
| Local / Desktop VM | **Vagrant** | Yes | CLI `vagrant up --provider=<name>`; `Vagrantfile` `config.vm.provider` | Plugin provider names (`virtualbox`, `vmware_desktop`, `libvirt`, `docker`); default `virtualbox`; create-time only, persisted for `ssh`/`halt`/`destroy` | [Providers](https://developer.hashicorp.com/vagrant/docs/providers), [vagrant up](https://developer.hashicorp.com/vagrant/docs/cli/up) |
| Local / Desktop VM | **Multipass** | Yes | CLI `multipass set local.driver=<driver>`; `multipass get local.driver` | `qemu` (Linux/macOS), `applevz` (macOS), `hcs` (Windows); daemon-global setting — switching hides instances created under other drivers | [Multipass docs](https://canonical.com/multipass/docs/stable/), [local.driver](https://github.com/canonical/multipass/blob/main/docs/reference/settings/local-driver.md) |
| Local / Desktop VM | **Incus** | Instance type only | CLI `incus launch <image> <name> --vm`; REST `type: "virtual-machine" \| "container"` (no VMM swap; raw flags via `raw.qemu`) | Selects container (LXC) vs VM (QEMU/KVM); VMM backend itself is fixed to QEMU | [Instances create](https://linuxcontainers.org/incus/docs/main/howto/instances_create/) |
| Local / Desktop VM | **OrbStack** | No | `orb config` exposes workload toggles (`rosetta`, `memory_mib`, `cpu`); no hypervisor selector | Single native macOS VM engine | [Machines](https://docs.orbstack.dev/machines/), [Docker](https://docs.orbstack.dev/docker/) |
| Local / Desktop VM | **Apple `container`** | No | Swift CLI `container run` boots lightweight per-container Linux microVMs; no alternate VMM flag | Fixed Apple `Virtualization.framework` on Apple Silicon macOS | [apple/container](https://github.com/apple/container) |
| Sandbox / MicroVM | **Kata Containers** | Yes (operator) | `configuration-<hypervisor>.toml` (`[hypervisor.qemu\|clh\|firecracker\|dragonball]`); CLI `kata-manager -S <hypervisor>` | `qemu`, `clh` (Cloud Hypervisor), `firecracker`, `dragonball`, `stratovirt`; operator-configured, exposed via K8s `RuntimeClass` | [Hypervisors](https://github.com/kata-containers/kata-containers/blob/main/docs/hypervisors.md) |
| Sandbox / MicroVM | **gVisor (`runsc`)** | Yes | CLI `runsc --platform=<platform>`; Docker `daemon.json` `runtimeArgs: ["--platform=..."]` | `systrap` (default), `kvm`, `ptrace` (deprecated), `auto`; per-invocation CLI flag or daemon runtime entry | [Platforms](https://gvisor.dev/docs/architecture_guide/platforms/) |
| Sandbox / MicroVM | **libvirt** | Yes | Connection URI `virsh -c qemu:///system\|lxc:///\|xen:///`; Domain XML `<domain type="...">` + `<emulator>` | `kvm`, `qemu`, `lxc`, `xen`, `bhyve`, `vz`; per-domain XML declaration on the chosen driver connection | [Domain XML](https://libvirt.org/formatdomain.html) |
| Sandbox / MicroVM | **Alibaba OpenSandbox** | Yes (operator) | Server/cluster deployment selects runtime backend (Docker, Kubernetes `RuntimeClass` / microVM); sandbox create API specifies image/resources, not host VMM | Operator-configured backend; multi-tenant callers do not pass raw VMM names | [OpenSandbox](https://github.com/opensandbox-group/OpenSandbox) |
| Sandbox / MicroVM | **Microsandbox** | No | CLI `msb` & SDKs (`PythonSandbox.create()`, `NodeSandbox.create()`) configure image/CPU/memory; no VMM flag | Fixed `libkrun` microVM backend locally | [microsandbox](https://github.com/superradcompany/microsandbox) |
| Sandbox / MicroVM | **Fly.io Machines** | No | REST `POST /v1/apps/{app_name}/machines` configures image/CPU/RAM/guest; no VMM field | Dedicated Firecracker microVMs exclusively; operator-opaque | [Machines API](https://docs.fly.io/machines/api/machines-resource) |
| Sandbox / MicroVM | **E2B** | No | SDK `Sandbox.create()` / REST exposes template/timeout/env; no VMM field | Firecracker microVMs exclusively; operator-opaque | [E2B Sandbox](https://docs.e2b.dev/sandbox) |
| Sandbox / MicroVM | **Daytona** | No | SDK `daytona.create()` / OpenAPI exposes image/resources/snapshots; no VMM field | Platform-managed sandbox runtime; operator-opaque | [Daytona Sandboxes](https://www.daytona.io/docs/en/sandboxes/) |
| Sandbox / MicroVM | **Modal** | No | SDK `modal.Sandbox.create()` exposes image/CPU/GPU/timeout; no hypervisor field | Platform-managed gVisor (and GPU isolation tiers); operator-opaque | [Modal Sandboxes](https://modal.com/docs/guide/sandboxes) |
| Sandbox / MicroVM | **Vercel Sandbox** | No | `@vercel/sandbox` / `vercel-sandbox` configures runtime image, timeout, resources, network policy; no VMM field | Dedicated Firecracker microVMs exclusively; operator-opaque | [Vercel Sandbox](https://vercel.com/docs/sandbox) |
| Sandbox / MicroVM | **CodeSandbox SDK** | No | SDK `sdk.sandboxes.create()` configures template/hibernation/ports; no VMM field | Platform-managed Firecracker microVMs; operator-opaque | [CodeSandbox SDK](https://github.com/codesandbox/codesandbox-sdk) |
| Sandbox / MicroVM | **Runloop** | No | Devbox API / `rl-cli` configures blueprint, resources, mount/network policies; no VMM field | Platform-managed cloud VMs; operator-opaque | [Runloop Docs](https://docs.runloop.ai/docs/overview/what-is-runloop) |
| Sandbox / MicroVM | **Blaxel** | No | Sandbox API configures image, memory/CPU, standby lifecycle, volumes; no VMM field | Platform-managed lightweight microVMs; operator-opaque | [Blaxel Sandboxes](https://docs.blaxel.ai/Sandboxes/Overview) |

### Pattern synthesis and design stance

| Method | Projects | Trade-offs | Stance | Reason |
|---|---|---|---|---|
| Per-container `--runtime` + `HostConfig.Runtime` | Docker, Podman, containerd (`ctr`) | Clean per-instance override and `inspect` visibility, but `"runtime"` collides directly with `BoxliteRuntime` (local vs REST). | Adapt | Keep per-instance create override and `inspect` exposure; reject the name `runtime`. |
| Per-instance `--vm-type` / `vmType` | Lima, Colima, Finch, Rancher Desktop | Lowercase tokens (`qemu`, `vz`, `krunkit`) and immutability fit VM lifecycles, but `"vm-type"` clashes with BoxLite's "box" vocabulary. | Adapt | Adopt immutable lowercase tokens; name the option `vmm`. |
| Create-time-only `--provider` | Vagrant | Passed once at `up` and remembered for `ssh`/`halt`/`destroy`; `"provider"` conflicts with cloud/auth provider terms. | Adapt | Apply `--vmm` only on `create`/`run`, never on `start`/`stop`/`exec`/`rm`. |
| Daemon/host-global `driver` / `provider` | Multipass (`local.driver`), Podman Machine (`CONTAINERS_MACHINE_PROVIDER`) | Switching Multipass `local.driver` hides existing VMs under other drivers; Podman shares one VM across containers. | Reject | BoxLite runs one VM per box; per-box persistence avoids split namespaces. Borrow Podman's `"libkrun"` value spelling. |
| Operator-configured VMM / `RuntimeClass` | Kata Containers, CRI-O, Kubernetes, gVisor, libvirt, OpenSandbox | Separates multi-tenant caller requests from host hypervisor binaries so operators control cloud VMMs. | Adopt for cloud | Keep VMM out of public REST/OpenAPI; cloud rollout runs silently via `apps/runner` (Go SDK `SetVmm`). |
| No public cloud VMM selector | Microsandbox, Apple `container`, Fly.io, E2B, Daytona, Modal, Vercel Sandbox, CodeSandbox SDK, Runloop, Blaxel, OrbStack, Incus | Every hosted cloud sandbox keeps VMM selection operator-opaque; avoids public OpenAPI churn and security surface expansion. | Adopt for REST | Keep `vmm` local-only across the 6 local surfaces; `RestRuntime` rejects `advanced.vmm` like `advanced.kernel`. |
| **Pick:** Local-only `advanced.vmm` + flat CLI `--vmm` + flat `BoxInfo.vmm` | BoxLite (`VmmKind`, `boxlite-vmm`, `advanced.kernel`, `privileged`, `capabilities` precedent) | Unambiguously names the VMM layer, aligns with `VmmKind` and `boxlite-vmm`, avoids `BoxliteRuntime` / `engine` ambiguity, keeps OpenAPI unchanged, and preserves legacy `advanced.engine` JSON via serde alias. | **Pick** | Clear domain naming, zero OpenAPI churn, zero breaking migration, and consistent across all six local surfaces. |

### Naming and placement trade-offs

| Dimension | Local-only `advanced.vmm` + CLI `--vmm` (**Pick**) | `advanced.engine` + CLI `--engine` | Top-level `BoxOptions.vmm` |
|---|---|---|---|
| Domain clarity | Exact match for `VmmKind` and `boxlite-vmm`; zero collision with `BoxliteRuntime` or `platform` | Generic term ("engine" can mean container engine, runtime, or VMM) | Clear name, but expands top-level `BoxOptions` for an expert local-only knob |
| Persisted compatibility | `#[serde(alias = "engine")]` reads legacy persisted `advanced.engine` JSON seamlessly | Direct match, no alias needed | Needs dual-field precedence + conflict checks against `advanced.*` |
| REST / OpenAPI scope | Local-only, matching `advanced.kernel` & `advanced.security`; zero OpenAPI/cloud surface churn | Same if local-only | Implies cross-runtime portability across REST |
| Existing stable contracts | Preserves `engine_unavailable` error code, `memory_checkpoint.engine`, and `BoxConfig.engine_kind` untouched | Same | Same |
| SDK convention alignment | Matches `privileged`, `capabilities`, and `kernel` (`advanced.*` on create, flat on CLI & `BoxInfo`) | Matches `privileged` / `capabilities` | Diverges from `sdks/node/src/advanced_options.rs` nesting rule |

### Key lessons applied

- **Avoid Multipass's namespace split**: Persisting `engine_kind` per box lets `libkrun` and `native` boxes coexist in one `boxlite list`.
- **Match Vagrant's create-only ergonomics**: Callers pass `--vmm` only on `create` or `run`; `start`, `stop`, `exec`, `inspect`, and `rm` use the saved VMM automatically.
- **Avoid Docker/Podman's `runtime` collision**: Naming the formal option `vmm` aligns with `VmmKind` and `boxlite-vmm` while leaving `BoxliteRuntime` unambiguous.
- **Match every cloud sandbox peer (E2B, Daytona, Fly.io, Modal, Vercel, CodeSandbox, Runloop, Blaxel)**: Cloud VMM selection is operator policy, not a public HTTP knob. BoxLite keeps `vmm` local-only (matching `advanced.kernel`), rejects `advanced.vmm` in `RestRuntime`, leaves OpenAPI untouched, and enables silent cloud rollout inside `apps/runner` via Go SDK `advanced.SetVmm(...)`.

## How it works

A local caller optionally passes `vmm` (`libkrun` or `native`) at box creation; the local runtime persists the resolved `VmmKind` on `BoxConfig.engine_kind`, enforces immutability on reuse, and exposes it on `BoxInfo.vmm` and `boxlite inspect` (`Vmm`). `RestRuntime` rejects `advanced.vmm` before sending any HTTP request and reports `BoxInfo.vmm` as `None`.

```mermaid
flowchart LR
    CLI["CLI: --vmm libkrun|native"] --> Opts["BoxOptions.advanced.vmm: Option&lt;VmmKind&gt;"]
    SDK["Local SDKs (Rust / Py / Node / Go / C)"] --> Opts
    Opts --> Local["Local Runtime: unwrap_or_default() -&gt; Libkrun"]
    Opts --> Remote["RestRuntime: reject advanced.vmm (Unsupported)"]
    Local --> DB["Persisted BoxConfig.engine_kind"]
    DB --> Info["Local BoxInfo.vmm / inspect .Vmm"]
    Runner["Cloud apps/runner (Go SDK SetVmm)"] -.-> Local
```

### Core model and compatibility

- **Public Rust type**: `boxlite::VmmKind` is re-exported at crate root (`src/boxlite/src/lib.rs`). `VmmKind` uses `#[serde(rename_all = "lowercase")]` with per-variant `#[serde(alias = "Libkrun")]`, `#[serde(alias = "Native")]`, and `#[serde(alias = "Firecracker")]`. `AdvancedBoxOptions.vmm` uses `#[serde(default, alias = "engine", skip_serializing_if = "Option::is_none")]`, so legacy persisted `{"advanced":{"engine":"Native"}}` or `{"advanced":{"engine":"native"}}` JSON rows and `.boxlite` archives deserialize cleanly into `advanced.vmm` and re-serialize as `{"advanced":{"vmm":"native"}}`.
- **Preserved stable identifiers**: `engine_unavailable` (OpenAPI/cloud/SDK error code), `memory_checkpoint.engine` (archive manifest), and `BoxConfig.engine_kind` (persisted SQLite struct field) remain unchanged for backward compatibility.
- **Formatting and validation**: `VmmKind::as_str(self) -> &'static str` and `Display` emit lowercase `"libkrun"`, `"native"`, and `"firecracker"`. `VmmKind::parse_selectable(&str)` accepts only `"libkrun"` and `"native"`, rejecting unknown or unimplemented strings (including `"firecracker"`) with `BoxliteError::InvalidArgument` (`expected "libkrun" or "native"`). In Rust, `VmmKind::validate_selectable(self)` rejects `VmmKind::Firecracker` with `BoxliteError::Unsupported`.
- **Default behavior**: `None` (or omitted/`""` on FFI/Go) resolves to `VmmKind::Libkrun` and is omitted during serialization (`skip_serializing_if = "Option::is_none"`).
- **Complete removal of `ExperimentalFeature::NativeVmm`**: `ExperimentalFeature` contains only `CustomKernel` (`"custom-kernel"`) and `NestedVirtualization` (`"nested-virtualization"`). Runtime directory mounts (`boxlite mount`, `LiteBox::mount()`, `boxlite serve` `/mounts`) rely directly on `EngineCapabilities.hot_mounts`, platform checks, and `CAP_SYS_ADMIN` checks without an experimental token. Passing a custom kernel in `advanced.kernel` continues to require `ExperimentalFeature::CustomKernel`.
- **Local-only boundary**: `BoxOptions::sanitize_remote` in `RestRuntime` rejects `advanced.vmm.is_some()` with `BoxliteError::Unsupported("vmm selection (advanced.vmm) is only supported by the local runtime")` — identical in placement and semantics to `advanced.kernel` and `advanced.nested_virtualization`. Untrusted REST archive imports (`import.rs`) continue rejecting `advanced.vmm`.
- **Immutability and checkpoint guard**: Local `get_or_create` refuses cross-VMM reuse. Checkpoint creation (`--checkpoint` / `RootfsSpec::Checkpoint`) rejects any explicit `vmm` override across Rust, CLI, C, Go, Python, and Node.
- **Metadata exposure**: `BoxInfo.vmm: Option<VmmKind>` (`#[serde(default, skip_serializing_if = "Option::is_none")]`) is populated with `Some(config.engine_kind)` locally and set to `None` over REST (since `Box` in OpenAPI does not expose VMM internals).

### Cross-surface API contract

| Surface | Create option (local runtime only) | Values | Invalid input error | Read metadata |
|---|---|---|---|---|
| Rust | `options.advanced.vmm: Option<VmmKind>` | `VmmKind::Libkrun`, `VmmKind::Native` | `BoxliteError::InvalidArgument` (`parse_selectable`) / `BoxliteError::Unsupported` (`validate_selectable` on `Firecracker`) | `info.vmm: Option<VmmKind>` (`None` over REST) |
| CLI | `--vmm <VMM>` on `CreateArgs` & `RunArgs` | `libkrun`, `native` (`VmmArg` `ValueEnum`) | Clap value validation error | `boxlite inspect` → `Vmm` (`"libkrun"`, `"native"`, or `null` over REST) |
| Python | `AdvancedBoxOptions(..., vmm=None)` | `"libkrun"`, `"native"`, `None` | `InvalidArgumentError` | `info.vmm: str \| None` (`None` over REST) |
| Node/TS | `advanced: { vmm?: BoxVmm }` | `"libkrun" \| "native"` (`BoxVmm`) | `napi::Error` (`InvalidArgument`) | `info.vmm?: string` (`undefined` over REST) |
| Go | `advanced.SetVmm(boxlite.Vmm) error` | `VmmLibkrun`, `VmmNative`, `""` | `*boxlite.Error` (`InvalidArgument`) | `info.Vmm` (`Vmm`, `""` over REST) |
| C | `boxlite_advanced_options_set_vmm(adv, vmm, &err)` | `"libkrun"`, `"native"`, `NULL` / `""` | `BoxliteErrorCode::InvalidArgument` | `info->vmm` (`char *`, `NULL` over REST; freed by `boxlite_free_box_info`) |
| REST / OpenAPI | Unsupported (`RestRuntime` rejects `advanced.vmm`) | N/A (not exposed in OpenAPI) | `BoxliteError::Unsupported` | Not exposed (`BoxInfo.vmm` decodes as `None`) |

### Concrete usage examples

**Rust:**
```rust
use boxlite::{AdvancedBoxOptions, BoxOptions, VmmKind};

let mut options = BoxOptions::default();
options.advanced.vmm = Some(VmmKind::Native);
// When using a custom kernel with native, also enable ExperimentalFeature::CustomKernel and set options.advanced.kernel.
```

**CLI:**
```bash
boxlite create --vmm libkrun --name dev alpine:latest
boxlite run --vmm native --rm alpine:latest echo hello
boxlite inspect -f '{{.Vmm}}' dev
```

**Python:**
```python
from boxlite import AdvancedBoxOptions, BoxOptions

options = BoxOptions(
    image="alpine:latest",
    advanced=AdvancedBoxOptions(vmm="native"),
)
```

**Node/TS:**
```typescript
import type { BoxVmm, JsBoxOptions } from "@boxlite-ai/boxlite";

const vmm: BoxVmm = "native";
const options: JsBoxOptions = {
  image: "alpine:latest",
  advanced: { vmm },
};
```

**Go (local & cloud `apps/runner`):**
```go
advanced, err := boxlite.NewAdvancedBoxOptions()
if err != nil {
    return err
}
defer advanced.Close()
if err := advanced.SetVmm(boxlite.VmmNative); err != nil {
    return err
}
box, err := runtime.Create(ctx, "alpine:latest", boxlite.WithAdvancedOptions(advanced))
```

**C:**
```c
CAdvancedBoxOptions* advanced = NULL;
boxlite_advanced_options_new(&advanced, &error);
boxlite_advanced_options_set_vmm(advanced, "native", &error);
boxlite_options_set_advanced(opts, advanced);
boxlite_advanced_options_free(advanced);
```

### Secondary changes

- **C ABI stability**: `boxlite_advanced_options_set_vmm` takes `const char *` (matching `checkpoints.rs`) so future VMMs never break enum ABI. `CBoxInfo.vmm` is appended after `resolved_image_size` (verified by `_Static_assert` in `sdks/c/tests/test_info.c`) and freed by `boxlite_free_box_info`.
- **Cloud rollout path**: Because `apps/runner` creates local boxes through the Go SDK (`advanced.SetVmm(...)`), hosted deployments can roll out `native` silently per runner/pool without adding a public VMM parameter to `openapi/box.openapi.yaml`.
- **No ambient `BOXLITE_VMM` env var**: CLI VMM selection is flag-only so ambient shell variables cannot silently break named `get_or_create` reuse or scripts.

## Validation

| Claim or risk | Check | Expected result | Status |
|---|---|---|---|
| Backward-compatible deserialization of legacy `advanced.engine` key & PascalCase `VmmKind` values | `BOXLITE_DEPS_STUB=1 cargo test -p boxlite --features "rest test-support" --lib -- vmm:: experimental:: runtime::options::tests runtime::import::tests` | Legacy `{"advanced":{"engine":"Native"}}` / `"Libkrun"` deserialize into `advanced.vmm` and re-serialize as `{"advanced":{"vmm":"native"}}` | Observed (re-verify after REST trim) |
| Local-only REST refusal & zero OpenAPI/cloud diff | `git diff origin/main -- openapi/ apps/api/` + `cargo test -p boxlite --features "rest test-support" --lib -- rest::runtime::tests rest::types::tests` | Empty diff on `openapi/` and `apps/api/`; `RestRuntime` rejects `advanced.vmm` (`Unsupported`) and reports `BoxInfo.vmm == None` | Planned (pending REST trim test run) |
| CLI `--vmm` parsing, error handling, `--checkpoint` conflict, and `inspect` `.Vmm` output | `BOXLITE_DEPS_STUB=1 cargo test -p boxlite-cli --bin boxlite -- --skip ssh_local_install_config --test-threads=4` | Valid values map to `advanced.vmm`; invalid value and `--checkpoint` combo fail; `inspect` prints `Vmm`; `mount` visible without `BOXLITE_EXPERIMENTAL` | Planned (re-verify after `serve` trim) |
| C and Go SDK option validation, ABI offset, memory freeing, checkpoint guard, and `BoxInfo.vmm` / `BoxInfo.Vmm` | `BOXLITE_DEPS_STUB=1 cargo test -p boxlite-c --lib`, `make test:unit:c` (`ctest -L unit`), `make test:unit:go` | All local `vmm` valid/reset/invalid/checkpoint/leak tests pass; REST `SetVmm` rejected (`Unsupported`); `CBoxInfo.vmm` offset pinned | Planned (update C/Go REST unit tests for local-only) |
| Python and Node/TS SDK option validation, `SimpleBox` forwarding, checkpoint guard, and `BoxInfo.vmm` | `BOXLITE_DEPS_STUB=1 cargo test -p boxlite-python --no-default-features --lib`, `cargo test -p boxlite-node --lib`, `vitest`, `tsc`, `prettier`, `ruff` | `InvalidArgumentError` / `InvalidArgument` on invalid values; `BoxInfo.vmm` returns `None` / `undefined` when absent | Observed (60 Py + 62 Node-Rust + 40 vitest passed) |
| Complete removal of `ExperimentalFeature::NativeVmm` (`"native-vmm"`) & 5-crate clippy check | `BOXLITE_DEPS_STUB=1 cargo test -p boxlite --features "native test-support" --lib -- litebox::box_impl::mounts litebox::mounts::tests` + `cargo clippy -- -D warnings` on all 5 Rust crates | `mount` works without `BOXLITE_EXPERIMENTAL=native-vmm`; `"native-vmm"` rejected as unknown; 0 clippy warnings/errors | Observed (17 native-mounts passed; re-verify clippy after REST trim) |
