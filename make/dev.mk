PHONY_TARGETS += _ensure-python-deps _ensure-node-deps _ensure-apps-deps
PHONY_TARGETS += build\:e2e\:drivers build\:e2e\:quickstart
PHONY_TARGETS += build\:e2e\:release-drivers

# Ensure Python venv exists (lightweight, no package install).
_ensure-python-deps:
	@if [ ! -d .venv ]; then \
		echo "📦 Creating virtual environment..."; \
		python3 -m venv .venv || { echo "❌ Failed to create virtual environment"; exit 1; }; \
	fi
	@. .venv/bin/activate && pip install -q uv && (cd sdks/python && uv pip install --group dev --group sync)

# Ensure Node SDK dependencies are installed (lightweight, no build).
_ensure-node-deps:
	@if [ ! -d sdks/node/node_modules ]; then \
		echo "📦 Installing Node SDK dependencies..."; \
		cd sdks/node && npm install --silent; \
	fi

# Ensure the apps/ yarn workspace (NestJS control plane etc.) is installed.
# apps/yarn.lock is gitignored, so a fresh tree has none — and Yarn 4 then
# walks up to the repo-root package.json and refuses ("not part of the
# project"). Seeding an empty apps/yarn.lock makes Yarn treat apps/ as its
# own project (per Yarn's own guidance), then a plain install populates it.
# Plain install (not --immutable) mirrors _ensure-node/python-deps and
# bootstraps the lockfile.
_ensure-apps-deps:
	@if [ ! -d apps/node_modules ] || [ ! -f apps/yarn.lock ]; then \
		echo "📦 Installing apps workspace dependencies (yarn)..."; \
		cd apps && { [ -f yarn.lock ] || : > yarn.lock; } && yarn install; \
	fi

# Build wheel locally with maturin + embedded runtime
dev\:python: $(if $(SETUP_DONE),,runtime\:debug) _ensure-python-deps
	@echo "🔨 Building wheel with maturin (embedded-runtime)..."
	@. .venv/bin/activate && pip install -q maturin && cd sdks/python && maturin develop --uv

dev\:c: $(if $(SETUP_DONE),,runtime\:debug)
	@echo "🔨 Building C SDK (debug)..."
	@cargo build -p boxlite-c
	@echo "✅ C SDK built:"
	@echo "   Library: target/debug/libboxlite.{dylib,so,a}"
	@echo "   Header:  sdks/c/include/boxlite.h"

# Blood confines package C sources to their own headers. Build against the
# generated SDK header here so downloaded packages only need the libraries.
BLOOD_LIB_DIR := $(abspath $(or $(CARGO_TARGET_DIR),$(PROJECT_ROOT)/target))/debug
dev\:blood: dev\:c
	@MACOSX_DEPLOYMENT_TARGET="$${MACOSX_DEPLOYMENT_TARGET:-15.0}" $(CC) -std=c11 -O2 -fPIC \
		-Isdks/c/include -c sdks/blood/bridge.c -o "$(BLOOD_LIB_DIR)/boxlite_blood.o"
	@$(AR) rcs "$(BLOOD_LIB_DIR)/libboxlite_blood.a" "$(BLOOD_LIB_DIR)/boxlite_blood.o"

# Build Node.js SDK locally with napi-rs (debug mode)
dev\:node: $(if $(SETUP_DONE),,runtime\:debug)
	@cd sdks/node && npm install --silent && npm run build:native && npm run build
	@echo "📦 Linking SDK to examples..."
	@cd examples/node && npm install --silent
	@echo "✅ Node.js SDK built and linked to examples"

GO_DEBUG_DIR = $(abspath $(or $(CARGO_TARGET_DIR),$(PROJECT_ROOT)/target))/debug
GO_DEV_TAGS = boxlite_dev
ifneq ($(strip $(CARGO_TARGET_DIR)),)
GO_DEV_TAGS = boxlite_dev,boxlite_external_archive
GO_DEV_ENV = CGO_LDFLAGS='$(CGO_LDFLAGS) "$(GO_DEBUG_DIR)/libboxlite.a"'
endif

# Build Go SDK locally (debug mode, static linking)
dev\:go: $(if $(SETUP_DONE),,runtime\:debug)
	@$(MAKE) build:go:archive
	@cd sdks/go && $(GO_DEV_ENV) go build -tags $(GO_DEV_TAGS) ./...
	@echo "✅ Go SDK built. You can now run: cd sdks/go && go test -tags boxlite_dev -v ./..."

PHONY_TARGETS += build\:go\:archive
build\:go\:archive:
	@cargo build -p boxlite-c $(GO_CARGO_FEATURES)
	@bash $(SCRIPT_DIR)/build/fix-go-symbols.sh "$(GO_DEBUG_DIR)/libboxlite.a"

# Native REST acceptance clients. SETUP_DONE=1 with BOXLITE_DEPS_STUB=1
# uses the same cloud-only build mode as e2e-cloud; no local VM is needed.
build\:e2e\:drivers: dev\:go
	@mkdir -p target/e2e
	$(CC) -std=c11 -Wall -Wextra -Werror -Isdks/c/include apps/e2e/sdks/c/e2e_domains.c -Ltarget/debug -lboxlite -Wl,-rpath,$(PROJECT_ROOT)/target/debug -o target/e2e/domain-c
	@cd sdks/go && $(GO_DEV_ENV) go build -tags $(GO_DEV_TAGS) -o ../../target/e2e/domain-go ../../apps/e2e/sdks/go/e2e_domains.go
	@cd sdks/go && $(GO_DEV_ENV) go build -tags $(GO_DEV_TAGS) -o ../../target/e2e/box-go ../../apps/e2e/sdks/go/e2e_box.go
	@cargo build --locked -p boxlite-e2e-rust --bin domain-rust --bin exists-rust

# Release drivers and Quickstart use the SDKs staged by the Cloud workflow.
E2E_RELEASE_ROOT := $(PROJECT_ROOT)/target/e2e-release
E2E_RELEASE_C_SDK := $(PROJECT_ROOT)/target/e2e-c-sdk
E2E_RELEASE_RUST_TARGET := $(PROJECT_ROOT)/target/e2e-release-rust
QUICKSTART_DIR := $(PROJECT_ROOT)/target/e2e/quickstart
QUICKSTART_CLIENTS ?= source

QUICKSTART_SDK_ROOT := $(PROJECT_ROOT)
QUICKSTART_C_INCLUDE := $(PROJECT_ROOT)/sdks/c/include
QUICKSTART_C_LIB := $(GO_DEBUG_DIR)
QUICKSTART_GO_ENV := $(GO_DEV_ENV)
QUICKSTART_GO_FLAGS := -tags $(GO_DEV_TAGS)
QUICKSTART_RUST_TARGET := $(abspath $(GO_DEBUG_DIR)/..)
ifeq ($(QUICKSTART_CLIENTS),release)
QUICKSTART_SDK_ROOT := $(E2E_RELEASE_ROOT)
QUICKSTART_C_INCLUDE := $(E2E_RELEASE_C_SDK)/include
QUICKSTART_C_LIB := $(E2E_RELEASE_C_SDK)/lib
QUICKSTART_GO_ENV :=
QUICKSTART_GO_FLAGS :=
QUICKSTART_RUST_TARGET := $(E2E_RELEASE_RUST_TARGET)
else ifneq ($(QUICKSTART_CLIENTS),source)
$(error QUICKSTART_CLIENTS must be source or release)
endif

build\:e2e\:quickstart:
	@node apps/e2e/render_quickstart.cjs "$(QUICKSTART_DIR)" "$(QUICKSTART_SDK_ROOT)/src/boxlite"
	@mkdir -p "$(QUICKSTART_DIR)/node_modules/@boxlite-ai"
	@ln -sfn "$(PROJECT_ROOT)/sdks/node" "$(QUICKSTART_DIR)/node_modules/@boxlite-ai/boxlite"
	$(CC) -std=c11 -pthread -I"$(QUICKSTART_C_INCLUDE)" "$(QUICKSTART_DIR)/main.c" -L"$(QUICKSTART_C_LIB)" -lboxlite \
		-Wl,-rpath,"$(QUICKSTART_C_LIB)" -o "$(QUICKSTART_DIR)/quickstart-c"
	@cd "$(QUICKSTART_SDK_ROOT)/sdks/go" && $(QUICKSTART_GO_ENV) go build -ldflags='-s -w' $(QUICKSTART_GO_FLAGS) \
		-o "$(QUICKSTART_DIR)/quickstart-go" "$(QUICKSTART_DIR)/main.go"
	@cp "$(QUICKSTART_SDK_ROOT)/Cargo.lock" "$(QUICKSTART_DIR)/Cargo.lock"
	@cargo build --manifest-path "$(QUICKSTART_DIR)/Cargo.toml" --target-dir "$(QUICKSTART_RUST_TARGET)"
	@cp "$(QUICKSTART_RUST_TARGET)/debug/quickstart-rust" "$(QUICKSTART_DIR)/quickstart-rust"

# The workflow checks out the selected release separately. Driver sources stay
# current, while headers, native libraries and SDK implementations come from it.
build\:e2e\:release-drivers:
	@mkdir -p target/e2e target/debug "$(E2E_RELEASE_ROOT)/sdks/go/include" "$(E2E_RELEASE_ROOT)/apps/e2e/sdks/rust"
	@cp "$(E2E_RELEASE_C_SDK)/lib/libboxlite.a" "$(E2E_RELEASE_ROOT)/sdks/go/"
	@cp "$(E2E_RELEASE_C_SDK)/include/boxlite.h" "$(E2E_RELEASE_ROOT)/sdks/go/include/"
	$(CC) -std=c11 -Wall -Wextra -Werror -I"$(E2E_RELEASE_C_SDK)/include" apps/e2e/sdks/c/e2e_domains.c -L"$(E2E_RELEASE_C_SDK)/lib" -lboxlite -Wl,-rpath,"$(E2E_RELEASE_C_SDK)/lib" -o target/e2e/domain-c
	@cd "$(E2E_RELEASE_ROOT)/sdks/go" && go build -o "$(PROJECT_ROOT)/target/e2e/domain-go" "$(PROJECT_ROOT)/apps/e2e/sdks/go/e2e_domains.go"
	@cd "$(E2E_RELEASE_ROOT)/sdks/go" && go build -o "$(PROJECT_ROOT)/target/e2e/box-go" "$(PROJECT_ROOT)/apps/e2e/sdks/go/e2e_box.go"
	@cp apps/e2e/sdks/rust/Cargo.toml apps/e2e/sdks/rust/e2e_domains.rs apps/e2e/sdks/rust/e2e_exists.rs "$(E2E_RELEASE_ROOT)/apps/e2e/sdks/rust/"
	@cd "$(E2E_RELEASE_ROOT)" && CARGO_TARGET_DIR="$(E2E_RELEASE_RUST_TARGET)" cargo build --locked -p boxlite-e2e-rust --bin domain-rust --bin exists-rust
	@cp "$(E2E_RELEASE_RUST_TARGET)/debug/domain-rust" target/debug/domain-rust
	@cp "$(E2E_RELEASE_RUST_TARGET)/debug/exists-rust" target/debug/exists-rust
