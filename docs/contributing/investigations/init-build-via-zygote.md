# Container init creation via the zygote

**Date:** 2026-07-14

**Status:** Init creation moved to the zygote in 2026-07; this page describes the current BoxLite OCI runner.

## Why launch from the zygote?

A child cloned by the multithreaded guest can inherit allocator locks held by threads that do not exist in the child. If the child allocates before `execve`, it can deadlock. The guest forks the zygote before starting Tokio and keeps it single-threaded. Both container init and tenant exec launch from that zygote.

## Create, start, and exec

The guest sends resolved launch plans over a Unix sequenced-packet socket. Pipe descriptors travel with the request via `SCM_RIGHTS`; a TTY launch instead returns a PTY master with its reply. The runner consumes BoxLite's typed launch plan, not an arbitrary OCI configuration file.

1. **Create (`BuildInit`):** The zygote selects a new PID namespace for its next child. The init child creates its private filesystem view, sets up I/O and credentials, and reports readiness. The reply includes the init PID in the guest's PID namespace. Init waits on a pipe while the guest registers its execution session.
2. **Start (`Start`):** The runner releases the start gate. Init runs the requested command as container PID 1. A close-on-exec pipe distinguishes successful exec from a typed launch error.
3. **Exec (`Build`):** The zygote selects init's PID namespace for its next child. The tenant joins init's existing IPC, UTS, mount, and optional cgroup namespaces, then enters init's root. It does not rebuild the root filesystem or replay its mounts, so it sees mounts added after init started.

On supported kernels each launch uses one successful `clone3`, without an intermediate process. `CLONE_PARENT` makes both init and tenant direct children of the guest agent; the guest reaper collects their exit status. The zygote restores its next-child PID namespace after each launch. New root mounts and mount namespace changes happen in the child, not the launch server.

## Runtime state and cgroups

The zygote owns an in-memory registry keyed by container ID. Each entry holds init's process identity, pinned namespace and root descriptors, cgroup handle, and `Created`, `Running`, or `Stopped` state. Start, status, signal, and remove requests go to this registry. There is no on-disk runtime state to reload; the guest still prepares the container filesystem and generated configuration files on disk.

When cgroup v2 is available, the runner creates a per-container group and applies requested limits to `cpu.max`, `memory.max`, and `pids.max`. It uses `CLONE_INTO_CGROUP` when available; otherwise the child waits until the parent writes its PID to `cgroup.procs`. If a private cgroup namespace was requested, init creates it after placement and bind-mounts only its own cgroup subtree read-only. The guest's hierarchy remains writable. A forced stop signals init and kills remaining cgroup members; removal releases the registry entry and removes the cgroup tree.

## Where to verify

- [`zygote_integration.rs`](../../../src/boxlite/tests/zygote_integration.rs) checks the launch path using the `[zygote] init build:` marker in the guest console log.
- [`run_init_semantics.rs`](../../../src/cli/tests/run_init_semantics.rs) exercises PID 1 and exit semantics.
- [`exec_mount_stability.rs`](../../../src/cli/tests/exec_mount_stability.rs) exercises init's mount view across tenant launches.
- [`container_cgroup_limits.rs`](../../../src/boxlite/tests/container_cgroup_limits.rs) checks the guest-visible cgroup and its limits.

Implementation: [`zygote.rs`](../../../src/guest/src/container/zygote.rs), [`runner/`](../../../src/guest/src/container/runner/), and [`reaper.rs`](../../../src/guest/src/reaper.rs).
