# Each library must compile without feature unification from another member.
.PHONY: cp-deps cp-compat cp-kvm cp-runner-kvm cp-api-runner-kvm cp-runner-nested-kvm
cp-deps:
	python3 -B src/apps/ci/test_boundaries.py
	python3 -B src/apps/ci/dependencies.py

cp-compat:
	python3 -B src/apps/ci/wire.py
	python3 -B src/apps/ci/test_wire.py
	python3 -B src/apps/ci/fixtures.py

# Native Runtime qualification is separate from the simulated Runner integration.
cp-kvm: _ensure-kvm _ensure-vmm-kernel
	@test -z "$$BOXLITE_DEPS_STUB" || { echo "Unset BOXLITE_DEPS_STUB for native qualification" >&2; exit 1; }
	$(MAKE) test:integration:vmm:m2 ENGINE=native M2_TEST_SUITES=exec_options NEXTEST_FILTER_EXPR='binary(=exec_options) & test(=test_working_dir)'

cp-runner-kvm: _ensure-kvm _ensure-vmm-kernel
	python3 -IB src/apps/ci/runner_kvm.py

.PHONY: cp-snapshot-kvm
cp-snapshot-kvm: _ensure-kvm _ensure-vmm-kernel
	python3 -IB src/apps/ci/runner_kvm.py --snapshot

cp-api-runner-kvm: _ensure-kvm _ensure-vmm-kernel
	$(if $(CP_DATABASE_URL),,python3 -B src/apps/local/with_endpoints.py )python3 -IB src/apps/ci/runner_kvm.py --api

cp-runner-nested-kvm: _vmm-nested-bundle
	NESTED_BUNDLE="$(CURDIR)/target/vmm/nested/image" python3 -IB src/apps/ci/runner_kvm.py --nested
