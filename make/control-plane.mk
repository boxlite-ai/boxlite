CP_MANIFEST := --manifest-path src/apps/Cargo.toml --locked
CP_PACKAGES := $(if $(CRATE),-p $(CRATE),--workspace)

.PHONY: cp-test cp-fmt cp-lint cp-build cp-run
cp-test cp-release-test cp-ops-bench: export CP_ULTRA_PROJECT := example-ultra
cp-test:
	cargo test $(CP_MANIFEST) $(CP_PACKAGES) $(CP_TEST_ARGS)
cp-build:
	cargo build $(CP_MANIFEST) $(CP_PACKAGES) $(CP_BUILD_ARGS)
cp-run:
	cargo run $(CP_MANIFEST) -p $(CRATE) $(CP_RUN_ARGS)
cp-fmt:
	cargo fmt --manifest-path src/apps/Cargo.toml $(if $(CRATE),-p $(CRATE),--all) $(CP_FMT_ARGS)
cp-lint:
	cargo clippy $(CP_MANIFEST) $(CP_PACKAGES) --all-targets -- -D warnings
include make/cp-local.mk

.PHONY: cp-telemetry cp-runner cp-api cp-autoscaler
cp-telemetry:
	cargo run $(CP_MANIFEST) -p cp-common --example telemetry
	cargo run $(CP_MANIFEST) -p cp-integration-tests --example trace
cp-runner:
	cargo run $(CP_MANIFEST) -p cp-runner --example runner
cp-api:
	$(if $(CP_DATABASE_URL),,python3 -B src/apps/local/with_endpoints.py )cargo test $(CP_MANIFEST) -p cp-api -p cp-integration-tests -- --ignored --nocapture
cp-autoscaler:
	cargo run $(CP_MANIFEST) -p cp-autoscaler --example handoff_local

.PHONY: cp-native-deploy-test
cp-native-deploy-test:
	$(MAKE) cp-build CRATE=cp-runner CP_BUILD_ARGS="--bin cp-runner"
	CP_NATIVE_TEST_RUNNER="$(abspath $(or $(CARGO_TARGET_DIR),src/apps/target))/debug/cp-runner" \
	  $(MAKE) cp-test CRATE=cp-autoscaler CP_TEST_ARGS="--lib gcp::tests::native -- --nocapture"
include make/cp-bench.mk
include make/cp-ci.mk
include make/cp-peers.mk

.PHONY: cp-scaler-ha-test cp-scaler-policy-test cp-release-test cp-ultra-test cp-ultra-artifacts
cp-ultra-test: cp-release-test cp-scaler-policy-test
	$(MAKE) cp-test CRATE=cp-integration-tests CP_TEST_ARGS="--test mocks"
	$(MAKE) cp-ultra-artifacts

cp-ultra-artifacts:
	PYTHONPATH=src/apps/deploy python3 -B src/apps/ci/ultra_artifacts.py

cp-scaler-ha-test:
	$(MAKE) cp-test CRATE=cp-autoscaler CP_TEST_ARGS=--lib
	python3 -B src/apps/autoscaler/tests/ha.py

CP_SOLVER_BIN := $(dir $(wildcard $(CURDIR)/target/cp-tools/ortools/bin/python3))
cp-scaler-policy-test:
	PATH="$(if $(CP_SOLVER_BIN),$(CP_SOLVER_BIN):)$$PATH" $(MAKE) cp-test CRATE=cp-autoscaler
	PATH="$(if $(CP_SOLVER_BIN),$(CP_SOLVER_BIN):)$$PATH" python3 -B src/apps/ci/scaler_policy.py

.PHONY: cp-pool-readiness
cp-pool-readiness:
	@PYTHONPATH=src/apps:src/apps/deploy python3 -B -m jobs.readiness

cp-release-test:
	PYTHONPATH=src/apps:src/apps/deploy python3 -B -m unittest discover -v -s src/apps/infra/tests
	PYTHONPATH=src/apps:src/apps/deploy python3 -B -m unittest discover -v -s src/apps/deploy/tests

include make/cp-ops.mk
