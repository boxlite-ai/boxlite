PHONY_TARGETS += kernel\:dind test\:docker\:dind fmt\:docker lint\:docker

DIND_FIRMWARE_DIR ?= $(PROJECT_ROOT)/.apps-local/firmware-dind
DIND_BUILD_ARGS ?=
DOCKER_ACCEPTANCE_ARGS ?=
DOCKER_PYTHON ?= .venv/bin/python
DOCKER_RUFF ?= .venv/bin/ruff

kernel\:dind: _ensure-python-deps
	@.venv/bin/python scripts/build/prepare_dind_firmware.py "$(DIND_FIRMWARE_DIR)" $(DIND_BUILD_ARGS)

test\:docker\:dind:
	@$(DOCKER_PYTHON) tests/docker/acceptance.py $(DOCKER_ACCEPTANCE_ARGS)

PHONY_TARGETS += test\:integration\:vmm\:dind test\:docker\:worker
test\:docker\:worker:
	@$(DOCKER_PYTHON) -m unittest discover -s tests/docker -p test_native_worker.py

NATIVE_DIND_TARGET = $(if $(CARGO_TARGET_DIR),$(abspath $(CARGO_TARGET_DIR)),$(PROJECT_ROOT)/target)
test\:integration\:vmm\:dind: _ensure-kvm _ensure-vmm-kernel $(if $(SETUP_DONE),,runtime\:debug)
	@cargo test -p boxlite --features native --example native_dind_worker
	@cargo build -p boxlite --features native --example native_dind_worker
	@VMM_KERNEL="$(VMM_KERNEL)" $(DOCKER_PYTHON) tests/docker/acceptance.py \
		--runner-a local --root "$(PROJECT_ROOT)" --runtime-dir "$(NATIVE_DIND_TARGET)/debug/runtime" \
		--native-worker "$(NATIVE_DIND_TARGET)/debug/examples/native_dind_worker" \
		--output "$(NATIVE_DIND_TARGET)/native-dind" $(DOCKER_ACCEPTANCE_ARGS)

fmt\:docker:
	@$(DOCKER_RUFF) format scripts/build/prepare_dind_firmware.py tests/scripts/test_linux_firmware_source.py tests/scripts/test_macos_firmware_source.py tests/docker

lint\:docker:
	@$(DOCKER_RUFF) check scripts/build/prepare_dind_firmware.py tests/scripts/test_linux_firmware_source.py tests/scripts/test_macos_firmware_source.py tests/docker
	@bash -n scripts/build/build-dind-kernel.sh
