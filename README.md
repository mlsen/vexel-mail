# VEXEL Mail (`vexel-mail`)

Ein schlanker, nativer E-Mail-, Kalender- & Kontakte-Client für Linux (Wayland) in Rust — in der Designsprache von **VEXEL DE** (Catppuccin Frappé/Macchiato/Mocha/Latte, Inter + JetBrains Mono, Classic Three-Pane Layout), aber komplett eigenständig auch auf anderen Wayland-Compositors (KDE, GNOME, Hyprland, Sway, Niri) nutzbar.

## Architektur & Features

Strikt getrennt in zwei Crates, damit die UI-Schicht jederzeit austauschbar bleibt:

- **`crates/vexel-mail-core` (UI-frei):**
  - **IMAP + SMTP** inkl. `IMAP IDLE` Push, `IMAP APPEND` in Gesendet, CC & Dateianhänge, `.ics`-Termineinladungen
  - **Rechtschreibprüfung beim Schreiben:** rote Wellenlinie unter unbekannten Wörtern, Vorschläge für das Wort am Cursor in der Format-Leiste, „lernen“ schreibt in `~/.config/vexel-mail/dictionary.txt`; nutzt hunspell, enchant-2 oder aspell (Sprache aus dem Locale oder `spell_lang = "de_DE"` in der `config.toml`, `"off"` schaltet ab). Zitate und Signatur werden übersprungen
  - **HTML-Signatur & Inline-Bilder:** in *Konten → Verwalten* eine `.html`-Datei als Signatur hinterlegen (Bilder daneben werden eingebettet); im Verfassen-Fenster fügt `🖼 Bild` Bilder als `![Name](Pfad)` ein, die beim Senden als `cid:`-Teile eingebettet werden
  - **OpenPGP & S/MIME über GnuPG:** in *Konten → Verwalten* `pgp` oder `smime` (optional `:Schlüssel-ID`) eintragen; beim Verfassen `🔏 Signieren` / `🔒 Verschlüsseln` (PGP/MIME bzw. S/MIME, auch für Exchange 365 per MIME-Versand). Eingehende Signaturen werden beim Sync geprüft und im Reader angezeigt; verschlüsselte Mails werden erst auf Klick entschlüsselt – der Klartext bleibt im Arbeitsspeicher, nicht im Cache. Schlüssel/Zertifikate kommen aus `gpg` bzw. `gpgsm`, Passphrasen fragt gpg-agent ab
  - **CalDAV/CardDAV für IMAP-Konten** (Nextcloud, mailbox.org, Posteo, Fastmail, …): in *Konten → Verwalten* Kalender- bzw. Adressbuch-Adresse (oder DAV-Wurzel, z. B. `https://cloud…/remote.php/dav/`) eintragen; Login wie IMAP. Kalenderfenster: 60 Tage zurück bis 1 Jahr voraus
  - **Microsoft 365 / Exchange 365 (Graph API)** inkl. OAuth2 (Browser-PKCE & Device Code), automatischer Token-Rotation, `@odata.deltaLink`-Sync, **Kalender** (`/me/calendarView`, RSVP, Termin erstellen) & **Kontakte** (`/me/contacts`)
  - **Lokaler SQLite-Cache (WAL)** inkl. FTS5-Volltextsuche, Rich-HTML-Parser (inkl. Outlook/Gmail/Plain-Text-Quotes & Tracking-Bild-Blocker), Attachment-Cache & automatischer Kontakterkennung aus E-Mails
  - Sichere Credential-Ablage (System Secret Service / `0600` `~/.config/vexel-mail/secrets.toml` / `password_cmd`)
  - `mailto:`-URI-Parser (RFC 6068) & vorbereitet für On-Premises Exchange (EWS)
- **`crates/vexel-mail` (Wayland-UI auf `vexel-ui`):**
  - **Mail:** Variante-A Three-Pane-Layout, Ungelesen-Zähler pro Konto & Ordner, nativer Rich-HTML-Lesebereich mit Datenschutz-Banner für blockierte externe Bilder, interaktive Termineinladungen, Verschieben in beliebige Ordner, Antworten mit Zitat, Allen antworten, Weiterleiten, Absender-Umschalter, CC, Dateianhänge, Kontakt-Autocomplete, Signaturen & Kontenverwaltung
  - **Kalender:** Monats-Mini-Kalender, Tages-Agenda, Detailansicht mit RSVP (`Zusagen`/`Vorbehalt`/`Ablehnen`), Teams/Zoom/Meet-Beitrittsbutton & `+ Termin`-Dialog
  - **Kontakte:** Adressbuch (M365, Lokal & automatisch aus Mails erkannt), Schnellsuche, Detailansicht mit Direkt-Mail & `+ Kontakt`-Dialog
  - **Shortcuts:** `Alt+1/2/3` (Mail/Kalender/Kontakte), `j`/`k` (Navigation), `/` (Suche), `c` (Verfassen), `r` (Antworten), `a` (Allen antworten), `f` (Weiterleiten), `m` (Ordner), `s` (Markieren), `u` (Ungelesen), `e` (Archiv), `d` (Löschen), `!` (Spam / Kein Spam), `Strg+P` (Drucken / PDF), `F5` (Sync), `Alt+t` (Theme)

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
   - `Calendars.ReadWrite` *(für Kalender & RSVP)*
   - `Contacts.Read` *(für M365-Kontakte)*
   - `MailboxSettings.ReadWrite` *(für die Abwesenheitsnotiz; bestehende Konten einmal neu anmelden)*
5. **Client-ID** und optional **Tenant-ID** in `vexel-mail` unter **`Konten` → `Exchange 365`** oder per CLI eingeben.

## Entwicklung, Packaging & Desktop-Integration

VEXEL Mail nutzt `vexel-ui`, `vexel-protocol` und `vexel-i18n` aus [vexel-de](https://github.com/mlsen/vexel-de). Für `cargo` muss vexel-de neben diesem Checkout liegen:

```bash
git clone https://github.com/mlsen/vexel-de ../vexel-de
```

Nix braucht das nicht: Das Flake holt vexel-de als gepinnten Input (`flake.lock`).

```bash
# Paket bauen (gegen das gepinnte vexel-de)
nix build
# … gegen den lokalen Checkout, z. B. für Änderungen an beiden Repos
nix build --override-input vexel-de path:../vexel-de
# Pin nachziehen, nachdem Änderungen in vexel-de gepusht sind
nix flake update vexel-de

# Entwicklungs-Shell mit Rust, Wayland-Libs & Fonts
nix develop

# Tests & Clippy
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings

# Release bauen & starten
cargo build --release -p vexel-mail
./target/release/vexel-mail

# Desktop-Integration (.desktop, SVG-Icon & mailto:-Handler) im Benutzerprofil installieren
./target/release/vexel-mail desktop install

# Direkt aus einem mailto:-Link starten
./target/release/vexel-mail "mailto:name@firma.de?subject=Hallo&body=Moin!"

# Konten per CLI verwalten
vexel-mail account add --email name@mailbox.org
vexel-mail account add-m365 --client-id <CLIENT_ID> --tenant-id <TENANT_ID> --device-code
vexel-mail account list
vexel-mail account test <ACCOUNT_ID>
vexel-mail account remove <ACCOUNT_ID>
```

Für NixOS / Home-Manager / `vexel-de` stellt das Flake `packages.<system>.default` sowie `vexel-mail.lib.mkPackage { inherit pkgs; }` (optional mit eigenem `vexelDeSrc`; siehe [nix/package.nix](nix/package.nix)) inkl. `.desktop`-Datei, SVG-Icon und `LD_LIBRARY_PATH`-Wrapper bereit.
