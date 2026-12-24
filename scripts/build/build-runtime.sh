#!/bin/bash
# Populate cargo's OUT_DIR/runtime with all binaries and libraries
#
# This script completes the runtime directory that contains everything
# needed to run BoxLite: shim binary, guest binary, the guest e2fsprogs tools,
# and all FFI libraries.
#
# Usage:
#   ./build-runtime.sh [--profile PROFILE]
#
# Options:
#   --profile PROFILE   Build profile: release or debug (default: release)
#
# The runtime directory will contain:
#   - boxlite-shim      VM subprocess runner (statically links libkrun + libgvproxy)
#   - boxlite-guest     Guest agent (Linux binary)
#   - guest-mke2fs      Guest e2fsprogs tool (static musl, embedded under a distinct name)
#   - guest-resize2fs      Guest e2fsprogs tool (static musl, embedded under a distinct name)
#   - libkrunfw.*          libkrunfw library (dlopen'd at runtime)

set -e

# Load common utilities
SCRIPT_BUILD_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
SCRIPT_DIR="$(cd "$SCRIPT_BUILD_DIR/.." && pwd)"
PROJECT_ROOT="$(cd "$SCRIPT_DIR/.." && pwd)"
source "$SCRIPT_DIR/common.sh"

# Print help message
print_help() {
    cat <<EOF
Usage: build-runtime.sh [OPTIONS]

Populate cargo's OUT_DIR/runtime with all binaries and libraries.

Options:
  --profile PROFILE   Build profile: release or debug (default: release)
  --help, -h          Show this help message

The runtime directory will contain:
  - boxlite-shim      VM subprocess runner (statically links libkrun + libgvproxy)
  - boxlite-guest     Guest agent (Linux binary)
  - guest-mke2fs      Guest e2fsprogs tool (static musl, embedded under a distinct name)
  - guest-resize2fs      Guest e2fsprogs tool (static musl, embedded under a distinct name)
  - libkrunfw.*          libkrunfw library (dlopen'd at runtime)

Examples:
  # Build release runtime in default location
  ./build-runtime.sh

  # Build debug runtime
  ./build-runtime.sh --profile debug

  # Full workflow
  bash scripts/build/build-guest.sh
  bash scripts/build/build-guest-deps.sh
  bash scripts/build/build-shim.sh
  ./build-runtime.sh

EOF
}

# Parse command-line arguments
parse_args() {
    PROFILE="release"

    while [[ $# -gt 0 ]]; do
        case $1 in
            --profile)
                PROFILE="$2"
                shift 2
                ;;
            --help|-h)
                print_help
                exit 0
                ;;
            *)
                echo "Unknown option: $1"
                echo "Run with --help for usage information"
                exit 1
                ;;
        esac
    done

    # Validate PROFILE value
    if [ "$PROFILE" != "release" ] && [ "$PROFILE" != "debug" ]; then
        echo "Invalid profile: $PROFILE"
        echo "Run with --profile release or --profile debug"
        exit 1
    fi
}

# Detect OS
detect_platform() {
    OS=$(detect_os)
    echo "🖥️  Platform: $OS"
}

# Build boxlite-shim binary
build_shim() {
    echo ""
    print_section "Building boxlite-shim binary..."

    local shim_path="$PROJECT_ROOT/target/$PROFILE/boxlite-shim"

    # Skip build if SKIP_SHIM_BUILD=1 and binary exists
    # Used in CI when shim is pre-built on Ubuntu host
    if [ "${SKIP_SHIM_BUILD:-0}" = "1" ]; then
        if [ -f "$shim_path" ] && [ -x "$shim_path" ]; then
            SHIM_BINARY="$shim_path"
            print_success "Using pre-built: $shim_path (SKIP_SHIM_BUILD=1)"
            return 0
        else
            print_error "SKIP_SHIM_BUILD=1 but shim binary not found at $shim_path"
            exit 1
        fi
    fi

    # Always build to ensure freshness (Cargo handles incremental compilation)
    bash "$SCRIPT_BUILD_DIR/build-shim.sh" --profile "$PROFILE"

    if [ -f "$shim_path" ]; then
        SHIM_BINARY="$shim_path"
        print_success "Built: $shim_path"
    else
        print_error "Failed to build boxlite-shim"
        exit 1
    fi
}

# Build boxlite-guest binary
build_guest() {
    echo ""
    print_section "Building boxlite-guest binary..."

    source "$SCRIPT_DIR/util.sh"
    local guest_path="$PROJECT_ROOT/target/$GUEST_TARGET/$PROFILE/boxlite-guest"

    # Skip build if SKIP_GUEST_BUILD=1 and binary exists
    # Used in CI when guest is pre-built on Ubuntu host
    if [ "${SKIP_GUEST_BUILD:-0}" = "1" ]; then
        if [ -f "$guest_path" ] && [ -x "$guest_path" ]; then
            GUEST_BINARY="$guest_path"
            print_success "Using pre-built: $guest_path (SKIP_GUEST_BUILD=1)"
            return 0
        else
            print_error "SKIP_GUEST_BUILD=1 but guest binary not found at $guest_path"
            exit 1
        fi
    fi

    # Build guest binary
    bash "$SCRIPT_BUILD_DIR/build-guest.sh" --profile "$PROFILE"

    if [ -f "$guest_path" ]; then
        GUEST_BINARY="$guest_path"
        print_success "Built: $guest_path"
    else
        print_error "Failed to build boxlite-guest"
        exit 1
    fi
}

# Build the guest e2fsprogs tools (mke2fs, resize2fs).
#
# These are required by minimal guest rootfs initialization on the default boot path, so they
# must always be produced here rather than treated as optional — a runtime
# missing them builds fine but fails on the first Box start.

# Validate a pre-built guest tool with the same checks build-guest-deps.sh
# applies to freshly built tools (verify_tool): a regular file (not a symlink),
# non-empty, mode 0755, and a statically-linked ELF for the guest target.
# SKIP_GUEST_BUILD must not trust a bad cache that would only fail at Box start.
verify_guest_tool() {
    local path="$1"
    local mode
    if [ ! -f "$path" ] || [ -L "$path" ] || [ ! -s "$path" ]; then
        print_error "Invalid cached guest tool (must be a regular, non-empty file): $path"
        exit 1
    fi
    mode="$(stat -c '%a' "$path" 2>/dev/null || stat -f '%Lp' "$path")"
    if [ "$mode" != "755" ]; then
        print_error "Guest tool must have mode 0755: $path (found $mode)"
        exit 1
    fi
    bash "$SCRIPT_DIR/util.sh" --verify-guest-elf "$GUEST_TARGET" "$path" || {
        print_error "Guest tool is not a valid static ELF for $GUEST_TARGET: $path"
        exit 1
    }
}

build_guest_deps() {
    echo ""
    print_section "Building guest e2fsprogs tools (mke2fs, resize2fs)..."

    source "$SCRIPT_DIR/util.sh"
    local mke2fs_path="$PROJECT_ROOT/target/$GUEST_TARGET/$PROFILE/mke2fs"
    local resize2fs_path="$PROJECT_ROOT/target/$GUEST_TARGET/$PROFILE/resize2fs"

    # Skip build if SKIP_GUEST_BUILD=1 and both tools already exist.
    # Used in CI when `make guest` (the build-guest action) pre-built and staged
    # them to .cache/, restored into target/ before this script runs.
    if [ "${SKIP_GUEST_BUILD:-0}" = "1" ] && [ -f "$mke2fs_path" ] && [ -f "$resize2fs_path" ]; then
        verify_guest_tool "$mke2fs_path"
        verify_guest_tool "$resize2fs_path"
        print_success "Using pre-built guest e2fsprogs tools (SKIP_GUEST_BUILD=1)"
        return 0
    fi

    bash "$SCRIPT_BUILD_DIR/build-guest-deps.sh" --target "$GUEST_TARGET" --profile "$PROFILE"

    if [ ! -f "$mke2fs_path" ] || [ ! -f "$resize2fs_path" ]; then
        print_error "Failed to build guest e2fsprogs tools (mke2fs, resize2fs) required for Box startup"
        exit 1
    fi
    print_success "Built: $mke2fs_path, $resize2fs_path"
}

# Compute the SHA256 digest of a file using sha256sum (Linux) or shasum (macOS).
sha256_file() {
    local path="$1" out
    if command -v sha256sum >/dev/null 2>&1; then
        out=$(sha256sum -- "$path") || return 1
    elif command -v shasum >/dev/null 2>&1; then
        out=$(shasum -a 256 -- "$path") || return 1
    else
        return 1
    fi
    printf '%s\n' "${out%% *}"
}

# Verify that build-info.txt matches the current SHA256 digests of the three
# kernel build inputs produced by build-vmm-boot.sh. Sets
# VMM_KERNEL_STALE_REASON and returns 1 on any missing, invalid, or mismatched entry.
verify_vmm_kernel_fingerprint() {
    local build_info="$1"
    if [ ! -f "$build_info" ] || [ ! -s "$build_info" ]; then
        VMM_KERNEL_STALE_REASON="missing or empty $build_info"
        return 1
    fi
    if ! command -v sha256sum >/dev/null 2>&1 && ! command -v shasum >/dev/null 2>&1; then
        VMM_KERNEL_STALE_REASON="neither sha256sum nor shasum is available"
        return 1
    fi

    local -a input_names=(kernel.lock kernel.config build-vmm-boot.sh)
    local -a input_paths=(
        "$PROJECT_ROOT/src/vmm/boot/kernel.lock"
        "$PROJECT_ROOT/src/vmm/boot/kernel.config"
        "$PROJECT_ROOT/scripts/build/build-vmm-boot.sh"
    )
    local i name path expected actual line count candidate

    for i in "${!input_names[@]}"; do
        name="${input_names[$i]}"
        path="${input_paths[$i]}"
        if [ ! -f "$path" ]; then
            VMM_KERNEL_STALE_REASON="missing kernel build input: $path"
            return 1
        fi

        expected=""
        count=0
        while IFS= read -r line || [ -n "$line" ]; do
            case "$line" in
                *"  $name")
                    candidate="${line%  $name}"
                    if [[ ! "$candidate" =~ ^[0-9a-f]{64}$ ]]; then
                        VMM_KERNEL_STALE_REASON="invalid sha256 entry for $name in $build_info"
                        return 1
                    fi
                    expected="$candidate"
                    count=$((count + 1))
                    ;;
            esac
        done < "$build_info"

        if [ "$count" -ne 1 ]; then
            VMM_KERNEL_STALE_REASON="missing or duplicate sha256 entry for $name in $build_info"
            return 1
        fi

        if ! actual=$(sha256_file "$path"); then
            VMM_KERNEL_STALE_REASON="failed to hash $path"
            return 1
        fi

        if [ "$expected" != "$actual" ]; then
            VMM_KERNEL_STALE_REASON="input fingerprint mismatch for $name (recorded=$expected, current=$actual)"
            return 1
        fi
    done

    return 0
}

# Verify or build the pinned Linux x86_64 Native VMM guest kernel (ELF64 vmlinux).
build_vmm_kernel() {
    if [ "$OS" != "linux" ] || [ "$(uname -m)" != "x86_64" ]; then
        return 0
    fi

    echo ""
    print_section "Checking VMM guest kernel (vmlinux)..."

    local default_kernel="$PROJECT_ROOT/target/vmm/boot/x86_64/vmlinux"
    local raw_kernel="${VMM_KERNEL:-}"
    local kernel_path="$default_kernel"
    if [ -n "$raw_kernel" ]; then
        if [[ "$raw_kernel" = /* ]]; then
            kernel_path="$raw_kernel"
        else
            kernel_path="$PROJECT_ROOT/$raw_kernel"
        fi
    fi

    local is_default=0
    if [ -z "$raw_kernel" ]; then
        is_default=1
    else
        local norm_kernel norm_default
        norm_kernel=$(python3 -c 'import os, sys; print(os.path.normpath(sys.argv[1]))' "$kernel_path")
        norm_default=$(python3 -c 'import os, sys; print(os.path.normpath(sys.argv[1]))' "$default_kernel")
        if [ "$norm_kernel" = "$norm_default" ]; then
            is_default=1
        fi
    fi

    local need_rebuild=0
    if [ -f "$kernel_path" ] && [ -s "$kernel_path" ]; then
        if ! python3 - "$kernel_path" <<'PY'
import os, struct, sys
path = sys.argv[1]
if os.path.getsize(path) < 64:
    sys.exit(1)
with open(path, "rb") as f:
    header = f.read(20)
if len(header) < 20:
    sys.exit(1)
if header[:4] != b"\x7fELF" or header[4] != 2 or header[5] != 1:
    sys.exit(1)
if struct.unpack_from("<H", header, 18)[0] != 62:
    sys.exit(1)
PY
        then
            print_error "VMM kernel is not a valid little-endian x86_64 ELF64 binary: $kernel_path"
            exit 1
        fi

        if [ "$is_default" -eq 0 ]; then
            print_success "Using pre-built VMM kernel: $kernel_path"
            return 0
        fi

        local VMM_KERNEL_STALE_REASON=""
        if verify_vmm_kernel_fingerprint "$(dirname "$default_kernel")/build-info.txt"; then
            print_success "Using pre-built VMM kernel: $kernel_path"
            return 0
        fi

        if [ "${SKIP_VMM_KERNEL_BUILD:-0}" = "1" ]; then
            print_error "SKIP_VMM_KERNEL_BUILD=1 but pre-built VMM kernel is stale: $VMM_KERNEL_STALE_REASON"
            print_error "Rebuild with 'make vmm:boot:host' or unset SKIP_VMM_KERNEL_BUILD"
            exit 1
        fi

        print_warning "Pre-built VMM kernel is stale ($VMM_KERNEL_STALE_REASON); rebuilding"
        need_rebuild=1
    fi

    if [ "$need_rebuild" -eq 0 ]; then
        if [ -e "$kernel_path" ] || [ -L "$kernel_path" ]; then
            print_error "VMM kernel path exists but is not a non-empty regular file: $kernel_path"
            exit 1
        fi

        if [ "$is_default" -eq 0 ]; then
            print_error "VMM_KERNEL is set but does not exist: $kernel_path"
            exit 1
        fi

        if [ "${SKIP_VMM_KERNEL_BUILD:-0}" = "1" ]; then
            print_error "SKIP_VMM_KERNEL_BUILD=1 but VMM kernel not found at $kernel_path"
            print_error "Run 'make vmm:boot:host' first or set VMM_KERNEL to a valid x86_64 ELF64 vmlinux"
            exit 1
        fi
    fi

    bash "$SCRIPT_BUILD_DIR/build-vmm-boot.sh"

    if [ ! -f "$kernel_path" ] || [ ! -s "$kernel_path" ]; then
        print_error "Failed to build VMM guest kernel at $kernel_path"
        exit 1
    fi
    print_success "Built: $kernel_path"
}

# Find and collect FFI libraries
collect_libraries() {
    echo ""
    print_section "Collecting FFI libraries..."

    cd "$PROJECT_ROOT"

    # Build boxlite crate to generate OUT_DIR with bundled libraries
    local build_flags=()
    if [ "$PROFILE" = "release" ]; then
        build_flags+=(--release)
    fi

    RUNTIME_LIBS_DIR=$(bash "$SCRIPT_BUILD_DIR/cargo-runtime-dir.sh" \
        "${build_flags[@]}" --lib -p boxlite)
    print_success "Found libraries at: $RUNTIME_LIBS_DIR"
}

# Add the binaries alongside the libraries cargo already staged
assemble_runtime() {
    echo ""
    print_section "Assembling runtime directory..."

    # The libraries are already in place — only the binaries are missing
    mkdir -p "$RUNTIME_LIBS_DIR"

    # Remove standalone boot asset files so incremental builds keep runtime clean.
    rm -f "$RUNTIME_LIBS_DIR/guest-vmlinux" "$RUNTIME_LIBS_DIR/guest-initramfs.cpio"

    print_step "Copying boxlite-shim... "
    cp "$SHIM_BINARY" "$RUNTIME_LIBS_DIR/"
    echo "✓"

    local uploader_profile=debug
    if [ "$PROFILE" = "release" ]; then
        uploader_profile=telemetry
    fi
    cp "$PROJECT_ROOT/target/$uploader_profile/boxlite-telemetry-upload" "$RUNTIME_LIBS_DIR/"

    print_step "Copying boxlite-guest... "
    cp "$GUEST_BINARY" "$RUNTIME_LIBS_DIR/"
    echo "✓"

    # Guest e2fsprogs tools, embedded under distinct names so they never shadow
    # the host mke2fs bundled by e2fsprogs-sys. build_guest_deps() has already
    # built them (or verified their presence), so these copies are unconditional.
    print_step "Copying guest-mke2fs... "
    cp "$PROJECT_ROOT/target/$GUEST_TARGET/$PROFILE/mke2fs" "$RUNTIME_LIBS_DIR/guest-mke2fs"
    echo "✓"

    print_step "Copying guest-resize2fs... "
    cp "$PROJECT_ROOT/target/$GUEST_TARGET/$PROFILE/resize2fs" "$RUNTIME_LIBS_DIR/guest-resize2fs"
    echo "✓"

    # Sign shim on macOS (always, to ensure proper entitlements)
    if [ "$OS" = "macos" ] && [ -f "$RUNTIME_LIBS_DIR/boxlite-shim" ]; then
        echo ""
        print_section "Signing boxlite-shim... "
        "$SCRIPT_BUILD_DIR/sign.sh" "$RUNTIME_LIBS_DIR/boxlite-shim"
        echo "✓"
    fi

    print_success "Runtime directory assembled"
}

# Point target/<profile>/runtime at the authoritative cargo outputs.
# Symlinks, not copies: make cli rebuilds shim/guest then refreshes these links.
# Bare `cargo build -p boxlite-cli` does not run this step.
publish_stable_runtime() {
    echo ""
    print_section "Publishing stable runtime dir..."

    source "$SCRIPT_DIR/util.sh"

    local stable_dir="$PROJECT_ROOT/target/$PROFILE/runtime"
    rm -rf "$stable_dir"
    mkdir -p "$stable_dir"

    relative_link() {
        local dest="$1"
        local link_name="$2"
        local rel
        rel=$(python3 -c 'import os,sys; print(os.path.relpath(sys.argv[1], sys.argv[2]))' \
            "$dest" "$stable_dir")
        ln -sfn "$rel" "$stable_dir/$link_name"
    }

    relative_link "$SHIM_BINARY" "boxlite-shim"
    relative_link "$GUEST_BINARY" "boxlite-guest"
    relative_link "$PROJECT_ROOT/target/$GUEST_TARGET/$PROFILE/mke2fs" "guest-mke2fs"
    relative_link "$PROJECT_ROOT/target/$GUEST_TARGET/$PROFILE/resize2fs" "guest-resize2fs"

    local filename
    for file in "$RUNTIME_LIBS_DIR"/*; do
        [ -e "$file" ] || continue
        filename=$(basename "$file")
        case "$filename" in
            boxlite-shim|boxlite-guest|guest-mke2fs|guest-resize2fs|*.tar.gz|*.tgz)
                continue
                ;;
        esac
        relative_link "$file" "$filename"
    done

    # assemble_runtime signs the OUT_DIR copy; the stable link points at cargo's
    # boxlite-shim, which needs the same entitlements on macOS.
    if [ "$OS" = "macos" ] && [ -f "$SHIM_BINARY" ]; then
        print_section "Signing cargo boxlite-shim..."
        "$SCRIPT_BUILD_DIR/sign.sh" "$SHIM_BINARY"
    fi

    print_success "Stable runtime: $stable_dir"
}

# Display runtime directory contents
show_summary() {
    echo ""
    print_section "Runtime Directory Summary"
    echo "Location: $RUNTIME_LIBS_DIR"
    echo ""
    echo "Contents:"
    ls -lh "$RUNTIME_LIBS_DIR" | tail -n +2 | while read -r line; do
        echo "  $line"
    done
    echo ""

    # Show file types
    echo "File types:"
    for file in "$RUNTIME_LIBS_DIR"/*; do
        if [ -f "$file" ]; then
            local filename
            local filetype
            filename=$(basename "$file")
            filetype=$(file "$file" | cut -d: -f2-)
            echo "  $filename:$filetype"
        fi
    done
}

# Main execution
main() {
    parse_args "$@"

    print_header "🔨 BoxLite Runtime Preparation"
    echo "Profile: $PROFILE"
    echo ""

    detect_platform
    build_vmm_kernel
    build_guest
    build_guest_deps
    build_shim
    collect_libraries
    echo "Destination: $RUNTIME_LIBS_DIR"

    assemble_runtime
    publish_stable_runtime
    show_summary

    echo ""
    print_success "✅ Runtime preparation complete!"
    echo ""
}

main "$@"
