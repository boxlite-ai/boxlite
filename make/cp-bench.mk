.PHONY: cp-bench cp-bench-build
cp-bench-build:
	cargo build $(CP_MANIFEST) --release -p cp-bench
cp-bench: cp-bench-build
	python3 -B src/apps/bench/run.py

# Explicit examples only. Neither build nor unit tests contact external services.
.PHONY: cp-load-build cp-load-test cp-load
cp-load-build:
	cargo build $(CP_MANIFEST) --release -p cp-autoscaler --example demand_load
	cargo build $(CP_MANIFEST) --release -p cp-bench --examples
cp-load-test:
	cargo test $(CP_MANIFEST) -p cp-autoscaler --example demand_load
	cargo test $(CP_MANIFEST) -p cp-bench --examples
cp-load:
	$(if $(CP_LOAD),,$(error Set CP_LOAD to an example name from src/apps/bench/README.md))
	cargo run $(CP_MANIFEST) --release -p cp-bench --example $(CP_LOAD) -- $(CP_LOAD_ARGS)

.PHONY: cp-demand-load
cp-demand-load:
	cargo run $(CP_MANIFEST) --release -p cp-autoscaler --example demand_load

# Build beforehand so compilation cannot delay a synchronized start.
.PHONY: cp-runner-load
cp-runner-load:
	python3 -B src/apps/bench/runner_load.py --binary $(or $(CARGO_TARGET_DIR),src/apps/target)/release/examples/runner_load $(CP_RUNNER_ARGS)
