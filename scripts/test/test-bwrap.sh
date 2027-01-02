#!/usr/bin/env bash
# Exercise the binary built by bubblewrap-sys even when PATH has a system bwrap.
set -euo pipefail
export LC_ALL=C

fail() {
    printf 'test-bwrap: %s\n' "$*" >&2
    exit 1
}

[[ $(uname -s) == Linux ]] || fail "requires Linux with unprivileged user namespaces"
[[ -z ${BOXLITE_DEPS_STUB+x} ]] || fail "unset BOXLITE_DEPS_STUB to build the bundled binary"
package=$(cargo pkgid -p bubblewrap-sys)
out=$(cargo build -p bubblewrap-sys --message-format=json-render-diagnostics |
    jq -ers --arg package "$package" '
        [.[] | select(.reason == "build-script-executed" and .package_id == $package)] |
        if length == 1 then .[0].out_dir else error("expected one bubblewrap-sys output") end')
bwrap="$out/bubblewrap-build/bwrap"
[[ $bwrap == /* && -x $bwrap ]] || fail "missing bundled binary: $bwrap"
"$bwrap" --version

# Match probe_user_namespace. An unavailable syscall and a policy denial have
# different outcomes; a generic namespace error must not pass the denial test.
probe=(--unshare-user --ro-bind / / -- true)
timeout 10s "$bwrap" "${probe[@]}"
scratch=$(mktemp -d /tmp/boxlite-bwrap.XXXXXXXX)
trap 'rm -rf -- "$scratch"' EXIT
for error in ENOSYS EPERM; do
    status=0
    timeout 10s strace -qqf -o "$scratch/trace" -e trace=mount_setattr \
        -e "inject=mount_setattr:error=$error" "$bwrap" "${probe[@]}" \
        2>"$scratch/stderr" || status=$?
    grep -q "$error.*INJECTED" "$scratch/trace" ||
        fail "expected a mount_setattr call with injected $error: $(cat "$scratch/stderr")"
    if [[ $error == ENOSYS ]]; then
        [[ $status == 0 ]] || fail "probe fallback failed: $(cat "$scratch/stderr")"
    elif [[ $status != 1 ]] || ! grep -Fq 'mount_setattr() failed' "$scratch/stderr"; then
        fail "expected probe to reject EPERM, got status $status: $(cat "$scratch/stderr")"
    fi
done
echo "PASS: user namespace probe, mount_setattr unavailable and denied"

args=(--unshare-user --unshare-pid --unshare-ipc --unshare-uts --die-with-parent --new-session
      --ro-bind /usr /usr)
for dir in /bin /lib /lib64; do
    if [[ -L $dir ]]; then
        args+=(--symlink "$(readlink "$dir")" "$dir")
    elif [[ -d $dir ]]; then
        args+=(--ro-bind "$dir" "$dir")
    fi
done
args+=(--dev /dev --proc /proc --tmpfs /tmp --clearenv --setenv PATH /usr/bin:/bin --chdir /)

check_mounts() {
    local root="$scratch/$1"
    shift
    mkdir -p "$root/work/real" "$root/sockets" "$root/links" "$root/tree/child"
    ln -s real "$root/work/current"
    ln -s "$root/sockets" "$root/links/box"
    echo original >"$root/work/real/data"
    echo mounted >"$root/source"

    # Socket policy grants both writable paths before the read-only parent.
    # Mount through an absolute parent alias, but never onto a symlink leaf.
    # shellcheck disable=SC2016 # $1 belongs to the sandbox shell.
    timeout 10s "$bwrap" "$@" "${args[@]}" \
        --bind "$root/sockets" "$root/sockets" \
        --bind "$root/links/box" "$root/links/box" \
        --bind "$root/work" "$root/work" \
        --ro-bind "$root/links" "$root/links" \
        --ro-bind "$root/work/real" "$root/work/real" \
        --symlink "$root/work" /tmp/alias \
        --ro-bind "$root/source" /tmp/alias/real/data \
        -- /bin/sh -ec '
            cd "$1"
            test "$(cat work/current/data)" = mounted
            test -L links/box
            test -c /dev/null
            echo writable >work/control
            echo connected >links/box/control
            if (echo bad >work/current/new) 2>/dev/null; then exit 11; fi
            if (echo bad >links/new) 2>/dev/null; then exit 12; fi
        ' sh "$root"
    [[ $(cat "$root/work/control") == writable && $(cat "$root/sockets/control") == connected ]] ||
        fail "writes did not reach the host paths"
    [[ $(cat "$root/work/real/data") == original && ! -e $root/work/real/new && ! -e $root/links/new ]] ||
        fail "read-only host data changed"

    # A second bind added after its parent cannot test recursive remounts.
    # Create an actual writable submount first, private to this user namespace.
    # shellcheck disable=SC2016 # Each shell receives its own positional arguments.
    timeout 10s unshare --user --map-root-user --mount -- sh -ec '
        mount -t tmpfs tmpfs "$1"
        echo nested >"$1/data"
        shift
        exec "$@"
    ' sh "$root/tree/child" "$bwrap" "$@" "${args[@]}" --ro-bind "$root/tree" /tree \
        -- /bin/sh -ec '
            test "$(cat /tree/child/data)" = nested
            grep -q " /tree/child ro,nosuid,nodev," /proc/self/mountinfo
            if (echo bad >/tree/child/data) 2>/dev/null; then exit 13; fi
        '

    local status=0
    timeout 10s "$bwrap" "$@" "${args[@]}" --bind "$root/work" "$root/work" \
        --ro-bind "$root/work/current" "$root/work/current" -- /bin/true \
        2>"$root/stderr" || status=$?
    if [[ $status != 1 ]] || ! grep -Fq "Can't mount on symlink destination $root/work/current" "$root/stderr"; then
        fail "expected symlink destination rejection, got status $status: $(cat "$root/stderr")"
    fi
    echo "PASS: ${root##*/} mounts, socket alias and symlink destination rejection"
}

check_mounts default
check_mounts mount-fallback --debug-opt=force-mount-setattr-fallback
check_mounts fallback --debug-opt=force-openat-fallback --debug-opt=force-mount-setattr-fallback
