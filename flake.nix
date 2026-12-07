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
    in
    {
      devShells.x86_64-linux.default = pkgs.mkShell {
        packages = with pkgs; [
          rustup gcc gnumake git curl wget file pkg-config patchelf
          cargo-nextest cargo-llvm-cov
          openssl gperf
          (python3.withPackages (ps: [ ps.pip ps.pyelftools ps.pytest ]))
          # Same minor as apps/go.work and CI.
          go_1_25
          golangci-lint jdk21_headless
          nodejs_22 corepack postgresql_17 redis mountpoint-s3 docker-client docker-compose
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
        '';
      };
    };
}
