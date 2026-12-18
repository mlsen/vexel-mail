# VEXEL Mail (`vexel-mail`)

Ein schlanker, nativer E-Mail-Client für Linux (Wayland) in Rust — in der Designsprache von **VEXEL DE** (Catppuccin Frappé/Macchiato/Mocha/Latte, Inter + JetBrains Mono, Classic Three-Pane Layout), aber komplett eigenständig auch auf anderen Wayland-Compositors (KDE, GNOME, Hyprland, Sway, Niri) nutzbar.

## Architektur

Strikt getrennt in zwei Crates, damit die UI-Schicht jederzeit austauschbar bleibt:

- **`crates/vexel-mail-core` (UI-frei):**
  - Modulares `MailBackend`-Trait: IMAP/SMTP inkl. IDLE-Push, Microsoft Graph / Exchange 365 inkl. OAuth2 (PKCE & Device Code) + Delta-Sync, vorbereitet für On-Prem Exchange EWS
  - Lokaler SQLite-Cache (WAL) inkl. FTS5-Volltextsuche, Rich-HTML-Parser & Attachment-Cache
  - Konfiguration (`~/.config/vexel-mail/config.toml`), sichere Credential-Ablage (Secret Service / `0600` `secrets.toml` / `password_cmd`) & vorbereitet für spätere Kalender-/Kontakte-Module
- **`crates/vexel-mail` (Wayland-UI auf `vexel-ui`):**
  - Variante-A Three-Pane-Layout (Konten/Ordner · Nachrichtenliste · nativer Rich-HTML-Lesebereich + Quick-Reply + Multi-Line Compose mit Markdown-Formatierung)
  - Live-Theme-Sync mit `vexel-wm` (und automatischer Fallback auf eingebettete Catppuccin-Themes außerhalb von VEXEL DE)
  - Tastatur-Shortcuts: `j`/`k` (Navigation), `/` (Suche), `c` (Verfassen), `r` (Antworten), `s` (Markieren), `u` (Ungelesen), `e` (Archiv), `F5` (Sync), `Alt+t` (Theme wechseln)

## Exchange 365 / Microsoft 365 einrichten (Entra ID)

Da `vexel-mail` keine fest einprogrammierten App-Secrets enthält, registrierst du in deinem Microsoft Entra ID (Azure AD) Tenant einmalig eine schlanke Public-Client-App:

1. **Entra ID → App-Registrierungen → Neue Registrierung** (z. B. `VEXEL Mail`).
2. **Umleitungs-URI (Redirect URI):** Plattform **Mobile und Desktopanwendungen** → `http://localhost` (für Browser-PKCE).
3. **Authentifizierung → Erweiterte Einstellungen:** **Öffentliche Clientflows zulassen (`Allow public client flows`) = Ja** (für Device-Code-Flow).
4. **API-Berechtigungen (Delegated, Microsoft Graph):**
   - `offline_access`
   - `User.Read`
   - `Mail.ReadWrite`
   - `Mail.Send`
5. **Anwendungs-ID (Client-ID)** und optional **Verzeichnis-ID (Tenant-ID)** in `vexel-mail` unter **`+ Konto` → `Exchange 365`** oder per CLI eingeben.

## Entwicklung & Start

```bash
# Entwicklungs-Shell mit Rust, Wayland-Libs & Fonts
nix develop

# Tests & Clippy
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings

# Starten (Standard: Catppuccin Frappé bzw. aktives VEXEL-DE-Theme)
cargo run --release -p vexel-mail

# Mit speziellem Theme außerhalb von VEXEL DE
cargo run --release -p vexel-mail -- --theme mocha

# IMAP/SMTP-Konto direkt per CLI anlegen & testen
vexel-mail account add --email name@mailbox.org
vexel-mail account add --email name@mailbox.org --password-cmd "pass show mail/mailbox"

# Exchange 365 Konto per CLI anlegen (Browser-PKCE oder Device-Code z. B. in VMs/headless)
vexel-mail account add-m365 --client-id <CLIENT_ID> --tenant-id <TENANT_ID_ODER_common>
vexel-mail account add-m365 --client-id <CLIENT_ID> --tenant-id <TENANT_ID> --device-code

# Konten auflisten, testen, entfernen
vexel-mail account list
vexel-mail account test <ACCOUNT_ID>
vexel-mail account remove <ACCOUNT_ID>
```
