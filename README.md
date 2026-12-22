# VEXEL Mail (`vexel-mail`)

Ein schlanker, nativer E-Mail-, Kalender- & Kontakte-Client für Linux (Wayland) in Rust — in der Designsprache von **VEXEL DE** (Catppuccin Frappé/Macchiato/Mocha/Latte, Inter + JetBrains Mono, Classic Three-Pane Layout), aber komplett eigenständig auch auf anderen Wayland-Compositors (KDE, GNOME, Hyprland, Sway, Niri) nutzbar.

## Architektur & Features

Strikt getrennt in zwei Crates, damit die UI-Schicht jederzeit austauschbar bleibt:

- **`crates/vexel-mail-core` (UI-frei):**
  - **IMAP + SMTP** inkl. kurzem Session-Pooling, `XOAUTH2`-Authentifizierung (z. B. Gmail/Outlook), `IMAP IDLE` Push, `IMAP APPEND` in Gesendet, CC & Dateianhänge, `.ics`-Termineinladungen, RFC-2369 `List-Unsubscribe` & Roh-Header-Speicherung
  - **Rechtschreibprüfung beim Schreiben:** rote Wellenlinie unter unbekannten Wörtern, Vorschläge für das Wort am Cursor in der Format-Leiste, „lernen“ schreibt in `~/.config/vexel-mail/dictionary.txt`; nutzt hunspell, enchant-2 oder aspell (Sprache aus dem Locale oder `spell_lang = "de_DE"` in der `config.toml`, `"off"` schaltet ab). Zitate und Signatur werden übersprungen
  - **HTML-Signatur & Inline-Bilder:** in *Konten → Verwalten* eine `.html`-Datei als Signatur hinterlegen (Bilder daneben werden eingebettet); im Verfassen-Fenster fügt `🖼 Bild` Bilder als `![Name](Pfad)` ein, die beim Senden als `cid:`-Teile eingebettet werden
  - **OpenPGP & S/MIME über GnuPG:** in *Konten → Verwalten* `pgp` oder `smime` (optional `:Schlüssel-ID`) eintragen; beim Verfassen `🔏 Signieren` / `🔒 Verschlüsseln` (PGP/MIME bzw. S/MIME, auch für Exchange 365 per MIME-Versand). Eingehende Signaturen werden beim Sync geprüft und im Reader angezeigt; verschlüsselte Mails werden erst auf Klick entschlüsselt – der Klartext bleibt im Arbeitsspeicher, nicht im Cache. Schlüssel/Zertifikate kommen aus `gpg` bzw. `gpgsm`, Passphrasen fragt gpg-agent ab
  - **CalDAV/CardDAV für IMAP-Konten** (Nextcloud, mailbox.org, Posteo, Fastmail, …): vollständiges Lesen, Erstellen, Bearbeiten & Löschen von Terminen (inkl. `RRULE`-Wiederholungen) und Kontakten inkl. vCard-Import/Export (`.vcf`). Kalenderfenster: 60 Tage zurück bis 1 Jahr voraus. Unveränderte Kalender und Adressbücher werden übersprungen (`getctag`/`sync-token`), aus geänderten nur neue und geänderte Einträge geladen (ETag-Vergleich, Multiget)
  - **Microsoft 365 / Exchange 365 (Graph API)** inkl. OAuth2 (Browser-PKCE & Device Code), automatischer Token-Rotation, `@odata.deltaLink`-Sync, Unterordner in beliebiger Tiefe, **Kalender** (`/me/calendarView`, RSVP, Termin erstellen/bearbeiten/löschen inkl. Serien) & **Kontakte** (`/me/contacts`, Lesen/Schreiben/Löschen)
  - **Lokaler SQLite-Cache (WAL)** inkl. FTS5-Volltextsuche mit strukturierten Suchoperatoren (`from:`, `to:`, `subject:`, `has:attachment`, `has:invite`, `is:unread`/`read`/`flagged`, `before:`, `after:`, `in:`/`folder:`), Rich-HTML-Parser (inkl. Inline-Bilder, Outlook/Gmail/Plain-Text-Quotes & 1×1-Tracking-Blocker), Attachment-Cache, zeitgesteuerter Postausgang (Senden später, Wiederholung nach Fehlern), lokale Filterregeln (`[[rules]]` in `config.toml`) & automatischer Kontakterkennung
  - Sichere Credential-Ablage (System Secret Service / `0600` `~/.config/vexel-mail/secrets.toml` / `password_cmd`)
  - `mailto:`-URI-Parser (RFC 6068). On-Premises-Exchange (EWS) gibt es bisher nur als Kontotyp, ohne Sync
- **`crates/vexel-mail` (Wayland-UI auf `vexel-ui`):**
  - **Mail:** Variante-A Three-Pane-Layout mit frei verschiebbaren Spaltentrennern (persistent in `config.toml`), Rechtsklick-Kontextmenü, Unterhaltungen (`Threads`-Schalter: nach Antwort-Headern, Aktionen gelten für die ganze Unterhaltung), Ungelesen-Zähler pro Konto & Ordner, nativer Rich-HTML-Lesebereich mit Textauswahl (`Strg+C`), Suche in der Mail (`Strg+F`), externe Bilder auf Klick oder für vertraute Absender (nie im Spam, nur öffentliche Adressen), `Abbestellen` (`List-Unsubscribe`), Header- & Inhaltsansicht (`Alt+U`), Undo-Send-Toast & zeitgesteuertem Versand (`⏰`), interaktiven Termineinladungen, Verschieben in beliebige Ordner, Antworten/Allen antworten/Weiterleiten, Kontakt-Autocomplete, Signaturen & Kontenverwaltung
  - **Kalender:** Monats-Mini-Kalender, **Agenda- und 7-Tage-Wochenansicht**, Multi-Kalender-Ein-/Ausblenden pro Konto, Detailansicht mit RSVP (`Zusagen`/`Vorbehalt`/`Ablehnen`), Teams/Zoom/Meet-Beitrittsbutton & vollständigem Erstellen/Bearbeiten/Löschen inkl. Serienregeln
  - **Kontakte:** Adressbuch (M365, CardDAV, Lokal & automatisch aus Mails erkannt), Schnellsuche, Detailansicht mit Direkt-Mail, Erstellen/Bearbeiten/Löschen & `.vcf` vCard-Import/Export
  - **Hintergrund-Daemon (`vexel-mail daemon`):** kopfloser Sync-Dienst für IMAP IDLE, geplante Postausgänge, Kalender-Erinnerungen & klickbare Desktop-Benachrichtigungen. Ist das Fenster offen, ruht er ganz und überlässt ihm Abgleich, Benachrichtigungen, Erinnerungen und den Postausgang; schließt es, gleicht er einmal vollständig ab und übernimmt wieder. Kontenänderungen in der `config.toml` übernimmt er selbst, `SIGTERM` beendet ihn nach laufenden Sendungen
  - **Shortcuts:** `Alt+1/2/3` (Mail/Kalender/Kontakte), `j`/`k` (Navigation), `/` bzw. `Strg+K` (Suche), `Strg+F` (In Mail suchen), `Strg+C` (Markierten Text kopieren), `c` (Verfassen), `r` (Antworten), `a` (Allen antworten), `f` (Weiterleiten), `m` (Ordner), `s` (Markieren), `u` (Ungelesen), `e` (Archiv), `d` (Löschen), `!` (Spam / Kein Spam), `Strg+P` (Drucken / PDF), `F5` (Sync), `Alt+U` (Header & Inhalt), `?` (alle Kürzel)

## IMAP mit XOAUTH2 (z. B. Gmail)

Bei `imap_auth = "xoauth2"` ist das „Passwort“ ein OAuth2-**Access-Token**, und das läuft nach etwa einer Stunde ab. Ein einmal gespeichertes Token funktioniert also nur kurz: Für den Dauerbetrieb muss `password_cmd` bei jedem Aufruf ein frisches Token ausgeben (z. B. [`oama`](https://github.com/pdobsan/oama) oder `mutt_oauth2.py`). VEXEL Mail ruft den Befehl bei jeder Verbindung auf. Für IMAP und SMTP gilt dasselbe Token.

```toml
[[accounts]]
imap_auth = "xoauth2"
password_cmd = "oama access ich@gmail.com"
```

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
   - `Contacts.ReadWrite` *(für M365-Kontakte lesen/bearbeiten; bestehende Konten zum Bearbeiten einmal neu anmelden)*
   - `MailboxSettings.ReadWrite` *(für die Abwesenheitsnotiz; bestehende Konten einmal neu anmelden)*
5. **Client-ID** und optional **Tenant-ID** in `vexel-mail` unter **`Konten` → `Exchange 365`** oder per CLI eingeben.

## Entwicklung, Packaging & Desktop-Integration

VEXEL Mail nutzt `vexel-ui`, `vexel-protocol` und `vexel-i18n` aus [vexel-de](https://github.com/mlsen/vexel-de) als Git-Abhängigkeiten, festgenagelt auf einen Commit (`rev` in `Cargo.toml`). Alle anderen Abhängigkeiten stehen auf exakten Versionen (`=x.y.z`). `cargo build` und `nix build` brauchen also keinen vexel-de-Checkout.

```bash
# Gegen einen lokalen vexel-de-Checkout (../vexel-de oder $VEXEL_DE_DIR) bauen, z. B. für
# Änderungen an beiden Repos (in `nix develop` auf dem PATH; Cargo.lock bleibt unverändert)
cargo-local build
cargo-local test --workspace

# Pin nachziehen, nachdem Änderungen in vexel-de gepusht sind: `rev` in Cargo.toml auf den
# neuen Commit setzen (alle drei Zeilen), dann
cargo update -p vexel-ui -p vexel-protocol -p vexel-i18n

# Entwicklungs-Shell mit Rust, Wayland-Libs & Fonts
nix develop

# Tests, Clippy & Nix Flake Checks
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
nix flake check

# Hintergrund-Daemon (IMAP IDLE, geplante Mails, Erinnerungen & Benachrichtigungen)
vexel-mail daemon

# Release bauen & starten
cargo build --release -p vexel-mail
./target/release/vexel-mail

# Desktop-Integration (.desktop, SVG-Icon & mailto:-Handler) im Benutzerprofil installieren
./target/release/vexel-mail desktop install

# Direkt aus einem mailto:-Link starten. Läuft schon ein Fenster, öffnet es das Verfassen-Fenster
# und kommt nach vorn; es gibt immer nur ein Fenster pro Postfach-Cache
./target/release/vexel-mail "mailto:name@firma.example?subject=Hallo&body=Moin!"

# Konten per CLI verwalten
vexel-mail account add --email name@mailbox.org
vexel-mail account add-m365 --client-id <CLIENT_ID> --tenant-id <TENANT_ID> --device-code
vexel-mail account list
vexel-mail account test <ACCOUNT_ID>
vexel-mail account remove <ACCOUNT_ID>
```

### NixOS / VEXEL OS

Das Flake bringt ein NixOS-Modul mit ([nix/module.nix](nix/module.nix)). Es installiert das Paket samt `.desktop`-Datei, Icon und `mailto:`-Zuordnung und startet `vexel-mail daemon` als systemd-Benutzerdienst in jeder grafischen Sitzung (VEXEL DE ebenso wie GNOME, KDE, Sway …):

```nix
# flake.nix des Systems (bei VEXEL OS: /etc/nixos/flake.nix)
inputs.vexel-mail.url = "github:mlsen/vexel-mail";

# in den Modulen des Systems
imports = [ inputs.vexel-mail.nixosModules.default ];
programs.vexel-mail.enable = true;
# programs.vexel-mail.daemon.enable = false;      # ohne Hintergrunddienst
# programs.vexel-mail.defaultMailClient = false;  # mailto: nicht übernehmen
```

Der Dienst heißt `vexel-mail-daemon` (`systemctl --user status vexel-mail-daemon`). Ohne Modul gibt es `packages.<system>.default`, `overlays.default` (`pkgs.vexel-mail`) und `vexel-mail.lib.mkPackage { inherit pkgs; }` (siehe [nix/package.nix](nix/package.nix)). Der Wrapper des Pakets bringt als Rückfall `hunspell` mit Wörterbüchern, `secret-tool`, `notify-send` und `xdg-open` mit; was im System installiert ist, hat Vorrang.

Zeichnet der Compositor keine Fensterdekoration (GNOME), bringt das Fenster eine eigene Titelleiste mit: ziehen zum Verschieben, Doppelklick zum Maximieren, Rechtsklick für das Fenstermenü, Knöpfe für Minimieren, Maximieren und Schließen, und die Fensterränder ändern die Größe.

Unter VEXEL DE folgt das Fenster Farbschema, Skalierung und Sprache des Desktops, und Passwörter liegen im GNOME-Schlüsselbund der Sitzung. Dateien (Anhänge, Signatur, vCard, „Speichern unter“) wählt man im Dialog von VEXEL Files; auf anderen Desktops kommen `zenity` oder `kdialog` zum Zug, ohne beides die Pfadzeile im Verfassen-Fenster.
