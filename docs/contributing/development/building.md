# Building from source

## Prerequisites

- Rust 1.89+ (stable)
- macOS (Apple Silicon) or Linux (x86_64/ARM64) with KVM
- Python 3.10+ (for Python SDK development)

## Quick start

```bash
# Clone the repository
git clone https://github.com/boxlite-ai/boxlite.git
cd boxlite

# Initialize submodules
git submodule update --init --recursive

# Build
make setup
make dev:python
```

## NixOS and Nix

`make setup` does not install packages on NixOS. Use the flake dev shell at the
repo root instead. It needs [flakes enabled](https://wiki.nixos.org/wiki/Flakes),
is community-maintained, and is verified on x86_64 NixOS only.

```bash
# Initialize this checkout's missing submodules, including new worktrees.
nix develop -c make setup:submodules
nix develop -c make cli
nix develop -c make test:unit:vmm
nix develop -c make test:unit:scripts test:vmm:boot test:apps:infra
nix develop -c make test:unit:guest
nix develop -c make test:unit:rust FILTER=jailer
```

Use the ordinary shell for builds and managed E2E. When `/bin/bash` is absent,
the shell directs Make to the flake's Bash. Managed services need the host's
mounts and FUSE helper. Finish builds before starting integration tests so they
can stage a consistent set of guest artifacts.

The shell's `make` runs `test*` targets through `boxlite-fhs` by itself, except
`test:e2e*`. Hooks that call `make test...` get the same environment. Prefix a
command with `boxlite-fhs` only when you run something other than `make`.

`boxlite-fhs` runs a command in a private mount namespace on Linux hosts that
allow unprivileged user namespaces. It supplies `/bin` and `/usr/bin` for
fixtures that use absolute paths or replace `PATH`. Static shell tools also work
inside the jailer's nested sandbox. Guest SSH tests see an empty login home and
Bash for the current account in `/etc/passwd`. The wrapper also isolates temporary
files, masks the system Bash startup file and lets Make resolve `cc` on `PATH`.
The command retains access to the worktree and host devices, so use it only for
trusted commands. Jailer tests compare the thread's seccomp state before and
after empty or rejected filters, including when a parent already filters it.

For automatic loading with nix-direnv, put `use flake` in a local `.envrc` and
run `direnv allow` in each trusted worktree. Then omit `nix develop -c` above.
`boxlite-fhs` maps only the current UID. Use that UID for named ACL entries
when testing inheritance inside the namespace.

For outbound HTTPS with secret injection, the sandbox reads the NixOS CA
bundle through `/etc/static/ssl/certs/ca-certificates.crt`. The jailer mounts
that file read-only when present, without exposing the rest of `/etc/static`.

To match the Runner host, the shell builds Mountpoint for S3 1.20.0 from source
and runs its tests. `checkFlags` skips three upstream tests whose results depend
on builder load. Recheck those skips when the version changes.

- `flake.lock` pins nixpkgs (`nixos-26.05`), so every host gets the same gcc,
  musl, glibc, Go, and LLVM. Run `nix flake update` to move the pin. Go is `go_1_25`,
  the minor version that `apps/go.work` and CI use.
- Rust is not pinned by Nix: rustup follows `rust-toolchain.toml`, as on CI.
  Run `rustup component add llvm-tools-preview` before collecting coverage.
  `cargo-nextest` and `cargo-llvm-cov` come from the dev shell.
- musl comes from `pkgsCross.musl64` as `x86_64-linux-musl-*` and `musl-gcc` on
  `PATH`; static glibc is on `LIBRARY_PATH` only. Adding either as a shell
  package breaks dynamic host links.
- `BOXLITE_LIBRESOLV_DIR` points `libgvproxy-sys` at a directory holding
  `libresolv.a`, for hosts without `/usr/lib/<triple>` or `/usr/lib64`.
- `clang-tools` supplies `clang-tidy` and `clang-format` with the system include
  paths, so `make lint:c` resolves libc headers on a host without `/usr/include`.
  `jq`, `ripgrep` and the `prek` hook runner are also supplied by the shell.
  Release workflow tests use the supplied `zip`, `unzip` and Perl's `shasum`.
  `util-linux` provides `flock` for deployment locking tests and `unshare`.
- Native guest tests use the shell's `libseccomp`; the musl guest build still
  builds its own static target library. Java 21 supports API client generation,
  and `golangci-lint` supports the Go CI lint command.
- The shell includes the Docker client and Compose; the container engine runs on
  the host. For rootless Podman, set
  `DOCKER_HOST="unix://$XDG_RUNTIME_DIR/podman/podman.sock"` before initial E2E
  setup. See [local E2E prerequisites](../../../apps/e2e/README.md#managed-local-e2e-preferred)
  for FUSE configuration and the single-stack reservation shared by worktrees.
  On NixOS, enable `programs.fuse.userAllowOther = true;` in the host configuration
  and activate it before running volume tests; entering the dev shell does not
  change `/etc/fuse.conf` or device permissions.
  Managed E2E volume writes run as guest GID 1000, and unprivileged libkrun
  virtio-fs returns `EPERM` when the host primary GID differs, as it does for
  NixOS `isNormalUser = true` accounts, which default to `users` (GID 100). Run
  `make test:e2e` with primary GID 1000, such as a NixOS user configuration
  whose primary group has that GID, or through `/run/wrappers/bin/sg <group>`.
- CI checks it: the `nix` job in `.github/workflows/test.yml` checks C lint and
  formatting, script, boot, infrastructure and guest tests in the clean dev
  shell. It also builds the CLI, checks CI tools and boots a box when build inputs change.
  A red `nix` job does not block merge yet, but a change to build
  scripts, Make recipes, or `-sys` crates that breaks the shell should fix
  `flake.nix` too. Ubuntu has `/usr/lib`, so CI misses a regression that breaks
  only on NixOS, such as a lost `BOXLITE_LIBRESOLV_DIR`.
- After a failed build, remove `src/deps/libkrun-sys/vendor/libkrun/target`
  before retrying; a stale libkrun build script stays cached there.

## Makefile targets

| Target             | Description                              |
|--------------------|------------------------------------------|
| `make setup`       | Install platform-specific dependencies   |
| `make guest`       | Build guest binary + filesystem tools    |
| `make shim`        | Build the host shim and Linux networking binaries |
| `make gvproxy`     | Build only the Linux network manager     |
| `make runtime`     | Build complete BoxLite runtime           |
| `make dev:python`  | Local Python SDK development             |
| `make dist:python` | Build portable Python wheels             |
| `make clean`       | Clean build artifacts                    |

## Linux network binaries

`make runtime` and `make runtime:debug` package three host executables together.
Keep them in the same directory when overriding `BOXLITE_RUNTIME_DIR`.

| Executable | Use |
|---|---|
| `boxlite-shim` | Default VM runner, including Boxes with networking disabled |
| `boxlite-shim-shared` | VM runner for networked Boxes using `BOXLITE_GVPROXY_MODE=shared` |
| `boxlite-gvproxy` | Standalone network manager for shared mode |

The Linux build compiles the same shim twice. Separate Cargo invocations keep
the embedded Go archive out of the shared shim. Both variants use the same
guest boot assets.

The manager and embedded archive use the same patched Go dependencies.
To rebuild the manager alone, run `make gvproxy PROFILE=debug`
for `target/debug/boxlite-gvproxy` or `make gvproxy` for the release build.

On a Linux KVM host with bubblewrap, use a local OCI image directory containing
`/bin/sh`, `/bin/sleep`, `mkfifo` and `nc`. The tests keep a TCP connection open
to one Box while a second reuses its host port.

A fresh client reconnects to a detached Box and changes its outbound policy.
In shared mode the tests
also inspect each shim's read-only data mount and check that only networked
Boxes use the manager.

```sh
export BOXLITE_REPRO_ROOTFS=/path/to/oci-layout
make test:integration:shared-gvproxy
BOXLITE_GVPROXY_MODE=embedded make test:integration:shared-gvproxy
```

## Release build profile

The workspace's `[profile.release]` in `Cargo.toml` sets `strip = "symbols"`
to strip debug symbols from release binaries without removing unwind tables.
Backtraces still work, but may show fewer function names or source locations.
`lto = "thin"` enables cross-codegen-unit link-time optimization (ThinLTO),
balancing runtime optimization with build time. The profile keeps Cargo's
`panic = "unwind"` default.

## Release version alignment

The runtime, CLI, C bindings, and Python/Node SDKs share the Rust workspace version.
Update these together when preparing a release:

- `Cargo.toml`: `workspace.package.version` and internal `workspace.dependencies` versions.
- `Cargo.lock`: the matching workspace package versions.
- `sdks/python/pyproject.toml`: `project.version`.
- `sdks/node/package.json` and `package-lock.json`: package version and lockfile root versions.
- Root `package.json`: the `@boxlite-ai/boxlite` dependency range.

Select Cargo lock entries by package name: third-party dependencies can share the
old version number. `boxlite-test-utils` keeps its independent version. The Go release
workflow derives its `sdks/go/v...` tag from `Cargo.toml`. Version edits prepare source
metadata; publishing follows the [release workflows](../../../.github/workflows/README.md).

## TLS dependency security updates

BoxLite's Rust HTTPS clients use rustls. Registry pulls trust both the bundled
Mozilla roots and the host certificate store, so update the certificate verifier
as well as the bundled roots when addressing CA distrust advisories.

For CVE-2026-111943, require `rustls-webpki` 0.103.16 or later in the 0.103 series
([RUSTSEC-2026-0382](https://rustsec.org/advisories/RUSTSEC-2026-0382.html)) and
resolve `webpki-roots` 1.x to at least 1.0.10
([RUSTSEC-2026-0381](https://rustsec.org/advisories/RUSTSEC-2026-0381.html)).
The existing direct `webpki` dependency sets the verifier minimum for downstream
Rust consumers too. `webpki-roots` 0.26.11 is a compatibility wrapper: its resolved
1.x parent supplies the roots and must also be patched.

Use package-specific `cargo update --precise` updates to keep unrelated versions
locked. Check `cargo audit` and the resolved dependency trees with default and
all features, then run the image tests with
`BOXLITE_DEPS_STUB=1 make test:unit:rust FILTER=images::`.
Rebuild and redistribute the CLI and SDK native binaries; editing the lockfile or
updating the host trust store does not update an already-built verifier or its
bundled roots.

## Platform support

| Platform | Architecture          | Hypervisor           |
|----------|-----------------------|----------------------|
| macOS    | ARM64 (Apple Silicon) | Hypervisor.framework |
| Linux    | x86_64                | KVM                  |
| Linux    | ARM64                 | KVM                  |

## Build scripts

Build scripts are located in `scripts/`:

```text
scripts/
├── setup/              # Platform-specific setup
│   ├── macos.sh
│   ├── ubuntu.sh
│   ├── manylinux.sh
│   └── musllinux.sh
├── build/              # Build scripts
│   ├── build-guest.sh         # Guest binary (cross-compile)
│   ├── build-guest-deps.sh    # Static guest e2fsprogs tools
│   ├── build-shim.sh          # Host shim variants
│   ├── build-gvproxy.sh       # Linux network manager
│   └── build-runtime.sh
├── package/            # Packaging scripts
└── common.sh           # Shared utilities
```

The Build Runtime workflow packages Cargo's runtime in the build environment,
including inside manylinux on Linux. It resolves links there and leaves a
`boxlite-runtime-v<version>-<target>.tar.gz` archive for the runner to upload.

Firmware, prebuilt runtime, libseccomp and kernel-header downloads retry a failed
transfer up to three times, waiting 1, 2 and 4 seconds between attempts. Each
attempt starts at the original URL so it can follow a fresh release redirect.
Firmware, libseccomp and kernel headers must match their pinned SHA-256 before
extraction. A checksum mismatch stops the build immediately.

An unset or empty `BOXLITE_CACHE` keeps downloaded firmware in the caller's build output directory.
The build hashes archive contents directly. Cache paths can contain backslashes
and, on Linux, non-UTF-8 bytes.
