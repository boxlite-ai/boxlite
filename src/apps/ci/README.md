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

## Native Runtime

On Linux x86_64 with read and write access to `/dev/kvm`, follow the
[Native VMM setup](../../../src/vmm/README.md), prepare the kernel with
`make vmm:boot`, unset `BOXLITE_DEPS_STUB` and run `make cp-kvm`.
The native M2 harness runs `exec_options::test_working_dir`, which creates
and starts a Box, executes `pwd` under `/tmp`, verifies its output and
stops the Box. Inspect `target/vmm-matrix/` for the selected test and
runtime artifacts. This checks the real Runtime separately from simulated
Runner protocol tests.
