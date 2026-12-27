# Control-plane checks

Run these commands from the repository root. The runtime REST test requires
the existing guest protocol compiler. The control-plane protocol uses Rust
derives and has no code generation step.

| Stage | Command | Evidence |
| --- | --- | --- |
| CI-1 | `make cp-fmt CP_FMT_ARGS=--check` then `make cp-build cp-lint cp-test` | Format, compile, Clippy and unit tests |
| CI-2 | `make cp-deps` | Eight independent library builds and tests, ClickHouse isolation, transitive dependencies and public REST isolation |
| CI-3 | `CP_BASE_SHA=$(git rev-parse HEAD) make cp-compat cp-peers` | Retained samples, contract tests and [mixed peer versions](peers/README.md) |
| CI-4 | `make cp-local-check` | Isolated local services and failure recovery |

Supply a full base commit ID for historical comparison. The check matches
versioned fixture paths across the move from `apps/control-plane/contracts`
to `src/apps/crates/contracts` and rejects any missing or changed samples.
On the first run without a prior release, `make cp-compat` tests the current fixture suite.
The existing API client drift workflow continues to check external schemas.

## Commit privacy

For `milion-boxes` pull requests, GitHub creates a temporary merge commit
on `refs/pull/<number>/merge`. Only its author email is exempt from the
GitHub noreply rule. The checkout must match the event SHA and have exactly
two parents. The first parent must equal or descend from the event's base
commit. If the base branch advanced, the scan still starts at the original
base so it covers the intervening commits. The committer, message, merged
changes and all contributor commits still undergo the usual checks. Pushes
and manual checks require noreply addresses even on merge commits.

## Next-pool tests

Run the following targets from the repository root. Each target exits zero
only on success. A missing tool, failed assertion, timeout or failed cleanup
returns nonzero. No cloud credentials or shared database are needed.

| Target | Prerequisites | Scope and cleanup |
| --- | --- | --- |
| `make cp-scaler-ha-test` | Rust, Python 3.11+, local Docker, kind, kubectl | Two processes compete on a real Lease using a private kubeconfig. The test kills the leader and blocks the next database takeover until a lock is released. A temporary PostgreSQL 16 container and a loopback GCE service test handoff, receipt loss and fencing. The harness stops its proxy, container and cluster. Keep the log and sanitized requests in `target/cp-local/scaler-ha-*/`. |
| `make cp-scaler-policy-test` | Rust, Python 3.11 or 3.12 with `ortools==9.14.6206`, Docker Compose v2 | Exercises injected clocks, real GLOP and the [isolated local suite](../local/README.md) for Autoscaler, including PostgreSQL, Valkey and Envoy. It invokes `cp-local-down` on errors too. |
| `make cp-release-test` | Python 3.11+, local files and advisory file locks | Executes the six Pulumi programs against mock providers and tests manifest, database, configuration, service and Runner jobs using injected dependencies. Temporary directories are removed on exit. |

The local `make cp-ultra-test` target combines the release and policy tests
with the standalone [mock processes](../tests/mocks/) and `make cp-ultra-artifacts`.
The latter builds two mock Runner versions for the local CPU and verifies
each running executable against its package, including the return to v1.
Run this target separately from other builds of the debug mock Runner.
### Native verification without a private publisher

On pushes to `milion-boxes`, the hosted Linux workers use read-only checkout
access. The service check builds release binaries, exercises the Runner
archive and starts the Autoscaler container without network access. The
runtime job rebuilds when its inputs change. Neither publishes business
artifacts or requires a GCP account.

| Command | Inputs and evidence |
| --- | --- |
| `make cp-native-disk-test` | Requires e2fsprogs on PATH. Formats a sparse 10 GiB ext4 file, checks its geometry, label and integrity, then verifies rejection of a truncated file. |
| `make cp-native-linux-test` | Linux x86_64 with Docker Buildx and protoc. Includes the disk test, real Runner package readback and startup guard, tamper rejection and an isolated GLOP solve inside the service image. |
| `make cp-native-runtime` | Fresh Linux x86_64 checkout after `make setup:submodules setup:build` with the VMM kernel toolchain. Builds the shim, guest, two filesystem tools and kernel. Writes verified files and a commit-bound inventory to `target/cp-native-runtime`. Use a fresh target for each build. |

Keep trusted runtime pins separate from the files being checked. The
inventory records what the worker built. A private publisher still needs
independently approved inputs, a qualified system disk and an API binary.
These checks do not boot a VM or exercise OS Config.
The policy suite runs
the real scaler reader against their snapshots via Envoy and Valkey. The
`cp-scaler-ha-test` suite separately checks the 60-second and 10-minute
deletion windows using a disposable database. CI invokes the underlying
checks individually. The [ultra configuration](../deploy/jobs/mstage.ultra.example.json)
starts disabled in observe mode. Only an ultra mock bucket can opt in to
accelerated scale-in. Test decisions cannot authorize a real VM deletion.
The mock suite does not certify the production API, Runner, or OS Config.

Keep OR-Tools separate from the Pulumi SDK to avoid conflicting protobuf
versions. The policy target automatically uses the following local environment
when present. Otherwise it uses the Python interpreter on PATH.

```sh
python3.12 -m venv target/cp-tools/ortools
target/cp-tools/ortools/bin/python3 -m pip install ortools==9.14.6206
```

The solver runs in isolated mode. A missing solver fails the
policy test even when the fallback allocator passes.

After an abrupt process termination, identify the exact run name from the
test output. For HA use `docker stop "$RUN_NAME"` and
`kind delete cluster --name "$RUN_NAME" --kubeconfig "$RUN_KUBECONFIG"`
only for that generated `scaler-ha-*` run. For policy tests run
`make cp-local-down CP_RUN_DIR="$RUN_DIR"` with the matching
`target/cp-local/scaler-policy-*` directory. Never prune shared volumes.

On pull requests and pushes, the control-plane workflow runs checks only.
Candidate publication requires a manual trusted ref and an existing tag.
See the [release procedures](../deploy/README.md) and
[private infrastructure prerequisites](../infra/README.md).

## Native Runtime

On Linux x86_64 with read and write access to `/dev/kvm`, follow the
[Native VMM setup](../../../src/vmm/README.md), prepare the kernel with
`make vmm:boot`, unset `BOXLITE_DEPS_STUB` and run `make cp-kvm`.
The native M2 harness runs `exec_options::test_working_dir`, which creates
and starts a Box, executes `pwd` under `/tmp`, verifies its output and
stops the Box. Inspect `target/vmm-matrix/` for the selected test and
runtime artifacts. This checks the real Runtime separately from simulated
Runner protocol tests.
