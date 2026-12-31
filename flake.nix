{
  description = "oriel: low-latency remote desktop host and client";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
    rust-overlay = {
      url = "github:oxalica/rust-overlay";
      inputs.nixpkgs.follows = "nixpkgs";
    };
    # The Android SDK and NDK for the Android client (`nix develop .#android`).
    android-nixpkgs = {
      url = "github:tadfisher/android-nixpkgs";
      inputs.nixpkgs.follows = "nixpkgs";
    };
  };

  outputs =
    {
      self,
      nixpkgs,
      rust-overlay,
      android-nixpkgs,
    }:
    let
      systems = [
        "x86_64-linux"
        "aarch64-linux"
        "aarch64-darwin"
        "x86_64-darwin"
      ];
      forAllSystems = f: nixpkgs.lib.genAttrs systems (system: f system);
      pkgsFor =
        system:
        import nixpkgs {
          inherit system;
          overlays = [ rust-overlay.overlays.default ];
        };

      # Libraries winit/wgpu/cpal dlopen at runtime on Linux.
      linuxRuntimeLibs =
        pkgs: with pkgs; [
          wayland
          libxkbcommon
          vulkan-loader
          libGL
          libx11
          libxcursor
          libxi
          libxrandr
          alsa-lib
          pipewire
          libva
          # gilrs (gamepads)
          systemd
        ];

      # Keeps the builder's home out of the binaries (panic locations, file
      # names in C asserts, debug info): Rust and C compilers see the Cargo
      # home as /cargo and this checkout as /oriel. Store paths stay. Cargo
      # cannot expand variables in its config, so the dev shells export the
      # flags; target-specific RUSTFLAGS (the Windows cross-build's) replace
      # CARGO_BUILD_RUSTFLAGS and need them too (`$ORIEL_REMAP_RUSTFLAGS`).
      remapPathsHook = ''
        oriel_root=$(git rev-parse --show-toplevel 2>/dev/null || pwd)
        oriel_cargo_home=''${CARGO_HOME:-$HOME/.cargo}
        export ORIEL_REMAP_RUSTFLAGS="--remap-path-prefix=$oriel_cargo_home=/cargo --remap-path-prefix=$oriel_root=/oriel"
        export CARGO_BUILD_RUSTFLAGS="''${CARGO_BUILD_RUSTFLAGS:+$CARGO_BUILD_RUSTFLAGS }$ORIEL_REMAP_RUSTFLAGS"
        for flags in CFLAGS CXXFLAGS; do
          export "$flags=''${!flags:+''${!flags} }-ffile-prefix-map=$oriel_cargo_home=/cargo -ffile-prefix-map=$oriel_root=/oriel"
        done
        unset oriel_root oriel_cargo_home flags
      '';
    in
    {
      packages = forAllSystems (
        system:
        let
          pkgs = pkgsFor system;
          lib = pkgs.lib;
          pyrowave = pkgs.callPackage ./nix/pyrowave.nix { };
          # License notices for a package's Rust crates (for the platform it
          # is built for), with oriel's own licenses, in
          # $out/share/licenses/<package>.
          rustNotices = package: ''
            licenses=$out/share/licenses/${package}
            (
              cd "$NIX_BUILD_TOP/$sourceRoot"
              install -Dm644 -t "$licenses" LICENSE-MIT LICENSE-APACHE
              bash scripts/rust-notices.sh ${package} "$licenses/THIRD-PARTY-NOTICES-RUST.txt" \
                ${pkgs.stdenv.hostPlatform.rust.rustcTarget}
            )
          '';
        in
        rec {
          inherit pyrowave;
          # License metadata for the libraries scripts/package-macos.sh
          # bundles (read by scripts/third-party-notices.sh).
          third-party-meta = pkgs.callPackage ./nix/third-party-meta.nix {
            nixpkgsRev = nixpkgs.rev;
            roots = [
              pkgs.ffmpeg_8
              pkgs.opus
              pkgs.libiconv
              pyrowave
            ]
            # libc++ on macOS.
            ++ lib.optional (pkgs.stdenv.cc.libcxx or null != null) pkgs.stdenv.cc.libcxx;
          };
          # The optional hub service (crates/oriel-hub), and its container
          # for the homelab (published by .github/workflows/hub.yml).
          hub = pkgs.rustPlatform.buildRustPackage {
            pname = "oriel-hub";
            version = "0.1.0";
            src = lib.cleanSource ./.;
            cargoLock.lockFile = ./Cargo.lock;
            cargoBuildFlags = [
              "-p"
              "oriel-hub"
            ];
            cargoTestFlags = [
              "-p"
              "oriel-hub"
            ];
            nativeBuildInputs = [
              pkgs.cargo-about
              pkgs.jq
            ];
            # nixpkgs' cargo setup hook would make the -sys crates link system
            # libraries; keep the vendored SQLite and AWS-LC that every other
            # target builds (their notices are in scripts/rust-notices.sh).
            dontCargoUseSystemLibs = true;
            postInstall = rustNotices "oriel-hub";
            meta.mainProgram = "oriel-hub";
          };
          # License notices for the Nix packages in the hub's image.
          hub-closure-notices = pkgs.callPackage ./nix/closure-notices.nix {
            rootPaths = [
              hub
              pkgs.cacert
            ];
            own = [ hub ];
            nixpkgsRev = nixpkgs.rev;
            packages = [
              {
                drv = pkgs.glibc;
                texts = [
                  "LICENSES"
                  "COPYING.LIB"
                  "COPYING.LESSERv2"
                  "COPYINGv2"
                  "COPYINGv3"
                ];
              }
              {
                drv = pkgs.stdenv.cc.cc;
                # glibc's libgcc_s, from a bootstrap build of the same GCC.
                paths = [ pkgs.glibc.libgcc ];
                texts = [
                  "COPYING.RUNTIME"
                  "COPYING3"
                  "COPYING3.LIB"
                  "COPYING"
                  "COPYING.LIB"
                ];
                note = "Its runtime libraries (libgcc_s, libstdc++) are under the GPL-3.0 with the GCC Runtime Library Exception 3.1 (COPYING.RUNTIME).";
              }
              {
                drv = pkgs.libidn2;
                texts = [
                  "COPYING"
                  "COPYING.LESSERv3"
                  "COPYINGv2"
                  "COPYING.unicode"
                ];
              }
              {
                drv = pkgs.libunistring;
                texts = [
                  "COPYING"
                  "COPYING.LIB"
                ];
              }
              {
                drv = pkgs.cacert;
                spdxTexts = [ "MPL-2.0" ];
                note = "The CA certificates from NSS's certdata.txt (the source above), in /etc/ssl/certs.";
              }
            ];
          };
          hub-container = pkgs.dockerTools.buildLayeredImage {
            name = "ghcr.io/fruitiex/oriel-hub";
            tag = "main";
            contents = [ pkgs.cacert ];
            # Licenses in /licenses: the hub's and its Rust crates', and those
            # of the Nix packages in the image.
            extraCommands = ''
              mkdir -p data tmp licenses
              chmod 1777 tmp
              cp -r ${hub}/share/licenses/oriel-hub/. ${hub-closure-notices}/. licenses/
            '';
            fakeRootCommands = "chown 10001:10001 data";
            config = {
              User = "10001:10001";
              Entrypoint = [ "${hub}/bin/oriel-hub" ];
              Env = [
                "ORIEL_HUB_BIND=0.0.0.0:8080"
                "ORIEL_HUB_DATA_DIR=/data"
                "SSL_CERT_FILE=${pkgs.cacert}/etc/ssl/certs/ca-bundle.crt"
              ];
              ExposedPorts = {
                "8080/tcp" = { };
                "48700/udp" = { };
              };
              Volumes."/data" = { };
              Labels = {
                "org.opencontainers.image.source" = "https://github.com/FruitieX/oriel";
                "org.opencontainers.image.revision" = self.rev or "dirty";
                "org.opencontainers.image.licenses" = "MIT OR Apache-2.0";
              };
            };
          };
          default = pkgs.rustPlatform.buildRustPackage {
            pname = "oriel";
            version = "0.1.0";
            src = lib.cleanSource ./.;
            cargoLock.lockFile = ./Cargo.lock;
            cargoBuildFlags = [
              "-p"
              "oriel"
            ];
            # Shown in Settings → App (the source has no .git).
            ORIEL_GIT_SHA = self.shortRev or self.dirtyShortRev or "unknown";
            ORIEL_BUILD_DATE =
              let
                d = self.lastModifiedDate or "19700101000000";
              in
              "${builtins.substring 0 4 d}-${builtins.substring 4 2 d}-${builtins.substring 6 2 d} ${builtins.substring 8 2 d}:${builtins.substring 10 2 d} UTC";
            doCheck = false;
            nativeBuildInputs = with pkgs; [
              pkg-config
              cmake
              rustPlatform.bindgenHook
              makeWrapper
              copyDesktopItems
              cargo-about
              jq
            ];
            desktopItems = [
              (pkgs.makeDesktopItem {
                name = "oriel";
                desktopName = "oriel";
                genericName = "Remote desktop";
                comment = "Connect to other computers or share this one";
                exec = "oriel";
                icon = "oriel";
                startupWMClass = "oriel";
                categories = [
                  "Network"
                  "RemoteAccess"
                ];
              })
            ];
            postInstall = ''
              install -Dm644 assets/oriel.svg $out/share/icons/hicolor/scalable/apps/oriel.svg
            ''
            + rustNotices "oriel";
            buildInputs = [
              pkgs.ffmpeg_8.dev
              pkgs.opus
            ]
            ++ lib.optionals pkgs.stdenv.hostPlatform.isLinux (
              [
                pkgs.pipewire.dev
                pkgs.systemd.dev
              ]
              ++ linuxRuntimeLibs pkgs
            );
            postFixup = lib.optionalString pkgs.stdenv.hostPlatform.isLinux ''
              wrapProgram $out/bin/oriel \
                --prefix LD_LIBRARY_PATH : ${lib.makeLibraryPath (linuxRuntimeLibs pkgs ++ [ pyrowave ])}
            '';
            meta = {
              description = "Low-latency remote desktop host and client";
              mainProgram = "oriel";
            };
          };
        }
        // lib.optionalAttrs (system == "x86_64-linux") {
          # The same for the DLLs scripts/package-windows.sh takes from Nix.
          third-party-meta-windows = pkgs.callPackage ./nix/third-party-meta.nix {
            nixpkgsRev = nixpkgs.rev;
            roots = with pkgs.pkgsCross.mingw-msvcrt-x86_64; [
              (callPackage ./nix/pyrowave.nix { })
              windows.pthreads
            ];
          };
        }
      );

      devShells = forAllSystems (
        system:
        let
          pkgs = pkgsFor system;
          lib = pkgs.lib;
          isLinux = pkgs.stdenv.hostPlatform.isLinux;
          # Cross-compiling the Windows host is set up on x86_64 Linux only.
          windowsCross = system == "x86_64-linux";
          mingw = pkgs.pkgsCross.mingw-msvcrt-x86_64;
          pyrowave = pkgs.callPackage ./nix/pyrowave.nix { };

          rust = pkgs.rust-bin.stable.latest.default.override {
            extensions = [
              "rust-src"
              "rust-analyzer"
              "clippy"
              "rustfmt"
            ];
            targets = lib.optional windowsCross "x86_64-pc-windows-gnu";
          };

          # Prebuilt LGPL FFmpeg for the Windows host (NVENC, AMF and QSV/VPL
          # encoders, D3D11VA). BtbN prunes daily autobuilds after about two
          # weeks but keeps the last one of each month for two years: use one
          # of those, of the same FFmpeg release.
          ffmpeg-win64 = pkgs.fetchzip {
            url = "https://github.com/BtbN/FFmpeg-Builds/releases/download/autobuild-2026-10-31-12-59/ffmpeg-n8.1.3-27-g8dca1586f4-win64-lgpl-shared-8.1.zip";
            hash = "sha256-lIgbmVwjmvEoKbJzakNfE3ocQSNqObBVmLb040KZrIM=";
          };

          # Cross-compiling for the Steam Frame (SteamOS on ARM64, glibc 2.39):
          # zig links against an older glibc's symbols, whatever nixpkgs
          # has. Headers and libraries of what SteamOS brings (ALSA, PipeWire,
          # udev) come from nixpkgs' ARM64 packages, only to build against.
          frameShell =
            let
              arm = pkgsFor "aarch64-linux";
              # As ffmpeg-win64, LGPL with software decoders to fall back on.
              ffmpeg-arm64 = pkgs.fetchzip {
                url = "https://github.com/BtbN/FFmpeg-Builds/releases/download/autobuild-2026-10-31-12-59/ffmpeg-n8.1.3-27-g8dca1586f4-linuxarm64-lgpl-shared-8.1.tar.xz";
                hash = "sha256-+WSHCc6X3/K0PpptQFVcun48XkAi0AiZVxnIk6AJffo=";
              };
            in
            pkgs.mkShell {
              nativeBuildInputs = with pkgs; [
                (rust-bin.stable.latest.default.override {
                  extensions = [ "clippy" ];
                  targets = [ "aarch64-unknown-linux-gnu" ];
                })
                cargo-zigbuild
                zig
                pkg-config
                cmake
                ninja
                # License notices (scripts/rust-notices.sh)
                cargo-about
                jq
                # The icon, and where libraries find each other.
                resvg
                patchelf
              ];
              LIBCLANG_PATH = "${pkgs.llvmPackages.libclang.lib}/lib";
              ORIEL_FFMPEG_ARM64 = ffmpeg-arm64;
              ORIEL_FRAME_PKG_CONFIG_PATH = lib.makeSearchPathOutput "dev" "lib/pkgconfig" [
                arm.alsa-lib
                arm.pipewire
                arm.systemdLibs
              ];
              ORIEL_FRAME_GLIBC_HEADERS = "${arm.glibc.dev}/include";
              shellHook = remapPathsHook;
            };

          androidShell =
            { emulator }:
            let
              androidSdk = android-nixpkgs.sdk.${system} (
                sdk:
                with sdk;
                [
                  cmdline-tools-latest
                  build-tools-37-0-0
                  platform-tools
                  platforms-android-37-0
                  ndk-30-0-16248370
                ]
                ++ lib.optionals emulator [
                  sdk.emulator
                  system-images-android-37-0-google-apis-x86-64
                ]
              );
              rustAndroid = pkgs.rust-bin.stable.latest.default.override {
                extensions = [
                  "rust-src"
                  "clippy"
                  "rustfmt"
                ];
                targets = [
                  "aarch64-linux-android"
                  "x86_64-linux-android"
                ];
              };
            in
            pkgs.mkShell {
              nativeBuildInputs = with pkgs; [
                rustAndroid
                cargo-ndk
                jdk17
                cmake
                ninja
                pkg-config
                zip
                unzip
                # The launcher icon from assets/oriel.svg.
                resvg
                # License notices (scripts/rust-notices.sh)
                cargo-about
                jq
              ];
              shellHook = remapPathsHook;
              ANDROID_HOME = "${androidSdk}/share/android-sdk";
              ANDROID_SDK_ROOT = "${androidSdk}/share/android-sdk";
              ANDROID_NDK_HOME = "${androidSdk}/share/android-sdk/ndk/30.0.16248370";
              JAVA_HOME = "${pkgs.jdk17}";
              LIBCLANG_PATH = "${pkgs.llvmPackages.libclang.lib}/lib";
            };
        in
        lib.optionalAttrs windowsCross {
          # The Steam Frame client: `scripts/build-frame.sh`.
          frame = frameShell;
        }
        // {
          # The Android client: `scripts/build-android.sh` builds the APK.
          android = androidShell { emulator = true; };
          # The same without the emulator, for CI.
          android-ci = androidShell { emulator = false; };


          default = pkgs.mkShell (
            {
              nativeBuildInputs =
                with pkgs;
                [
                  rust
                  # License notices (scripts/third-party-notices.sh,
                  # scripts/rust-notices.sh)
                  jq
                  cargo-about
                  # Windows installer (scripts/package-windows.sh)
                  nsis
                  zip
                  pkg-config
                  clang
                  cmake
                  ninja
                  glslang
                ]
                ++ lib.optionals isLinux [ vulkan-tools iproute2 util-linux ]
                # The app icon (scripts/package-macos.sh)
                ++ lib.optionals pkgs.stdenv.hostPlatform.isDarwin [ resvg ]
                ++ lib.optionals windowsCross [ wineWow64Packages.stable ];
              buildInputs =
                with pkgs;
                [
                  ffmpeg_8.dev
                  ffmpeg_8.lib
                  opus
                  vulkan-headers
                ]
                ++ lib.optionals isLinux (
                  [
                    pipewire.dev
                    systemd.dev
                  ]
                  ++ linuxRuntimeLibs pkgs
                );

              LIBCLANG_PATH = "${pkgs.llvmPackages.libclang.lib}/lib";
              # No run path to ./outputs/out/lib (the shell's $out) in the
              # binaries built here.
              NIX_NO_SELF_RPATH = true;
              shellHook =
                remapPathsHook
                + lib.optionalString windowsCross ''
                  export CARGO_TARGET_X86_64_PC_WINDOWS_GNU_RUSTFLAGS="$CARGO_TARGET_X86_64_PC_WINDOWS_GNU_RUSTFLAGS $ORIEL_REMAP_RUSTFLAGS"
                  # winpthreads' headers (sched.h for AWS-LC's jitterentropy);
                  # the mingw compiler does not search them on its own.
                  export CFLAGS_x86_64_pc_windows_gnu="-isystem ${mingw.windows.pthreads}/include $CFLAGS"
                  # Prefixed mingw tools (dlltool for windows-rs import libraries).
                  export PATH="$PATH:${mingw.stdenv.cc}/bin:${mingw.stdenv.cc.bintools.bintools}/bin"
                '';
            }
            // lib.optionalAttrs isLinux {
              ORIEL_PYROWAVE_LIB = "${pyrowave}/lib/libpyrowave-shared.so.1";
              LD_LIBRARY_PATH = lib.makeLibraryPath (linuxRuntimeLibs pkgs);
            }
            // lib.optionalAttrs pkgs.stdenv.hostPlatform.isDarwin {
              # PyroWave's native Metal port (see nix/pyrowave.nix).
              ORIEL_PYROWAVE_LIB = "${pyrowave}/lib/libpyrowave-metal.1.dylib";
            }
            // lib.optionalAttrs windowsCross {
              # The mingw compiler is not on nativeBuildInputs: its setup hook
              # would take over CC for native builds.
              CARGO_TARGET_X86_64_PC_WINDOWS_GNU_LINKER = "${mingw.stdenv.cc}/bin/x86_64-w64-mingw32-cc";
              CARGO_TARGET_X86_64_PC_WINDOWS_GNU_RUSTFLAGS = "-L native=${mingw.windows.pthreads}/lib";
              CC_x86_64_pc_windows_gnu = "${mingw.stdenv.cc}/bin/x86_64-w64-mingw32-cc";
              CXX_x86_64_pc_windows_gnu = "${mingw.stdenv.cc}/bin/x86_64-w64-mingw32-c++";
              AR_x86_64_pc_windows_gnu = "${mingw.stdenv.cc.bintools.bintools}/bin/x86_64-w64-mingw32-ar";
              ORIEL_FFMPEG_WIN64 = ffmpeg-win64;
              ORIEL_MINGW_PTHREADS = mingw.windows.pthreads;
              ORIEL_MINGW_CC = mingw.stdenv.cc;
              ORIEL_WINE = "${pkgs.wineWow64Packages.stable}/bin/wine";
              ORIEL_PYROWAVE_WIN64 = mingw.callPackage ./nix/pyrowave.nix { };
            }
          );
        }
      );

      formatter = forAllSystems (system: (pkgsFor system).nixfmt-rfc-style);
    };
}
