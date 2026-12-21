# Each library must compile without feature unification from another member.
.PHONY: cp-deps cp-compat cp-kvm
cp-deps:
	python3 -B apps/control-plane/ci/test_boundaries.py
	python3 -B apps/control-plane/ci/dependencies.py

cp-compat:
	python3 -B apps/control-plane/ci/wire.py
	python3 -B apps/control-plane/ci/test_wire.py
	python3 -B apps/control-plane/ci/fixtures.py

# Native Runtime qualification is separate from the simulated Runner integration.
cp-kvm: _ensure-kvm _ensure-vmm-kernel
	@test -z "$$BOXLITE_DEPS_STUB" || { echo "Unset BOXLITE_DEPS_STUB for native qualification" >&2; exit 1; }
	$(MAKE) test:integration:vmm:m2 ENGINE=native M2_TEST_SUITES=exec_options NEXTEST_FILTER_EXPR='binary(=exec_options) & test(=test_working_dir)'
