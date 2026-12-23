# Runner release operations

Use the environment-locked deployment entry point (`entry.py`, component
`runner`). The release request identifies the candidate by `tag` and
`sha256`, and the previous stable manifest by `options.previous_tag` and
`options.previous_sha256`. Both digests are lowercase SHA-256 values of the
exact release-candidate.json bytes. A rollback of an interrupted deployment
retains both manifest identities and the original release UUID. Only the
action changes. The controller owns pool_control and its revision checks.

## Private deployment runner

* Use Python 3.11+, gcloud with a short-lived deployment identity, gh with
  release read access, and cp-scaler on PATH. Set `CP_SCALER_URL` to the
  internal Autoscaler endpoint and inject `CP_SCALER_TOKEN` for the release role.
* Set `CP_API_URL=https://api.ENV.internal:8443`, `CP_API_TOKEN` and
  `CP_VALKEY_URL=redis://envoy.ENV.internal:6379` using the same environment's
  stack outputs. Use a trusted certificate chain for the private API. Set
  `REDISCLI_AUTH` only if the Envoy listener requires password authentication.
* The deployment identity needs regional and zonal Compute inventory reads,
  zonal OS policy assignment create/get/delete and report reads. The VM's
  OS Config agent needs its normal service permissions and object read
  access to immutable Runner packages. The image must include
  `/opt/boxlite/bin/install-runner-next` from deploy/scripts with root-only
  write access. Only the online installer holds
  `/run/lock/boxlite-runner-next.lock`. ExecStartPre reads metadata, mounts
  the data disk and resizes its filesystem without touching the executable
  or waiting on that lock, so restart can complete while the installer runs.
  The package is a tar.gz containing
  `runner-next`. The helper verifies both checksums, atomically replaces
  `/opt/boxlite/bin/runner-next`, restarts only `runner-next.service` and
  verifies the executable of its actual MainPID, preserving the previous file.
* Persist the restricted release directory across job and leader changes.
  Use a shared filesystem with flock, atomic rename and fsync. Keep the
  original rollout.json with the environment's release records. It records
  the frozen identities, configuration, individual requests, evidence for
  each stop and admission, OS Config revisions and both stable pointers.

## Internal commands

Every command accepts `--env dev|stage|prod|ultra --project PROJECT --region REGION
--release-id UUID`. Run mutating helpers only inside the deployment entry
point's exclusive environment lock.

* `scripts/discover-runners` returns the entire regional roster for the
  selected new pool and lists missing unique labels. The read-only view
  permits pending labels. Frozen rollout rosters require all five labels.
* `scripts/wait-runners-ready` accepts `--minimum N`, repeated
  `--instance VM_ID` and `--timeout SECONDS` (0 to 900). It compares new
  machines against their verified create plan. `scripts/verify-runner-version`
  requires the exact instance IDs of a completed batch, `--state FILE` and
  `--candidate FILE --sha256 HASH`. It checks the accepted policy revision,
  new process, binary digest and serving status. While stopped, the rollout
  uses the same check_version routine with additional process replacement,
  control revision, stopped-admission and OS Config compliance checks.
* `release/rollout.py`, `scripts/pause-autoscaler` and `scripts/resume-autoscaler`
  take `--state FILE --candidate FILE --sha256 HASH --previous FILE
  --previous-sha256 HASH`. Optionally pass `--config FILE` with
  stages.ENV.deploy.runnerRollout or the options object. Defaults are one
  canary for 300 seconds, 10 percent per zone rounded down with a minimum of
  one host and a 30 second minimum observation per later batch. Each batch
  has a 900 second deadline. A missing deploy or runnerRollout
  section uses defaults for that environment. A missing target environment
  fails validation. Recovery uses the release record even if configuration
  has since changed.
* Run rollout.py with `--action deploy` for the complete operation. An
  optional separate pause checks capacity and waits for the same owner to
  reach paused. With `--defer-resume` rollout.py stops after verifying and
  recording the final pointer. resume-autoscaler checks this record and
  current evidence before submitting resume. Only an active pool back in
  its original mode with the expected stable pointer confirms completion.

## Recovery

Resume the same action after a workflow interruption. The same request ID
is looked up if the scaler response was lost. An uncertain OS Config POST
is reconciled by its deterministic assignment ID and policy content. A missing
or mismatched result blocks progress. Check the release record, assignments,
live VM identities and controller operation receipts before any intervention.
An expired renewal leaves the pause in place. Re-enter through the original
release owner. Capacity exhaustion, an unconfirmed stop, a missing snapshot
or an ambiguous outcome fail the job. Keep the environment locked and alert
the on-call operator.

Use `--action abort` before any dispatch. This path verifies the absence of
assignments, releases only this operation's stops and checks the initial
pointer. After dispatch use `--action rollback`. It retires forward policies
before any reverse assignment, checks the original roster and rolls changed
processes back through the same admission, version and canary gates. If the
pointer was already changed, rollback uses set-stable to restore both the
previous tag and the previous digest before resuming.

## API integration for N6 and N7

Private API POST requests under `/internal/runner/release/` carry env, region,
project and release_id. Responses must return the same release_id and
verified=true. The API is responsible for authorizing the deployment identity
and checking stop ownership atomically. Requests with request_id must be
idempotent and bound to the complete body.

| Operation | Required evidence |
| --- | --- |
| inventory | instances keyed by numeric VM ID as text, each with vm_instance_id, plan_id, verified, retiring, binary_digest from its create plan |
| capacity | sufficient for config and the proposed IDs, with the remaining hosts serving |
| stop | request_id, reservations_closed, control_revs keyed by VM ID. Increase control_rev while preserving unrelated stop reasons |
| probe | echoed hosts, reconciled, operations_settled, release_owns_stop, other_stops_cleared and actual accepting state |
| resume | request_id, other_stops_cleared. Compare host identities and revisions, remove only the release's stop, then increment control_rev |
| verify-image | exact artifact and qualified=true after independent verification of the new-machine images |

The local `make cp-release-test` rehearses these peers, the scaler CLI,
Compute inventory and OS Config using an injected clock. Live registration,
new-machine qualification, IAM, private connectivity, actual shim and Box
continuity and production-scale observation are integration checks for N6/N7.
