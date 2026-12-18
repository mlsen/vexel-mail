{
  pkgs,
  vexelDeSrc ? ../../vexel-de,
}:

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
pkgs.rustPlatform.buildRustPackage {
  pname = "vexel-mail";
  version = "0.1.0";

  src = pkgs.runCommand "vexel-mail-combined-src" { } ''
    mkdir -p $out/vexel-mail $out/vexel-de/crates
    cp -r ${./..}/. $out/vexel-mail/
    cp -r ${vexelDeSrc}/crates/vexel-ui $out/vexel-de/crates/
    cp -r ${vexelDeSrc}/crates/vexel-protocol $out/vexel-de/crates/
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

  cargoBuildFlags = [ "-p" "vexel-mail" ];
  doCheck = false;

  postInstall = ''
    install -Dm644 assets/vexel-mail.desktop \
      $out/share/applications/vexel-mail.desktop
    install -Dm644 assets/vexel-mail.svg \
      $out/share/icons/hicolor/scalable/apps/vexel-mail.svg
    wrapProgram $out/bin/vexel-mail \
      --prefix LD_LIBRARY_PATH : "${pkgs.lib.makeLibraryPath runtimeLibs}"
  '';

  meta = with pkgs.lib; {
    description = "Lightweight native Wayland email, calendar & contacts client in Rust";
    license = licenses.mit;
    platforms = platforms.linux;
    mainProgram = "vexel-mail";
  };
}
