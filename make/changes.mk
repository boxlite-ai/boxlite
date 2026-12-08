# Base commit for change detection: origin's main/master merge-base, falling
# back to local main/master only when no remote base is available. Local default
# branches may contain unpushed commits that must remain in the topic selection.
# On main/master, use HEAD~1.
CHANGE_BASE := $(shell \
  BRANCH=$$(git rev-parse --abbrev-ref HEAD 2>/dev/null); \
  if [ "$$BRANCH" = "main" ] || [ "$$BRANCH" = "master" ]; then \
    BASE=HEAD~1; \
  else \
    BASE=""; \
    for ref in refs/remotes/origin/main refs/remotes/origin/master refs/heads/main refs/heads/master; do \
      if BASE=$$(git merge-base HEAD "$$ref" 2>/dev/null); then break; fi; \
    done; \
    if [ -z "$$BASE" ]; then BASE=HEAD~1; fi; \
  fi; \
  echo "$$BASE")

# Paths that differ from the change base in branch commits, the index or the
# working tree.
define changed_paths
git diff --name-only $(CHANGE_BASE) HEAD 2>/dev/null; git diff --name-only 2>/dev/null; git diff --cached --name-only 2>/dev/null
endef

# Detect changed components from branch commits, index and working tree changes.
# Returns component tags: rust cli ffi python node c go apps ci openapi dev
define detect_changes
$(shell \
  CHANGED="$$($(changed_paths))"; \
  if [ -z "$$CHANGED" ]; then exit 0; fi; \
  echo "$$CHANGED" | grep -q '^src/boxlite/' && printf 'rust '; \
  echo "$$CHANGED" | grep -q '^src/shared/' && printf 'rust '; \
  echo "$$CHANGED" | grep -q '^src/guest/' && printf 'rust '; \
  echo "$$CHANGED" | grep -q '^src/shim/' && printf 'rust '; \
  echo "$$CHANGED" | grep -q '^src/hypervisor/' && printf 'rust '; \
  echo "$$CHANGED" | grep -q '^src/vmm/' && printf 'rust '; \
  echo "$$CHANGED" | grep -q '^apps/e2e/sdks/rust/' && printf 'rust '; \
  echo "$$CHANGED" | grep -q '^src/cli/' && printf 'cli '; \
  echo "$$CHANGED" | grep -q '^sdks/python/' && printf 'python '; \
  echo "$$CHANGED" | grep -q '^sdks/node/' && printf 'node '; \
  echo "$$CHANGED" | grep -q '^sdks/c/' && printf 'c '; \
  echo "$$CHANGED" | grep -q '^sdks/go/' && printf 'go '; \
  echo "$$CHANGED" | grep -q '^apps/' && printf 'apps '; \
  echo "$$CHANGED" | grep -q '^openapi/' && printf 'openapi '; \
  echo "$$CHANGED" | grep -q '^Cargo\.toml$$' && printf 'rust '; \
  echo "$$CHANGED" | grep -q '^Cargo\.lock$$' && printf 'rust '; \
  echo "$$CHANGED" | grep -q '^\.github/workflows/' && printf 'ci '; \
  echo "$$CHANGED" | grep -q '^\.github/actions/' && printf 'ci '; \
  echo "$$CHANGED" | grep -Eq '^(Makefile$$|make/|scripts/|tests/scripts/|rust-toolchain\.toml$$|flake\.(nix|lock)$$|\.pre-commit-config\.yaml$$)' && printf 'dev '; \
)
endef

CHANGED_COMPONENTS := $(sort $(detect_changes))

# Apps paths changed on this branch that still exist.
CHANGED_APPS_PATHS := $(sort $(shell \
  CHANGED="$$($(changed_paths))"; \
  echo "$$CHANGED" | grep -E '^apps/' | while IFS= read -r path; do \
    [ -f "$$path" ] && echo "$$path"; \
  done))

# Apps TypeScript files among them, relative to apps/.
CHANGED_APPS_FILES := $(patsubst apps/%,%,$(filter %.ts %.tsx,$(CHANGED_APPS_PATHS)))

# Those under api/ and dashboard/, the apps projects whose format target runs prettier.
CHANGED_PRETTIER_FILES := $(filter api/% dashboard/%,$(CHANGED_APPS_FILES))

# Map test components to format/lint surfaces.
# cli doesn't need a separate formatter — cargo fmt --all and clippy --workspace cover it.
# ci, openapi and dev have no language formatter/linter targets. Keep them out
# of quality.mk's per-component dispatch.
FMT_COMPONENTS := $(sort $(filter-out ci openapi dev,$(subst cli,rust,$(CHANGED_COMPONENTS))))
