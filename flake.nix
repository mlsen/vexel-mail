{
  description = "VEXEL Mail — Lightweight Wayland Mail, Calendar & Contacts Client in Rust (IMAP, Exchange 365)";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-26.11";
    # vexel-ui, vexel-protocol and vexel-i18n come from here (cargo uses them as path deps from
    # ../vexel-de; the package puts this checkout there). Build against a local checkout with
    # `--override-input vexel-de path:../vexel-de`, move the pin with `nix flake update vexel-de`.
    vexel-de = {
      url = "github:mlsen/vexel-de";
      flake = false;
    };
  };

  outputs = { self, nixpkgs, vexel-de }:
    let
      systems = [ "x86_64-linux" "aarch64-linux" ];
      forAllSystems = f: nixpkgs.lib.genAttrs systems (system: f nixpkgs.legacyPackages.${system});
    in
    {
      # Reusable Nix package builder for NixOS / Home-Manager / vexel-de integration:
      #   vexel-mail.lib.mkPackage { inherit pkgs; }  (vexelDeSrc: the pinned vexel-de by default)
      lib.mkPackage = { pkgs, vexelDeSrc ? vexel-de }: import ./nix/package.nix { inherit pkgs vexelDeSrc; };

      packages = forAllSystems (pkgs: {
        default = import ./nix/package.nix { inherit pkgs; vexelDeSrc = vexel-de; };

        desktop-assets = pkgs.runCommand "vexel-mail-desktop-assets" { } ''
          install -Dm644 ${./assets/vexel-mail.desktop} \
            $out/share/applications/vexel-mail.desktop
          install -Dm644 ${./assets/vexel-mail.svg} \
            $out/share/icons/hicolor/scalable/apps/vexel-mail.svg
        '';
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
              sqlite
              xdg-utils
              desktop-file-utils
              inter
              jetbrains-mono
            ] ++ runtimeLibs;

            LD_LIBRARY_PATH = pkgs.lib.makeLibraryPath runtimeLibs;
            RUST_LOG = "info";

            # cargo builds against a vexel-de checkout next to this one.
            shellHook = ''
              if [ ! -d ../vexel-de/crates ]; then
                echo "vexel-mail: cargo needs vexel-de next to this checkout:" >&2
                echo "  git clone https://github.com/mlsen/vexel-de ../vexel-de" >&2
              fi
            '';
          };
        });
    };
}
