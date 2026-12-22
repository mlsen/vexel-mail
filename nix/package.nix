{
  pkgs,
}:

let
  lib = pkgs.lib;

  runtimeLibs = with pkgs; [
    wayland
    libxkbcommon
    dbus
    fontconfig
    freetype
    openssl
    sqlite
  ];

  # Only the files cargo needs: never copy build output (target/, result) into the store.
  mailSrc = lib.cleanSourceWith {
    name = "vexel-mail-src";
    src = ./..;
    filter =
      path: type:
      let
        base = baseNameOf path;
      in
      lib.cleanSourceFilter path type
      && !(lib.elem base [
        "target"
        "result"
        "mockups"
      ])
      && !(lib.hasPrefix "result-" base);
  };

  # Hash of the vexel-de checkout at the `rev` pinned in Cargo.toml. When that rev changes:
  #   nix flake prefetch github:mlsen/vexel-de/<rev>     (the "hash" it prints)
  vexelDeHash = "sha256-xNRUSvYL5CNsKnof1QDklg+yrtJm1hRQgyJkR2l6wmc=";

in
pkgs.rustPlatform.buildRustPackage {
  pname = "vexel-mail";
  version = "0.1.0";

  src = mailSrc;

  cargoLock = {
    lockFile = ../Cargo.lock;
    # vexel-ui, vexel-protocol and vexel-i18n: git deps on vexel-de, pinned by `rev` in Cargo.toml.
    # A fixed hash instead of allowBuiltinFetchGit, which downloads while evaluating: that
    # breaks every evaluation without network, such as an offline install from the VEXEL OS ISO.
    outputHashes = lib.genAttrs [
      "vexel-i18n-0.1.0"
      "vexel-protocol-0.1.0"
      "vexel-ui-0.1.0"
    ] (_: vexelDeHash);
  };

  nativeBuildInputs = with pkgs; [
    pkg-config
    makeWrapper
  ];

  buildInputs = runtimeLibs;

  cargoBuildFlags = [
    "-p"
    "vexel-mail"
  ];
  doCheck = false;

  postInstall = ''
    install -Dm644 assets/vexel-mail.desktop \
      $out/share/applications/vexel-mail.desktop
    install -Dm644 assets/vexel-mail.svg \
      $out/share/icons/hicolor/scalable/apps/vexel-mail.svg
    # Helpers the client runs, as a fallback (suffix: what is installed on the system wins):
    # hunspell with German/English dictionaries for spell checking, secret-tool so passwords
    # and tokens go to the Secret Service (GNOME Keyring on VEXEL OS, KWallet, KeePassXC)
    # instead of the 0600 file, notify-send and xdg-open/xdg-mime.
    wrapProgram $out/bin/vexel-mail \
      --prefix LD_LIBRARY_PATH : "${lib.makeLibraryPath runtimeLibs}" \
      --suffix PATH : "${
        lib.makeBinPath [
          pkgs.hunspell
          pkgs.libsecret
          pkgs.libnotify
          pkgs.xdg-utils
        ]
      }" \
      --suffix DICPATH : "${pkgs.hunspellDicts.de_DE}/share/hunspell:${pkgs.hunspellDicts.en_US}/share/hunspell"
  '';

  meta = with lib; {
    description = "Lightweight native Wayland email, calendar & contacts client in Rust";
    license = licenses.mit;
    platforms = platforms.linux;
    mainProgram = "vexel-mail";
  };
}
