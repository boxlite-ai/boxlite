# blbench

BoxLite link/density daily load-test executor. Applies a well-defined load to
the target environment, records every operation into JSONL ledgers, and a
Python read side aggregates generic-metric reports (success rates / latency
percentiles / time ranges / error classes). **The code produces no business
verdicts** — deeper analysis and degradation detection are done by AI reading
the reports and the daily series. This is a deliberate design decision (see
`design/link-loadtest-framework-design.md` 3.6, "verdict and report contract").

Background and decision record: this directory combines the b2000 load-test
tool (verified at 2000-box scale) + an industry survey (sandbox / microVM
load-test cases) + link-pressure methodology. The full design doc lives at
`design/link-loadtest-framework-design.md` in the local design workspace; the
industry survey at `research/2026-12-26-sandbox-microvm-stress-test-survey.md`.

## Why this builds standalone

This crate carries its own `[workspace]` (the empty workspace section in
Cargo.toml) and the boxlite root workspace member list does not include
`benchmark/` — a double guard: **a normal boxlite build never touches this
directory, and this dependency tree never leaks into the main build.**

## Layout

```text
benchmark/blbench/
  Cargo.toml        # standalone crate (Rust load executor)
  configs/stage-daily.yaml  # stage round config for perf-blbench.yml
  src/
    main.rs         #   CLI: daily / suite / drain / sweep; exit-code contract
    config.rs       #   config parsing + dependency/topology/intro validation (schema blbench-config/4)
    events.rs       #   run-dir ledgers: events / phases / ownership / suites (append + flush per line)
    api.rs          #   BoxLite REST client: bearer, pooled HTTP/2, X-Request-Id, {prefix} discovery
    sched.rs        #   open-model rate executor: pacing + bounded in-flight + backpressure refill
    suite/          #   suite registry + implementations
      create_ramp.rs  #   link-create-ramp (gradient box creation)
      api_gate.rs     #   link-api-gate (read-only API gate with a runtime fuse)
      start_loop.rs   #   link-start-loop (stop → start rounds over a fixed fleet)
      resident_egress.rs / churn.rs / reimage.rs  #   b500 density suites
  report/
    run.py          #   read side: report.json + report.md (stdlib only)
    notify.py       #   slack sink: enabled=false writes the payload file only (v1 default)
```

## Build and test

```bash
cd benchmark/blbench
cargo build            # debug build
cargo test             # unit tests (config validation / pacing / backpressure / API paths)
cargo clippy --all-targets
cargo build --release  # prefer release for real load (tool-side latency pollutes measurements)
```

CI covers this crate too: a change under `benchmark/` selects the Test
workflow's Rust suite (which runs `cargo test` here) and the Lint workflow's
Rust jobs (which format- and clippy-check it through `make fmt:check:rust` /
`make clippy`).

## Suites (cases)

Cases land incrementally: this PR ships the framework plus the implemented
suites below; the rest follow the implementation path in the design doc
(section 7.3).

The **Domain** column splits suites by what part of the system they pressure —
two measurement domains, one engine:

- `link` — the whole request path: client rate → control-plane API → PG/Redis
  → runners. The ceiling is usually the control plane (instance count,
  database connections).
- `density` — one runner host's capacity and stability: resident boxes, churn,
  reimage. These bypass the API layer; the ceiling is host resources (CPU /
  memory / fd / sockets).

The suite-name prefix encodes the domain (`link-*` vs `b500-*`). Keeping the
two apart makes failure attribution clean: mixing both in one suite blurs
which side ran out first.

**Every case is implemented inside blbench** — a native Rust suite appending
the shared JSONL ledger. No case runs as an external tool (a raw k6 run, a
one-off script): unified report production and cross-case analysis depend on
the single data contract, and maintaining per-case output formats costs far
more over time than the one-time migration. External load tools (e.g. k6) may
only ever enter as an output-adapter data source for special scenarios — never
the default path. The density suites' direct Stage-REST transport is a
suite-internal choice; the ledger is always blbench's.

| Suite | Domain | What it measures | Status |
|---|---|---|---|
| `link-create-ramp` | link | Gradient box creation at a fixed open-model arrival rate (10/20/40 per s); exposes dispatch capacity and the ready-latency distribution. | **Implemented (this PR)** |
| `link-start-loop` | link | Stop → start loop over a fixed fleet; graceful shutdown and restart from the existing disk (no dispatch, no image pull). | **Implemented (this PR)** |
| `link-exec-ac` | link | Same command in one-shot vs interactive long-connection form; the only variable is the connection mode. | Planned |
| `link-svc-proxy` | link | Drives the box-service proxy path at a fixed open rate to the control-plane instance ceiling; errors split into connection-pool vs database saturation. | Planned |
| `link-api-gate` | link | Control-plane API daily gate: smoke plus sustained average load on read-only endpoints, native blbench rate scheduling; the runtime fuse acts as the stop-loss. | **Implemented (this PR)** |
| `link-restore-dirty` | link | Cold↔hot round trip of a stateful box (stop vs full-checkpoint cold paths; restore on the same or a different instance); endpoint is the first command after restore. | Planned |
| `link-storage` | link | Fixed fio profiles inside boxes; storage-path latency distribution. | Planned |
| `b500-suite1-resident-egress` | density | Resident fleet at target density, egress probes driven from every box. | **Implemented (this PR)** |
| `b500-suite2-churn` | density | Rolling create+delete replacement with backpressure refill at steady density. | **Implemented (this PR)** |
| `b500-suite3-reimage` | density | Full-fleet reimage in serial plus batched ladders (100/150/250 at the 500-box scale). | **Implemented (this PR)** |
| `b500-soak-cap` | density | Fill hosts to the memory-headroom cap, drain in one shot, reconcile counts per round. | Planned |

The `b500-` prefix marks the density-domain suites whose mechanics come from
the b2000 tool (verified at 2000-box scale on a special-config environment)
and whose daily scale is 500 boxes on the current dev environment. Box counts
always live in config params, never in code.

## Config (YAML, schema blbench-config/4)

```yaml
schema: blbench-config/4

run:
  name: daily-20261230
  platform: { url: "https://api.dev.boxlite.ai", api_key_env: BOXLITE_API_KEY }
  box: { image: "ghcr.io/boxlite-ai/boxlite-agent-node:v0.1.0", cpus: 1, memory_mib: 128, disk_gb: 4 }

suites:
  - name: link-create-ramp
    enabled: true
    depends_on: []
    introduction: "Ramps box creation from 10 to 40 boxes/s (open model) to expose dispatch capacity and the ready-latency distribution."
    params: { arrival_rate: 10, ramp: [10, 20, 40], step_secs: 300,
               concurrency_cap: 100, target_boxes: 200, verify: "count+ready" }

report:
  slack: { enabled: false, webhook_url_env: BLBENCH_SLACK_WEBHOOK_URL }
```

Load-time validation (any failure → exit code 2, the run never starts):
1. every `depends_on` reference must be defined;
2. every enabled suite must have all transitive ancestors enabled (disable S1
   & enable S2 is rejected);
3. the dependency graph must be acyclic (topological check);
4. the enabled subset must have a valid execution order (stable within a
   layer by declaration order);
5. `introduction` must be present and non-empty.

`link-create-ramp` params (unknown keys are rejected):

| Param | Default | Meaning |
|---|---|---|
| `arrival_rate` | required (when ramp is empty) | fixed arrival rate (ops/s, open model) |
| `ramp` | `[]` | gradient rates (e.g. `[10,20,40]`), one phase per rate |
| `step_secs` / `duration_secs` | 300 | per-phase duration (gradient) / single-phase duration (seconds) |
| `concurrency_cap` | 100 | in-flight cap (create→start→ready all count as in flight) |
| `target_boxes` | 200 | box-creation cap for this run (accumulated across phases) |
| `verify` | `count+ready` | v1 supports only this value |
| `clean_start` | `false` | wipe the benchmark org before running (**dedicated benchmark org only**) |
| `ready_timeout_secs` | 120 | per-box readiness polling timeout (records `verify_timeout`) |
| `poll_interval_ms` | 1000 | readiness poll interval |
| `cleanup` | `keep` | `keep` leaves the fleet for later suites; `delete` removes this run's boxes at the end |
| `list_page_size` | 100 | listing page size |

`link-api-gate` params (unknown keys are rejected):

| Param | Default | Meaning |
|---|---|---|
| `smoke_rate` | 5 | smoke-tier arrival rate (ops/s, open model) |
| `smoke_duration_secs` | 60 | smoke-tier duration (seconds) |
| `average_rate` | 20 | average-tier arrival rate (ops/s, open model) |
| `average_duration_secs` | 300 | average-tier duration (seconds) |
| `max_inflight` | 100 | in-flight request cap (both tiers) |
| `fuse_consecutive_failures` | 50 | consecutive failed ops within a tier that trip the runtime fuse; the tier aborts with a loud `fuse` event and the run continues |
| `list_page_size` | 100 | listing page size (a successful listing also refreshes the box ids the `get` ops target) |

Both tiers drive read-only endpoints only: even ops issue `gate_list`
(list boxes), odd ops issue `gate_get` (get box) against a listed id — `get`
ops are skipped while the org has no boxes. One event per request; no
thresholds, no verdicts.

`link-start-loop` params (unknown keys are rejected):

| Param | Default | Meaning |
|---|---|---|
| `fleet_boxes` | 10 | fleet size; the suite builds its own fleet (phase 0) and deletes it at the end |
| `rounds` | 5 | stop → start rounds (one phase row per round) |
| `op_concurrency` | 10 | concurrent stop / start / poll workers per round |
| `ready_timeout_secs` | 120 | per-member poll deadline to `stopped` / `running` (records `verify_timeout`) |
| `poll_interval_ms` | 1000 | poll interval |

Each round is: concurrent stop → poll every member to `stopped` → concurrent
start → poll back to `running` → one reconciliation event counting diffs and
stuck members. Member failures are counts, never aborts; the suite aborts
only on infrastructure-level transport collapse (consecutive transport
failures, the create-ramp discipline).

## Usage

```bash
# full cron round (suites in topological order)
blbench daily --config daily.yaml

# single suite (debug / resume; ancestors must be completed in the run dir,
# otherwise pass --with-deps)
blbench suite --config daily.yaml --name link-create-ramp
blbench suite --config daily.yaml --name link-create-ramp --with-deps

# sweep crash residue from a shared org by blbench name prefix (blb-);
# dry-run unless --apply
blbench sweep --config daily.yaml --apply

# build the report (read side, stdlib only)
python3 report/run.py runs/<timestamp>-<run name>
python3 report/notify.py runs/<timestamp>-<run name>   # slack sink (dry-run by default)
```

Prerequisites: the environment variable named by `api_key_env` holds a
BoxLite API key; cloud deployments need `/v1/me` to return `path_prefix`
(single-tenant `boxlite serve` is also supported, with the prefix absent).
Cleanup / `cleanup: delete` only ever removes boxes recorded in this run's
ownership ledger; `clean_start: true` wipes every box in the org — **use it
only on a dedicated benchmark org**.

## Deployed stage round (perf-blbench.yml)

`.github/workflows/perf-blbench.yml` chains blbench strictly after the
ComputeSDK TTI benchmark: when a TTI run on stage finishes successfully, the
blbench round starts immediately — same fixed 4 vCPU / 8 GiB worker
(`boxlite-4vcpu-8gbmem-30gbdisk`; hosted Ubuntu while `BOXLITE_CI_DISABLE`
pauses BoxLite CI), same stage key (`BOXLITE_STAGE_API_KEY`) and
organization. TTI runs against dev or prod skip the chain, and a failed TTI
run does not chain a round. The round still waits on the `e2e-cloud-stage`
queue (queued, never cancelled), so it never overlaps another stage load.
`workflow_dispatch` runs a round on demand, optionally one suite for
debugging. Contracts:

- **Shared-org safety.** The organization also holds cloud E2E and TTI boxes,
  so the round config never sets `clean_start` (it wipes every box in the
  org). `cleanup: keep` leaves this run's fleet standing so the gate suite
  can read against it, and reconcile counts by the `blb-{run id}-` prefix.
  The workflow sweeps the `blb-` prefix before the round (residue from a run
  killed before its own cleanup — its ledger dies with the worker) and after
  the round (this run's fleet). The sweep refuses any prefix outside `blb-`.
- **Config.** `configs/stage-daily.yaml`: the create ramp (10 → 20 boxes/s,
  target 100, `cleanup: keep`) followed by the read-only `link-api-gate`.
  The round's shape lives in the config file, never in code; edit it to
  change the round.
- **Transport.** The startup line prints `API transport: HTTP/2` — the pooled
  HTTP/2 client pays a burst's handshakes once instead of once per in-flight
  request (the e2e TTI transport lesson, boxlite #4120). If the line shows
  `HTTP/1.1`, the endpoint negotiated no h2 and connections are per-request
  again.
- **Output.** The job summary carries `report.md`, followed by the full
  `report.json` in a collapsible block; the run ledgers upload as an
  artifact, and `drain` against the artifact's run dir removes anything this
  run's ledger still owns.

## Runbook: from zero to a report

Step-by-step for a first run. Prerequisites: a BoxLite API key, and a
**dedicated benchmark organization** (`clean_start: true` deletes every box in
the org — never point this at a shared environment).

**Step 0 — build**

```bash
cd benchmark/blbench && cargo build --release
# binary: target/release/blbench
```

**Step 1 — credentials** (the env var name comes from your config)

```bash
export BOXLITE_API_KEY=...
```

**Step 2 — write a minimal, known-good config** (`daily.yaml`; deliberately
tiny so the first run is cheap and safe):

```yaml
schema: blbench-config/4

run:
  name: first-run
  platform: { url: "https://api.dev.boxlite.ai", api_key_env: BOXLITE_API_KEY }
  box: { image: "ghcr.io/boxlite-ai/boxlite-agent-node:v0.1.0", cpus: 1, memory_mib: 128, disk_gb: 4 }

suites:
  - name: link-create-ramp
    enabled: true
    depends_on: []
    introduction: "Small first run validating the framework end to end."
    params: { arrival_rate: 2, duration_secs: 60, concurrency_cap: 10,
               target_boxes: 10, clean_start: true, cleanup: delete }

report:
  slack: { enabled: false, webhook_url_env: BLBENCH_SLACK_WEBHOOK_URL }
```

**Step 3 — run**

```bash
./target/release/blbench daily --config daily.yaml
```

Expected console, in order: `run dir: ...` → `API prefix: ...` →
`API transport: HTTP/2` → `suite link-create-ramp started` →
`[link-create-ramp] done: issued ...` → `suite link-create-ramp completed` →
`all suites completed (1) ...`, exit code `0`. Everything lands in
`runs/<UTC timestamp>-first-run/`.

**Step 4 — report**

```bash
python3 report/run.py runs/<dir>      # writes report.json + report.md
python3 report/notify.py runs/<dir>   # slack sink (default: writes payload, does not send)
```

`report.md` holds per-phase success rates, latency percentiles (percentiles
below the sample floors are flagged), the reconciliation delta and the event
time window per suite — generic metrics only, no verdicts.

**Step 5 — debug or resume a single suite (optional)**

```bash
blbench suite --config daily.yaml --name link-create-ramp --run-dir runs/<dir>
# re-runs into the existing dir; declared ancestors must be completed there,
# otherwise add --with-deps to run them first
```

**Troubleshooting**: any startup problem (config rule violation, missing API
key, unknown suite) prints the exact reason and exits `2`; a suite that fails
mid-run exits `1` with the error in `suites.jsonl`; Ctrl-C exits `4`. Ledger
lines are flushed per line, so data written before a crash stays intact.

## Run-directory data contract

| File | Content |
|---|---|
| `config.yaml` / `run_config.json` | raw config archive / normalized JSON (keeps the read side YAML-free) |
| `events.jsonl` | one row per operation: ts / run / suite / phase (omitted for suite-level events) / op / box / ok / error_kind / http_status / latency_ms / trace_id |
| `phases.jsonl` | one row per load phase: param snapshot, issued count, window bounds |
| `ownership.jsonl` | ownership ledger (acquire / release); destruction only reads this |
| `suites.jsonl` | one row per suite execution (the ancestor-completion check reads it) |
| `report.json` / `report.md` | read-side output: generic metrics, no business verdict |
| `slack-payload.json` | pending Slack message written by notify (when enabled=false) |

Error-class vocabulary (`error_kind`): `connect` / `timeout` / `transport`
(transport layer), `http_4xx` / `http_5xx` / `rate_limited` (429) /
`conflict` (409) (HTTP layer), `verify_timeout` (readiness poll deadline,
recorded in the event detail). Non-2xx responses are expected measurement
outcomes and land in the ledger normally; v1 does **no blind retries**. A
create returning 408 means hosted creation may have been admitted — the
response body may carry a `boxId`; the tool records that ID in the event
detail and counts it in reconciliation, without retrying.

## Exit codes

| Code | Meaning |
|---|---|
| 0 | all suites completed |
| 1 | interrupted (at least one suite failed) |
| 2 | parameter / config error (validation failure, missing API key) |
| 4 | interrupt signal (Ctrl-C) |

Verdicts never map to exit codes (judgment belongs to AI; design 3.6).

## v1 implemented / not implemented (stated honestly)

Implemented: config validation and topological scheduling, the full
`link-create-ramp` flow (gradient creation → start → readiness polling →
count reconciliation → optional teardown), `link-api-gate` (two-tier
read-only API gate with a runtime fuse), `link-start-loop` (self-contained
fleet stop → start rounds with per-round reconciliation), JSONL ledgers, the
Python generic-metric report, the Slack payload (dry-run by default), Ctrl-C
exit.

Not implemented (present in the design doc, absent here): the full preflight
set (environment snapshot / warmup / sampler — a config preflight section is
parsed but skipped with a notice), the other 5 suites (see the Suites table),
platform-side metric
pulling (`platform_metrics/`), the exec-sampling verify mode, real Slack
delivery (the interface is ready), the AI verdict sink. Scope corresponds to
step 1 of the implementation path (design 7.3).
