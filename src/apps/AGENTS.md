# BoxLite Cloud

Run Make targets from the repository root. This independent Cargo workspace
uses src/apps/Cargo.lock. Keep dependency changes local to this workspace.

- Keep shared protocol types in crates/contracts and connection handling in
  crates/rpc or the individual client crates. Keep service policy, SQL and Lua
  in the owning service. Shared AlloyDB migrations live in migrations/.
- The Runner uses local SQLite. Keep SQLx and cp-database out of its dependency
  graph. Only the Runner may link the Runtime in production.
- Create service directories when their first implementation lands. Keep
  module filenames in snake_case and export the public API through lib.rs.
- Keep component tests with their package. Put tests spanning service crates
  in the cp-integration-tests package under tests/.
- Use make cp-fmt CP_FMT_ARGS=--check, make cp-lint and make cp-test. Run
  make cp-deps for dependency changes and make cp-compat cp-peers for protocol
  changes. Use make cp-local-check for isolated integration coverage.

See README.md and ci/README.md for examples and prerequisites.
