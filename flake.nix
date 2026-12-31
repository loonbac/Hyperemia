{
  description = "Hyperemia: wallpaper daemon (Blood logic + minimal Rust Wayland/wgpu host)";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
  };

  outputs = { self, nixpkgs, ... }:
    let
      lib = nixpkgs.lib;
      systems = [ "x86_64-linux" ];
      forAllSystems = f: lib.genAttrs systems (system: f (import nixpkgs {
        inherit system;
        config.allowUnfree = false;
      }));

      # Blood compiler: official release archive (same one install.sh fetches).
      # Pinned by sha256 so the Blood cdylib build is reproducible.
      bloodVersion = "0.0.28";
      bloodCompiler = pkgs: pkgs.stdenvNoCC.mkDerivation {
        pname = "blood-compiler";
        version = bloodVersion;
        src = pkgs.fetchurl {
          url = "https://github.com/anomalyco/blood/releases/download/v${bloodVersion}/blood-${bloodVersion}-linux-x86_64.tar.gz";
          sha256 = "6722f48ec0407017595c0539682077132385607710f1657e3766884a6483365b";
        };
        dontUnpack = true;
        installPhase = ''
          runHook preInstall
          mkdir -p $out/bin $out/share/blood
          tar -xzf $src -C $out/share/blood
          ln -s $out/share/blood/blood $out/bin/blood
          ln -s $out/share/blood/blood-dev $out/bin/blood-dev
          runHook postInstall
        '';
        meta = {
          description = "Blood language compiler (${bloodVersion})";
          homepage = "https://blood-lang.org";
          platforms = [ "x86_64-linux" ];
        };
      };

      # Blood's release binary expects /lib64/ld-linux-x86-64.so.2 and fingerprints itself by
      # that interpreter path; patching the binary (patchelf/autoPatchelfHook) changes the
      # fingerprint and the compiler then rejects its bundled K2 std-store manifest.
      # In the Nix build sandbox /lib64 does not exist, so bind a glibc there with proot
      # without modifying the binary.
      bloodRunner = pkgs: pkgs.writeShellScriptBin "blood" ''
        exec ${pkgs.proot}/bin/proot -b ${pkgs.glibc}/lib:/lib64 ${bloodCompiler pkgs}/share/blood/blood "$@"
      '';
    in
    {
      packages = forAllSystems (pkgs: {
        hyperemia = pkgs.rustPlatform.buildRustPackage (let
          # Runtime GPU stack: wgpu dlopens Vulkan/EGL/GLES at runtime, so these must be
          # real store references (buildInputs + rpath), not just build-time names.
          runtimeLibs = with pkgs; [ wayland vulkan-loader libxkbcommon mesa libglvnd ];
        in {
          pname = "hyperemia";
          version = "0.1.0";
          src = ./.;
          cargoHash = "sha256-HkmvYpDmRsdtcGXdAuN6amkGt4jMi8VPdmls5i9+8A4=";
          nativeBuildInputs = [ (bloodRunner pkgs) pkgs.pkg-config pkgs.patchelf pkgs.clang pkgs.lld pkgs.binutils pkgs.makeWrapper ];
          buildInputs = runtimeLibs;
          # build.rs runs the Blood compiler to produce the cdylib it links.
          BLOOD_BIN = "${bloodRunner pkgs}/bin/blood";
          BLOOD_CC = "${pkgs.clang}/bin/clang";
          postInstall = ''
            mkdir -p $out/lib
            so="$(find . -name libhyperemia_blood.so | head -n1)"
            if [ -z "$so" ]; then
              echo "libhyperemia_blood.so not found; target tree:" >&2
              find . -maxdepth 6 >&2
              exit 1
            fi
            install -Dm755 "$so" $out/lib/libhyperemia_blood.so
            # ffmpeg/ffprobe for video wallpapers: put them on the wrapped binary's
            # PATH so the daemon works without system ffmpeg.
            wrapProgram $out/bin/hyperemia \
              --prefix PATH : ${pkgs.ffmpeg}/bin
            patchelf --set-rpath "$out/lib:${lib.makeLibraryPath runtimeLibs}" \
              $out/bin/.hyperemia-wrapped
            # Keep the buildInputs closure references (vulkan-loader, mesa, libglvnd,
            # libxkbcommon) that patchelf's rpath shrink would otherwise drop.
            mkdir -p "$out/nix-support"
            for l in ${lib.escapeShellArgs runtimeLibs}; do
              echo "$l" >> "$out/nix-support/runtime-inputs"
            done
          '';
          # Avoid the fixup hook shrinking the explicit GPU rpath entries away.
          dontPatchELF = true;
          allowedReferences = [ "out" ] ++ runtimeLibs ++ [ pkgs.glibc pkgs.bashNonInteractive pkgs.ffmpeg.bin ];
          meta = {
            description = "Wallpaper daemon: Blood state/transitions + Rust layer-shell/wgpu host";
            license = lib.licenses.mit;
            mainProgram = "hyperemia";
            platforms = [ "x86_64-linux" ];
          };
        });
        default = self.packages.${pkgs.stdenv.hostPlatform.system}.hyperemia;
      });

      apps = forAllSystems (pkgs: {
        default = {
          type = "app";
          program = "${self.packages.${pkgs.stdenv.hostPlatform.system}.hyperemia}/bin/hyperemia";
        };
      });

      devShells = forAllSystems (pkgs: {
        default = pkgs.mkShell {
          packages = with pkgs; [
            cargo
            rustc
            rustfmt
            clippy
            pkg-config
            wayland
            vulkan-loader
            libxkbcommon
            mesa
            libglvnd
            (bloodRunner pkgs)
            proot
            glibc
            clang
            lld
            binutils
            ffmpeg
          ];
        };
      });
    };
}
