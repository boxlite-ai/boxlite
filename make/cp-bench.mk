.PHONY: cp-bench
cp-bench:
	cargo build --release -p cp-bench
	python3 -B apps/control-plane/bench/run.py

# Explicit examples only. Neither build nor unit tests contact external services.
.PHONY: cp-load-build cp-load-test cp-load
cp-load-build:
	cargo build --locked --release -p cp-autoscaler --example demand_load
	cargo build --locked --release -p cp-bench --examples
cp-load-test:
	cargo test --locked -p cp-autoscaler --example demand_load
	cargo test --locked -p cp-bench --examples
cp-load:
	$(if $(CP_LOAD),,$(error Set CP_LOAD to an example name from apps/control-plane/bench/README.md))
	cargo run --locked --release -p cp-bench --example $(CP_LOAD) -- $(CP_LOAD_ARGS)

.PHONY: cp-demand-load
cp-demand-load:
	cargo run --locked --release -p cp-autoscaler --example demand_load

# Build beforehand so compilation cannot delay a synchronized start.
.PHONY: cp-runner-load
cp-runner-load:
	python3 -B apps/control-plane/bench/runner_load.py --binary target/release/examples/runner_load $(CP_RUNNER_ARGS)
