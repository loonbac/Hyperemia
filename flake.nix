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
      bloodVersion = "0.0.23";
      bloodCompiler = pkgs: pkgs.stdenvNoCC.mkDerivation {
        pname = "blood-compiler";
        version = bloodVersion;
        src = pkgs.fetchurl {
          url = "https://github.com/anomalyco/blood/releases/download/v${bloodVersion}/blood-${bloodVersion}-linux-x86_64.tar.gz";
          sha256 = "22bc7b4896607dfc0d69dab91db54416b94367b81646e77d12054f682866ec9a";
        };
        dontUnpack = true;
        nativeBuildInputs = [ pkgs.patchelf ];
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
    in
    {
      packages = forAllSystems (pkgs: {
        hyperemia = pkgs.rustPlatform.buildRustPackage {
          pname = "hyperemia";
          version = "0.1.0";
          src = ./.;
          cargoHash = lib.fakeHash;
          nativeBuildInputs = [ (bloodCompiler pkgs) pkgs.pkg-config pkgs.patchelf ];
          buildInputs = with pkgs; [ wayland vulkan-loader libxkbcommon ];
          # build.rs runs the Blood compiler to produce the cdylib it links.
          BLOOD_BIN = "${bloodCompiler pkgs}/bin/blood";
          postInstall = ''
            mkdir -p $out/lib
            install -Dm755 target/release/build/hyperemia-*/out/libhyperemia_blood.so \
              $out/lib/libhyperemia_blood.so
            patchelf --set-rpath "$out/lib:${lib.makeLibraryPath [ pkgs.wayland pkgs.vulkan-loader ]}" \
              $out/bin/hyperemia
          '';
          meta = {
            description = "Wallpaper daemon: Blood state/transitions + Rust layer-shell/wgpu host";
            license = lib.licenses.mit;
            mainProgram = "hyperemia";
            platforms = [ "x86_64-linux" ];
          };
        };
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
            (bloodCompiler pkgs)
          ];
        };
      });
    };
}
