PHONY_TARGETS += fmt lint clippy clippy\:vmm lint\:apps fmt\:apps fmt\:check\:apps fmt\:apps\:proxy
PHONY_TARGETS += audit\:apps

# Match mbuild publication's production dependency gate without installing packages.
audit\:apps:
	@cd apps && corepack yarn npm audit --severity high --environment production

clippy\:vmm:
	@cargo clippy -p boxlite-hypervisor -p boxlite-vmm --all-targets -- -D warnings

# Smart format and lint cover only changed components. For apps they receive
# the branch's changed TypeScript files, because the workspace-wide runs also
# rewrite or report files a commit did not touch.
prettier_files = $(if $(filter apps,$(1)),FILES="$(CHANGED_PRETTIER_FILES)")
apps_files = $(if $(filter apps,$(1)),FILES="$(CHANGED_APPS_FILES)")

# Smart format: only format changed components.
fmt:
ifeq ($(FMT_COMPONENTS),)
	@echo "📋 No changed components — skipping formatting."
	@echo "   (Use 'make fmt:all' to format everything)"
else
	@echo "📋 Formatting changed components: $(FMT_COMPONENTS)"
	@$(foreach comp,$(FMT_COMPONENTS),$(MAKE) fmt:$(comp) $(call prettier_files,$(comp)) &&) true
	@echo "✅ Formatting complete"
endif

# Format all supported language surfaces unconditionally.
fmt\:all:
	@$(MAKE) fmt:rust
	@$(MAKE) fmt:python
	@$(MAKE) fmt:node
	@$(MAKE) fmt:c
	@$(MAKE) fmt:go
	@$(MAKE) fmt:apps
	@echo "✅ Formatting complete"

# Smart format check: only check changed components.
fmt\:check:
ifeq ($(FMT_COMPONENTS),)
	@echo "📋 No changed components — skipping format checks."
	@echo "   (Use 'make fmt:check:all' to check everything)"
else
	@echo "📋 Checking formatting for changed components: $(FMT_COMPONENTS)"
	@$(foreach comp,$(FMT_COMPONENTS),$(MAKE) fmt:check:$(comp) $(call prettier_files,$(comp)) &&) true
	@echo "✅ Formatting checks passed"
endif

# Check formatting for all supported language surfaces unconditionally.
fmt\:check\:all:
	@$(MAKE) fmt:check:rust
	@$(MAKE) fmt:check:python
	@$(MAKE) fmt:check:node
	@$(MAKE) fmt:check:c
	@$(MAKE) fmt:check:go
	@$(MAKE) fmt:check:apps
	@echo "✅ Formatting checks passed"

fmt\:rust:
	@echo "🔧 Formatting Rust code..."
	@cargo fmt --all

fmt\:check\:rust:
	@echo "🔍 Checking Rust formatting..."
	@cargo fmt --all -- --check

fmt\:python: _ensure-python-deps
	@echo "🔧 Formatting Python SDK..."
	@. .venv/bin/activate && cd sdks/python && ruff format .

fmt\:check\:python: _ensure-python-deps
	@echo "🔍 Checking Python SDK formatting..."
	@. .venv/bin/activate && cd sdks/python && ruff format --check .

fmt\:node: _ensure-node-deps
	@echo "🔧 Formatting Node SDK..."
	@cd sdks/node && npm run format

fmt\:check\:node: _ensure-node-deps
	@echo "🔍 Checking Node SDK formatting..."
	@cd sdks/node && npm run format:check

fmt\:c:
	@echo "🔧 Formatting C SDK..."
	@CLANG_FORMAT="$$(command -v clang-format || true)"; \
	if [ -z "$$CLANG_FORMAT" ] && [ -x "/opt/homebrew/opt/llvm/bin/clang-format" ]; then \
		CLANG_FORMAT="/opt/homebrew/opt/llvm/bin/clang-format"; \
	fi; \
	if [ -z "$$CLANG_FORMAT" ]; then \
		echo "❌ clang-format not found. Install LLVM/clang-format to format C SDK files."; \
		exit 1; \
	fi; \
	"$$CLANG_FORMAT" -i sdks/c/tests/*.c

fmt\:check\:c:
	@echo "🔍 Checking C SDK formatting..."
	@CLANG_FORMAT="$$(command -v clang-format || true)"; \
	if [ -z "$$CLANG_FORMAT" ] && [ -x "/opt/homebrew/opt/llvm/bin/clang-format" ]; then \
		CLANG_FORMAT="/opt/homebrew/opt/llvm/bin/clang-format"; \
	fi; \
	if [ -z "$$CLANG_FORMAT" ]; then \
		echo "❌ clang-format not found. Install LLVM/clang-format to check C SDK formatting."; \
		exit 1; \
	fi; \
	"$$CLANG_FORMAT" --dry-run --Werror sdks/c/tests/*.c

# Format the apps/ workspace via the repo's own blessed script
# (nx run-many format + root-level prettier over TS/JSON/YAML). FILES limits a
# run to listed paths relative to apps/; an empty FILES has nothing to format.
fmt\:apps: _ensure-apps-deps
ifeq ($(origin FILES),undefined)
	@echo "🔧 Formatting apps workspace..."
	@cd apps && yarn format
else ifneq ($(FILES),)
	@cd apps && yarn prettier --write $(FILES)
else
	@echo "📋 No changed prettier-formatted apps files — skipping apps formatting."
endif

fmt\:apps\:proxy:
	@cd apps/proxy && gofmt -w .

# apps/ mixes prettier and `go fmt` per project, so the check runs the formatter itself and
# fails when it changes any apps file. Hashing each modified file before and after keeps it
# usable on a dirty tree; CI runs it on a clean checkout. FILES limits the check like
# fmt:apps, and compares without writing.
fmt\:check\:apps: _ensure-apps-deps
ifeq ($(origin FILES),undefined)
	@echo "🔍 Checking apps workspace formatting..."
	@snapshot() { git diff --name-only -- apps | while read -r f; do \
		[ -f "$$f" ] && echo "$$(git hash-object "$$f") $$f"; done | sort; }; \
	before="$$(snapshot)"; \
	$(MAKE) --no-print-directory fmt:apps || exit 1; \
	changed="$$(comm -3 <(printf '%s\n' "$$before" | grep -v '^$$') <(snapshot) \
		| tr -d '\t' | cut -d' ' -f2- | sort -u)"; \
	if [ -n "$$changed" ]; then \
		echo "❌ make fmt:apps reformatted these files; commit the result:"; \
		echo "$$changed"; \
		exit 1; \
	fi
else ifneq ($(FILES),)
	@cd apps && yarn prettier --check $(FILES)
else
	@echo "📋 No changed prettier-formatted apps files — skipping apps format check."
endif

# Smart lint: only lint changed components.
lint:
ifeq ($(FMT_COMPONENTS),)
	@echo "📋 No changed components — skipping lint checks."
	@echo "   (Use 'make lint:all' to lint everything)"
else
	@echo "📋 Linting changed components: $(FMT_COMPONENTS)"
	@$(foreach comp,$(FMT_COMPONENTS),$(MAKE) lint:$(comp) $(call apps_files,$(comp)) &&) true
	@echo "✅ Lint checks passed"
endif

# Lint all supported language surfaces unconditionally.
lint\:all:
	@$(MAKE) lint:rust
	@$(MAKE) lint:python
	@$(MAKE) lint:node
	@$(MAKE) lint:c
	@$(MAKE) lint:go
	@$(MAKE) lint:apps
	@echo "✅ Lint checks passed"

# Safe autofix path: fix apps lint, format, fix Python lint, then verify all lint checks.
# Apps autofix runs before the formatter so its edits get formatted, and it prunes
# eslint-suppressions.json entries that no longer occur. The changed-files
# formatter does not visit that file, and ESLint rewrites it without its final
# newline, so the autofix formats it itself.
lint\:fix:
	@if echo "$(FMT_COMPONENTS)" | grep -q 'apps'; then \
		echo "🔧 Autofixing apps lint issues..."; \
		$(MAKE) _ensure-apps-deps && cd apps && yarn nx show projects >/dev/null && yarn lint:fix && \
			yarn prettier --write eslint-suppressions.json; \
	fi
	@$(MAKE) fmt
	@if echo "$(FMT_COMPONENTS)" | grep -q 'python'; then \
		echo "🔧 Autofixing Python SDK lint issues..."; \
		. .venv/bin/activate && cd sdks/python && ruff check --fix .; \
	fi
	@$(MAKE) lint

# Lint the apps/ workspace TypeScript via the repo's own blessed script
# (eslint "**/*.{ts,tsx}"). `nx show projects` builds the project graph first:
# without it, @nx/enforce-module-boundaries skips itself and passes. FILES limits
# a run to listed paths relative to apps/; an empty FILES has nothing to lint.
lint\:apps: _ensure-apps-deps
ifeq ($(origin FILES),undefined)
	@echo "🔍 Linting apps workspace (TypeScript)..."
	@cd apps && yarn nx show projects >/dev/null && yarn lint:ts
	@echo "✅ apps workspace lint passed"
else ifneq ($(FILES),)
	@echo "🔍 Linting apps TypeScript files: $(FILES)"
	@cd apps && yarn nx show projects >/dev/null && yarn eslint --flag v10_config_lookup_from_file --max-warnings 0 $(FILES)
else
	@echo "📋 No changed apps TypeScript files — skipping apps lint."
endif

lint\:rust:
	@$(MAKE) clippy

lint\:python: _ensure-python-deps
	@echo "🔍 Linting Python SDK..."
	@. .venv/bin/activate && cd sdks/python && ruff check .
	@echo "🔍 Checking Python SDK dependency policy..."
	@. .venv/bin/activate && cd sdks/python && python -c "import sys; tomllib = __import__('tomllib') if sys.version_info >= (3, 11) else __import__('tomli'); config=tomllib.load(open('pyproject.toml','rb')); deps=config.get('project',{}).get('dependencies',[]); (print(f'ERROR: pyproject.toml has required dependencies: {deps}') or print('Move dependencies to [project.optional-dependencies] instead.') or sys.exit(1)) if deps else print('✓ No required dependencies')"

lint\:node: _ensure-node-deps
	@echo "🔍 Checking Node SDK lockfile..."
	@cd sdks/node && node scripts/check-lockfile.mjs
	@echo "🔍 Checking Node SDK native import boundary..."
	@if rg -n "from ['\"]\\.\\./native/|import\\(['\"]\\.\\./native/" \
		sdks/node/lib --glob '*.ts' --glob '!native.ts'; then \
		echo ""; \
		echo "❌ Checked-in Node TypeScript must not import ../native/ outside lib/native.ts."; \
		exit 1; \
	fi
	@echo "🔍 Linting Node SDK (TypeScript type check)..."
	@cd sdks/node && npx tsc --noEmit

lint\:c:
	@echo "🔍 Linting C SDK..."
	@# Banned unsafe C functions — platform-independent check.
	@# macOS clang-tidy skips DeprecatedOrUnsafeBufferHandling (no Annex K),
	@# so this grep catches memcpy/memset/sprintf/strcpy etc. on all platforms.
	@if grep -rn 'memcpy\|memmove\|memset\|sprintf\b\|strcat\|strcpy\|gets\b\|strtok' \
		--include='*.c' sdks/c/tests/ sdks/c/src/ 2>/dev/null | \
		grep -v '// NOLINT' ; then \
		echo ""; \
		echo "❌ Banned unsafe C functions found above."; \
		echo "   Use bounded alternatives (= {0} init, char loops, strlcpy, snprintf)."; \
		echo "   Add '// NOLINT' comment to suppress if intentional."; \
		exit 1; \
	fi
	@CLANG_TIDY="$$(command -v clang-tidy || true)"; \
	if [ -z "$$CLANG_TIDY" ] && [ -x "/opt/homebrew/opt/llvm/bin/clang-tidy" ]; then \
		CLANG_TIDY="/opt/homebrew/opt/llvm/bin/clang-tidy"; \
	fi; \
	if [ -z "$$CLANG_TIDY" ]; then \
		echo "❌ clang-tidy not found. Install LLVM/clang-tidy to lint C SDK files."; \
		exit 1; \
	fi; \
	for file in sdks/c/tests/*.c; do \
		"$$CLANG_TIDY" --warnings-as-errors='*' "$$file" -- -std=c11 -D_XOPEN_SOURCE=700 -Isdks/c/include || exit 1; \
	done

fmt\:go:
	@cd apps/libs/common-go && gofmt -w pkg/featureusage
	@echo "🔧 Formatting Go code..."
	@cd sdks/go && gofmt -w .
	@cd src/deps/libgvproxy-sys/gvproxy-bridge && gofmt -w .
	@cd apps/image-service && go fmt ./...
	@cd apps/runner && gofmt -w .
	@$(MAKE) fmt:apps:secret-server

PHONY_TARGETS += fmt\:apps\:secret-server lint\:apps\:secret-server
fmt\:apps\:secret-server:
	@cd apps/secret-server && gofmt -w .

lint\:apps\:secret-server:
	@cd apps/secret-server && GOWORK=off go vet ./...
	@cd apps/secret-server && test -z "$$(gofmt -l .)" || (gofmt -l . && exit 1)

fmt\:proxy:
	@cd apps/proxy && gofmt -w pkg/proxy

fmt\:check\:go:
	@echo "🔍 Checking Go formatting..."
	@cd sdks/go && test -z "$$(gofmt -l .)" || (gofmt -l . && exit 1)
	@cd src/deps/libgvproxy-sys/gvproxy-bridge && \
		test -z "$$(gofmt -l .)" || (gofmt -l . && exit 1)
	@cd apps/image-service && test -z "$$(gofmt -l .)" || (gofmt -l . && exit 1)
	@cd apps/secret-server && test -z "$$(gofmt -l .)" || (gofmt -l . && exit 1)

lint\:go:
	@echo "🔍 Linting Go code (vet)..."
	@cd sdks/go && go vet -tags boxlite_dev ./...
	@cd src/deps/libgvproxy-sys/gvproxy-bridge && go vet ./...
	@cd apps/image-service && go vet ./...
	@$(MAKE) lint:apps:secret-server

clippy: _ensure-python-deps
	@echo "🔍 Running Rust clippy checks..."
	@if [ "$$(uname)" = "Darwin" ]; then \
		BOXLITE_DEPS_STUB=1 cargo clippy --workspace --all-targets --all-features --exclude boxlite-guest -- -D warnings && \
		BOXLITE_DEPS_STUB=1 cargo clippy -p boxlite-guest --target "$$(bash scripts/util.sh --target)" --all-targets --all-features -- -D warnings; \
	else \
		BOXLITE_DEPS_STUB=1 cargo clippy --workspace --all-targets --all-features -- -D warnings; \
	fi
