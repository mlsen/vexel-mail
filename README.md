# VEXEL Mail (`vexel-mail`)

Ein schlanker, nativer E-Mail-Client für Linux (Wayland) in Rust — in der Designsprache von **VEXEL DE** (Catppuccin Frappé/Macchiato/Mocha/Latte, Inter + JetBrains Mono, Classic Three-Pane Layout), aber komplett eigenständig auch auf anderen Wayland-Compositors (KDE, GNOME, Hyprland, Sway, Niri) nutzbar.

## Architektur

Strikt getrennt in zwei Crates, damit die UI-Schicht jederzeit austauschbar bleibt:

- **`crates/vexel-mail-core` (UI-frei):**
  - Modulares `MailBackend`-Trait (geplant: IMAP/SMTP, Microsoft Graph / Exchange 365, später On-Prem Exchange EWS)
  - Lokaler SQLite-Cache inkl. FTS5-Volltextsuche
  - Konfiguration (`~/.config/vexel-mail/config.toml`) & vorbereitet für spätere Kalender-/Kontakte-Module
- **`crates/vexel-mail` (Wayland-UI auf `vexel-ui`):**
  - Variante-A Three-Pane-Layout (Konten/Ordner · Nachrichtenliste · Lesebereich + Quick-Reply + Compose-Modal)
  - Live-Theme-Sync mit `vexel-wm` (und automatischer Fallback auf eingebettete Catppuccin-Themes außerhalb von VEXEL DE)
  - Tastatur-Shortcuts: `j`/`k` (Navigation), `/` (Suche), `c` (Verfassen), `r` (Antworten), `s` (Markieren), `u` (Ungelesen), `t` (Theme wechseln)

## Entwicklung & Start

```bash
# Entwicklungs-Shell mit Rust, Wayland-Libs & Fonts
nix develop

# Tests & Clippy
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings

# Starten (Standard: Catppuccin Frappé bzw. aktives VEXEL-DE-Theme)
cargo run -p vexel-mail

# Mit speziellem Theme außerhalb von VEXEL DE
cargo run -p vexel-mail -- --theme mocha

# Echtes IMAP/SMTP-Konto direkt per CLI anlegen & testen
cargo run -p vexel-mail -- account add --email name@mailbox.org
# Oder mit externem Passwort-Manager (pass, rbw, secret-tool, ...):
cargo run -p vexel-mail -- account add --email name@mailbox.org --password-cmd "pass show mail/mailbox"
cargo run -p vexel-mail -- account list
cargo run -p vexel-mail -- account test imap-name-mailbox-org
```
