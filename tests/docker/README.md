# Docker acceptance

These tests run real Docker daemons inside BoxLite guests on Linux x86_64 and
Apple Silicon macOS. Each worker owns one native SDK runtime.

## Native VMM

On Linux x86_64 with KVM, the host kernel build tools, Python 3.10+ and
registry access, run the following from the repository root.

```sh
make vmm:boot:host
systemd-run --user --scope make test:integration:vmm:dind DOCKER_PYTHON=python3
```

The local Rust worker enables guest privilege and selects the Native engine
with `VMM_KERNEL` (default `target/vmm/boot/x86_64/vmlinux`). The coordinator
checks the shim boot event and the staged ELF digest before running D1 and D2.
Both phases must pass and the worker must confirm cleanup before
`target/native-dind/<run>/result.json` records completion.

Pass `DOCKER_ACCEPTANCE_ARGS='--download-proxy http://HOST:PORT'` for a
guest-reachable download proxy. Treat the output directory as private.

A failed run retains the runtime home for diagnosis. When startup fails,
the worker accepts the Box's `Failed` state during cleanup so the original
startup error reaches the caller. The run still fails.

If recovery also fails,
check that home for a running Box named `native-dind` before deleting it.

## Build and run

Prepare the [DinD firmware and SDK](../../docs/guides/docker-in-docker.md)
on each host. The coordinator needs Python 3.10+. Linux SSH workers need KVM
access and a delegated user scope (`systemd-run --user --scope`).

```sh
make test:docker:dind DOCKER_ACCEPTANCE_ARGS='--runner-a user@host-a --root /path/to/boxlite --output /path/to/evidence'
```

Set `DOCKER_PYTHON` to the coordinator Python when it is outside `.venv`.
`--python` selects the worker Python; its default is `ROOT/.venv/bin/python`
for SSH and the coordinator Python for `local`.
`--runtime-dir` selects the worker native runtime through `BOXLITE_RUNTIME_DIR`.
`--known-hosts` selects the coordinator's SSH known-hosts file.
`--state-root` selects runtime storage. `--download-proxy` optionally
provides guest package/registry access; service containers receive no proxy.

For Apple Silicon, run the worker directly on the Mac with `--runner-a local`.
Point `--root` at the checkout containing the worker scripts and keep runtime
state and evidence on the selected output volume:

```sh
make test:docker:dind DOCKER_PYTHON=/path/to/sdk-python DOCKER_ACCEPTANCE_ARGS='--runner-a local --root /path/to/boxlite --state-root "/path/to/output volume/state" --output "/path/to/output volume/evidence"'
```

D1 requires `docker info`, a pulled image, a Dockerfile build with a unique
marker and execution with `--pull=never`. D2 requires a two-service Compose
application and HTTP 200 with that marker through the backend service name.

## Evidence and cleanup

Each run creates a unique output directory containing `result.json`,
`guest.log` and worker logs (`*-worker.log` locally, `*-ssh.log` over SSH).
The result records host/runtime/Box identities, including host OS and architecture,
and individual assertions.

The Native worker records its PID, home and staged
kernel digest. For Python workers, macOS uses `IOPlatformUUID` as its machine identity
and records `host_netns: null`; Linux records its machine ID and network namespace.
Guest logs include commands, exit codes and output;
the Python worker also keeps `commands.log` and `acceptance-boxes.json`.

Successful runs remove their Boxes and close forwarders. Failures retain Box
disks and daemon diagnostics under the selected state root. Inspect or remove
those Boxes with the same BoxLite runtime home before deleting that directory.
Logs include local infrastructure details and belong in private evidence storage.
