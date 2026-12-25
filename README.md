# VEXEL Mail (`vexel-mail`)

A lean, native email, calendar & contacts client for Linux (Wayland) in Rust — in the design language of **VEXEL DE** (Catppuccin Frappé/Macchiato/Mocha/Latte, Inter + JetBrains Mono, classic three-pane layout), but fully standalone and usable on other Wayland compositors too (KDE, GNOME, Hyprland, Sway, Niri).

## Architecture & Features

Strictly split into two crates, so the UI layer stays replaceable at any time:

- **`crates/vexel-mail-core` (UI-free):**
  - **IMAP + SMTP** incl. short-lived session pooling, `XOAUTH2` authentication (e.g. Gmail/Outlook), `IMAP IDLE` push, `IMAP APPEND` to Sent, CC & file attachments, `.ics` meeting invitations, RFC 2369 `List-Unsubscribe` & raw header storage
  - **Spell check while writing:** red wavy underline below unknown words, suggestions for the word at the cursor in the format bar, "learn" writes to `~/.config/vexel-mail/dictionary.txt`; uses hunspell, enchant-2 or aspell (language of the interface or `spell_lang = "en_US"` in `config.toml`, `"off"` disables it). Quotes and the signature are skipped
  - **HTML signature & inline images:** set an `.html` file as the signature in *Accounts → Manage* (images next to it are embedded); in the compose window `🖼 Image` inserts images as `![name](path)`, which are embedded as `cid:` parts when sending
  - **OpenPGP & S/MIME via GnuPG:** enter `pgp` or `smime` (optionally `:key-id`) in *Accounts → Manage*; when composing, `🔏 Sign` / `🔒 Encrypt` (PGP/MIME or S/MIME, also for Exchange 365 via MIME send). Incoming signatures are verified during sync and shown in the reader; encrypted mails are only decrypted on click – the plaintext stays in memory, not in the cache. Keys/certificates come from `gpg` or `gpgsm`, passphrases are asked for by gpg-agent
  - **CalDAV/CardDAV for IMAP accounts** (Nextcloud, mailbox.org, Posteo, Fastmail, …): full reading, creating, editing & deleting of events (incl. `RRULE` recurrences) and contacts incl. vCard import/export (`.vcf`). Calendar window: 60 days back to 1 year ahead. Unchanged calendars and address books are skipped (`getctag`/`sync-token`), from changed ones only new and changed entries are loaded (ETag comparison, multiget)
  - **Microsoft 365 / Exchange 365 (Graph API)** incl. OAuth2 (browser PKCE & device code), automatic token rotation, `@odata.deltaLink` sync, subfolders at any depth, **calendar** (`/me/calendarView`, RSVP, create/edit/delete events incl. series) & **contacts** (`/me/contacts`, read/write/delete)
  - **Local SQLite cache (WAL)** incl. FTS5 full-text search with structured search operators (`from:`, `to:`, `subject:`, `has:attachment`, `has:invite`, `is:unread`/`read`/`flagged`, `before:`, `after:`, `in:`/`folder:`), rich HTML parser (incl. inline images, Outlook/Gmail/plain-text quotes & 1×1 tracking blocker), attachment cache, scheduled outbox (send later, retry after errors), local filter rules (`[[rules]]` in `config.toml`) & automatic contact detection
  - Secure credential storage (system Secret Service / `0600` `~/.config/vexel-mail/secrets.toml` / `password_cmd`)
  - `mailto:` URI parser (RFC 6068). On-premises Exchange (EWS) only exists as an account type so far, without sync
- **`crates/vexel-mail` (Wayland UI on `vexel-ui`):**
  - **Mail:** variant A three-pane layout with freely draggable column dividers (persisted in `config.toml`), right-click context menu, conversations (`Threads` toggle: by reply headers, actions apply to the whole conversation), unread counters per account & folder, native rich HTML reading pane with text selection (`Ctrl+C`), search within the mail (`Ctrl+F`), external images on click or for trusted senders (never in spam, public addresses only), `Unsubscribe` (`List-Unsubscribe`), header & content view (`Alt+U`), undo-send toast & scheduled sending (`⏰`), interactive meeting invitations, moving to any folder, reply/reply all/forward, contact autocomplete, signatures & account management
  - **Calendar:** mini month calendar, **agenda and 7-day week view**, showing/hiding multiple calendars per account, detail view with RSVP (`Accept`/`Tentative`/`Decline`), Teams/Zoom/Meet join button & full create/edit/delete incl. recurrence rules
  - **Contacts:** address book (M365, CardDAV, local & automatically detected from mails), quick search, detail view with direct mail, create/edit/delete & `.vcf` vCard import/export
  - **Background daemon (`vexel-mail daemon`):** headless sync service for IMAP IDLE, scheduled outbox, calendar reminders & clickable desktop notifications. While the window is open it rests completely and leaves sync, notifications, reminders and the outbox to it; when the window closes, it runs one full sync and takes over again. It picks up account changes in `config.toml` by itself, `SIGTERM` stops it after sends in progress have finished
  - **Shortcuts:** `Alt+1/2/3` (mail/calendar/contacts), `j`/`k` (navigation), `/` or `Ctrl+K` (search), `Ctrl+F` (search in mail), `Ctrl+C` (copy selected text), `c` (compose), `r` (reply), `a` (reply all), `f` (forward), `m` (folder), `s` (star), `u` (unread), `e` (archive), `d` (delete), `!` (spam / not spam), `Ctrl+P` (print / PDF), `F5` (sync), `Alt+U` (header & content), `?` (all shortcuts)

## IMAP with XOAUTH2 (e.g. Gmail)

With `imap_auth = "xoauth2"` the "password" is an OAuth2 **access token**, and that expires after about an hour. A token saved once therefore only works briefly: for continuous use, `password_cmd` has to print a fresh token on every call (e.g. [`oama`](https://github.com/pdobsan/oama) or `mutt_oauth2.py`). VEXEL Mail runs the command on every connection. The same token is used for IMAP and SMTP.

```toml
[[accounts]]
imap_auth = "xoauth2"
password_cmd = "oama access me@gmail.com"
```

## Setting up Exchange 365 / Microsoft 365 (Entra ID)

Since `vexel-mail` ships no hard-coded app secrets, you register a slim public client app once in your Microsoft Entra ID (Azure AD) tenant:

1. **Entra ID → App registrations → New registration** (e.g. `VEXEL Mail`).
2. **Redirect URI:** platform **Mobile and desktop applications** → `http://localhost` (for browser PKCE).
3. **Authentication → Advanced settings:** **Allow public client flows = Yes** (for the device code flow).
4. **API permissions (delegated, Microsoft Graph):**
   - `offline_access`
   - `User.Read`
   - `Mail.ReadWrite`
   - `Mail.Send`
   - `Calendars.ReadWrite` *(for calendar & RSVP)*
   - `Contacts.ReadWrite` *(for reading/editing M365 contacts; sign in to existing accounts again once to edit)*
   - `MailboxSettings.ReadWrite` *(for the out-of-office reply; sign in to existing accounts again once)*
5. Enter the **client ID** and optionally the **tenant ID** in `vexel-mail` under **`Accounts` → `Exchange 365`** or via the CLI.

## Development, Packaging & Desktop Integration

VEXEL Mail uses `vexel-ui`, `vexel-protocol` and `vexel-i18n` from [vexel-de](https://github.com/mlsen/vexel-de) as git dependencies, pinned to a commit (`rev` in `Cargo.toml`). All other dependencies are set to exact versions (`=x.y.z`). So `cargo build` and `nix build` need no vexel-de checkout.

```bash
# Build against a local vexel-de checkout (../vexel-de or $VEXEL_DE_DIR), e.g. for
# changes to both repos (on PATH in `nix develop`; Cargo.lock stays unchanged)
cargo-local build
cargo-local test --workspace
cargo-local clippy --workspace --all-targets -- -D warnings

# Move the pin after changes in vexel-de are pushed: set `rev` in Cargo.toml to the
# new commit (all three lines), then
cargo update -p vexel-ui -p vexel-protocol -p vexel-i18n

# Development shell with Rust, Wayland libs & fonts
nix develop

# Tests, Clippy & Nix flake checks
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
nix flake check

# Background daemon (IMAP IDLE, scheduled mails, reminders & notifications)
vexel-mail daemon

# Build & run a release
cargo build --release -p vexel-mail
./target/release/vexel-mail

# Install the desktop integration (.desktop, SVG icon & mailto: handler) into the user profile
./target/release/vexel-mail desktop install

# Start directly from a mailto: link. If a window is already running, it opens the compose window
# and comes to the front; there is only ever one window per mailbox cache
./target/release/vexel-mail "mailto:name@company.example?subject=Hello&body=Hi!"

# Manage accounts via the CLI
vexel-mail account add --email name@mailbox.org
vexel-mail account add-m365 --client-id <CLIENT_ID> --tenant-id <TENANT_ID> --device-code
vexel-mail account list
vexel-mail account test <ACCOUNT_ID>
vexel-mail account remove <ACCOUNT_ID>
```

### NixOS / VEXEL OS

The flake comes with a NixOS module ([nix/module.nix](nix/module.nix)). It installs the package with its `.desktop` file, icon and `mailto:` association and starts `vexel-mail daemon` as a systemd user service in every graphical session (VEXEL DE as well as GNOME, KDE, Sway …):

```nix
# the system's flake.nix (on VEXEL OS: /etc/nixos/flake.nix)
inputs.vexel-mail.url = "github:mlsen/vexel-mail";

# in the system's modules
imports = [ inputs.vexel-mail.nixosModules.default ];
programs.vexel-mail.enable = true;
# programs.vexel-mail.daemon.enable = false;      # without the background service
# programs.vexel-mail.defaultMailClient = false;  # don't take over mailto:
```

The service is called `vexel-mail-daemon` (`systemctl --user status vexel-mail-daemon`). Without the module there are `packages.<system>.default`, `overlays.default` (`pkgs.vexel-mail`) and `vexel-mail.lib.mkPackage { inherit pkgs; }` (see [nix/package.nix](nix/package.nix)). As a fallback, the package's wrapper brings along `hunspell` with dictionaries, `secret-tool`, `notify-send` and `xdg-open`; whatever is installed on the system takes precedence.

If the compositor draws no window decoration (GNOME), the window brings its own title bar: drag to move, double-click to maximize, right-click for the window menu, buttons for minimize, maximize and close, and the window edges resize.

Under VEXEL DE the window follows the desktop's color scheme, scaling and language, and passwords are kept in the session's GNOME keyring. Files (attachments, signature, vCard, "Save as") are picked in the VEXEL Files dialog; on other desktops `zenity` or `kdialog` are used, and without either the path line in the compose window.
