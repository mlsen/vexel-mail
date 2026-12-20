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

in
pkgs.rustPlatform.buildRustPackage {
  pname = "vexel-mail";
  version = "0.1.0";

  src = mailSrc;

  cargoLock = {
    lockFile = ../Cargo.lock;
    # vexel-ui, vexel-protocol and vexel-i18n: git deps on vexel-de, pinned by `rev` in Cargo.toml.
    allowBuiltinFetchGit = true;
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
    # Spell checking: hunspell with German/English dictionaries as a fallback (suffix: a
    # checker and dictionaries installed on the system win).
    wrapProgram $out/bin/vexel-mail \
      --prefix LD_LIBRARY_PATH : "${lib.makeLibraryPath runtimeLibs}" \
      --suffix PATH : "${lib.makeBinPath [ pkgs.hunspell ]}" \
      --suffix DICPATH : "${pkgs.hunspellDicts.de_DE}/share/hunspell:${pkgs.hunspellDicts.en_US}/share/hunspell"
  '';

  meta = with lib; {
    description = "Lightweight native Wayland email, calendar & contacts client in Rust";
    license = licenses.mit;
    platforms = platforms.linux;
    mainProgram = "vexel-mail";
  };
}
