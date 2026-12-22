# CI-3 rolling upgrades

Run `make cp-peers` from the repository root with a local copy of commit
`5b03523f4734f711161711b2ef59b7e14b02d9c6`. A missing baseline fails the
check. Git never switches branches or fetches a checkout. To also force
Cargo offline after caching dependencies, use `CARGO_NET_OFFLINE=true make cp-peers`.

The check builds the same harness in the pinned and working-tree versions
of `cp-runner`. The baseline uses the root workspace and `apps/control-plane/runner`.
The current peer uses `src/apps/Cargo.toml` and `src/apps/runner`. Each uses
its own Cargo.lock, cp-contracts, cp-rpc and cp-common sources. The temporary
workspaces include local edits. Cargo caches for the two versions stay
separate under `target/cp-peers/`. Each run removes its source copies,
executable copies and SQLite journals.

Each version starts a Runner on an ephemeral loopback port and launches
the other client in a separate process. Both clients verify ACK followed
by STARTED or FAILED, query terminal bytes, then resubmit the same attempts
and compare both replies byte for byte. The Runner checks that only two
acceptances and one release changed capacity. The new client also requires
an explicit RPC failure from the old Runner for ListInventory before it
queries results. A timeout or broken connection fails the test.
