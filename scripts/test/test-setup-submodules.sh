#!/usr/bin/env bash
set -euo pipefail

repo_root="$(git rev-parse --show-toplevel)"

# A hook exports GIT_DIR for the checkout that runs this test. The fixture
# repositories below must stay scratch directories, so none of the caller's
# git variables survive.
for name in $(env | cut -d= -f1 | grep '^GIT_' || true); do unset "$name"; done
subject="$repo_root/scripts/setup/setup-submodules.sh"
scratch="$(mktemp -d "${TMPDIR:-/tmp}/boxlite-submodules-test.XXXXXX")"

cleanup() {
    case "$scratch" in
        "${TMPDIR:-/tmp}"/boxlite-submodules-test.*) rm -rf -- "$scratch" ;;
        *) printf 'refusing to clean unexpected test path: %s\n' "$scratch" >&2 ;;
    esac
}
trap cleanup EXIT

fail() {
    printf 'test-setup-submodules: %s\n' "$1" >&2
    exit 1
}
# Leaves in `dirty` the submodules that are uninitialized, at another commit
# or in a conflict. The status is read to its end: `grep -q` on a pipe would
# exit at the first match and, under pipefail, report the SIGPIPE'd git
# instead of the match. A status git cannot report fails the test instead of
# reading as clean.
dirty_submodules() {
    local status
    status="$(git -C "$1" submodule status)" || \
        fail "git cannot report the submodule status of $1"
    dirty="$(grep '^[+-U]' <<<"$status" || true)"
}

[[ -x "$subject" ]] || fail "production setup script is missing or not executable"

missing_checkout="$scratch/missing-checkout"
mkdir -p "$missing_checkout"
if "$subject" "$missing_checkout" >"$scratch/missing-checkout.stdout" \
    2>"$scratch/missing-checkout.stderr"; then
    fail "missing checkout was accepted"
fi
[[ ! -s "$scratch/missing-checkout.stdout" ]] || fail "missing-checkout error was written to stdout"
grep -qi 'expected a BoxLite checkout' "$scratch/missing-checkout.stderr" || \
    fail "missing-checkout failure was not written to stderr"

create_remote() {
    local owner="$1"
    local repository="$2"
    local nested_oid="${3:-}"
    local seed="$scratch/seed-$owner-$repository"
    local bare="$scratch/remotes/$owner/$repository.git"

    mkdir -p "$seed" "$(dirname "$bare")"
    git -C "$seed" init -q -b main
    git -C "$seed" config user.name "BoxLite Setup Test"
    git -C "$seed" config user.email "setup-test@boxlite.invalid"
    printf '%s/%s\n' "$owner" "$repository" >"$seed/README.md"
    git -C "$seed" add README.md
    if [[ -n "$nested_oid" ]]; then
        printf '[submodule "nested"]\n\tpath = nested\n\turl = https://example.invalid/unvalidated.git\n' \
            >"$seed/.gitmodules"
        git -C "$seed" add .gitmodules
        git -C "$seed" update-index --add --cacheinfo "160000,$nested_oid,nested"
    fi
    git -C "$seed" commit -qm "seed $owner/$repository"
    git clone -q --bare "$seed" "$bare"
    git -C "$seed" rev-parse HEAD
}

nested_oid="$(create_remote untrusted nested)"
libkrun_oid="$(create_remote boxlite-ai libkrun "$nested_oid")"
libkrunfw_oid="$(create_remote boxlite-ai libkrunfw)"
e2fsprogs_oid="$(create_remote tytso e2fsprogs)"
bubblewrap_oid="$(create_remote containers bubblewrap)"

fixture="$scratch/superproject"
mkdir -p "$fixture"
git -C "$fixture" init -q -b main
git -C "$fixture" config user.name "BoxLite Setup Test"
git -C "$fixture" config user.email "setup-test@boxlite.invalid"
git config -f "$scratch/gitconfig" "url.file://$scratch/remotes/boxlite-ai/.insteadOf" "https://github.com/boxlite-ai/"
git config -f "$scratch/gitconfig" "url.file://$scratch/remotes/tytso/.insteadOf" "https://github.com/tytso/"
git config -f "$scratch/gitconfig" "url.file://$scratch/remotes/containers/.insteadOf" "https://github.com/containers/"
cp "$repo_root/.gitmodules" "$fixture/.gitmodules"
git -C "$fixture" add .gitmodules
git -C "$fixture" update-index --add --cacheinfo "160000,$libkrun_oid,src/deps/libkrun-sys/vendor/libkrun"
git -C "$fixture" update-index --add --cacheinfo "160000,$libkrunfw_oid,src/deps/libkrun-sys/vendor/libkrunfw"
git -C "$fixture" update-index --add --cacheinfo "160000,$e2fsprogs_oid,src/deps/e2fsprogs-sys/vendor/e2fsprogs"
git -C "$fixture" update-index --add --cacheinfo "160000,$bubblewrap_oid,src/deps/bubblewrap-sys/vendor/bubblewrap"
git -C "$fixture" commit -qm "add fixture submodules"

cp "$fixture/.gitmodules" "$scratch/gitmodules.original"
git config -f "$fixture/.gitmodules" submodule.src/deps/libkrun-sys/vendor/libkrun.url \
    "https://example.invalid/libkrun.git"
if "$subject" "$fixture" >"$scratch/unexpected-url.log" 2>&1; then
    fail "unexpected URL was accepted"
fi
grep -qi 'refusing unexpected submodule' "$scratch/unexpected-url.log" || \
    fail "unexpected URL failure was not explicit"
cp "$scratch/gitmodules.original" "$fixture/.gitmodules"

git config -f "$fixture/.gitmodules" submodule.src/deps/libkrun-sys/vendor/libkrun.path \
    "src/deps/libkrun-sys/vendor/unexpected"
if "$subject" "$fixture" >"$scratch/unexpected-path.log" 2>&1; then
    fail "unexpected submodule path was accepted"
fi
grep -qi 'refusing unexpected submodule' "$scratch/unexpected-path.log" || \
    fail "unexpected path failure was not explicit"
cp "$scratch/gitmodules.original" "$fixture/.gitmodules"

git config -f "$fixture/.gitmodules" submodule.extra.path extra
if "$subject" "$fixture" >"$scratch/unexpected-count.log" 2>&1; then
    fail "unexpected submodule count was accepted"
fi
grep -qi 'expected 4 submodules, found 5' "$scratch/unexpected-count.log" || \
    fail "unexpected count failure was not explicit"
cp "$scratch/gitmodules.original" "$fixture/.gitmodules"

for invalid_jobs in 0 17; do
    if BOXLITE_SUBMODULE_JOBS="$invalid_jobs" "$subject" "$fixture" \
        >"$scratch/invalid-jobs-$invalid_jobs.log" 2>&1; then
        fail "invalid job count $invalid_jobs was accepted"
    fi
    grep -q 'must be between 1 and 16' "$scratch/invalid-jobs-$invalid_jobs.log" || \
        fail "job-count $invalid_jobs failure was not explicit"
done

missing_count="$(git -C "$fixture" submodule status --recursive | grep -c '^-')"
[[ "$missing_count" == "4" ]] || fail "expected 4 missing submodules, found $missing_count"

GIT_CONFIG_GLOBAL="$scratch/gitconfig" GIT_ALLOW_PROTOCOL=file:https \
    BOXLITE_SUBMODULE_JOBS=2 "$subject" "$fixture" \
    >"$scratch/first-run.log"
grep -qi 'initializing with 2 jobs' "$scratch/first-run.log" || \
    fail "first run did not use the configured job count"
grep -qi 'initialized' "$scratch/first-run.log" || fail "first run did not initialize submodules"

verify_oid() {
    local path="$1"
    local expected
    local actual

    expected="$(git -C "$fixture" rev-parse "HEAD:$path")"
    actual="$(git -C "$fixture/$path" rev-parse HEAD)"
    [[ "$actual" == "$expected" ]] || fail "$path checked out $actual instead of $expected"
}

verify_oid "src/deps/libkrun-sys/vendor/libkrun"
verify_oid "src/deps/libkrun-sys/vendor/libkrunfw"
verify_oid "src/deps/e2fsprogs-sys/vendor/e2fsprogs"
verify_oid "src/deps/bubblewrap-sys/vendor/bubblewrap"

libkrun_path="$fixture/src/deps/libkrun-sys/vendor/libkrun"
dirty_submodules "$libkrun_path"
[[ -n "$dirty" ]] || fail "unvalidated nested submodule was initialized"

dirty_submodules "$fixture"
[[ -z "$dirty" ]] || fail "initialized submodule status was not clean: $dirty"

GIT_CONFIG_GLOBAL="$scratch/gitconfig" GIT_ALLOW_PROTOCOL=file:https \
    "$subject" "$fixture" >"$scratch/second-run.log"
grep -qi 'already initialized' "$scratch/second-run.log" || fail "second run was not idempotent"

# A clone interrupted between fetch and checkout keeps its gitlink and objects but
# loses the index and every worktree file. Git still reports such a submodule as
# present, so the script has to recognise the empty checkout on its own.
interrupted="src/deps/bubblewrap-sys/vendor/bubblewrap"
interrupted_gitdir="$fixture/.git/modules/$interrupted"
[[ -f "$interrupted_gitdir/index" ]] || fail "fixture submodule has no index to remove"
rm -f "$interrupted_gitdir/index"
find "$fixture/$interrupted" -mindepth 1 -maxdepth 1 ! -name .git -exec rm -rf {} +
[[ ! -e "$fixture/$interrupted/README.md" ]] || fail "interrupted-clone fixture kept its checkout"
dirty_submodules "$fixture"
if grep -q "^-.*$interrupted" <<<"$dirty"; then
    fail "interrupted-clone fixture reads as missing; it must read as present"
fi

GIT_CONFIG_GLOBAL="$scratch/gitconfig" GIT_ALLOW_PROTOCOL=file:https \
    "$subject" "$fixture" >"$scratch/repair-run.log" 2>&1 || \
    fail "repair run failed: $(cat "$scratch/repair-run.log")"
[[ -f "$fixture/$interrupted/README.md" ]] || \
    fail "interrupted clone was not repaired: $interrupted has no checkout"
verify_oid "$interrupted"
dirty_submodules "$fixture"
[[ -z "$dirty" ]] || fail "repaired submodule status was not clean: $dirty"

printf 'test-setup-submodules: all checks passed\n'
