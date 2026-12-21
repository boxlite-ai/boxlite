# Formal VMM engine selection API

**Status:** Implemented

## TL;DR

Promote VMM engine selection (`libkrun` or `native`) to a formal option across Rust, CLI, Python, Node/TS, Go, C, and REST while removing `ExperimentalFeature::NativeVmm` completely and preserving `libkrun` as the default.

## Problem

BoxLite supports two local VMM backends: `libkrun` (the default) and `native` (`boxlite-vmm`).
Previously, engine selection lived behind `ExperimentalFeature::NativeVmm` (`src/boxlite/src/experimental.rs`) and a Rust-only `#[doc(hidden)]` field `AdvancedBoxOptions.engine` (`src/boxlite/src/runtime/advanced_options.rs`).

This caused five concrete gaps:

- **No cross-surface entry point**: CLI (`create`/`run`), Python, Node/TS, Go, C, and REST had no API to select an engine.
- **Explicit default blocked**: `require_for_options` checked `options.advanced.engine.is_some()`, so even explicit `Some(VmmKind::Libkrun)` failed without `ExperimentalFeature::NativeVmm`.
- **Redundant experimental gate on mounts**: Runtime directory mounts (`boxlite mount`) already enforce `EngineCapabilities.hot_mounts`, Linux x86_64 platform checks, and `CAP_SYS_ADMIN` restrictions, making `ExperimentalFeature::NativeVmm` redundant once engine selection is formal.
- **Serde casing mismatch**: `VmmKind` (`src/boxlite/src/vmm/mod.rs`) serialized in PascalCase (`"Libkrun"`, `"Native"`), while `FromStr`, `as_checkpoint_engine_id`, and every other BoxLite wire enum (`MountType`, `NetworkMode`, `RegistryTransport`, `CheckpointKind`) use lowercase.
- **No metadata visibility**: `BoxInfo` (`src/boxlite/src/runtime/types.rs`) and `boxlite inspect` did not report which engine owns a box, even though `BoxConfig.engine_kind` persists it.

## Scope

### Goals

- Expose formal VMM engine selection (`libkrun` and `native`, default preserved as `libkrun`) across Rust, CLI, Python, Node/TS, Go, C, and REST/OpenAPI.
- Completely remove `ExperimentalFeature::NativeVmm` (`"native-vmm"`) and `boxlite::experimental::native_vmm`; only `custom-kernel` and `nested-virtualization` remain in `ExperimentalFeature` / `BOXLITE_EXPERIMENTAL`.
- Expose the persisted engine on `BoxInfo`, `boxlite inspect`, and the REST `Box` schema.
- Preserve wire and storage compatibility with existing persisted boxes, `.boxlite` archives, and older REST servers.

### Hard constraints

- Omitting the engine option keeps `libkrun` as default and omits `engine` from serialized JSON manifests and REST requests (`additionalProperties: false` on `CreateBoxRequest`).
- Existing persisted SQLite `box_config` rows and `.boxlite` archives containing PascalCase `"Libkrun"` / `"Native"` deserialize without migration.
- Engine choice is immutable after box creation; `get_or_create` refuses cross-engine reuse, and `--checkpoint` creation refuses any explicit engine override.
- Hosted cloud API (`apps/api`) fails closed on client-supplied `advanced.engine`, and untrusted REST archive imports continue rejecting `advanced.engine`.

### Non-goals

- Bundling a default kernel for `native` (selecting `advanced.kernel` continues to require `ExperimentalFeature::CustomKernel`).
- Exposing unimplemented `VmmKind::Firecracker` on public CLI, SDK, or OpenAPI surfaces.
- Changing the default engine from `libkrun` to `native`.

### Acceptance

- All seven surfaces (Rust, CLI, Python, Node/TS, Go, C, REST/OpenAPI) accept `"libkrun"`, `"native"`, or omitted/default, and reject unknown values with `InvalidArgument` (`InvalidArgumentError` in Python).
- `BOXLITE_EXPERIMENTAL` and `ExperimentalFeature` contain only `custom-kernel` and `nested-virtualization`; `boxlite mount` is visible and relies directly on engine `hot_mounts` and security checks.
- Default REST requests omit `advanced.engine`; explicit requests send `"libkrun"` or `"native"`.
- `BoxInfo.engine` and `boxlite inspect` report the box's engine; legacy PascalCase records deserialize cleanly.

## Related work and lessons

We evaluated **21 projects** across three categories against primary documentation. No single cross-industry flag name exists because container tools use `runtime` while VM managers split across `vm-type`, `provider`, `driver`, and `platform`. However, mature implementations strongly converge on two rules: **per-instance create-time selection persisted with the instance** for local engines, and **omitted default plus server-side admission** for multi-tenant REST APIs.

### Competitor API availability summary (15 expose a selector; 6 do not)

| Availability tier | Count | Projects | Exact selector mechanism | Takeaway for BoxLite |
|---|---|---|---|---|
| **Per-instance user-facing selector** | 9 | Docker, Podman, containerd (`ctr`), Kubernetes, Lima, Colima, Vagrant, gVisor (`runsc`), libvirt | CLI flag (`--runtime`, `--vm-type`, `--provider`, `--platform`) and/or per-instance spec (`HostConfig.Runtime`, `vmType`, `runtimeClassName`, `<domain type>`) | **Closest fit for local BoxLite**: pass once at create/run, persist per box, expose on inspect. |
| **Host / daemon / desktop-VM global selector** | 4 | Podman Machine, Rancher Desktop, Finch, Multipass | Env var (`CONTAINERS_MACHINE_PROVIDER`), desktop VM config (`virtualMachine.type`, `vmType`), or daemon setting (`local.driver`) | **Avoid**: global switches either share one VM across containers or hide boxes created under another driver (Multipass). |
| **Operator / cluster-side only** | 2 | CRI-O, Kata Containers | Host TOML (`crio.conf` `runtime_type`, `configuration-<hypervisor>.toml`, `kata-manager -S`); callers pick indirectly via `RuntimeClass` | **Adapt for multi-tenant REST**: server controls which engines clients may request. |
| **No VMM engine selector (opaque)** | 6 | Incus (container vs `--vm` only; fixed QEMU), OrbStack, Fly.io Machines, E2B, Daytona, Modal | None exposed — platform/product owns the hypervisor choice (`Firecracker`, `gVisor`, `QEMU`, or single native VM) | **Counterevidence for cloud & defaults**: keep everyday default zero-knob (omit `engine`) and fail closed in cloud `apps/api`. |

### Categorized competitor inventory (21 projects)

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
| Sandbox / VMM | **Kata Containers** | Yes (operator) | `configuration-<hypervisor>.toml` (`[hypervisor.qemu\|clh\|firecracker\|dragonball]`); CLI `kata-manager -S <hypervisor>` | `qemu`, `clh` (Cloud Hypervisor), `firecracker`, `dragonball`, `stratovirt`; operator-configured, exposed via K8s `RuntimeClass` | [Hypervisors](https://github.com/kata-containers/kata-containers/blob/main/docs/hypervisors.md) |
| Sandbox / VMM | **gVisor (`runsc`)** | Yes | CLI `runsc --platform=<platform>`; Docker `daemon.json` `runtimeArgs: ["--platform=..."]` | `systrap` (default), `kvm`, `ptrace` (deprecated), `auto`; per-invocation CLI flag or daemon runtime entry | [Platforms](https://gvisor.dev/docs/architecture_guide/platforms/) |
| Sandbox / VMM | **libvirt** | Yes | Connection URI `virsh -c qemu:///system\|lxc:///\|xen:///`; Domain XML `<domain type="...">` + `<emulator>` | `kvm`, `qemu`, `lxc`, `xen`, `bhyve`, `vz`; per-domain XML declaration on the chosen driver connection | [Domain XML](https://libvirt.org/formatdomain.html) |
| Sandbox / VMM | **Fly.io Machines** | No | REST `POST /v1/apps/{app_name}/machines` configures image/CPU/RAM/guest; no VMM field | Dedicated Firecracker microVMs exclusively; operator-opaque | [Machines API](https://docs.fly.io/machines/api/machines-resource) |
| Sandbox / VMM | **E2B** | No | SDK `Sandbox.create()` / REST exposes template/timeout/env; no VMM field | Firecracker microVMs exclusively; operator-opaque | [E2B Sandbox](https://docs.e2b.dev/sandbox) |
| Sandbox / VMM | **Daytona** | No | SDK `daytona.create()` / OpenAPI exposes image/resources/snapshots; no VMM field | Platform-managed sandbox runtime; operator-opaque | [Daytona Sandboxes](https://www.daytona.io/docs/en/sandboxes/) |
| Sandbox / VMM | **Modal** | No | SDK `modal.Sandbox.create()` exposes image/CPU/GPU/timeout; no hypervisor field | Platform-managed gVisor (and GPU isolation tiers); operator-opaque | [Modal Sandboxes](https://modal.com/docs/guide/sandboxes) |

### Pattern synthesis and design stance

| Method | Projects | Trade-offs | Stance | Reason |
|---|---|---|---|---|
| Per-container `--runtime` + `HostConfig.Runtime` | Docker, Podman, containerd (`ctr`) | Clean per-instance override and `inspect` visibility, but `"runtime"` collides directly with `BoxliteRuntime` (local vs REST). | Adapt | Keep per-instance create override and `inspect` exposure; reject the name `runtime`. |
| Per-instance `--vm-type` / `vmType` | Lima, Colima, Finch, Rancher Desktop | Lowercase engine tokens (`qemu`, `vz`, `krunkit`) and immutability fit VM lifecycles, but `"vm-type"` clashes with BoxLite's "box" vocabulary. | Adapt | Adopt immutable lowercase tokens; name the option `engine`. |
| Create-time-only `--provider` | Vagrant | Passed once at `up` and remembered for `ssh`/`halt`/`destroy`; `"provider"` conflicts with cloud/auth provider terms. | Adapt | Apply `--engine` only on `create`/`run`, never on `start`/`stop`/`exec`/`rm`. |
| Daemon/host-global `driver` / `provider` | Multipass (`local.driver`), Podman Machine (`CONTAINERS_MACHINE_PROVIDER`) | Switching Multipass `local.driver` hides existing VMs under other drivers; Podman shares one VM across containers. | Reject | BoxLite runs one VM per box; per-box persistence avoids split namespaces. Borrow Podman's `"libkrun"` value spelling. |
| Operator-configured VMM / `RuntimeClass` | Kata Containers, CRI-O, Kubernetes, gVisor, libvirt | Separates multi-tenant caller requests from host hypervisor binaries so servers control allowed engines. | Adapt | REST servers validate `advanced.engine` and fail closed when unsupported (hosted API rejects client engine override). |
| No public VMM selector | E2B, Daytona, Fly.io Machines, Modal, OrbStack, Incus | Keeps hosted APIs minimal and protects operator policy, but prevents local users from selecting or qualifying VMM engines. | Adapt | Omit `engine` by default on REST; preserve zero-knob defaults for everyday users. |
| **Pick:** `advanced.engine` + flat CLI `--engine` + flat `BoxInfo.engine` | BoxLite (`privileged`, `capabilities` precedent) | Reuses persisted `advanced.engine` JSON path and aligns every SDK with BoxLite's expert-option split (`advanced.*` on create, flat on CLI and `BoxInfo`). | **Pick** | Zero manifest migration, lowest LOC, and consistent across all seven surfaces. |

### Option comparison (`advanced.engine` vs top-level `BoxOptions.engine`)

| Dimension | Option A: `advanced.engine` + flat CLI `--engine` (**Pick**) | Option B: Top-level `BoxOptions.engine` |
|---|---|---|
| Persisted manifest / SQLite | Zero schema migration (`advanced.engine` already persisted) | Requires dual-field precedence, deprecation, and archive compatibility rules |
| BoxLite convention alignment | Matches `privileged` and `capabilities` (`advanced.*` on create, flat on CLI & `BoxInfo`) | Diverges from `sdks/node/src/advanced_options.rs` convention nesting new expert options |
| Caller ergonomics | Explicit `AdvancedBoxOptions` wrapper; flat `--engine` in CLI | Shorter SDK call (`BoxOptions(engine=...)`) at the cost of a larger core struct |
| Maintenance risk | One field path across Rust, C, Go, Python, Node, and OpenAPI | Two paths (`engine` and `advanced.engine`) during migration |

### Key lessons applied

- **Avoid Multipass's namespace split**: Persisting `engine_kind` per box lets `libkrun` and `native` boxes coexist in one `boxlite list`.
- **Match Vagrant's create-only ergonomics**: Callers pass `--engine` only on `create` or `run`; `start`, `stop`, `exec`, `inspect`, and `rm` use the saved engine automatically.
- **Avoid Docker/Podman's `runtime` collision**: BoxLite already uses `engine` across internal types and OpenAPI (`advanced.engine`, `engine_kind`, `engine_unavailable` in `openapi/box.openapi.yaml:3684`).
- **Respect the cloud trust boundary (E2B, Daytona, Fly.io, Modal)**: REST requests omit `engine` when unset, `boxlite serve` honors `advanced.engine`, and hosted `apps/api` fails closed with `"engine selection is not supported for cloud boxes"`.

## How it works

A caller optionally passes `engine` (`libkrun` or `native`) at box creation; BoxLite persists the resolved `VmmKind` on `BoxConfig.engine_kind`, enforces immutability on reuse, and exposes it on `BoxInfo` and `boxlite inspect`.

```mermaid
flowchart LR
    CLI["CLI: --engine libkrun|native"] --> Opts["BoxOptions.advanced.engine: Option&lt;VmmKind&gt;"]
    SDK["SDKs (Rust / Py / Node / Go / C)"] --> Opts
    REST["REST: CreateBoxRequest.advanced.engine"] --> Opts
    Opts --> Local["Local Runtime: unwrap_or_default() -&gt; Libkrun"]
    Opts --> Remote["RestRuntime: omit if None; send lowercase if Some"]
    Local --> DB["Persisted BoxConfig.engine_kind"]
    Remote --> Server["boxlite serve (supports engine) / apps/api (fail closed)"]
    DB --> Info["BoxInfo.engine / Box.engine / inspect .Engine"]
    Server --> Info
```

### Core model and compatibility

- **Public Rust type**: `boxlite::VmmKind` is re-exported at crate root (`src/boxlite/src/lib.rs`). `VmmKind` uses `#[serde(rename_all = "lowercase")]` with per-variant `#[serde(alias = "Libkrun")]`, `#[serde(alias = "Native")]`, and `#[serde(alias = "Firecracker")]` so existing SQLite rows and `.boxlite` archives continue deserializing cleanly.
- **Formatting and validation**: `VmmKind::as_str(self) -> &'static str` and `Display` emit lowercase `"libkrun"`, `"native"`, and `"firecracker"`. `VmmKind::parse_selectable(&str)` accepts only `"libkrun"` and `"native"`, rejecting unknown or unimplemented strings (including `"firecracker"`) with `BoxliteError::InvalidArgument` (`expected "libkrun" or "native"`). In Rust, `VmmKind::validate_selectable(self)` rejects `VmmKind::Firecracker` with `BoxliteError::Unsupported`.
- **Default behavior**: `None` (or omitted/`""` on FFI/Go) resolves to `VmmKind::Libkrun` and is omitted during serialization (`skip_serializing_if = "Option::is_none"`).
- **Complete removal of `ExperimentalFeature::NativeVmm`**: `ExperimentalFeature` contains only `CustomKernel` (`"custom-kernel"`) and `NestedVirtualization` (`"nested-virtualization"`). Runtime directory mounts (`boxlite mount`, `LiteBox::mount()`, `boxlite serve` `/mounts`) rely directly on `EngineCapabilities.hot_mounts`, platform checks, and `CAP_SYS_ADMIN` checks without an experimental token. Passing a custom kernel in `advanced.kernel` continues to require `ExperimentalFeature::CustomKernel`.
- **Immutability and checkpoint guard**: Both local and REST `get_or_create` refuse cross-engine reuse. Checkpoint creation (`--checkpoint` / `RootfsSpec::Checkpoint`) rejects any explicit `engine` override across Rust, CLI, C, Go, Python, and Node.
- **Metadata exposure**: `BoxInfo.engine: Option<VmmKind>` (`#[serde(default, skip_serializing_if = "Option::is_none")]`) is populated with `Some(config.engine_kind)` locally and mapped from `Box.engine` over REST. Older servers or records omitting `engine` decode as `None`.

### Cross-surface API contract

| Surface | Create option | Values | Invalid input error | Read metadata |
|---|---|---|---|---|
| Rust | `options.advanced.engine: Option<VmmKind>` | `VmmKind::Libkrun`, `VmmKind::Native` | `BoxliteError::InvalidArgument` (`parse_selectable`) / `BoxliteError::Unsupported` (`validate_selectable` on `Firecracker`) | `info.engine: Option<VmmKind>` |
| CLI | `--engine <ENGINE>` on `CreateArgs` & `RunArgs` | `libkrun`, `native` (`EngineArg` `ValueEnum`) | Clap value validation error | `boxlite inspect` → `Engine` (`"libkrun"`, `"native"`, or `null`) |
| Python | `AdvancedBoxOptions(..., engine=None)` | `"libkrun"`, `"native"`, `None` | `InvalidArgumentError` | `info.engine: str \| None` |
| Node/TS | `advanced: { engine?: BoxEngine }` | `"libkrun" \| "native"` (`BoxEngine`) | `napi::Error` (`InvalidArgument`) | `info.engine?: string` (`undefined` when absent) |
| Go | `advanced.SetEngine(boxlite.Engine) error` | `EngineLibkrun`, `EngineNative`, `""` | `*boxlite.Error` (`InvalidArgument`) | `info.Engine` (`Engine`, `""` when unknown) |
| C | `boxlite_advanced_options_set_engine(adv, engine, &err)` | `"libkrun"`, `"native"`, `NULL` / `""` | `BoxliteErrorCode::InvalidArgument` | `info->engine` (`char *`, `NULL` when unknown; freed by `boxlite_free_box_info`) |
| REST / OpenAPI | `CreateBoxRequest.advanced.engine` (`EngineKind`) | `"libkrun"`, `"native"` (omitted if unset) | HTTP 400 (`InvalidArgument` / validation) | `Box.engine` (non-nullable optional; omitted when unknown) |

### Complete public API change inventory (for API review)

Every added, promoted, modified, or removed public interface across all seven surfaces, paired with its competitor/BoxLite reference and rationale:

| Surface | Change | Exact Public API / Schema | Default & Compatibility | Competitor / BoxLite Reference & Why |
|---|---|---|---|---|
| **Rust** | Promoted | `pub use vmm::VmmKind;` + `as_str()`, `Display`, `parse_selectable(&str)`, `validate_selectable(self)` | `#[default] Libkrun`; lowercase serde + PascalCase aliases (`Libkrun`, `Native`, `Firecracker`) | Aligns with BoxLite lowercase wire enums (`MountType`, `NetworkMode`, `CheckpointKind`); aliases keep existing SQLite rows and `.boxlite` archives readable without migration. |
| **Rust** | Promoted | `AdvancedBoxOptions.engine: Option<VmmKind>` (removed `#[doc(hidden)]` & `NativeVmm` gate) | `None` → `Libkrun`; omitted on serialize | Reuses existing persisted `advanced.engine` JSON path and matches BoxLite `privileged`/`capabilities` expert-option placement. |
| **Rust** | Added | `BoxInfo.engine: Option<VmmKind>` | `Some(config.engine_kind)` locally; `None` if older REST server omits | Mirrors Docker `inspect .HostConfig.Runtime` and BoxLite `BoxInfo.privileged` (flat top-level metadata). |
| **Rust** | Removed | `ExperimentalFeature::NativeVmm` (`"native-vmm"`) & `boxlite::experimental::native_vmm::configure` | `"native-vmm"` now rejected as unknown; `CustomKernel` & `NestedVirtualization` unchanged | Engine selection is now formal; runtime `mount` already checks `EngineCapabilities.hot_mounts`, Linux x86_64, and `CAP_SYS_ADMIN`, making `NativeVmm` redundant. |
| **CLI** | Added | `boxlite create --engine <libkrun\|native>` and `boxlite run --engine <libkrun\|native>` | Omitted → `libkrun`; mutually exclusive with `--checkpoint`; no `BOXLITE_ENGINE` env var | Flat create-time flag matches Docker `--runtime`, Lima/Colima `--vm-type`, Vagrant `up --provider`, and BoxLite `--privileged`/`--kernel`; omitting env var avoids Multipass/Podman Machine ambient-state pitfalls. |
| **CLI** | Added | `boxlite inspect` field `Engine` (`"libkrun"`, `"native"`, or `null`) | Read-only persisted value; `boxlite list` columns unchanged | Matches Docker `inspect .HostConfig.Runtime` while keeping `list` concise. |
| **CLI** | Modified | `boxlite mount` subcommand unhidden (no longer gated on `BOXLITE_EXPERIMENTAL=native-vmm`) | Still enforces `hot_mounts` capability + Linux x86_64 + `CAP_SYS_ADMIN` | Follows complete removal of `ExperimentalFeature::NativeVmm`. |
| **Python** | Added | `AdvancedBoxOptions(..., engine: str \| None = None)` + getter/setter; `BoxInfo.engine: str \| None` | `None` → default; unknown string raises `InvalidArgumentError`; `SimpleBox` forwards `advanced` | Follows `PyAdvancedBoxOptions` (`privileged`, `capabilities`) and `PyBoxInfo.privileged` patterns. |
| **Node / TS** | Added | `export type BoxEngine = "libkrun" \| "native"`; `JsAdvancedBoxOptions.engine?: BoxEngine`; `AdvancedBoxOptions.engine?: BoxEngine`; `JsBoxInfo.engine?: string` | Omitted → default; invalid string raises `InvalidArgument`; `JsBoxInfo.engine` is `undefined` when absent | Matches `CheckpointKind` string-union style and `sdks/node/src/advanced_options.rs` rule nesting new expert knobs under `advanced`. |
| **Go** | Added | `type Engine string` (`EngineLibkrun = "libkrun"`, `EngineNative = "native"`); `(*AdvancedBoxOptions).SetEngine(Engine) error`; `BoxInfo.Engine Engine` | `""` resets to default / means unknown on `BoxInfo` | Matches Go SDK `NetworkMode` / `CheckpointKind` typed string constants and `AdvancedBoxOptions.Set*` builders. |
| **C** | Added | `BoxliteErrorCode boxlite_advanced_options_set_engine(CAdvancedBoxOptions*, const char*, CBoxliteError*)`; `CBoxInfo.engine` (`char *`) | `NULL`/`""` resets to default; `CBoxInfo.engine` appended at end of struct (`NULL` if unknown, freed by `boxlite_free_box_info`) | `const char*` matches `checkpoints.rs` so adding a 3rd engine never breaks C enum ABI; appending `engine` preserves `CBoxInfo` field offsets. |
| **REST / OpenAPI** | Added | `EngineKind` (`enum: [libkrun, native]`); optional `CreateBoxAdvancedOptions.engine`; optional non-nullable `Box.engine` | Omitted when `None` (wire-compatible with older servers using `additionalProperties: false`) | Mirrors Docker `HostConfig.Runtime` omission-on-default and OAS 3.1 non-nullable rules (`Box.privileged`). |
| **REST Servers** | Modified | `boxlite serve` & `openapi/reference-server` honor `advanced.engine` & return `Box.engine`; `apps/api` cloud DTO fails closed (`engine?: never`) | Cloud boxes reject client-specified `engine`; untrusted archive import still rejects `advanced.engine` | Follows Kubernetes `RuntimeClass` / Kata Containers operator control and E2B / Daytona / Fly.io / Modal cloud trust boundary. |

### Key API design decisions and competitor traceability

| Decision | Our choice | Referenced competitors / BoxLite precedent | What we rejected & why |
|---|---|---|---|
| **1. Parameter name** | `engine` (`--engine`) | BoxLite internal & OpenAPI vocabulary (`advanced.engine`, `engine_kind`, `engine_unavailable`) | Rejected `runtime` (Docker/Podman/containerd — collides with `BoxliteRuntime`), `vm-type` (Lima/Colima — clashes with "box"), `provider` (Vagrant/Podman Machine — collides with cloud/auth providers), `driver` (Multipass). |
| **2. Parameter placement** | `advanced.engine` on create; flat `--engine` in CLI; flat `BoxInfo.engine` on read | BoxLite `privileged` / `capabilities` / `kernel` split; flat CLI like Docker/Lima/Vagrant | Rejected top-level `BoxOptions.engine` (would duplicate persisted `advanced.engine` and require dual-field conflict/migration rules). |
| **3. Scope & mutability** | Per-box, create-time-only, persisted on `BoxConfig.engine_kind`; no `BOXLITE_ENGINE` env var | Lima (`vmType`), Docker (`HostConfig.Runtime`), Vagrant (`up --provider`) | Rejected Multipass `local.driver` (host-global switch hides boxes on other drivers) and Podman Machine `CONTAINERS_MACHINE_PROVIDER` (ambient env silently breaks `get_or_create` and scripts). |
| **4. Value tokens & compat** | Lowercase `"libkrun"` / `"native"`; omit = `libkrun`; `Firecracker` not exposed publicly; PascalCase serde aliases | Podman Machine (`libkrun`), Lima/Colima lowercase tokens, BoxLite wire enums | Rejected exposing unimplemented `firecracker` in CLI/SDK/OpenAPI; rejected breaking legacy PascalCase SQLite rows. |
| **5. Experimental gate** | Completely remove `ExperimentalFeature::NativeVmm` (`"native-vmm"`), keep `CustomKernel` | BoxLite capability-based enforcement (`EngineCapabilities.hot_mounts`) | Rejected keeping `native-vmm` solely for `mount` (redundant double-gate once engine selection is formal). |
| **6. REST & Cloud boundary** | Optional `advanced.engine` in OpenAPI; omitted when unset; local `boxlite serve` supports it; cloud `apps/api` fails closed | Docker Engine API (omit default) + Kata/K8s (server admission) + E2B/Daytona/Fly.io/Modal (cloud hypervisor opaque) | Rejected letting untrusted cloud API callers choose arbitrary host hypervisors or sending `"engine": null` to older servers. |
| **7. Cross-SDK typing & ABI** | Rust enum, CLI `ValueEnum`, Python `str \| None`, TS string union `BoxEngine`, Go `type Engine string`, C `const char*` + appended `CBoxInfo.engine` | Each SDK's existing BoxLite precedent (`checkpoints.rs`, `NetworkMode`, `CheckpointKind`, `PyAdvancedBoxOptions`) | Rejected C `enum` parameter (future engines would break C ABI) and inserting `CBoxInfo.engine` mid-struct (would shift ABI offsets). |

### Concrete usage examples

**Rust:**
```rust
use boxlite::{AdvancedBoxOptions, BoxOptions, VmmKind};

let mut options = BoxOptions::default();
options.advanced.engine = Some(VmmKind::Native);
// When using a custom kernel with native, also enable ExperimentalFeature::CustomKernel and set options.advanced.kernel.
```

**CLI:**
```bash
boxlite create --engine libkrun --name dev alpine:latest
boxlite run --engine native --rm alpine:latest echo hello
boxlite inspect -f '{{.Engine}}' dev
```

**Python:**
```python
from boxlite import AdvancedBoxOptions, BoxOptions

options = BoxOptions(
    image="alpine:latest",
    advanced=AdvancedBoxOptions(engine="native"),
)
```

**Node/TS:**
```typescript
import type { BoxEngine, JsBoxOptions } from "@boxlite-ai/boxlite";

const engine: BoxEngine = "native";
const options: JsBoxOptions = {
  image: "alpine:latest",
  advanced: { engine },
};
```

**Go:**
```go
advanced, err := boxlite.NewAdvancedBoxOptions()
if err != nil {
    return err
}
defer advanced.Close()
if err := advanced.SetEngine(boxlite.EngineNative); err != nil {
    return err
}
box, err := runtime.Create(ctx, "alpine:latest", boxlite.WithAdvancedOptions(advanced))
```

**C:**
```c
CAdvancedBoxOptions* advanced = NULL;
boxlite_advanced_options_new(&advanced, &error);
boxlite_advanced_options_set_engine(advanced, "native", &error);
boxlite_options_set_advanced(opts, advanced);
boxlite_advanced_options_free(advanced);
```

**REST (`POST /v1/{prefix}/boxes`):**
```json
{
  "image": "alpine:latest",
  "advanced": {
    "engine": "native"
  }
}
```
When `engine` is unset, `advanced.engine` is omitted from the JSON body so older servers (`additionalProperties: false`) keep working unchanged.

### Secondary changes

- **C ABI stability**: `boxlite_advanced_options_set_engine` takes `const char *` (matching `checkpoints.rs`) so future engines never break enum ABI. `CBoxInfo.engine` is appended after `resolved_image_size` (verified by `_Static_assert` in `sdks/c/tests/test_info.c`) and freed by `boxlite_free_box_info`.
- **REST servers**: `boxlite serve` and `openapi/reference-server/server.py` accept `advanced.engine` and return `engine` on `BoxResponse`. Hosted `apps/api` validates `EngineKind` against OpenAPI and fails closed on client-supplied `advanced.engine` (`"engine selection is not supported for cloud boxes"`).
- **No ambient `BOXLITE_ENGINE` env var**: CLI engine selection is flag-only so ambient shell variables cannot silently break named `get_or_create` reuse or scripts.

## Validation

| Claim or risk | Check | Expected result | Status |
|---|---|---|---|
| Backward-compatible deserialization of legacy PascalCase `VmmKind` & lowercase serialization | `BOXLITE_DEPS_STUB=1 cargo test -p boxlite --features "rest test-support" --lib -- persisted_engine_choice engine rest::runtime::tests rest::types::tests` | Legacy `"Native"`/`"Libkrun"` deserialize; re-serialize as `"native"`/`"libkrun"`; REST omits `engine` when `None` | Observed (129 passed) |
| CLI `--engine` parsing, error handling, `--checkpoint` conflict, and `inspect` output | `BOXLITE_DEPS_STUB=1 cargo test -p boxlite-cli --bin boxlite -- engine commands::create::tests commands::run::tests commands::inspect::tests` | Valid values map to `advanced.engine`; invalid value and `--checkpoint` combo fail; `inspect` prints `Engine` | Observed (24 passed) |
| OpenAPI 3.1 schema, nullability, and cloud DTO fail-closed rejection | `make test:apps:api TEST_FILES='boxlite-openapi.spec\|create-box.dto.spec'` & reference-server `unittest` | Accepts omission, `"libkrun"`, `"native"`; rejects `null`/unknown/extra keys; cloud DTO refuses `engine` | Observed (140 + 30 passed) |
| C and Go SDK option validation, ABI offset, memory freeing, checkpoint guard, and `BoxInfo.engine` | `cargo test -p boxlite-c --lib`, `make test:unit:c`, `make test:unit:go` | All engine valid/reset/invalid/checkpoint/leak/REST round-trip tests pass; `CBoxInfo.engine` offset pinned | Observed (187 C-Rust + 10 C + Go passed) |
| Python and Node/TS SDK option validation, `SimpleBox` forwarding, checkpoint guard, and `BoxInfo.engine` | `cargo test -p boxlite-python --no-default-features --lib`, `cargo test -p boxlite-node --lib`, vitest + `tsc` | `InvalidArgumentError` / `InvalidArgument` on invalid values; `BoxInfo.engine` returns `None` / `undefined` when absent | Observed (60 Py + 62 Node-Rust + 40 vitest passed) |
| Complete removal of `ExperimentalFeature::NativeVmm` (`"native-vmm"`) across code and runtime mounts | `BOXLITE_DEPS_STUB=1 cargo test` on `boxlite` (`rest`, `native`), `boxlite-cli`, `boxlite-c`, `boxlite-python`, `boxlite-node` + `make test:unit:go` + `cargo clippy -- -D warnings` on all 5 Rust crates | `mount` works without `BOXLITE_EXPERIMENTAL=native-vmm`; `"native-vmm"` rejected as unknown; 0 clippy warnings/errors | Observed (138 `boxlite` rest/exp/mounts, 17 `boxlite` native mounts, 467 `boxlite-cli`, 187 `boxlite-c`, 60 `boxlite-python`, 62 `boxlite-node`, Go PASS, 5-crate clippy 0 warnings) |
