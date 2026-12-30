# Compile no services. Distribute the archive digest through protected configuration.
.PHONY: cp-ops-bundle cp-ops-verify
cp-ops-bundle:
	python3 -IB src/apps/ci/ops_bundle.py build
cp-ops-verify:
	python3 -IB src/apps/ci/ops_bundle.py verify

.PHONY: cp-management-bundle cp-management-bundle-test
cp-management-bundle:
ifeq ($(filter management,$(CP_REUSED)),)
	$(MAKE) cp-build CRATE=cp-autoscaler CP_BUILD_ARGS='--release --bin cp-scaler'
endif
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

.PHONY: cp-manual-services cp-manual-runtime cp-manual-fetch
cp-manual-services cp-manual-runtime cp-manual-fetch:
	python3 -IB src/apps/ci/manual_inputs.py $(patsubst cp-manual-%,%,$@)

.PHONY: cp-manual-reuse-services cp-manual-reuse-runtime cp-manual-reuse-management
cp-manual-reuse-services cp-manual-reuse-runtime cp-manual-reuse-management:
	python3 -IB src/apps/ci/ci_reuse.py reuse $(patsubst cp-manual-reuse-%,%,$@)

.PHONY: cp-manual-verify-services cp-manual-verify-runtime
cp-manual-verify-services cp-manual-verify-runtime:
	python3 -IB src/apps/ci/ci_reuse.py verify $(patsubst cp-manual-verify-%,%,$@)

.PHONY: cp-native-disk-test cp-native-linux-test cp-native-runtime
cp-native-disk-test:
	PYTHONPATH=src/apps/deploy python3 -B src/apps/ci/native_release.py disk

cp-native-linux-test: cp-native-disk-test
ifeq ($(filter api,$(CP_REUSED)),)
	$(MAKE) cp-build CRATE=cp-api CP_BUILD_ARGS='--release --bin cp-api'
endif
ifeq ($(filter runner,$(CP_REUSED)),)
	$(MAKE) cp-build CRATE=cp-runner CP_BUILD_ARGS='--release --bin cp-runner'
endif
ifeq ($(filter autoscaler,$(CP_REUSED)),)
	$(MAKE) cp-build CRATE=cp-autoscaler CP_BUILD_ARGS='--release --bin autoscaler-next'
endif
	PYTHONPATH=src/apps/deploy python3 -B src/apps/ci/native_release.py services

cp-native-runtime:
	@test ! -e target/cp-native-runtime
	@mkdir -p target/release
	$(MAKE) guest
	$(MAKE) shim
	$(MAKE) vmm:boot:host
	PYTHONPATH=src/apps/deploy python3 -B src/apps/ci/native_release.py runtime

# Pin the approved management manifest independently of its CI download.
.PHONY: cpctrl-install cpctrl-update
cpctrl-install cpctrl-update:
	python3 -IB src/apps/ci/install_operator.py

.PHONY: cp-operator-test
cp-operator-test: export CP_ULTRA_PROJECT := example-ultra
cp-operator-test:
	PYTHONPATH=src/apps:src/apps/deploy:src/apps/deploy/tests python3 -B -m unittest -v test_install_operator test_sdk
	PYTHONPATH=src/apps:src/apps/deploy python3 -B -m unittest discover -v -s src/apps/deploy/tests -p 'test_operator*.py'

.PHONY: cp-ck-test cp-ck-prepare
cp-ck-test:
	PYTHONPATH=src/apps:src/apps/deploy:src/apps/local python3 -B src/apps/deploy/tests/live_ck.py

cp-ck-prepare:
	@PYTHONPATH=src/apps:src/apps/deploy python3 -B src/apps/deploy/management/prepare_ck.py $(CP_CK_ARGS)

.PHONY: cp-operator-bundle
cp-operator-bundle:
	python3 -IB src/apps/ci/operator_package.py
