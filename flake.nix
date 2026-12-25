{
  description = "VEXEL Mail — Lightweight Wayland Mail, Calendar & Contacts Client in Rust (IMAP, Exchange 365)";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-26.11";
  };

  outputs = { self, nixpkgs }:
    let
      systems = [ "x86_64-linux" "aarch64-linux" ];
      forAllSystems = f: nixpkgs.lib.genAttrs systems (system: f nixpkgs.legacyPackages.${system});
    in
    {
      # Reusable Nix package builder for NixOS / Home-Manager / vexel-de integration:
      #   vexel-mail.lib.mkPackage { inherit pkgs; }
      lib.mkPackage = { pkgs }: import ./nix/package.nix { inherit pkgs; };

      # `pkgs.vexel-mail` for system flakes: nixpkgs.overlays = [ vexel-mail.overlays.default ];
      overlays.default = final: _prev: {
        vexel-mail = import ./nix/package.nix { pkgs = final; };
      };

      # `programs.vexel-mail.enable = true;`: package, mailto: handler and the background
      # daemon as a user service (see nix/module.nix).
      nixosModules.default = import ./nix/module.nix { inherit (self.lib) mkPackage; };

      packages = forAllSystems (pkgs: {
        default = import ./nix/package.nix { inherit pkgs; };

        desktop-assets = pkgs.runCommand "vexel-mail-desktop-assets" { } ''
          install -Dm644 ${./assets/vexel-mail.desktop} \
            $out/share/applications/vexel-mail.desktop
          install -Dm644 ${./assets/vexel-mail.svg} \
            $out/share/icons/hicolor/scalable/apps/vexel-mail.svg
        '';
      });

      checks = forAllSystems (pkgs:
        let
          pkg = import ./nix/package.nix { inherit pkgs; };
        in
        {
          build = pkg;

          tests-and-clippy = pkg.overrideAttrs (old: {
            pname = "vexel-mail-checks";
            nativeBuildInputs = (old.nativeBuildInputs or [ ]) ++ [
              pkgs.clippy
              pkgs.rustfmt
            ];
            FONTCONFIG_FILE = pkgs.makeFontsConf {
              fontDirectories = [
                pkgs.inter
                pkgs.jetbrains-mono
                pkgs.dejavu_fonts
              ];
            };
            cargoBuildFlags = [ ];
            doCheck = false;
            buildPhase = ''
              runHook preBuild
              export XDG_CACHE_HOME="$TMPDIR/cache"
              mkdir -p "$XDG_CACHE_HOME"
              cargo fmt --all -- --check
              cargo clippy --workspace --all-targets -- -D warnings
              cargo test --workspace
              runHook postBuild
            '';
            installPhase = ''
              mkdir -p $out
              touch $out/passed
            '';
            postInstall = "";
          });
        });

      devShells = forAllSystems (pkgs:
        let
          runtimeLibs = with pkgs; [
            wayland
            libxkbcommon
            dbus
            fontconfig
            freetype
            openssl
            sqlite
          ];
        in
        {
          default = pkgs.mkShell {
            packages = with pkgs; [
              rustc
              cargo
              rustfmt
              clippy
              rust-analyzer
              pkg-config
              git
              util-linux # flock for dev/cargo-local
              sqlite
              xdg-utils
              desktop-file-utils
              inter
              jetbrains-mono
            ] ++ runtimeLibs;

            LD_LIBRARY_PATH = pkgs.lib.makeLibraryPath runtimeLibs;
            RUST_LOG = "info";

            # dev/cargo-local: cargo against a local vexel-de checkout (../vexel-de).
            shellHook = ''
              export PATH="$PWD/dev:$PATH"
            '';
          };
        });
    };
}
