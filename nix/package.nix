{
  pkgs,
  vexelDeSrc ? ../../vexel-de,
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

  # Pick sub-paths of vexel-de without importing the whole checkout: interpolating a plain
  # path would copy every file of it (incl. target/ and the multi-GB VM disk image) into the store.
  deSub =
    p:
    if builtins.isPath vexelDeSrc then
      builtins.path {
        path = vexelDeSrc + "/${p}";
        name = "vexel-de-${baseNameOf p}";
        filter = path: type: baseNameOf path != "target";
      }
    else
      "${vexelDeSrc}/${p}";
in
pkgs.rustPlatform.buildRustPackage {
  pname = "vexel-mail";
  version = "0.1.0";

  src = pkgs.runCommand "vexel-mail-combined-src" { } ''
    mkdir -p $out/vexel-mail $out/vexel-de/crates
    cp -r ${mailSrc}/. $out/vexel-mail/
    cp -r ${deSub "crates/vexel-ui"} $out/vexel-de/crates/vexel-ui
    cp -r ${deSub "crates/vexel-protocol"} $out/vexel-de/crates/vexel-protocol
    cp -r ${deSub "crates/vexel-i18n"} $out/vexel-de/crates/vexel-i18n
    # vexel-i18n embeds the desktop's catalogs from here.
    cp -r ${deSub "locales"} $out/vexel-de/locales
    # vexel-ui/-protocol inherit version/edition/deps from the vexel-de workspace, so cargo
    # needs its root manifest; restrict the member list to the crates vendored above.
    sed '/^members = \[/,/^\]/c members = ["crates/vexel-protocol", "crates/vexel-ui", "crates/vexel-i18n"]' \
      ${deSub "Cargo.toml"} > $out/vexel-de/Cargo.toml
    chmod -R u+w $out
  '';

  sourceRoot = "vexel-mail-combined-src/vexel-mail";

  cargoLock = {
    lockFile = ../Cargo.lock;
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
