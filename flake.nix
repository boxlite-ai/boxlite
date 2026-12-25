# Nix dev shell for building BoxLite from source: `nix develop -c make cli`.
# Community-maintained, x86_64 Linux only. Mirrors scripts/setup/setup-ubuntu.sh;
# Rust stays on rustup so it follows rust-toolchain.toml like CI.
{
  description = "BoxLite development environment";

  inputs.nixpkgs.url = "github:NixOS/nixpkgs/nixos-26.05";

  outputs =
    { nixpkgs, ... }:
    let
      pkgs = nixpkgs.legacyPackages.x86_64-linux;
      # libgvproxy-sys links libresolv statically; a dir holding only that archive
      # keeps the rest of glibc.static off the dynamic link path.
      resolvDir = pkgs.runCommand "libresolv-static" { } ''
        mkdir -p $out && ln -s ${pkgs.glibc.static}/lib/libresolv.a $out/
      '';
      # Match the Runner host image, which installs Mountpoint for S3 1.20.0
      # (apps/infra/stack/runners.ts). With 1.22.3 a write handle is invalidated
      # once another handle opens the file, so virtio-fs writes fail with EIO.
      mountpointS3 = pkgs.mountpoint-s3.overrideAttrs (old: rec {
        version = "1.20.0";
        src = pkgs.fetchFromGitHub {
          owner = "awslabs";
          repo = "mountpoint-s3";
          tag = "v${version}";
          hash = "sha256-wHjnlBtJ8ieqFjU2X6SF3HW+CR/Gg+shBhl200ivaBk=";
          fetchSubmodules = true;
        };
        cargoDeps = pkgs.rustPlatform.fetchCargoVendor {
          inherit src;
          name = "${old.pname}-${version}";
          hash = "sha256-1zQMoipLwXEHF0LxWQgFz3JXYCD0MUAmvtzqGL+k2cs=";
        };
        # These tests expect a background upload to fail within 10,000 writes. The
        # queue accepts them all without waiting, so a busy builder finishes first.
        checkFlags = old.checkFlags ++ [
          "--skip=upload::incremental::tests::test_append_failure_during_write"
          "--skip=upload::incremental::tests::test_append_partial_failure_during_write"
          "--skip=upload::incremental::tests::test_append_failure_on_object_replaced"
        ];
      });
      # A real musl toolchain: nixpkgs musl-gcc wraps the glibc gcc and fails on
      # -latomic_asneeded. Scripts expect x86_64-linux-musl-* and musl-gcc names.
      muslCC = pkgs.pkgsCross.musl64.stdenv.cc;
      muslAlias = pkgs.runCommand "musl-alias" { } ''
        mkdir -p $out/bin
        for t in ${muslCC}/bin/x86_64-unknown-linux-musl-*; do
          ln -s $t $out/bin/x86_64-linux-musl-''${t##*/x86_64-unknown-linux-musl-}
        done
        ln -s ${muslCC}/bin/x86_64-unknown-linux-musl-gcc $out/bin/musl-gcc
      '';
      # Native builds need the Bash named by make/vars.mk. Inside boxlite-fhs,
      # fixtures with a restricted PATH expect GNU Make's /bin/sh default.
      shellMake = pkgs.writeShellScriptBin "make" ''
        # Test targets need boxlite-fhs: its /bin and /usr/bin hold the static
        # fixtures that nested sandboxes can execute without /nix/store.
        # Managed E2E needs the host's mounts and FUSE helper instead.
        if [[ -z "''${BOXLITE_TEST_ENV:-}" ]]; then
          for arg in "$@"; do
            case "$arg" in
              [A-Za-z_]*=*|-*|test:e2e*) ;;
              test*)
                if fhs=$(command -v boxlite-fhs); then
                  exec "$fhs" make "$@"
                fi
                break
                ;;
            esac
          done
        fi
        if [[ ! -x /bin/bash ]]; then
          set -- SHELL=${pkgs.runtimeShell} "$@"
        elif ! command -v sh >/dev/null; then
          set -- SHELL=/bin/sh "$@"
        fi
        exec ${pkgs.gnumake}/bin/make "$@"
      '';
      # Fixtures reset PATH to /usr/bin:/bin. The nested jailer mounts these
      # directories without /nix/store, so its shell and applets must be local.
      testBin = pkgs.runCommand "boxlite-test-bin" { } ''
        mkdir -p "$out"
        for pkg in ${pkgs.lib.concatStringsSep " " (with pkgs; [
          bash coreutils diffutils findutils gawk gnugrep gnused jq openssh shellMake
        ])}; do
          ln -s "$pkg"/bin/* "$out/"
        done
        ln -s ${pkgs.util-linux}/bin/flock "$out/"
        cp ${pkgs.pkgsStatic.busybox}/bin/busybox "$out/"
        for tool in sh cat touch true; do
          ln -sf busybox "$out/$tool"
        done
      '';
      # Bind only the fixture paths. Rebinding / with bwrap adds nosuid, which
      # prevents a nested user namespace from remounting a bind read-only.
      mountTestTools = pkgs.writeShellScript "boxlite-mount-tools" ''
        set -eu
        scratch=$1
        shift
        mount -n --bind -o ro ${testBin} /usr/bin
        if [[ ! /bin -ef /usr/bin ]]; then
          mount -n --bind -o ro ${testBin} /bin
        fi
        # Bash can read the NixOS bashrc on Node's socket-backed stdin and
        # overwrite a fixture's restricted PATH.
        if [[ -f /etc/bashrc ]]; then
          mount -n --bind -o ro ${pkgs.emptyFile} /etc/bashrc
        fi
        # Make libc and direct passwd readers see the same login account.
        if [[ -S /run/nscd/socket ]]; then
          mount -n --bind -o ro ${pkgs.emptyDirectory} /run/nscd
        fi
        mount -n --bind -o ro "$scratch/passwd" /etc/passwd
        # Root's SSH test runner unshares mounts in this user namespace.
        # Ordinary callers create a nested user namespace of their own.
        if (( UID == 0 )); then
          exec "$@"
        fi
        exec setpriv --bounding-set=-all --inh-caps=-all --ambient-caps=-all -- "$@"
      '';
      testEnv = pkgs.writeShellScriptBin "boxlite-fhs" ''
        set -eu
        export BOXLITE_TEST_ENV=1
        scratch=$(mktemp -d)
        trap 'rm -rf -- "$scratch"' EXIT
        mkdir "$scratch/tmp"
        # Guest SSH tests start a login shell. Avoid personal startup scripts
        # without changing HOME for Cargo and other build tools.
        awk -F: -v OFS=: -v uid="$UID" '
          $3 == uid { $6 = "${pkgs.emptyDirectory}"; $7 = "/bin/bash" }
          { print }
        ' /etc/passwd > "$scratch/passwd"
        # Let Make use cc from PATH, including a fixture's own compiler.
        unset CC
        export PATH="${shellMake}/bin:$PATH" TMPDIR="$scratch/tmp"
        unshare --user --map-current-user --mount --propagation private --keep-caps \
          ${mountTestTools} "$scratch" "$@"
      '';
    in
    {
      devShells.x86_64-linux.default = pkgs.mkShell {
        packages = with pkgs; [
          testEnv bash openssh uv
          rustup gcc shellMake git curl wget file pkg-config patchelf
          cargo-nextest cargo-llvm-cov
          openssl gperf
          (python3.withPackages (ps: [ ps.pip ps.pyelftools ps.pytest ]))
          # Same minor as apps/go.work and CI.
          go_1_25
          golangci-lint jdk21_headless
          nodejs_22 corepack postgresql_17 redis mountpointS3 docker-client docker-compose
          # clang-tools comes first: its clang-tidy wrapper adds the libc include
          # paths, which the bare libclang tools lack on a host without /usr/include.
          clang-tools
          llvm libclang
          # Make recipes call jq and rg by name.
          jq ripgrep prek gh
          zip unzip perl xz zstd
          util-linux bubblewrap
          flex bison bc elfutils
          meson ninja libcap libseccomp
          protobuf cmake
        ];
        LIBCLANG_PATH = "${pkgs.libclang.lib}/lib";
        JAVA_HOME = "${pkgs.jdk21_headless}";
        # Static glibc only for -static links; as a package it breaks dynamic ones.
        LIBRARY_PATH = "${pkgs.glibc.static}/lib";
        BOXLITE_LIBRESOLV_DIR = "${resolvDir}";
        shellHook = ''
          # Python extension modules (greenlet, PyO3) link libstdc++ dynamically.
          export LD_LIBRARY_PATH="${pkgs.stdenv.cc.cc.lib}/lib''${LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}"
          # musl only via PATH aliases; as a package it would leak into host gcc links.
          export PATH="''${CARGO_HOME:-$HOME/.cargo}/bin:${muslAlias}/bin:$PATH"
          if [[ ! -x /bin/bash ]]; then
            export PATH="${shellMake}/bin:$PATH"
          fi
        '';
      };
    };
}
