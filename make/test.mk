# Disable reporting for test tools and all their children, including nested make.
export BOXLITE_TELEMETRY
test coverage codecov: override BOXLITE_TELEMETRY := off
test\:% coverage\:%: override BOXLITE_TELEMETRY := off

# The boxlite --lib harness compiles out real producers. Its explicit test
# writers use temporary directories and exercise the environment controls.
RUST_UNIT_ENV = env -u BOXLITE_TELEMETRY -u BOXLITE_TELEMETRY_URL -u BOXLITE_TELEMETRY_INTERVAL -u DO_NOT_TRACK

PHONY_TARGETS += test test\:unit\:cli test\:unit\:vmm test\:unit\:guest test\:guest-perms test\:guest-artifacts test\:perf\:import-export _ensure-infra-deps test\:apps\:infra test\:apps\:infra-config test\:skill\:boxlite-diagrams
PHONY_TARGETS += test\:integration\:vmm\:kvm test\:integration\:vmm\:elf test\:integration\:vmm\:linux _ensure-kvm _ensure-vmm-kernel test\:vmm\:boot
PHONY_TARGETS += test\:integration\:vmm\:hvf _ensure-hvf
PHONY_TARGETS += test\:apps\:runner
PHONY_TARGETS += test\:auto-resize test\:auto-resize\:guest test\:auto-resize\:runner
PHONY_TARGETS += test\:unit\:openapi\:server
PHONY_TARGETS += test\:apps\:infra-local
PHONY_TARGETS += test\:apps\:mbuild
PHONY_TARGETS += test\:apps\:proxy test\:apps\:dashboard
PHONY_TARGETS += test\:apps\:mdeploy test\:e2e\:drivers
PHONY_TARGETS += test\:apps\:ci-listener
PHONY_TARGETS += test\:apps\:feature-usage
PHONY_TARGETS += _local-registry
PHONY_TARGETS += _guest-boot-probe
PHONY_TARGETS += test\:apps\:infra\:mdeploy test\:apps\:infra\:mstage
PHONY_TARGETS += test\:integration\:c\:agents
PHONY_TARGETS += test\:integration\:agent-sdk-parity
PHONY_TARGETS += test\:integration\:lifecycle-race
PHONY_TARGETS += test\:integration\:bwrap

# Mirrors GitHub Actions strategy.fail-fast. Default false: aggregator
# targets run every sub-suite even if an earlier one fails, then exit
# non-zero with a summary of which suites failed. Set FAIL_FAST=true to
# abort at the first failing suite (original behavior).
FAIL_FAST ?= false
export FAIL_FAST

# Scope a run by test name: make <target> FILTER=<pattern>. Empty = full
# suite. Works for every test target. FILTER is mapped to each runner's
# native name selector, so match semantics are per-runner (nextest/ctest/
# go: regex, pytest -k / vitest -t: expression/substring).
export FILTER
PHONY_TARGETS += test\:fractional-cpus\:acceptance

# Advanced nextest-only filter expression. Use this for CI-specific exclusions
# that cannot be expressed as a simple positive FILTER pattern.
export NEXTEST_FILTER_EXPR

# Shared by unit-test and coverage targets; CI uses nextest's bounded CI profile.
# Scoped to the guest invocation; Cargo passes listing and test argv to this runner.
GUEST_RUNNER_CONFIG = --config "target.'cfg(target_os = \"linux\")'.runner = [\"$(PROJECT_ROOT)/src/guest/src/service/ssh/tests/runner.sh\"]"
NEXTEST_PROFILE_FLAG = $(if $(NEXTEST_PROFILE),--profile $(NEXTEST_PROFILE),)
NEXTEST_FILTER   = $(if $(NEXTEST_FILTER_EXPR),-E '$(NEXTEST_FILTER_EXPR)',$(if $(FILTER),-E 'test(~$(FILTER))',))
NEXTEST_CLI_FILTER = $(if $(NEXTEST_FILTER_EXPR),-E '$(NEXTEST_FILTER_EXPR)',$(if $(FILTER),-E 'test(~$(FILTER))',-E 'not binary(stress_disk)'))
CARGOTEST_FILTER = $(if $(FILTER),$(FILTER),)
# The `--features rest` pass (RUST_UNIT_REST_ARGS) is the only one that compiles
# the `rest` module at all — `rest` is not a default feature and nothing else
# in the test build enables it — so every rest-gated test lives or dies by this
# filter. It covers the whole module: scoped to one test module it silently
# skipped the other six.
REST_CARGOTEST_FILTER = $(if $(FILTER),$(FILTER),rest::)
PYTEST_FILTER    = $(if $(FILTER),-k '$(FILTER)',)
VITEST_FILTER    = $(if $(FILTER),-t '$(FILTER)',)
CTEST_FILTER     = $(if $(FILTER),-R '$(FILTER)',)
GOTEST_FILTER    = $(if $(FILTER),-run '$(FILTER)',)
# RACE=1 runs the Go suites under the race detector; the detector's slowdown
# pushes the full SDK suite past half an hour, so race runs get an hour.
GOTEST_RACE      = $(if $(RACE),-race -timeout 60m,)

# The Rust unit-test crate set, shared by test:unit:rust and the coverage
# targets so coverage measures exactly what the unit suite runs. Test builds
# still get boxlite's default features back through the boxlite-test-utils
# dev-dependency, so they need the vendored submodules or BOXLITE_DEPS_STUB=1.
RUST_UNIT_CORE_ARGS   = -p boxlite --no-default-features --features native --lib
RUST_UNIT_SHARED_ARGS = -p boxlite-shared --lib
RUST_UNIT_REST_ARGS   = -p boxlite --no-default-features --features rest --lib
RUST_UNIT_VMM_ARGS    = -p boxlite-hypervisor -p boxlite-vmm --lib

CLI_INTEGRATION_TESTS = $(basename $(notdir $(filter-out src/cli/tests/stress_disk.rs,$(wildcard src/cli/tests/*.rs))))

# $(call run_suites,<space-separated make targets>)
# Runs each target via a recursive $(MAKE). With FAIL_FAST=false the loop
# continues past failures and exits non-zero at the end listing the
# failed targets; with FAIL_FAST=true it breaks on the first failure.
define run_suites
	@rc=0; failed=""; \
	for t in $(1); do \
		echo ""; \
		if ! $(MAKE) $$t; then \
			rc=1; failed="$$failed $$t"; \
			if [ "$(FAIL_FAST)" = "true" ]; then break; fi; \
		fi; \
	done; \
	echo ""; \
	if [ $$rc -ne 0 ]; then \
		echo "❌ Failed suites:$$failed"; \
		exit 1; \
	fi
endef

# Heavy shared setup (runtime build + Rust image cache) is built ONCE by the
# integration aggregators before they fan out; SETUP_DONE=1 tells the per-suite
# recursive sub-makes (and the dev:* prereqs) to skip rebuilding it. Running a
# leaf directly (SETUP_DONE unset) still builds its own prerequisites.
export SETUP_DONE

# $(call run_integration_suites,<space-separated make targets>)
# Like run_suites, but builds the shared runtime once up front (unless a parent
# already did, signalled by SETUP_DONE) and runs every suite with SETUP_DONE=1
# so no sub-make re-derives the phony runtime:debug / warm-cache prereqs.
define run_integration_suites
	@if [ -z "$(SETUP_DONE)" ]; then \
		echo "🔧 Preparing shared test runtime (once)..."; \
		$(MAKE) runtime:debug || exit 1; \
		if echo "$(1)" | grep -qE 'test:integration:(rust|core)'; then \
			$(MAKE) test:warm-cache:rust SETUP_DONE=1 || exit 1; \
		fi; \
	fi
	@rc=0; failed=""; \
	for t in $(1); do \
		echo ""; \
		if ! $(MAKE) $$t SETUP_DONE=1; then \
			rc=1; failed="$$failed $$t"; \
			if [ "$(FAIL_FAST)" = "true" ]; then break; fi; \
		fi; \
	done; \
	echo ""; \
	if [ $$rc -ne 0 ]; then \
		echo "❌ Failed suites:$$failed"; \
		exit 1; \
	fi
endef

# Default test target runs only changed components.
test:
	@$(MAKE) test:changed

test\:setup\:submodules:
	@bash $(SCRIPT_DIR)/test/test-setup-submodules.sh

test\:integration\:bwrap:
	@bash "$(SCRIPT_DIR)/test/test-bwrap.sh"

# Pinned BoxLite diagram skill validator. This suite is deterministic: it uses
# local stand-ins for gh and Mermaid CLI while exercising the real parser,
# source, diff, and cross-view validation code from agent-tooling.
test\:skill\:boxlite-diagrams:
	@echo "🧪 Running BoxLite diagrams skill validator tests..."
	@./.agent-tooling/install.sh >/dev/null
	@hooks_path="$$(git config --get core.hooksPath)"; \
	tooling_root="$$(cd "$$hooks_path/.." && pwd)"; \
	python3 -m unittest discover -s "$$tooling_root/.agents/skills/boxlite-diagrams/tests" -v

# Smart test: only test components with changes, fall back to full matrix.
# An apps change also needs the infra tests, which are the `ci` suite. Selecting that
# suite by name lets `sort` drop the repeat when workflow files changed too.
test\:changed:
ifeq ($(CHANGED_COMPONENTS),)
	@echo "📋 No changed components detected — skipping tests."
	@echo "   (Use 'make test:all' to run the full test matrix)"
else
	@echo "📋 Changed components: $(CHANGED_COMPONENTS)"
	$(call run_suites,$(addprefix test:changed:,$(sort $(CHANGED_COMPONENTS) $(if $(filter apps,$(CHANGED_COMPONENTS)),ci))))
	@echo ""
	@echo "✅ All changed-component tests passed"
endif

# Per-component test dispatch targets (map component tag → existing test targets).
#
# rust runs the reference-server suite first: its error table is keyed on the
# Display text of `BoxliteError` (src/shared/src/errors.rs, this component), so
# a new variant leaves the reference server answering the caller's mistake as a
# server fault. It costs milliseconds and fails before the long suites start.
test\:changed\:rust:
	@$(MAKE) test:unit:openapi
	@$(MAKE) test:unit:rust
	@$(MAKE) test:integration:rust

test\:changed\:cli:
	@$(MAKE) test:integration:cli

test\:changed\:ffi:
	@$(MAKE) test:unit:ffi

test\:changed\:python:
	@$(MAKE) test:all:python

test\:changed\:node:
	@$(MAKE) test:all:node

test\:changed\:c:
	@$(MAKE) test:unit:c
	@$(MAKE) test:integration:c

test\:changed\:go:
	@$(MAKE) test:unit:go

test\:changed\:blood:
	@$(MAKE) test:unit:blood

# The infra tests are left to `test:changed:ci`, so they still run when the Go build here fails.
test\:changed\:apps:
	@$(MAKE) test:apps:projects

# The Box API contract and the reference server that implements it.
test\:changed\:openapi:
	@$(MAKE) test:unit:openapi

# Workflow and composite-action changes, plus every apps change. Runs only the infra suite:
# that suite is what asserts across .github (caller/callee permissions, Environment allowlists,
# the deploy step list, and the composite actions' own shell).
test\:changed\:ci:
	@$(MAKE) test:apps:infra

# Integration-only for changed components (used by E2E CI on PRs).
test\:integration\:changed:
ifeq ($(CHANGED_COMPONENTS),)
	@echo "📋 No changed components detected — skipping integration tests."
else
	@echo "📋 Running integration tests for changed components: $(CHANGED_COMPONENTS)"
	$(call run_integration_suites,$(strip \
		$(if $(filter rust,$(CHANGED_COMPONENTS)),test:integration:rust) \
		$(if $(filter cli,$(CHANGED_COMPONENTS)),test:integration:cli) \
		$(if $(filter python,$(CHANGED_COMPONENTS)),test:integration:python) \
		$(if $(filter node,$(CHANGED_COMPONENTS)),test:integration:node) \
		$(if $(filter blood,$(CHANGED_COMPONENTS)),test:integration:blood) \
		$(if $(filter c,$(CHANGED_COMPONENTS)),test:integration:c)))
	@echo ""
	@echo "✅ Changed-component integration tests passed"
endif

# Full matrix: all unit suites + all integration suites.
test\:all:
	@echo "📋 Running full test matrix (unit → integration)"
	$(call run_suites,test:unit test:integration test:apps)
	@echo ""
	@echo "✅ All tests passed (full matrix)"

# Unit matrix.
test\:unit:
	@echo "── Unit tests (core, sdk) ──"
	$(call run_suites,test:unit:core test:unit:sdk)
	@echo ""
	@echo "✅ Unit test matrix passed"

# Integration matrix.
test\:integration:
	@echo "── Integration tests (core, sdk) ──"
	$(call run_integration_suites,test:integration:core test:integration:sdk)
	@echo ""
	@echo "✅ Integration test matrix passed"

# Stress suites: intentionally excluded from the default integration matrix.
test\:stress:
	@echo "── Stress tests ──"
	$(call run_integration_suites,test:stress:disk)
	@echo ""
	@echo "✅ Stress test matrix passed"

# Core unit suites: Rust unit + FFI unit + gvproxy bridge unit.
test\:unit\:core:
	@echo "── Core unit suites (rust, openapi, ffi, gvproxy) ──"
	$(call run_suites,test:unit:rust test:unit:openapi test:unit:ffi test:unit:gvproxy)

# Core integration suites: Rust integration + CLI integration.
test\:integration\:core:
	@echo "── Core integration suites (rust, cli) ──"
	$(call run_integration_suites,test:integration:rust test:integration:cli)

# SDK unit suites: Python unit + Node unit + C unit + Go unit.
test\:unit\:sdk:
	@echo "── SDK unit suites (python, node, c, go) ──"
	$(call run_suites,test:unit:python test:unit:node test:unit:c test:unit:go)

# SDK integration suites run on the VM-capable E2E runner, including Go archives.
test\:integration\:sdk:
	@echo "── SDK integration suites (python, node, c, go) ──"
	$(call run_integration_suites,test:integration:python test:integration:node test:integration:c test:integration:go)

# Rust unit tests (parallel via nextest, fallback to serial cargo test).
#
# Status accumulation: every crate set always runs (so a `-p boxlite-shared`
# regression isn't masked by a `-p boxlite` failure aborting first), but
# the recipe exits non-zero if ANY of them failed. POSIX shell otherwise
# evaluates `cmd_a; cmd_b` as the rc of cmd_b, silently swallowing cmd_a.
test\:unit\:rust:
	@echo "🧪 Running Rust unit tests..."
	@rc=0; \
	if command -v cargo-nextest >/dev/null 2>&1; then \
		$(RUST_UNIT_ENV) cargo nextest run --no-tests=warn $(NEXTEST_PROFILE_FLAG) $(RUST_UNIT_CORE_ARGS) $(NEXTEST_FILTER) || rc=$$?; \
		cargo nextest run --no-tests=warn $(NEXTEST_PROFILE_FLAG) $(RUST_UNIT_SHARED_ARGS) $(NEXTEST_FILTER) || rc=$$?; \
		cargo nextest run --no-tests=warn $(NEXTEST_PROFILE_FLAG) $(RUST_UNIT_VMM_ARGS) $(NEXTEST_FILTER) || rc=$$?; \
	else \
		$(RUST_UNIT_ENV) cargo test $(RUST_UNIT_CORE_ARGS) -- --test-threads=1 $(CARGOTEST_FILTER) || rc=$$?; \
		cargo test $(RUST_UNIT_SHARED_ARGS) -- --test-threads=1 $(CARGOTEST_FILTER) || rc=$$?; \
		cargo test $(RUST_UNIT_VMM_ARGS) -- --test-threads=1 $(CARGOTEST_FILTER) || rc=$$?; \
	fi; \
	$(RUST_UNIT_ENV) cargo test $(RUST_UNIT_REST_ARGS) -- --test-threads=1 $(REST_CARGOTEST_FILTER) || rc=$$?; \
	exit $$rc

# Inline tests also execute installed proxies through the actual CLI binary.
test\:unit\:cli:
	@if command -v cargo-nextest >/dev/null 2>&1; then \
		bash "$(SCRIPT_DIR)/test/with-cli-binary.sh" cargo nextest run -p boxlite-cli $(NEXTEST_PROFILE_FLAG) -E 'test(::tests::)'; \
	else \
		bash "$(SCRIPT_DIR)/test/with-cli-binary.sh" cargo test -p boxlite-cli --bins -- --test-threads=1 '::tests::'; \
	fi

# Hypervisor and VMM crate unit tests alone; they need no VM and no vendored
# submodules.
test\:unit\:vmm:
	@cargo test $(RUST_UNIT_VMM_ARGS) -- $(CARGOTEST_FILTER)

# Stubbed-tool contract tests for the kernel build scripts; they never compile Linux or start a box.
test\:vmm\:boot:
	@python3 "$(PROJECT_ROOT)/src/vmm/boot/tests/test_build.py"
	@python3 "$(PROJECT_ROOT)/src/vmm/boot/tests/test_box_build.py"
	@python3 "$(PROJECT_ROOT)/src/vmm/boot/tests/test_runtime_kernel.py"

# CPU bandwidth acceptance requires a delegated CPU controller (or root).
test\:fractional-cpus\:acceptance: _ensure-kvm $(if $(SETUP_DONE),,runtime\:debug)
	@cargo test -p boxlite --test fractional_cpus $(CARGOTEST_FILTER) -- --ignored --test-threads=1 --nocapture

# Missing /dev/kvm must fail hardware qualification, not report skipped tests as a pass.
_ensure-kvm:
	@test "$$(uname -s -m)" = "Linux x86_64" || { echo "Linux x86_64 is required" >&2; exit 1; }
	@test -r /dev/kvm -a -w /dev/kvm || { echo "Read/write access to /dev/kvm is required" >&2; exit 1; }

# Run the ignored hardware tests explicitly and bound a stalled guest with a timeout.
# Both crates run even when one fails, so one report shows every result.
VMM_KVM_TESTS_TIMEOUT ?= 600s
VMM_KVM_SNAPSHOT_TESTS := snapshot::tests::execution::kvm_ snapshot::tests::restore::kvm_
VMM_LINUX_SNAPSHOT_TESTS := snapshot::tests::restore::kvm_linux_

test\:integration\:vmm\:kvm: _ensure-kvm
	@cargo test -p boxlite-hypervisor -p boxlite-vmm --lib --no-run
	@status=0; \
	timeout 60s cargo test -p boxlite-hypervisor --lib kvm:: -- --ignored --test-threads=1 || status=1; \
	timeout $(VMM_KVM_TESTS_TIMEOUT) cargo test -p boxlite-vmm --lib -- --ignored --test-threads=1 vm::tests:: tests::kvm:: $(VMM_KVM_SNAPSHOT_TESTS) --skip $(VMM_LINUX_SNAPSHOT_TESTS) || status=1; \
	exit $$status

# make vmm:boot produces this kernel by default.
VMM_KERNEL ?= $(CURDIR)/target/vmm/boot/x86_64/vmlinux
export VMM_KERNEL

# Freestanding allocator scenario used by both boot qualification and coverage.
VMM_BALLOON_INIT ?= $(CURDIR)/target/vmm/boot/balloon-init
export VMM_BALLOON_INIT

# Freestanding guest that watches its disk grow while it runs.
VMM_DISK_GROW_INIT ?= $(CURDIR)/target/vmm/boot/disk-grow-init
export VMM_DISK_GROW_INIT

# Freestanding guest that exercises virtio-blk across pause/export/resume/restore.
VMM_BLK_SNAPSHOT_INIT ?= $(CURDIR)/target/vmm/boot/blk-snapshot-init
export VMM_BLK_SNAPSHOT_INIT

# Freestanding guest that exercises virtio-fs across pause/export/resume/restore.
VMM_FS_SNAPSHOT_INIT ?= $(CURDIR)/target/vmm/boot/fs-snapshot-init
export VMM_FS_SNAPSHOT_INIT

# Freestanding virtio-mem grow and shrink scenario.
VMM_HOTPLUG_INIT ?= $(CURDIR)/target/vmm/boot/hotplug-init
export VMM_HOTPLUG_INIT
VMM_CPU_SCALING_INIT ?= $(CURDIR)/target/vmm/boot/cpu-scaling-init
export VMM_CPU_SCALING_INIT

# Freestanding guest that prints ticks through the virtio-console port.
VMM_CONSOLE_SNAPSHOT_INIT ?= $(CURDIR)/target/vmm/boot/console-snapshot-init
export VMM_CONSOLE_SNAPSHOT_INIT

# Freestanding guest that echoes ticks over UDP through gvproxy.
VMM_NET_SNAPSHOT_INIT ?= $(CURDIR)/target/vmm/boot/net-snapshot-init
export VMM_NET_SNAPSHOT_INIT

# One gvproxy network per VM for the virtio-net snapshot/restore E2E test.
VMM_GVPROXY_E2E ?= $(CURDIR)/target/vmm/boot/gvproxy-e2e
export VMM_GVPROXY_E2E

# Freestanding guest that echoes ticks over one vsock flow.
VMM_VSOCK_SNAPSHOT_INIT ?= $(CURDIR)/target/vmm/boot/vsock-snapshot-init
export VMM_VSOCK_SNAPSHOT_INIT

$(VMM_BALLOON_INIT): $(PROJECT_ROOT)/src/vmm/tests/boot/balloon_init.c
$(VMM_DISK_GROW_INIT): $(PROJECT_ROOT)/src/vmm/tests/boot/disk_grow_init.c
$(VMM_BLK_SNAPSHOT_INIT): $(PROJECT_ROOT)/src/vmm/tests/boot/blk_snapshot_init.c
$(VMM_FS_SNAPSHOT_INIT): $(PROJECT_ROOT)/src/vmm/tests/boot/fs_snapshot_init.c
$(VMM_CPU_SCALING_INIT): $(PROJECT_ROOT)/src/vmm/tests/boot/cpu_scaling_init.c
$(VMM_HOTPLUG_INIT): $(PROJECT_ROOT)/src/vmm/tests/boot/hotplug_init.c
$(VMM_CONSOLE_SNAPSHOT_INIT): $(PROJECT_ROOT)/src/vmm/tests/boot/console_snapshot_init.c
$(VMM_NET_SNAPSHOT_INIT): $(PROJECT_ROOT)/src/vmm/tests/boot/net_snapshot_init.c
$(VMM_VSOCK_SNAPSHOT_INIT): $(PROJECT_ROOT)/src/vmm/tests/boot/vsock_snapshot_init.c
$(VMM_BALLOON_INIT) $(VMM_DISK_GROW_INIT) $(VMM_BLK_SNAPSHOT_INIT) $(VMM_FS_SNAPSHOT_INIT) $(VMM_HOTPLUG_INIT) $(VMM_CPU_SCALING_INIT) $(VMM_CONSOLE_SNAPSHOT_INIT) $(VMM_NET_SNAPSHOT_INIT) $(VMM_VSOCK_SNAPSHOT_INIT):
	@mkdir -p "$(@D)"
	$(CC) -O2 -nostdlib -static -fno-pie -no-pie -fno-stack-protector -fno-builtin -Wl,--build-id=none "$<" -o "$@"

GVPROXY_BRIDGE_DIR := $(PROJECT_ROOT)/src/deps/libgvproxy-sys/gvproxy-bridge
$(VMM_GVPROXY_E2E): $(wildcard $(GVPROXY_BRIDGE_DIR)/cmd/gvproxy-e2e/*.go) \
	$(addprefix $(GVPROXY_BRIDGE_DIR)/,go.mod go.sum go-with-gvproxy-patch.sh write-vendor-overlay.go gvisor-tap-vsock.patch)
	@mkdir -p "$(@D)"
	cd $(PROJECT_ROOT)/src/deps/libgvproxy-sys/gvproxy-bridge && bash go-with-gvproxy-patch.sh build -o "$@" ./cmd/gvproxy-e2e

_ensure-vmm-kernel:
	@test -r "$(VMM_KERNEL)" || { echo "VMM_KERNEL=$(VMM_KERNEL) is not readable; run make vmm:boot or set VMM_KERNEL" >&2; exit 1; }

# Load the real ELF kernel and read it through a KVM vCPU; this does not boot Linux.
test\:integration\:vmm\:elf: _ensure-kvm _ensure-vmm-kernel
	@cargo test -p boxlite-vmm --lib --no-run
	@timeout 60s cargo test -p boxlite-vmm --lib boot::elf::tests:: -- --ignored --test-threads=1

# Every ignored boot test bounds itself with its own watchdog, so the wrapper
# must not be shorter than their sum: at most 9 x BOOT_TIMEOUT (30 s) plus
# 3 x balloon (35 s) = 375 s, before guest boot and teardown on a loaded host.
# A shorter wrapper kills the whole suite instead of the one test that hangs.
VMM_BOOT_TESTS_TIMEOUT ?= 900s

# Boot the real kernel on KVM and the legacy devices, on one and four vCPUs: up to its root-mount
# panic, up to the panic when a generated init exits, and on a ttyS0 console until a generated
# init restarts, once through the public Vm::new as the M1 smoke test.
test\:integration\:vmm\:linux: _ensure-kvm _ensure-vmm-kernel $(VMM_BALLOON_INIT) $(VMM_DISK_GROW_INIT) $(VMM_BLK_SNAPSHOT_INIT) $(VMM_FS_SNAPSHOT_INIT) $(VMM_HOTPLUG_INIT) $(VMM_CPU_SCALING_INIT) $(VMM_CONSOLE_SNAPSHOT_INIT) $(VMM_NET_SNAPSHOT_INIT) $(VMM_VSOCK_SNAPSHOT_INIT) $(VMM_GVPROXY_E2E)
	@cargo test -p boxlite-vmm --lib --no-run
	@timeout $(VMM_BOOT_TESTS_TIMEOUT) cargo test -p boxlite-vmm --lib -- --ignored --test-threads=1 --nocapture boot::tests:: $(VMM_LINUX_SNAPSHOT_TESTS) --skip boot::tests::guest_mounts::

# Exercise the production guest mount adapter inside a real initramfs guest.
PHONY_TARGETS += test\:integration\:vmm\:mounts
test\:integration\:vmm\:mounts: export VMM_GUEST_MOUNT_INIT := $(PROJECT_ROOT)/target/vmm/guest-mount/x86_64-unknown-linux-musl/release/boxlite-guest
test\:integration\:vmm\:mounts: _ensure-kvm _ensure-vmm-kernel vmm\:guest-mount-init
	@cargo test -p boxlite-vmm --lib --no-run
	@timeout 60s cargo test -p boxlite-vmm --lib boot::tests::guest_mounts:: -- --ignored --test-threads=1

# Boot the real kernel through the native engine inside boxlite-shim: the M1 initramfs to its marker,
# a typed Unsupported failure into the exit file, and an alpine box through the runtime up to
# PID 1 on the initramfs root, readiness, shebang exec, stop and removal.
VMM_GUEST ?= $(if $(CARGO_TARGET_DIR),$(abspath $(CARGO_TARGET_DIR)),$(PROJECT_ROOT)/target)/x86_64-unknown-linux-musl/debug/boxlite-guest
VMM_GUEST_PROBE ?= $(if $(CARGO_TARGET_DIR),$(abspath $(CARGO_TARGET_DIR)),$(PROJECT_ROOT)/target)/x86_64-unknown-linux-musl/debug/examples/guest-boot-probe
export VMM_GUEST VMM_GUEST_PROBE

_guest-boot-probe: $(if $(SETUP_DONE),,runtime\:debug)
	@bash "$(SCRIPT_DIR)/test/build-guest-boot-probe.sh"

test\:integration\:vmm\:native: _ensure-kvm _ensure-vmm-kernel $(if $(SETUP_DONE),,runtime\:debug) _guest-boot-probe $(VMM_DISK_GROW_INIT) $(VMM_HOTPLUG_INIT)
	@cargo test -p boxlite --features native --lib --no-run
	@timeout 300s cargo test -p boxlite --features native --lib vmm::native::tests:: -- --ignored --test-threads=1
	@timeout 600s cargo test -p boxlite --features native --test native_vmm -- --ignored --test-threads=1 $(CARGOTEST_FILTER)

# Run full memory checkpoint E2E suites (Rust native engine + CLI) on KVM.
PHONY_TARGETS += test\:integration\:checkpoint
test\:integration\:checkpoint: _ensure-kvm _ensure-vmm-kernel $(if $(SETUP_DONE),,runtime\:debug)
	@status=0; \
	timeout 600s cargo test -p boxlite --features native --test checkpoint_e2e -- --ignored --test-threads=1 $(CARGOTEST_FILTER) || status=1; \
	timeout 600s cargo test -p boxlite-cli --test checkpoint_full_e2e -- --test-threads=1 $(CARGOTEST_FILTER) || status=1; \
	exit $$status

# PR2 primitives: descriptor registration, guest RPC attach/detach, and reference lifetime.
PHONY_TARGETS += test\:integration\:vmm\:mount-delivery
test\:integration\:vmm\:mount-delivery: export BOXLITE_TEST_ENGINE := native
test\:integration\:vmm\:mount-delivery: _ensure-kvm _ensure-vmm-kernel $(if $(SETUP_DONE),,runtime\:debug)
	@cargo test -p boxlite --features native --test native_mount_delivery --no-run
	@timeout 180s cargo test -p boxlite --features native --test native_mount_delivery -- --ignored --test-threads=1 --nocapture

# A host without Hypervisor.framework must fail HVF qualification, not report skipped tests as a pass.
_ensure-hvf:
	@test "$$(uname -s -m)" = "Darwin arm64" || { echo "macOS arm64 is required" >&2; exit 1; }
	@test "$$(sysctl -n kern.hv_support 2>/dev/null)" = 1 || { echo "Hypervisor.framework is unavailable on this host" >&2; exit 1; }

# Run the ignored HVF hardware tests one at a time, since a process holds one HVF VM; the
# runner signs each test binary with the hypervisor entitlement and bounds a stalled guest.
test\:integration\:vmm\:hvf: export CARGO_TARGET_AARCH64_APPLE_DARWIN_RUNNER := $(SCRIPT_DIR)/test/hvf-runner.sh
test\:integration\:vmm\:hvf: _ensure-hvf
	@cargo test -p boxlite-hypervisor --lib hvf::tests:: -- --ignored --test-threads=1

# Guest crate unit tests. Linux-only (the crate does not build elsewhere) and
# excluded from test:unit:rust because the zygote suite forks real processes.
# nextest's process-per-test isolation is what makes the whole crate runnable:
# several suites assert on process-global state (raw fd numbers, waitpid), so
# they can interfere under a shared process. The cargo fallback has no such
# isolation, so it stays on the modules that are pure logic.
test\:unit\:guest:
	@if [ "$$(uname)" != "Linux" ]; then \
		echo "⏭️  Guest unit tests require Linux"; \
		exit 0; \
	fi; \
	echo "🧪 Running guest unit tests..."; \
	if command -v cargo-nextest >/dev/null 2>&1; then \
		cargo nextest run $(GUEST_RUNNER_CONFIG) --no-tests=fail $(NEXTEST_PROFILE_FLAG) -p boxlite-guest $(NEXTEST_FILTER); \
	else \
		cargo test -p boxlite-guest --bins -- --test-threads=1 $(if $(FILTER),$(FILTER),capabilit spec::tests sysctl::tests); \
	fi

# Keep ordinary guest mount tests unprivileged. Only explicitly ignored tests
# whose names contain `privileged_` run as root, inside a private mount
# namespace so bind mounts cannot escape into the host namespace.
test\:guest-perms:
	@if [ "$$(uname)" != "Linux" ]; then \
		echo "⏭️  Guest mount tests require Linux"; \
		exit 0; \
	fi; \
	echo "🧪 Running guest mount tests..."; \
	cargo test -p boxlite-guest --bin boxlite-guest 'storage::attach::tests' -- \
		--test-threads=1 --skip privileged_ || exit $$?; \
	if ! command -v jq >/dev/null 2>&1; then \
		echo "❌ jq is required to locate the prebuilt guest test executable"; \
		exit 1; \
	fi; \
	if ! test_metadata=$$(mktemp "$${TMPDIR:-/tmp}/boxlite-guest-perms.XXXXXX"); then \
		echo "❌ Could not create temporary Cargo metadata file"; \
		exit 1; \
	fi; \
	trap 'rm -f -- "$$test_metadata"' EXIT; \
	if ! cargo test -p boxlite-guest --bin boxlite-guest --no-run \
		--message-format=json >"$$test_metadata"; then \
		echo "❌ Failed to build the boxlite-guest test executable"; \
		exit 1; \
	fi; \
	if ! test_binary=$$(jq --slurp --raw-output --exit-status \
		'[.[] | select(.reason == "compiler-artifact" and .profile.test == true and .target.name == "boxlite-guest" and .executable != null) | .executable] | last' \
		"$$test_metadata"); then \
		echo "❌ Could not parse the prebuilt boxlite-guest test executable"; \
		exit 1; \
	fi; \
	if [ -z "$$test_binary" ] || [ ! -x "$$test_binary" ]; then \
		echo "❌ Could not locate the prebuilt boxlite-guest test executable"; \
		exit 1; \
	fi; \
	echo "🔐 Running privileged guest mount tests..."; \
	if [ "$$(id -u)" -eq 0 ]; then \
		unshare --mount --propagation private -- \
			"$$test_binary" 'storage::attach::tests::privileged_' \
			--ignored --test-threads=1; \
	elif command -v sudo >/dev/null 2>&1 && sudo -n true >/dev/null 2>&1; then \
		sudo -n unshare --mount --propagation private -- \
			"$$test_binary" 'storage::attach::tests::privileged_' \
			--ignored --test-threads=1; \
	else \
		echo "❌ Privileged guest mount tests require root or passwordless sudo"; \
		exit 1; \
	fi

# Build and qualify the standalone guest artifacts. Native x86_64 release also
# exercises verifier rejection paths; matching native Linux runs tool smoke tests.
test\:guest-artifacts: export _BOXLITE_GUEST_TARGET_ARG := $(value GUEST_TARGET)
test\:guest-artifacts: export _BOXLITE_PROFILE_ARG := $(value PROFILE)
test\:guest-artifacts:
	@target="$${_BOXLITE_GUEST_TARGET_ARG:-$$(bash "$$PWD/scripts/util.sh" --target)}"; \
	profile="$${_BOXLITE_PROFILE_ARG:-release}"; \
	bash "$$PWD/scripts/test/test-guest-artifacts.sh" --target "$$target" --profile "$$profile"

# Pre-warm Rust integration test image cache (internal helper, still callable).
test\:warm-cache\:rust: $(if $(SETUP_DONE),,runtime\:debug)
	@echo "🔥 Warming Rust integration test image cache..."
	@mkdir -p /tmp/boxlite-test
	@./target/debug/boxlite --home /tmp/boxlite-test \
		--registry docker.m.daocloud.io \
		--registry docker.xuanyuan.me \
		--registry docker.1ms.run \
		--registry docker.io \
		pull alpine:latest 2>/dev/null || \
		echo "  ⚠️ Pre-warm skipped (pull failed, tests will pull on-demand)"
	@echo "✅ Rust integration image cache ready"

# Rust integration tests (requires VM environment).
# FILTER works here and on every test target, e.g. make test:integration:rust FILTER=copy
test\:integration\:rust: $(if $(SETUP_DONE),,runtime\:debug test\:warm-cache\:rust)
	@echo "🧪 Running Rust integration tests (requires VM)..."
	@if command -v cargo-nextest >/dev/null 2>&1; then \
		cargo nextest run -p boxlite --features krun,gvproxy,native --test '*' --no-fail-fast --profile vm \
			$(NEXTEST_FILTER); \
	else \
		cargo test -p boxlite --features krun,gvproxy,native --test '*' --no-fail-fast -- --test-threads=1 --nocapture \
			$(CARGOTEST_FILTER); \
	fi

# Controlled dual-stack peers and the Runner share the same test host.
PHONY_TARGETS += test\:integration\:dual-stack
test\:integration\:dual-stack: $(if $(SETUP_DONE),,runtime\:debug)
	@cargo test -p boxlite --features krun,gvproxy,native,rest --test dual_stack -- --ignored --nocapture

# Explicit opt-in: these ignored tests must execute, not merely match FILTER.
test\:integration\:lifecycle-race: $(if $(SETUP_DONE),,runtime\:debug)
	@test -n "$$BOXLITE_REPRO_ROOTFS" -a -d "$$BOXLITE_REPRO_ROOTFS" || { \
		echo "Set BOXLITE_REPRO_ROOTFS to a local OCI image directory" >&2; exit 1; }
	@test -z "$$BOXLITE_DEPS_STUB" || { echo "Real VM tests cannot use dependency stubs" >&2; exit 1; }
	@if command -v cargo-nextest >/dev/null 2>&1; then \
		cargo nextest run -p boxlite --features krun,gvproxy,native --lib --test start_stop_race \
			-E 'binary(start_stop_race) | test(implicit_job_rechecks_after_admission)' \
			--run-ignored only --no-tests=fail --no-fail-fast --profile vm; \
	else \
		cargo test -p boxlite --features krun,gvproxy,native --test start_stop_race \
			-- --ignored --test-threads=1 --nocapture && \
		cargo test -p boxlite --features krun,gvproxy,native --lib \
			-- --ignored --test-threads=1 --nocapture implicit_job_rechecks_after_admission; \
	fi

# OpenCode agent adapter and `boxlite agent` CLI tests (requires VM). Ignored by the suites above:
# each Box needs the OpenCode 2.2.2 release binary named by BOXLITE_TEST_OPENCODE_BINARY.
PHONY_TARGETS += test\:integration\:codex test\:integration\:codex-cloud test\:unit\:codex-schema
test\:integration\:codex-cloud:
	@test -n "$$BOXLITE_E2E_URL" && test -n "$$BOXLITE_E2E_PREFIX" && test -n "$$BOXLITE_E2E_API_KEY" || { echo "Set BOXLITE_E2E_URL, BOXLITE_E2E_PREFIX and BOXLITE_E2E_API_KEY for dev"; exit 1; }
	@cargo test -p boxlite --features rest,test-support --test agents_codex managed_codex_over_rest -- --ignored --exact

test\:unit\:codex-schema:
	@uv run --no-project --with jsonschema python src/boxlite/tests/common/codex_schema.py "$(MAKE)"

test\:integration\:codex: $(if $(SETUP_DONE),,runtime\:debug)
	@test -x "$$BOXLITE_TEST_CODEX_BINARY" || { echo "Set BOXLITE_TEST_CODEX_BINARY to bin/codex in an unpacked Linux Codex 0.177.4 package"; exit 1; }
	@cargo test -p boxlite --features krun,gvproxy,test-support,native --test agents_codex -- --ignored --test-threads=1 --nocapture

test\:integration\:agents: $(if $(SETUP_DONE),,runtime\:debug)
	@test -n "$$BOXLITE_TEST_OPENCODE_BINARY" || { \
		echo "❌ Set BOXLITE_TEST_OPENCODE_BINARY to the OpenCode 2.2.2 glibc Linux binary"; exit 1; }
	@echo "🧪 Running OpenCode agent tests (requires VM)..."
	@if command -v cargo-nextest >/dev/null 2>&1; then \
		cargo nextest run -p boxlite --features krun,gvproxy,test-support,native --test agents_opencode --run-ignored only \
			--no-fail-fast --profile vm $(NEXTEST_FILTER); \
	else \
		cargo test -p boxlite --features krun,gvproxy,test-support,native --test agents_opencode --no-fail-fast -- \
			--ignored --test-threads=1 --nocapture $(CARGOTEST_FILTER); \
	fi && \
	if command -v cargo-nextest >/dev/null 2>&1; then \
		cargo nextest run -p boxlite-cli --test agents --run-ignored only \
			--no-fail-fast --profile vm $(NEXTEST_FILTER); \
	else \
		cargo test -p boxlite-cli --test agents --no-fail-fast -- \
			--ignored --test-threads=1 --nocapture $(CARGOTEST_FILTER); \
	fi

# Manual release-mode benchmark. Kept out of every aggregate and CI suite.
test\:perf\:import-export: runtime
	@echo "📊 Running manual 1 GiB import/export benchmark (release, serial)..."
	@echo "   Commit: $$(git rev-parse --short HEAD 2>/dev/null || echo unknown)"
	@echo "   Ensure at least 8 GiB of free disk space and no competing I/O workload."
	@cargo test --release -p boxlite --features krun,gvproxy \
		--test import_export_benchmark -- --ignored --test-threads=1 --nocapture

# BoxLite C SDK unit tests.
test\:integration\:c\:agents:
	@test -n "$$BOXLITE_TEST_OPENCODE_BINARY" || { \
		echo "❌ Set BOXLITE_TEST_OPENCODE_BINARY to the OpenCode 2.2.2 glibc Linux binary"; exit 1; }
	@$(MAKE) dev:c
	@mkdir -p sdks/c/tests/build
	@cd sdks/c/tests/build && cmake .. -DBOXLITE_LIB_DIR="$(if $(CARGO_TARGET_DIR),$(abspath $(CARGO_TARGET_DIR)),$(PROJECT_ROOT)/target)/debug"
	@cd sdks/c/tests/build && cmake --build . --target test_agents_opencode -j
	@BOXLITE_C_AGENT_VM_BIN="$(PROJECT_ROOT)/sdks/c/tests/build/test_agents_opencode" \
		cargo test -p boxlite-c --lib c_opencode_vm_matches_rust -- --ignored --test-threads=1 --nocapture

# Local, three-language acceptance with the shared scripted OpenCode model.
# Kept separate from archive integration and hosted CI.
test\:integration\:go\:agents:
	@test -n "$$BOXLITE_TEST_OPENCODE_BINARY" || { \
		echo "❌ Set BOXLITE_TEST_OPENCODE_BINARY to the OpenCode 2.2.2 glibc Linux binary"; exit 1; }
	@$(MAKE) dev:go GO_CARGO_FEATURES="--features test-support"
	@mkdir -p sdks/c/tests/build
	@cd sdks/c/tests/build && cmake .. -DBOXLITE_LIB_DIR="$(if $(CARGO_TARGET_DIR),$(abspath $(CARGO_TARGET_DIR)),$(PROJECT_ROOT)/target)/debug"
	@cd sdks/c/tests/build && cmake --build . --target test_agents_opencode -j
	@cd sdks/go && $(GO_DEV_ENV) go test -c -tags $(GO_DEV_TAGS),boxlite_agent_vm -o "$(GO_DEBUG_DIR)/go-agent-vm"
	@BOXLITE_C_AGENT_VM_BIN="$(PROJECT_ROOT)/sdks/c/tests/build/test_agents_opencode" \
		BOXLITE_GO_AGENT_VM_BIN="$(GO_DEBUG_DIR)/go-agent-vm" \
		cargo test -p boxlite-c --lib go_opencode_vm_matches_rust -- --ignored --test-threads=1 --nocapture
	@BOXLITE_GO_AGENT_VM_BIN="$(GO_DEBUG_DIR)/go-agent-vm" \
		cargo test -p boxlite-c --lib go_opencode_vm_parity -- --ignored --test-threads=1 --nocapture

# Rerun the scenario matrix without repeating the C/Go/Rust result comparison.
test\:integration\:go\:agents\:parity:
	@test -n "$$BOXLITE_TEST_OPENCODE_BINARY" || { \
		echo "❌ Set BOXLITE_TEST_OPENCODE_BINARY to the OpenCode 2.2.2 glibc Linux binary"; exit 1; }
	@$(MAKE) dev:go GO_CARGO_FEATURES="--features test-support"
	@cd sdks/go && $(GO_DEV_ENV) go test -c -tags $(GO_DEV_TAGS),boxlite_agent_vm -o "$(GO_DEBUG_DIR)/go-agent-vm"
	@BOXLITE_GO_AGENT_VM_BIN="$(GO_DEBUG_DIR)/go-agent-vm" \
		cargo test -p boxlite-c --lib go_opencode_vm_parity -- --ignored --test-threads=1 --nocapture

# Run the same OpenCode scenario in Rust, Python and Node, comparing each SDK
# result with the Rust result produced in this invocation.
test\:integration\:agent-sdk-parity: $(if $(SETUP_DONE),,runtime\:debug)
	@test -n "$$BOXLITE_TEST_OPENCODE_BINARY" || { echo "Set BOXLITE_TEST_OPENCODE_BINARY" >&2; exit 1; }
	@set -eu; parity_dir="$$(mktemp -d "$${TMPDIR:-/tmp}/boxlite-agent-parity.XXXXXXXX")"; \
	trap 'rm -rf "$$parity_dir"' EXIT; \
	export BOXLITE_AGENT_RUST_BASELINE="$$parity_dir/rust.json"; \
	$(MAKE) test:integration:agents SETUP_DONE=1 CARGOTEST_FILTER=opencode_agent_creates_sends_streams_and_waits NEXTEST_FILTER="-E 'test(opencode_agent_creates_sends_streams_and_waits)' --no-tests=pass"; \
	test -s "$$BOXLITE_AGENT_RUST_BASELINE"; \
	$(MAKE) test:integration:python SETUP_DONE=1 PYTEST_FILTER='-k python_agent_opencode_flow'; \
	$(MAKE) test:integration:node SETUP_DONE=1 VITEST_FILTER='tests/agents-opencode.integration.test.ts'

test\:unit\:ffi:
	@echo "🧪 Running BoxLite C SDK unit tests..."
	@if command -v cargo-nextest >/dev/null 2>&1; then \
		cargo nextest run -p boxlite-c $(NEXTEST_FILTER); \
	else \
		cargo test -p boxlite-c $(CARGOTEST_FILTER); \
	fi

# Go bridge unit tests for the embedded gvproxy library.
test\:unit\:gvproxy:
	@echo "🧪 Running gvproxy bridge unit tests..."
	@cd src/deps/libgvproxy-sys/gvproxy-bridge && bash go-with-gvproxy-patch.sh test ./... $(GOTEST_FILTER)

# Opt-in Linux network namespace test. Run with permission to create
# network namespaces and configure veth links in the test environment.
.PHONY: test\:integration\:gvproxy
test\:integration\:gvproxy:
	@cd src/deps/libgvproxy-sys/gvproxy-bridge && bash go-with-gvproxy-patch.sh test \
		-exec 'unshare --net env BOXLITE_TEST_MANAGED_NET=1' -run '^TestManagedLinuxSockets$$' -count=1 -v .

# OpenAPI reference-server unit tests: the error class the server answers with
# must be one openapi/box.openapi.yaml declares, and must match the triple
# `BoxliteError::http()` (src/shared/src/errors.rs) gives the same failure —
# the reference server is what src/boxlite/tests/rest_integration.rs points the
# Rust client at, so a class it gets wrong is a class every conformance run
# gets wrong.
#
# Run the dependency-backed server contract suite as well as the stdlib-only
# error mapping checks. The server target supplies its own Python dependencies.
test\:unit\:openapi:
	@$(MAKE) test:unit:openapi:server
	@. .venv/bin/activate && uv run --with pyyaml --with jsonschema --python .venv/bin/python python -m unittest discover -s openapi/tests -p 'test_*.py' -v
	@echo "🧪 Running OpenAPI reference-server unit tests..."
	@python3 -m unittest discover -s openapi/reference-server/tests -p 'test_error*.py' -v

test\:unit\:openapi\:server: _ensure-python-deps
	@. .venv/bin/activate && PYTHONPATH=openapi/reference-server/tests uv run --with fastapi --with uvicorn --with sse-starlette --with PyJWT --with python-multipart --with python-dotenv --with pyyaml --python .venv/bin/python python -m unittest -v test_handle_cache test_exec_sync

test\:unit\:scripts:
	@python3 -m unittest discover -s tests/scripts -p 'test_*.py' -v

# CLI integration tests.
test\:integration\:cli: $(if $(SETUP_DONE),,runtime\:debug)
	@echo "🧪 Running CLI integration tests..."
	@if command -v cargo-nextest >/dev/null 2>&1; then \
		cargo nextest run -p boxlite-cli --tests --profile vm --no-fail-fast \
		$(NEXTEST_CLI_FILTER); \
	else \
		rc=0; \
		for test_name in $(CLI_INTEGRATION_TESTS); do \
			cargo test -p boxlite-cli --test $$test_name --no-fail-fast -- --test-threads=4 \
			$(CARGOTEST_FILTER) || rc=$$?; \
		done; \
		case 'commands::ssh::setup::vm_install::ssh_local_install_config' in \
			*"$(FILTER)"*) cargo test -p boxlite-cli --bin boxlite --no-fail-fast -- \
				--test-threads=1 '::vm_install::' || rc=$$? ;; \
		esac; \
		exit $$rc; \
	fi

test\:stress\:disk: $(if $(SETUP_DONE),,runtime\:debug)
	@echo "🧪 Running disk pressure stress tests..."
	@if command -v cargo-nextest >/dev/null 2>&1; then \
		cargo nextest run -p boxlite-cli --test stress_disk --profile vm --no-fail-fast \
		$(NEXTEST_FILTER); \
	else \
		cargo test -p boxlite-cli --test stress_disk --no-fail-fast -- --test-threads=1 \
		$(CARGOTEST_FILTER); \
	fi

# Python SDK unit tests.
test\:unit\:python: _ensure-python-deps
	@echo "🧪 Running Python SDK unit tests..."
	@. .venv/bin/activate && cd sdks/python && python -m pytest tests/ -v -m "not integration" $(PYTEST_FILTER)
	@echo "🧪 Running Python binding (Rust) unit tests..."
	@# --no-default-features drops pyo3's extension-module so the test binary can
	@# link libpython; see sdks/python/Cargo.toml.
	@cargo test -p boxlite-python --no-default-features --lib $(CARGOTEST_FILTER)

# Runs an SDK suite with the local test registry up and its address in
# BOXLITE_TEST_REGISTRY, so its boxes resolve images without the internet
# (src/boxlite/tests/README.md). BOXLITE_TEST_REGISTRIES=upstream runs it
# bare, so its harness pulls from the public mirrors as before.
ifeq ($(BOXLITE_TEST_REGISTRIES),upstream)
WITH_LOCAL_REGISTRY =
else
WITH_LOCAL_REGISTRY = $(if $(CARGO_TARGET_DIR),$(abspath $(CARGO_TARGET_DIR)),$(PROJECT_ROOT)/target)/debug/with-local-registry
endif

_local-registry:
	@cargo build -q -p boxlite-test-utils --bin with-local-registry

# Python SDK integration tests.
test\:integration\:python: _local-registry
	@$(MAKE) dev:python
	@echo "🧪 Running Python SDK integration tests..."
	@BOXLITE_HOME=$$(mktemp -d /tmp/boxlite-test-python-XXXXXX) && \
	 trap "rm -rf $$BOXLITE_HOME" EXIT && \
	 . .venv/bin/activate && cd sdks/python && BOXLITE_HOME=$$BOXLITE_HOME $(WITH_LOCAL_REGISTRY) python -m pytest tests/ -v -m "integration" $(PYTEST_FILTER)

# Python SDK full suite.
test\:all\:python:
	$(call run_suites,test:unit:python test:integration:python)

# Node.js SDK unit tests.
test\:unit\:node: _ensure-node-deps
	@echo "🧪 Running Node.js SDK unit tests..."
	@cargo build -p boxlite-node --example agent_record_fixture
	@cd sdks/node && BOXLITE_AGENT_FIXTURE_DIR="$(abspath $(or $(CARGO_TARGET_DIR),target))/debug/examples" npm test -- $(VITEST_FILTER)
	@echo "🧪 Running Node.js binding (Rust) unit tests..."
	@cargo test -p boxlite-node --lib $(CARGOTEST_FILTER)

# Node.js SDK integration tests (requires VM environment).
test\:integration\:node: _local-registry
	@$(MAKE) dev:node
	@echo "🧪 Running Node.js SDK integration tests (requires VM)..."
	@cd sdks/node && $(WITH_LOCAL_REGISTRY) npm run test:integration -- $(VITEST_FILTER)

# Node.js SDK full suite.
test\:all\:node:
	$(call run_suites,test:unit:node test:integration:node)

BLOOD_TEST_ENV = LIBRARY_PATH="$(BLOOD_LIB_DIR)" \
	DYLD_LIBRARY_PATH="$(BLOOD_LIB_DIR)" LD_LIBRARY_PATH="$(BLOOD_LIB_DIR)" \
	BOXLITE_RUNTIME_DIR="$(BLOOD_LIB_DIR)/runtime" BOXLITE_TELEMETRY=off BLOOD_NO_VERDICT_CACHE=1

test\:unit\:blood: dev\:blood
	@$(CC) -std=c11 -Wall -Wextra -Werror $(BLOOD_TEST_CFLAGS) -Isdks/c/include sdks/blood/tests/teardown.c \
		-L"$(BLOOD_LIB_DIR)" -lboxlite -o "$(BLOOD_LIB_DIR)/test_blood_teardown"
	@$(BLOOD_TEST_ENV) "$(BLOOD_LIB_DIR)/test_blood_teardown"
	@cd sdks/blood && $(BLOOD_TEST_ENV) python3 tests/rest.py

test\:integration\:blood test\:network\:blood: dev\:blood
	@home=$$(mktemp -d /tmp/boxlite-blood-XXXXXX) && trap 'rm -rf "$$home"' EXIT && \
	 cd sdks/blood && BOXLITE_HOME="$$home" BLOOD_TEST_COHORT=0 $(BLOOD_TEST_ENV) \
	 blood test --engine native --tag $(if $(findstring network,$@),network,vm) --timeout 240

test\:examples\:blood: cli
	@$(MAKE) dev:blood SETUP_DONE=1
	@$(BLOOD_TEST_ENV) bash sdks/blood/tests/examples.sh "$(BLOOD_LIB_DIR)/boxlite"

# C SDK unit tests (no VM required).
test\:unit\:c:
	@echo "🧪 Running C SDK unit tests..."
	@$(MAKE) dev:c
	@mkdir -p sdks/c/tests/build
	@cd sdks/c/tests/build && cmake .. -DBOXLITE_LIB_DIR="$(if $(CARGO_TARGET_DIR),$(abspath $(CARGO_TARGET_DIR)),$(PROJECT_ROOT)/target)/debug"
	@cd sdks/c/tests/build && cmake --build . -j
	@cd sdks/c/tests/build && ctest --verbose --output-on-failure -L unit $(CTEST_FILTER)

# C SDK integration tests (requires VM environment).
test\:integration\:c:
	@echo "🧪 Running C SDK integration tests (requires VM)..."
	@$(MAKE) dev:c
	@mkdir -p sdks/c/tests/build
	@cd sdks/c/tests/build && cmake .. -DBOXLITE_LIB_DIR="$(if $(CARGO_TARGET_DIR),$(abspath $(CARGO_TARGET_DIR)),$(PROJECT_ROOT)/target)/debug"
	@cd sdks/c/tests/build && cmake --build . -j
	@cd sdks/c/tests/build && ctest --verbose --output-on-failure -L integration $(CTEST_FILTER)

# C SDK full suite.
test\:all\:c:
	$(call run_suites,test:unit:c test:integration:c)

# Go SDK unit tests.
test\:unit\:go:
	@echo "🧪 Running Go SDK unit tests..."
	@$(MAKE) dev:go GO_CARGO_FEATURES="--features test-support"
	@cd sdks/go && $(GO_DEV_ENV) go test -a -count=1 -tags $(GO_DEV_TAGS),boxlite_agent_test $(GOTEST_RACE) -v $(GOTEST_FILTER) ./...

# The native runtime constructor requires host virtualization for archive and SSH usage tests.
test\:integration\:go: dev\:go
	@echo "🧪 Running Go SDK archive and SSH usage integration tests..."
	@cd sdks/go && $(GO_DEV_ENV) go test -count=1 -tags=$(GO_DEV_TAGS),boxlite_integration -v $(GOTEST_FILTER) ./integration/archive
	@cd sdks/go && $(GO_DEV_ENV) go test -count=1 -tags=$(GO_DEV_TAGS),boxlite_runner,boxlite_integration -v $(if $(FILTER),$(GOTEST_FILTER),-run TestSSHUsage) .

# Go SDK full suite.
test\:all\:go:
	@$(MAKE) test:unit:go

# apps/ workspace test matrix (all Nx projects). FILTER maps to Jest's
# --testNamePattern (per-runner semantics, like the other suites).
#
# Depends on dev:go so target/debug/libboxlite.a is built before any Nx Go
# project links against it. GOFLAGS=-tags=boxlite_dev (inherited by every
# `go test` Nx spawns) routes the cgo build through sdks/go/bridge_cgo_dev.go,
# which links target/debug/libboxlite.a + the in-repo sdks/c/include headers.
# Without the tag, `go test` uses bridge_cgo_prebuilt.go, which needs the
# downloaded sdks/go/{libboxlite.a,include} bundle (absent on dev checkouts)
# and fails #579. Same pattern as test:unit:go above.
_ensure-infra-deps:
	@if [ ! -x apps/infra/node_modules/.bin/c8 ]; then \
		echo "📦 Installing SST deployment dependencies..."; \
		cd apps/infra && npm ci --no-audit --no-fund; \
	fi

# Type-check first: the suite runs under `tsx --test`, which strips types without checking them, so
# a signature change that no longer compiles still leaves every test green. tsconfig.tooling.json
# is the subset that checks without `sst install`; test:apps:infra-config below covers the rest.
test\:apps\:infra-local:
	@$(MAKE) -C apps/infra-local test

PHONY_TARGETS += test\:apps\:box-metric
test\:apps\:box-metric:
	@node --test apps/infra/clickhouse/tests/box-metric.test.mjs

test\:apps\:infra: _ensure-infra-deps
	@echo "🧪 Type-checking infrastructure scripts..."
	@cd apps/infra && npm run --silent typecheck:tooling
	@echo "🧪 Running infrastructure script tests..."
	@cd apps/infra && npm test

PHONY_TARGETS += test\:apps\:infra\:auth0
test\:apps\:infra\:auth0: _ensure-infra-deps
	@cd apps/infra && npm run --silent typecheck:tooling
	@cd apps/infra && node --conditions=development --import tsx --test auth0/*.test.ts auth0/tests/*.test.ts bootstrap/auth0*.test.ts bootstrap/configure-auth0-login.test.ts

test\:apps\:mdeploy: _ensure-infra-deps
	@cd apps/infra && npm run --silent typecheck:mdeploy
	@cd apps/infra && npm run --silent test:mdeploy

test\:apps\:mbuild: _ensure-infra-deps
	@cd apps/infra && npm run --silent typecheck:mbuild
	@cd apps/infra && npm run --silent test:mbuild

test\:apps\:infra-config: _ensure-apps-deps _ensure-infra-deps
	@echo "🧪 Installing and type-checking the SST deployment config..."
	@cd apps/infra && IAM_PERMISSIONS_BOUNDARY_STAGE=ci npm run sst -- install --stage ci
	@cd apps/infra && npm run typecheck

test\:apps\:infra\:mdeploy: _ensure-infra-deps
	@cd apps/infra && npm run --silent typecheck:mdeploy
	@cd apps/infra && npm exec -- tsx --conditions=development --test --test-concurrency=1 mdeploy/test/*.test.ts

test\:apps\:infra\:mstage: _ensure-infra-deps
	@cd apps/infra && npm run --silent typecheck:mstage
	@cd apps/infra && npm exec -- tsx --conditions=development --test --test-concurrency=1 mstage/test/*.test.ts

test\:apps\:api: _ensure-apps-deps
	@echo "🧪 Running API unit tests..."
	@cd apps && yarn nx run api:test --runInBand $(if $(TEST_FILES),--testPathPatterns '$(TEST_FILES)',) $(if $(FILTER),--testNamePattern '$(FILTER)',)

test\:apps\:dashboard: _ensure-apps-deps
	@cd apps && yarn nx run dashboard:test --run $(if $(FILTER),--testNamePattern '$(FILTER)',)

PHONY_TARGETS += test\:apps\:dashboard\:auth0 test\:apps\:dashboard\:quality test\:apps\:dashboard\:production
test\:apps\:dashboard\:auth0: _ensure-apps-deps
	@cd apps && node --import tsx --test dashboard/scripts/tests/auth0.test.mjs infra/auth0/tests/hosted-login.spec.ts

PHONY_TARGETS += test\:apps\:dashboard\:live
test\:apps\:dashboard\:live: _ensure-apps-deps
	@cd apps && node dashboard/scripts/production.mjs

test\:apps\:dashboard\:quality:
	@$(MAKE) test:apps:dashboard:auth0
	@cd apps && node --test dashboard/scripts/tests/lighthouse.test.mjs
	@cd apps && yarn nx run-many --target=build --projects=api-client,analytics-api-client,shared-contracts
	@cd apps/dashboard && VITE_ENABLE_MOCKING=true VITE_BASE_API_URL=/api VITE_API_URL=/api \
		yarn vite build --mode quality --outDir ../dist/dashboard-quality --emptyOutDir
	@cd apps && node dashboard/scripts/quality.mjs

test\:apps\:dashboard\:production: _ensure-apps-deps
	@cd apps && VITE_BASE_API_URL=%BOXLITE_BASE_API_URL% \
		yarn nx run dashboard:build:production --skip-nx-cache --outDir=../dist/dashboard-production
	@cd apps && node --test dashboard/scripts/tests/production.test.mjs

test\:apps\:ci-listener: _ensure-apps-deps
	@cd apps && yarn nx run ci-listener:test --runInBand $(if $(FILTER),--testNamePattern '$(FILTER)',)

PHONY_TARGETS += test\:apps\:github-ci-runner
test\:apps\:github-ci-runner: _ensure-apps-deps
	@cd apps && yarn nx run github-ci-runner:test --runInBand $(if $(FILTER),--testNamePattern '$(FILTER)',)

test\:apps\:runner: dev\:go
	@echo "🧪 Running runner Go tests..."
	@cd apps/runner && $(GO_DEV_ENV) go test -tags $(GO_DEV_TAGS),boxlite_runner $(GOTEST_RACE) ./... $(GOTEST_FILTER)

# Temporary auto-resize verification. The feature is intentionally opt-in so
# ordinary builds and tests keep the Guest/Runner resize path disabled.
test\:auto-resize: test\:auto-resize\:guest test\:auto-resize\:runner

test\:auto-resize\:guest:
	@cargo test -p boxlite-guest --no-default-features --bin boxlite-guest -- service::memory_growth_client::tests $(CARGOTEST_FILTER)
	@BOXLITE_AUTO_RESIZE=1 cargo test -p boxlite-guest --features auto-resize --bin boxlite-guest -- service::memory_growth_client::tests $(CARGOTEST_FILTER)
	@BOXLITE_AUTO_RESIZE=1 cargo test -p boxlite-guest --features auto-resize --bin boxlite-guest -- service::memory_pressure::enabled::tests $(CARGOTEST_FILTER)

test\:auto-resize\:runner:
	@cd apps/runner && BOXLITE_AUTO_RESIZE=1 $(GO_DEV_ENV) GOFLAGS=-tags=$(GO_DEV_TAGS),boxlite_runner go test -count=1 ./cmd/runner/config ./pkg/services

PHONY_TARGETS += test\:integration\:runner test\:integration\:runner\:agents
test\:integration\:runner: dev\:go
	@cd apps/runner && $(GO_DEV_ENV) go test -count=1 -tags $(GO_DEV_TAGS),boxlite_runner,boxlite_integration ./pkg/boxlite $(GOTEST_FILTER)

test\:integration\:runner\:agents: dev\:go $(if $(WITH_LOCAL_REGISTRY),_local-registry)
	@test -f "$$BOXLITE_TEST_OPENCODE_BINARY" || { echo "Set BOXLITE_TEST_OPENCODE_BINARY to the guest OpenCode 2.2.2 executable" >&2; exit 1; }
	@opencode_path="$$(realpath "$$BOXLITE_TEST_OPENCODE_BINARY")" && \
		cd apps/runner && BOXLITE_TEST_OPENCODE_BINARY="$$opencode_path" $(GO_DEV_ENV) $(WITH_LOCAL_REGISTRY) go test -count=1 -v -tags $(GO_DEV_TAGS),boxlite_runner,boxlite_integration -run '$(if $(FILTER),$(FILTER),^TestAgentVM)' ./pkg/api/controllers

test\:apps\:proxy:
	@cd apps/proxy && go test ./... $(GOTEST_FILTER)

PHONY_TARGETS += test\:apps\:secret-server
test\:apps\:secret-server:
	@cd apps/secret-server && GOWORK=off go test -race ./... $(GOTEST_FILTER)
test\:apps\:feature-usage:
	@cd apps/libs/common-go && go test ./pkg/featureusage $(GOTEST_FILTER)

PHONY_TARGETS += run\:apps\:secret-server
run\:apps\:secret-server:
	@cd apps/secret-server && ENVIRONMENT=local SECRET_SERVER_ROLE=$${SECRET_SERVER_ROLE:-write} SECRET_SERVER_AUTH_MODE=dev SECRET_SERVER_ATTESTORS=$${SECRET_SERVER_ATTESTORS:-dev} GOWORK=off go run ./cmd/secret-server

SECRET_SERVER_INTEGRATION_PACKAGES := ./internal/database ./internal/fetch ./internal/secretstore ./internal/server ./internal/testdb ./cmd/secret-server
SECRET_SERVER_INTEGRATION_TESTS := ^Test(Integration|MigrateSIGTERM|StartupRejectsWrongPersistentKey|PostgresStartupAndReadiness|WrongKeyDoesNotStartServer|RunRejectsOccupiedPort|StartupClosesPoolWhenValidatorConstructionFails|RunBoundsDatabaseCleanup|FetchRuntimeRequiresAttestation|FetchRuntimeRequiresGCPRunnerRegistry|FetchStartupRejectsInvalidEndpoint|StartupWaitsForMigrationLock|CreateOverridesDatabaseQuery)$$
PHONY_TARGETS += _require-secret-test-database test\:apps\:secret-server\:integration
_require-secret-test-database:
	@test -n "$$SECRET_TEST_DATABASE_URL" || { echo "Set SECRET_TEST_DATABASE_URL to a disposable PostgreSQL server before running Secret Server integration tests." >&2; exit 1; }

test\:apps\:secret-server\:integration: _require-secret-test-database
	@cd apps/secret-server && GOWORK=off go test -race -count=1 $(SECRET_SERVER_INTEGRATION_PACKAGES) -run '$(SECRET_SERVER_INTEGRATION_TESTS)'

PHONY_TARGETS += test\:apps\:secret-server\:secret-list-api
test\:apps\:secret-server\:secret-list-api: _ensure-apps-deps
	@bash apps/secret-server/tests/secret-list-api.sh

PHONY_TARGETS += test\:apps\:secret-server\:credential-api
test\:apps\:secret-server\:credential-api:
	@NODE_PATH="$${NODE_PATH:-$(PROJECT_ROOT)/apps/node_modules}" node apps/secret-server/tests/credential-api.cjs


test\:apps:
	@$(MAKE) test:apps:infra
	@$(MAKE) test:apps:projects

PHONY_TARGETS += test\:apps\:projects
test\:apps\:projects: _ensure-apps-deps dev\:go
	@echo "🧪 Running apps workspace project tests..."
	# One project at a time: each project's test runner already takes every
	# core, and concurrent projects trip per-test timeouts on a loaded host.
	@cd apps && GOFLAGS=-tags=boxlite_dev yarn nx run-many --target=test --all --parallel=1 $(if $(FILTER),-- --testNamePattern '$(FILTER)',)

test\:rest\:inventory: _ensure-apps-deps
	@cd apps && yarn node ../scripts/test/rest/inventory.mjs

test\:rest\:cli:
	@bash scripts/test/rest/run_cli_matrix.sh "$${AUTH:-oidc}" "$${SCOPE:-smoke}"

test\:rest\:e2e:
	@cd apps/e2e || exit 1; status=0; \
	 BOXLITE_E2E_AUTH=$${AUTH:-api-key} python3 -m pytest cases/ -v $(PYTEST_FILTER) || status=$$?; \
	 if [ -n "$${BOXLITE_E2E_EXIT_FILE:-}" ]; then printf '%s\n' "$$status" > "$$BOXLITE_E2E_EXIT_FILE" || exit 1; fi; \
	 exit "$$status"

test\:rest\:report:
	@python3 scripts/test/rest/report.py

# Validate the production server against a real Rust REST client. Run
# SETUP_DONE=1 make test:e2e:serve:volume after preparing runtime artifacts.
PHONY_TARGETS += test\:e2e\:serve\:volume
test\:e2e\:serve\:volume:
	@echo "🧪 Starting boxlite serve and exercising volume REST CRUD..."
	@$(MAKE) test:integration:cli FILTER=volume_crud_over_rest

PHONY_TARGETS += build\:test\:rest test\:rest\:archive
build\:test\:rest:
	@cargo nextest archive -p boxlite-cli --test volumes_rest --archive-file target/volumes-rest.tar.zst

test\:rest\:archive:
	@cargo-nextest nextest run --archive-file target/volumes-rest.tar.zst --workspace-remap "$(PROJECT_ROOT)" --profile vm --no-tests=fail -E 'test(=volume_crud_over_rest)'

# Validate acceptance-client invocation without a running cloud or VM.
test\:e2e\:drivers:
	@cargo test --locked -p boxlite-e2e-rust $(CARGOTEST_FILTER)

# Installer-script smoke test: structural assertions on the rendered
# install.sh (atomic replace, integrity envelope, pinned-install trust
# tiers). Runs in a couple of seconds, no toolchain required beyond sh.
test\:install-script:
	@echo "🧪 Running installer script smoke test..."
	@bash scripts/release/test_install.sh

# ─── E2E: SDK → API → Runner → VM ───────────────────────────────────────────
export FILTER E2E_ARGS
E2E_STATE_DIR ?= $(PROJECT_ROOT)/target/e2e
E2E_PYTHON ?= $(PROJECT_ROOT)/.venv-e2e/bin/python
export E2E_PYTHON
# A command-line E2E_STATE_DIR must win over an inherited BOXLITE_E2E_STATE_DIR,
# or down would tear down the stale state dir while builds fill the new one.
ifeq ($(origin E2E_STATE_DIR),command line)
BOXLITE_E2E_STATE_DIR = $(E2E_STATE_DIR)
else
BOXLITE_E2E_STATE_DIR ?= $(E2E_STATE_DIR)
endif
export BOXLITE_E2E_STATE_DIR

test\:e2e\:setup:
	@python3 apps/e2e/local.py setup

test\:e2e\:up:
	@python3 apps/e2e/local.py up

test\:e2e\:down:
	@python3 apps/e2e/local.py down

test\:e2e\:doctor:
	@python3 apps/e2e/local.py doctor

test\:e2e\:status:
	@python3 apps/e2e/local.py status

test\:e2e:
	@python3 apps/e2e/local.py run

test\:e2e\:deps:
	@python3 apps/e2e/python_env.py "$(E2E_PYTHON)"

test\:e2e\:deps\:apps:
	@cd apps && corepack yarn install --immutable

test\:e2e\:deps\:node:
	@cd sdks/node && node scripts/check-lockfile.mjs && npm ci --no-audit --no-fund

test\:e2e\:build\:python:
	@"$(E2E_PYTHON)" -m uv pip install --python "$(E2E_PYTHON)" --no-deps --no-build-isolation --config-settings 'build-args=--locked --profile dev' --editable sdks/python


# Go's build cache does not track external CGO archives.
test\:e2e\:build\:runner:
	@python3 apps/e2e/build_runner.py "$(abspath $(E2E_STATE_DIR))"

test\:e2e\:build\:proxies:
	@mkdir -p "$(E2E_STATE_DIR)/bin"
	@cd apps/proxy && go build -o "$(abspath $(E2E_STATE_DIR))/bin/proxy" ./cmd/proxy
	@cd apps/image-service && go build -o "$(abspath $(E2E_STATE_DIR))/bin/registry-proxy" ./cmd/registry-proxy

test\:e2e\:build\:node:
	@cd sdks/node && npm run build:native -- -- --locked && npm run build

test\:e2e\:two-sided:
	@PR_REF=$${PR_REF:?must set PR_REF=<branch>} bash apps/e2e/two_sided.sh

# ─── Stress: deployed REST API ─────────────────────────────────────────────
test\:stress\:api-read:
	@command -v k6 >/dev/null 2>&1 || { echo "k6 is required. Install with: brew install k6"; exit 2; }
	@k6 run scripts/test/stress/api-read.k6.js

test\:stress\:api-read-local:
	@command -v k6 >/dev/null 2>&1 || { echo "k6 is required. Install with: brew install k6"; exit 2; }
	@BOXLITE_STRESS_START_RATE=$${BOXLITE_STRESS_START_RATE:-1} \
	BOXLITE_STRESS_RATE_1=$${BOXLITE_STRESS_RATE_1:-1} \
	BOXLITE_STRESS_RATE_2=$${BOXLITE_STRESS_RATE_2:-3} \
	BOXLITE_STRESS_RATE_3=$${BOXLITE_STRESS_RATE_3:-5} \
	BOXLITE_STRESS_STAGE_1=$${BOXLITE_STRESS_STAGE_1:-20s} \
	BOXLITE_STRESS_STAGE_2=$${BOXLITE_STRESS_STAGE_2:-20s} \
	BOXLITE_STRESS_STAGE_3=$${BOXLITE_STRESS_STAGE_3:-20s} \
	BOXLITE_STRESS_RAMP_DOWN=$${BOXLITE_STRESS_RAMP_DOWN:-5s} \
	BOXLITE_STRESS_PREALLOCATED_VUS=$${BOXLITE_STRESS_PREALLOCATED_VUS:-10} \
	BOXLITE_STRESS_MAX_VUS=$${BOXLITE_STRESS_MAX_VUS:-30} \
	BOXLITE_STRESS_P95_MS=$${BOXLITE_STRESS_P95_MS:-2500} \
	BOXLITE_STRESS_P99_MS=$${BOXLITE_STRESS_P99_MS:-4000} \
	k6 run --summary-trend-stats 'avg,min,med,p(90),p(95),p(99),max' scripts/test/stress/api-read.k6.js

test\:stress\:api-create-box:
	@command -v k6 >/dev/null 2>&1 || { echo "k6 is required. Install with: brew install k6"; exit 2; }
	@k6 run --summary-trend-stats 'avg,min,med,p(90),p(95),p(99),max' scripts/test/stress/api-create-box.k6.js

test\:stress\:api-create-box-local:
	@command -v k6 >/dev/null 2>&1 || { echo "k6 is required. Install with: brew install k6"; exit 2; }
	@BOXLITE_STRESS_START_RATE=$${BOXLITE_STRESS_START_RATE:-0.02} \
	BOXLITE_STRESS_RATE_1=$${BOXLITE_STRESS_RATE_1:-0.05} \
	BOXLITE_STRESS_RATE_2=$${BOXLITE_STRESS_RATE_2:-0.1} \
	BOXLITE_STRESS_RATE_3=$${BOXLITE_STRESS_RATE_3:-0.1} \
	BOXLITE_STRESS_STAGE_1=$${BOXLITE_STRESS_STAGE_1:-30s} \
	BOXLITE_STRESS_STAGE_2=$${BOXLITE_STRESS_STAGE_2:-1m} \
	BOXLITE_STRESS_STAGE_3=$${BOXLITE_STRESS_STAGE_3:-1m} \
	BOXLITE_STRESS_RAMP_DOWN=$${BOXLITE_STRESS_RAMP_DOWN:-20s} \
	BOXLITE_STRESS_PREALLOCATED_VUS=$${BOXLITE_STRESS_PREALLOCATED_VUS:-2} \
	BOXLITE_STRESS_MAX_VUS=$${BOXLITE_STRESS_MAX_VUS:-5} \
	BOXLITE_STRESS_P95_MS=$${BOXLITE_STRESS_P95_MS:-45000} \
	BOXLITE_STRESS_P99_MS=$${BOXLITE_STRESS_P99_MS:-60000} \
	k6 run --summary-trend-stats 'avg,min,med,p(90),p(95),p(99),max' scripts/test/stress/api-create-box.k6.js

test\:stress\:api-vm-lifecycle:
	@command -v k6 >/dev/null 2>&1 || { echo "k6 is required. Install with: brew install k6"; exit 2; }
	@k6 run --summary-trend-stats 'avg,min,med,p(90),p(95),p(99),max' scripts/test/stress/api-vm-lifecycle.k6.js

test\:stress\:api-vm-lifecycle-local:
	@command -v k6 >/dev/null 2>&1 || { echo "k6 is required. Install with: brew install k6"; exit 2; }
	@BOXLITE_STRESS_RUNNER_CPUS=$${BOXLITE_STRESS_RUNNER_CPUS:-8} \
	BOXLITE_STRESS_VM_LIMIT=$${BOXLITE_STRESS_VM_LIMIT:-2} \
	BOXLITE_STRESS_VUS=$${BOXLITE_STRESS_VUS:-2} \
	BOXLITE_STRESS_DURATION=$${BOXLITE_STRESS_DURATION:-1m} \
	BOXLITE_STRESS_HOLD_SECONDS=$${BOXLITE_STRESS_HOLD_SECONDS:-20} \
	BOXLITE_STRESS_GRACEFUL_STOP=$${BOXLITE_STRESS_GRACEFUL_STOP:-2m} \
	BOXLITE_STRESS_P95_MS=$${BOXLITE_STRESS_P95_MS:-60000} \
	BOXLITE_STRESS_P99_MS=$${BOXLITE_STRESS_P99_MS:-90000} \
	k6 run --summary-trend-stats 'avg,min,med,p(90),p(95),p(99),max' scripts/test/stress/api-vm-lifecycle.k6.js

PHONY_TARGETS += plugin-boxlite-force
PLUGIN_PYTHON ?= python3
plugin-boxlite-force:

test\:unit\:plugins: plugin-boxlite-force
	@PYTHONDONTWRITEBYTECODE=1 $(PLUGIN_PYTHON) -m unittest discover -s tests/plugins -p 'test_*.py'

# Explicit-engine milestone matrices. The facade configures every new Box, including
# literal BoxOptions and recovery subprocesses; normal test runs remain krun.
PHONY_TARGETS += test\:integration\:vmm\:m2 test\:integration\:vmm\:m2\:run test\:integration\:vmm\:m2\:list
PHONY_TARGETS += test\:integration\:vmm\:m3 test\:integration\:vmm\:m3\:run test\:integration\:vmm\:m3\:list
M2_TEST_SUITES := lifecycle shutdown detach recovery exec_options exec_user run_main_command resize_tty zygote_integration copy snapshot clone_export_import network gvproxy_backend network_spec copy_ownership execution_shutdown
M3_TEST_SUITES := copy_ownership mount_security secret_substitution security_enforcement network_spec volume_matrix container_cgroup_limits
ENGINE ?= native
# Runtime mount scenarios assert the native engine, so they join M3 only under ENGINE=native.
test\:integration\:vmm\:m2: MATRIX = m2
test\:integration\:vmm\:m3: MATRIX = m3
test\:integration\:vmm\:m2 test\:integration\:vmm\:m2\:run test\:integration\:vmm\:m2\:list: MATRIX_TEST_SUITES = $(M2_TEST_SUITES)
test\:integration\:vmm\:m3 test\:integration\:vmm\:m3\:run test\:integration\:vmm\:m3\:list: MATRIX_TEST_SUITES = $(M3_TEST_SUITES) $(if $(filter native,$(ENGINE)),runtime_mounts)
MATRIX_TEST_ARGS = -p boxlite --features krun,gvproxy,native $(foreach suite,$(MATRIX_TEST_SUITES),--test $(suite)) --run-ignored all --profile vm $(NEXTEST_FILTER)

test\:integration\:vmm\:m2 test\:integration\:vmm\:m3: _ensure-kvm _ensure-vmm-kernel $(if $(SETUP_DONE),,runtime\:debug)
	@ENGINE='$(ENGINE)' MATRIX_MAKE='$(MAKE)' bash "$(SCRIPT_DIR)/test/vmm-matrix.sh" '$(MATRIX)' $(MATRIX_TEST_SUITES)

test\:integration\:vmm\:m2\:list test\:integration\:vmm\:m3\:list:
	@cargo nextest list $(MATRIX_TEST_ARGS) --message-format json

test\:integration\:vmm\:m2\:run test\:integration\:vmm\:m3\:run:
	@cargo nextest run $(MATRIX_TEST_ARGS) --no-fail-fast --retries 0 --success-output final

PHONY_TARGETS += test\:apps\:cloud-app-supervisor

test\:apps\:cloud-app-supervisor:
	@$(MAKE) -C apps/cloud-app-supervisor test

# Exercise nested KVM (hypervisor, VMM, and Native box) without downloading an OCI image.
PHONY_TARGETS += test\:integration\:vmm\:nested
test\:integration\:vmm\:nested: _ensure-kvm _ensure-vmm-kernel $(if $(SETUP_DONE),,runtime\:debug)
	@mkdir -p target/vmm/nested
	$(CC) -static -O2 -o target/vmm/nested/probe src/boxlite/tests/native_nested/probe.c src/boxlite/src/kvm_smoke.c
	RUSTFLAGS="-C target-feature=+crt-static -C relocation-model=static" cargo build -p boxlite-vmm --example nested_linux --target x86_64-unknown-linux-gnu
	python3 src/boxlite/tests/native_nested/bundle.py target/vmm/nested/probe target/vmm/nested/image target/x86_64-unknown-linux-gnu/debug/examples/nested_linux "$(VMM_KERNEL)"
	@cargo test -p boxlite-hypervisor -p boxlite-vmm --lib --no-run
	@cargo test -p boxlite --features native --test native_nested --no-run
	timeout 60s cargo test -p boxlite-hypervisor --lib -- kvm_nested_vcpu_round_trips_and_rejects_missing_nested_state --ignored --test-threads=1 --nocapture
	timeout 60s cargo test -p boxlite-vmm --lib -- snapshot::tests::restore::nested_kvm_export_restore_and_reexport --ignored --test-threads=1 --nocapture
	NESTED_BUNDLE="$(CURDIR)/target/vmm/nested/image" timeout 180s cargo test -p boxlite --features native --test native_nested -- --ignored --test-threads=1 --nocapture

# Keep the Runner and any orphaned VM descendants in a disposable user unit.
PHONY_TARGETS += test\:e2e\:runner-logs
test\:e2e\:runner-logs: _ensure-infra-deps
	@systemd-run --user --wait --collect --pipe --same-dir --property=RuntimeMaxSec=180 \
		--setenv=PATH --setenv=RUNNER_LOG_IMAGE --setenv=INSECURE_REGISTRIES \
		./apps/infra/node_modules/.bin/tsx --test apps/infra/mdeploy/tests/runner-logs.test.ts

PHONY_TARGETS += test\:telemetry
test\:telemetry: test\:telemetry\:client

PHONY_TARGETS += test\:telemetry\:client
test\:telemetry\:client:
	@cargo test -p boxlite --no-default-features --features rest --test telemetry_usage --test telemetry_runtime

PHONY_TARGETS += test\:telemetry\:latency
test\:telemetry\:latency:
	@BOXLITE_DEPS_STUB=1 cargo test --release -p boxlite --no-default-features --features rest --test telemetry_usage -- --ignored --exact latency_budget --nocapture

PHONY_TARGETS += test\:apps\:box-metric-collector build\:box-metric-collector
test\:apps\:box-metric-collector:
	@cd apps/otel-collector/exporter && go test ./boxmetric

build\:box-metric-collector:
	@mkdir -p apps/dist/apps/otel-collector
	@cd apps && GOWORK=off go run -mod=mod go.opentelemetry.io/collector/cmd/builder@v0.144.0 --config otel-collector/builder-config.yaml
