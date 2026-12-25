# Compile no services. Distribute the archive digest through protected configuration.
.PHONY: cp-ops-bundle cp-ops-verify
cp-ops-bundle:
	python3 -IB src/apps/ci/ops_bundle.py build
cp-ops-verify:
	python3 -IB src/apps/ci/ops_bundle.py verify

.PHONY: cp-ops-bench
cp-ops-bench: cp-ops-bundle
	PYTHONPATH=src/apps:src/apps/deploy python3 -B src/apps/deploy/tests/ops_bench.py
