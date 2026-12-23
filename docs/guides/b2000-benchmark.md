# B2000 benchmark setup

**This page describes the `benchmark/b2000` experiment branch. None of it ships in a release, and
none of it is product behavior: it exists so one stage can measure 2000 concurrent boxes, and the
pieces below disappear with the branch.**

The benchmark drives 2000 boxes against one GCP stage host, and every box probes the host it runs
on while the control plane absorbs the churn of 2000 box lifecycles. Four pieces carry that load:
a probe sink in the runner, the probe contract each box follows, the pinned benchmark host, and a
Cloud Run sizing for the stage's control plane.

## The runner's probe sink

`startBenchmarkSink` in
[`apps/runner/cmd/runner/main.go`](../../apps/runner/cmd/runner/main.go) binds `127.0.0.1:60000`
on the host — unconditionally, with no flag and no configuration — and serves:

- `GET /ping` → `200` with the exact two-byte body `ok`
- any other method on `/ping` → `405`
- any other path → `404`

A bind failure is fatal: the runner logs the error and exits, because every box probe would fail
against a silently skipped sink, and a benchmark that ran to completion on a dead endpoint would
only measure garbage. Its behavior is pinned by
[`apps/runner/cmd/runner/sink_test.go`](../../apps/runner/cmd/runner/sink_test.go).

The response body is two bytes on purpose. Returning `204 No Content` would save nothing — an
empty response and a two-byte response cost the same — and the workload driver rejects the code:
BusyBox `wget` inside a box exits nonzero on a `204`, which would turn a healthy probe into a
failed one. The `200` + `ok` contract keeps the driver's exit code meaningful and gives the driver
a body to verify instead of a status alone.

## The box-side probe contract

Each box probes `http://host.boxlite.internal:60000/ping` over its host alias — gvproxy forwards
that name to the host's loopback, which is why the sink binds there and why it must be up before
anything advertises the runner as ready. The full workload description — what a box does between
probes, and how the benchmark consumes the results — lives in the benchmark tool repository and is
not repeated here.

## The benchmark host

The single runner is pinned to `n4-highmem-96` — 96 vCPU with 768 GiB, so the resident memory
budget for 2000 boxes clears the measured agent-runtime residency (~150–205 MiB per box, which
overflows the 384 GiB of the `n4d-standard` shape) — via `B2000_MACHINE` in
[`apps/infra/mdeploy/stack/providers/gcp/runner-zones.ts`](../../apps/infra/mdeploy/stack/providers/gcp/runner-zones.ts).
GCE ignores `machineType` on an already-created runner, so a recorded runner with a different type
stops the deploy instead of silently benchmarking stale hardware; the old host has to leave the
state first. The type is pinned by
[`apps/infra/mdeploy/test/runner-sizing.test.ts`](../../apps/infra/mdeploy/test/runner-sizing.test.ts)
and
[`apps/infra/mdeploy/test/components.test.ts`](../../apps/infra/mdeploy/test/components.test.ts).

## The stage API sizing

The stage's control plane (`boxlite-app-stage-api`) is sized for benchmark bursts in the deploy
stack rather than by hand in gcloud:

| Setting | Value | Where |
| --- | --- | --- |
| min instances | 5 | [`apps/infra/mdeploy/stack/providers/gcp/api.ts`](../../apps/infra/mdeploy/stack/providers/gcp/api.ts), `benchmarkSizingFor` |
| max instances | 10 | same |
| per-instance concurrency | 320 | same |
| `DB_POOL_MAX` | `25` | [`apps/infra/mdeploy/src/stack-env.ts`](../../apps/infra/mdeploy/src/stack-env.ts) |

Five warm instances keep the first burst of box calls off a cold start; ten cap the cost of an
experiment that runs for hours; 320 concurrent requests per instance clears the fan-in of 2000
boxes where the default pin of 80 would queue them; and `DB_POOL_MAX=25` matches the pool ceiling
that sizing was validated against. The GCP provider is only reached by GCP stages and the sizing
is gated on the stage named `stage`, so no other environment inherits any of it. Targeted tests
pin all four values:
[`apps/infra/mdeploy/test/gcp-pitfalls.test.ts`](../../apps/infra/mdeploy/test/gcp-pitfalls.test.ts)
and
[`apps/infra/mdeploy/test/stack-env.test.ts`](../../apps/infra/mdeploy/test/stack-env.test.ts).
