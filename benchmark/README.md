# benchmark

BoxLite load-testing and benchmark tooling. **Every sub-project here builds
standalone**: each one carries its own `Cargo.toml` / dependency tree and is not
part of the boxlite main build — a normal boxlite build (root `make`) never
touches this directory, and builds here are never affected by the main build.

| Sub-project | What it is | Language |
|---|---|---|
| [`blbench/`](./blbench/) | link/density daily load-test framework (design doc `design/link-loadtest-framework-design.md`): open-model fixed-arrival-rate pressure with bounded concurrency, per-operation JSONL ledger, stdlib-only Python read side that aggregates generic-metric reports | Rust executor + Python read side |
| `b2000/` (external repo `boxlite-tests/roblox-b2000`) | density load-test tool verified at 2000-box scale; the reference implementation blbench absorbed mechanics from (not in this repository — placeholder note only) | Python |

Background: blbench covers "daily-schedulable load regression" — interface
success rates and performance stability under load. Functional correctness
belongs to e2e tests, not here. Design, concept model (run / suite / phase /
event) and the verdict contract live in
`design/link-loadtest-framework-design.md`.
