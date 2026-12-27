# Compile no services. Distribute the archive digest through protected configuration.
.PHONY: cp-ops-bundle cp-ops-verify
cp-ops-bundle:
	python3 -IB src/apps/ci/ops_bundle.py build
cp-ops-verify:
	python3 -IB src/apps/ci/ops_bundle.py verify

.PHONY: cp-management-bundle cp-management-bundle-test
cp-management-bundle:
	$(MAKE) cp-build CRATE=cp-autoscaler CP_BUILD_ARGS='--release --bin cp-scaler'
	python3 -IB src/apps/ci/management.py
cp-management-bundle-test:
	PYTHONPATH=src/apps:src/apps/deploy python3 -B -m unittest discover -v -s src/apps/deploy/tests -p 'test_g1*.py'

.PHONY: cp-ops-bench
cp-ops-bench: cp-ops-bundle
	PYTHONPATH=src/apps:src/apps/deploy python3 -B src/apps/deploy/tests/ops_bench.py

.PHONY: cp-privacy cp-privacy-install cp-privacy-artifact cp-ops-install-local
cp-privacy:
	python3 -IB src/apps/ci/privacy.py $(if $(CP_BASE_SHA),ci,staged)
cp-privacy-install:
	python3 -IB src/apps/ci/privacy.py install
cp-privacy-artifact:
	python3 -IB src/apps/ci/privacy.py artifact target/cp-ops/cpctrl.tar.gz
cp-ops-install-local: cp-ops-verify
	python3 -IB src/apps/ci/install_local.py
