CP_MEMBERS := cp-audit cp-contracts cp-common cp-database cp-valkey cp-storage cp-http cp-pubsub cp-rpc cp-runner cp-api cp-bench cp-autoscaler
CP_PACKAGES := $(if $(CRATE),-p $(CRATE),-p 'cp-*')
.PHONY: cp-test cp-fmt cp-lint cp-build cp-run
cp-test:
	cargo test $(CP_PACKAGES) $(CP_TEST_ARGS)
cp-build:
	cargo build $(CP_PACKAGES)
cp-run:
	cargo run -p $(CRATE) $(CP_RUN_ARGS)
cp-fmt:
	cargo fmt $(foreach p,$(or $(CRATE),$(CP_MEMBERS)),-p $(p)) $(CP_FMT_ARGS)
cp-lint:
	cargo clippy $(CP_PACKAGES) --all-targets -- -D warnings
include make/cp-local.mk

.PHONY: cp-telemetry cp-runner cp-api cp-autoscaler
cp-telemetry:
	cargo run -p cp-common --example telemetry
	cargo run -p cp-api --example trace
cp-runner:
	cargo run -p cp-runner --example runner
cp-api:
	$(if $(CP_DATABASE_URL),,python3 -B apps/control-plane/local/with_endpoints.py )cargo test -p cp-api -- --ignored --nocapture
cp-autoscaler:
	cargo run -p cp-autoscaler
include make/cp-bench.mk
include make/cp-ci.mk
include make/cp-peers.mk
