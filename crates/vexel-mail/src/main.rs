mod theme;
mod ui;
mod waker;
mod worker;

use std::io::{self, Write};
use std::os::fd::AsRawFd;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

use clap::{Parser, Subcommand};
use smithay_client_toolkit::{
    compositor::{CompositorHandler, CompositorState},
    delegate_compositor, delegate_keyboard, delegate_output, delegate_pointer, delegate_registry,
    delegate_seat, delegate_shm, delegate_xdg_shell, delegate_xdg_window,
    output::{OutputHandler, OutputState},
    registry::{ProvidesRegistryState, RegistryState},
    registry_handlers,
    seat::{
        keyboard::{KeyEvent, KeyboardHandler, Keysym, Modifiers},
        pointer::{PointerEvent, PointerEventKind, PointerHandler},
        Capability, SeatHandler, SeatState,
    },
    shell::{
        xdg::{
            window::{Window, WindowConfigure, WindowDecorations, WindowHandler},
            XdgShell,
        },
        WaylandSurface,
    },
    shm::{slot::SlotPool, Shm, ShmHandler},
};
use tracing::{error, info, warn};
use tracing_subscriber::EnvFilter;
use vexel_mail_core::{
    delete_token_bundle, fetch_profile, guess_imap_smtp_hosts, login_pkce_loopback,
    poll_device_code, sanitize_html_for_browser, save_token_bundle, seed_demo_data_if_empty,
    start_device_code, Account, AccountConfig, AppConfig, CredentialStore, Folder, FolderRole,
    FolderSelection, GraphBackend, ImapBackend, ListFilter, MailStore, MailboxCounts, Message,
    OutgoingDraft, ProtocolKind, SecretStorageKind,
};
use vexel_protocol::Theme;
use vexel_ui::{
    send_desktop_notification, ui_layout_scale, write_clipboard_text, AppearanceWatcher, Canvas,
    FractionalScaleHandler, FractionalScaling, InputKey, KeyRepeater, SurfaceScale, TextEngine,
    TextInput, TextInputEvent,
};
use wayland_client::{
    globals::registry_queue_init,
    protocol::{wl_keyboard, wl_output, wl_pointer, wl_seat, wl_shm, wl_surface},
    Connection, QueueHandle,
};

use crate::theme::{next_builtin_theme, resolve_initial_theme};
use crate::ui::{
    AccountModalState, AccountModalTab, ComposeState, FocusTarget, M365AuthUiPrompt,
    MailRenderInput, MailRenderer, UiHit,
};
use crate::waker::Waker;
use crate::worker::{SyncWorker, WorkerCmd, WorkerEvent};

const BTN_LEFT: u32 = 0x110;

#[derive(Debug, Parser)]
#[command(
    name = "vexel-mail",
    about = "VEXEL Mail — Lightweight Wayland Mail Client (IMAP, Exchange 365, On-Prem EWS)"
)]
struct Cli {
    /// Theme override when running standalone (frappe, macchiato, mocha, latte)
    #[arg(long)]
    theme: Option<String>,

    /// Path to SQLite cache database (defaults to ~/.local/share/vexel-mail/cache.db)
    #[arg(long)]
    db: Option<PathBuf>,

    /// Start in compact density mode
    #[arg(long)]
    compact: bool,

    /// Force demo data mode (uses an isolated in-memory/temp cache)
    #[arg(long)]
    demo: bool,

    #[command(subcommand)]
    command: Option<CliCommand>,
}

#[derive(Debug, Subcommand)]
enum CliCommand {
    /// Manage configured mail accounts from the terminal
    Account {
        #[command(subcommand)]
        action: AccountCommand,
    },
}

#[derive(Debug, Subcommand)]
enum AccountCommand {
    /// Add and test an IMAP/SMTP account
    Add {
        #[arg(long)]
        email: String,
        #[arg(long)]
        name: Option<String>,
        #[arg(long)]
        id: Option<String>,
        #[arg(long)]
        username: Option<String>,
        #[arg(long)]
        imap_host: Option<String>,
        #[arg(long)]
        imap_port: Option<u16>,
        #[arg(long)]
        smtp_host: Option<String>,
        #[arg(long)]
        smtp_port: Option<u16>,
        /// Optional shell command that prints the password (e.g. `pass show mail/privat`)
        #[arg(long)]
        password_cmd: Option<String>,
        /// Skip live IMAP connection test when saving
        #[arg(long)]
        skip_test: bool,
    },
    /// Add an Exchange 365 (Microsoft Graph) account via OAuth2 PKCE or Device Code
    AddM365 {
        /// Entra ID Application (Client) ID
        #[arg(long)]
        client_id: String,
        /// Tenant ID, 'common', or 'organizations' (defaults to 'common')
        #[arg(long, default_value = "common")]
        tenant_id: String,
        /// Use Device Code flow instead of local browser loopback PKCE
        #[arg(long)]
        device_code: bool,
        /// Optional custom account ID
        #[arg(long)]
        id: Option<String>,
        /// Optional display name override
        #[arg(long)]
        name: Option<String>,
    },
    /// List configured accounts
    List,
    /// Test connection for an account ID (IMAP or Exchange 365)
    Test { id: String },
    /// Remove a configured account and its stored credentials
    Remove { id: String },
}

fn slugify_account_id(email: &str) -> String {
    let base: String = email
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect();
    format!("imap-{}", base.trim_matches('-'))
}

fn slugify_m365_account_id(email: &str) -> String {
    let base: String = email
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect();
    format!("m365-{}", base.trim_matches('-'))
}

fn parse_host_port(raw: &str, default_port: u16) -> (String, u16) {
    let trimmed = raw.trim();
    if let Some((h, p)) = trimmed.rsplit_once(':') {
        if let Ok(port) = p.parse::<u16>() {
            return (h.trim().to_string(), port);
        }
    }
    (trimmed.to_string(), default_port)
}

fn run_account_cli(action: AccountCommand) -> i32 {
    let mut cfg = AppConfig::load_or_default();
    let secrets = CredentialStore::new();

    match action {
        AccountCommand::List => {
            if cfg.accounts.is_empty() {
                println!(
                    "Keine Konten konfiguriert ({}).",
                    AppConfig::default_config_path().display()
                );
                println!("Tipp: vexel-mail account add --email name@mailbox.org");
                return 0;
            }
            for acc in &cfg.accounts {
                let endpoint = match acc.protocol {
                    ProtocolKind::Imap => format!(
                        "{}:{}",
                        acc.imap_host.as_deref().unwrap_or("-"),
                        acc.effective_imap_port()
                    ),
                    ProtocolKind::Exchange365 => {
                        format!(
                            "graph.microsoft.com (tenant: {})",
                            acc.effective_tenant_id()
                        )
                    }
                    ProtocolKind::ExchangeOnPrem => "ews (planned)".into(),
                };
                println!(
                    "{:<24} {:<6} {:<28} {}",
                    acc.id,
                    acc.protocol.badge_label(),
                    acc.email,
                    endpoint
                );
            }
            0
        }

        AccountCommand::Test { id } => {
            let Some(acc) = cfg.accounts.iter().find(|a| a.id == id) else {
                eprintln!("Konto '{id}' nicht gefunden.");
                return 1;
            };
            let result = match acc.protocol {
                ProtocolKind::Imap => {
                    ImapBackend::from_config(acc, &secrets).and_then(|b| b.test_connection())
                }
                ProtocolKind::Exchange365 => {
                    GraphBackend::from_config(acc, &secrets).and_then(|b| b.test_connection())
                }
                ProtocolKind::ExchangeOnPrem => {
                    eprintln!("On-Premises Exchange (EWS) ist noch nicht implementiert.");
                    return 1;
                }
            };
            match result {
                Ok(msg) => {
                    println!("OK: {msg}");
                    0
                }
                Err(err) => {
                    eprintln!("FEHLER: {err}");
                    1
                }
            }
        }

        AccountCommand::Remove { id } => {
            if !cfg.remove_account_config(&id) {
                eprintln!("Konto '{id}' nicht gefunden.");
                return 1;
            }
            if let Err(err) = cfg.save_default() {
                eprintln!("Config konnte nicht gespeichert werden: {err}");
                return 1;
            }
            secrets.delete_password(&id);
            delete_token_bundle(&secrets, &id);
            if let Ok(store) = MailStore::open(&cfg.resolved_db_path()) {
                let _ = store.remove_account(&id);
            }
            println!("Konto '{id}' entfernt.");
            0
        }

        AccountCommand::AddM365 {
            client_id,
            tenant_id,
            device_code,
            id,
            name,
        } => {
            let stop = AtomicBool::new(false);
            let bundle = if device_code {
                println!("Starte Microsoft Device-Code Login (Tenant: {tenant_id})...");
                let prompt = match start_device_code(&tenant_id, &client_id) {
                    Ok(p) => p,
                    Err(err) => {
                        eprintln!("Device-Code Start fehlgeschlagen: {err}");
                        return 1;
                    }
                };
                println!("\n  URL : {}", prompt.verification_uri);
                println!("  Code: {}\n", prompt.user_code);
                println!("Warte auf Bestätigung im Browser...");
                match poll_device_code(&tenant_id, &client_id, &prompt, &stop) {
                    Ok(b) => b,
                    Err(err) => {
                        eprintln!("Device-Code Anmeldung fehlgeschlagen: {err}");
                        return 1;
                    }
                }
            } else {
                println!("Starte Microsoft OAuth2 PKCE Login (Tenant: {tenant_id})...");
                match login_pkce_loopback(&tenant_id, &client_id, &stop, |auth_url| {
                    println!("Öffne im Browser:\n  {auth_url}\n");
                    let _ = Command::new("xdg-open")
                        .arg(auth_url)
                        .stdin(Stdio::null())
                        .stdout(Stdio::null())
                        .stderr(Stdio::null())
                        .spawn();
                }) {
                    Ok(b) => b,
                    Err(err) => {
                        eprintln!("PKCE Anmeldung fehlgeschlagen: {err}");
                        return 1;
                    }
                }
            };

            let profile = match fetch_profile(&bundle.access_token) {
                Ok(p) => p,
                Err(err) => {
                    eprintln!("Microsoft Graph Profilabfrage fehlgeschlagen: {err}");
                    return 1;
                }
            };
            let email = profile.email;
            let acc_id = id.unwrap_or_else(|| slugify_m365_account_id(&email));
            let display_name = name.unwrap_or(profile.display_name);
            let acc_cfg = AccountConfig::new_exchange365(
                acc_id.clone(),
                display_name,
                email.clone(),
                tenant_id,
                client_id,
            );

            match save_token_bundle(&secrets, &acc_id, &bundle) {
                Ok(SecretStorageKind::SecretService) => {
                    println!("OAuth2-Tokens im System-Keyring (Secret Service) gespeichert.");
                }
                Ok(SecretStorageKind::LocalProtectedFile) => {
                    println!(
                        "OAuth2-Tokens in ~/.config/vexel-mail/secrets.toml (0600) gespeichert."
                    );
                }
                Err(err) => {
                    eprintln!("OAuth2-Tokens konnten nicht gespeichert werden: {err}");
                    return 1;
                }
            }

            cfg.upsert_account_config(acc_cfg.clone());
            if let Err(err) = cfg.save_default() {
                eprintln!("Config konnte nicht gespeichert werden: {err}");
                return 1;
            }
            if let Ok(store) = MailStore::open(&cfg.resolved_db_path()) {
                let _ = store.remove_demo_accounts();
                let _ = store.upsert_account(&acc_cfg.to_account());
            }

            println!(
                "Exchange 365 Konto '{}' ({}) gespeichert in {}.",
                acc_id,
                email,
                AppConfig::default_config_path().display()
            );
            0
        }

        AccountCommand::Add {
            email,
            name,
            id,
            username,
            imap_host,
            imap_port,
            smtp_host,
            smtp_port,
            password_cmd,
            skip_test,
        } => {
            let (g_imap_h, g_imap_p, g_smtp_h, g_smtp_p) = guess_imap_smtp_hosts(&email);
            let final_imap_host = imap_host.unwrap_or(g_imap_h);
            let final_imap_port = imap_port.unwrap_or(g_imap_p);
            let final_smtp_host = smtp_host.unwrap_or(g_smtp_h);
            let final_smtp_port = smtp_port.unwrap_or(g_smtp_p);
            let acc_id = id.unwrap_or_else(|| slugify_account_id(&email));
            let display_name =
                name.unwrap_or_else(|| email.split('@').next().unwrap_or(&email).to_string());

            let mut acc_cfg = AccountConfig::new_imap(
                acc_id.clone(),
                display_name,
                email.clone(),
                final_imap_host,
                final_imap_port,
                final_smtp_host,
                final_smtp_port,
            );
            if let Some(u) = username {
                acc_cfg.username = Some(u);
            }
            acc_cfg.password_cmd = password_cmd.clone();

            let password = if password_cmd.is_some() {
                match secrets.resolve_password(&acc_id, password_cmd.as_deref()) {
                    Ok(pw) => pw,
                    Err(err) => {
                        eprintln!("password_cmd fehlgeschlagen: {err}");
                        return 1;
                    }
                }
            } else {
                print!("Passwort / App-Passwort für {email}: ");
                let _ = io::stdout().flush();
                let mut line = String::new();
                if io::stdin().read_line(&mut line).is_err() {
                    eprintln!("Konnte Passwort nicht lesen.");
                    return 1;
                }
                line.trim_end_matches(['\r', '\n']).to_string()
            };

            if !skip_test {
                println!(
                    "Teste IMAP-Verbindung zu {}:{} ...",
                    acc_cfg.imap_host.as_deref().unwrap_or(""),
                    acc_cfg.effective_imap_port()
                );
                let backend = ImapBackend::with_password(acc_cfg.clone(), password.clone());
                match backend.test_connection() {
                    Ok(msg) => println!("OK: {msg}"),
                    Err(err) => {
                        eprintln!("Verbindung fehlgeschlagen: {err}");
                        return 1;
                    }
                }
            }

            if password_cmd.is_none() {
                match secrets.store_password(&acc_id, &password) {
                    Ok(SecretStorageKind::SecretService) => {
                        println!("Passwort im System-Keyring (Secret Service) gespeichert.");
                    }
                    Ok(SecretStorageKind::LocalProtectedFile) => {
                        println!(
                            "Passwort in ~/.config/vexel-mail/secrets.toml (0600) gespeichert."
                        );
                    }
                    Err(err) => {
                        eprintln!("Passwort konnte nicht gespeichert werden: {err}");
                        return 1;
                    }
                }
            }

            cfg.upsert_account_config(acc_cfg.clone());
            if let Err(err) = cfg.save_default() {
                eprintln!("Config konnte nicht gespeichert werden: {err}");
                return 1;
            }
            if let Ok(store) = MailStore::open(&cfg.resolved_db_path()) {
                let _ = store.remove_demo_accounts();
                let _ = store.upsert_account(&acc_cfg.to_account());
            }

            println!(
                "Konto '{}' ({}) gespeichert in {}.",
                acc_id,
                email,
                AppConfig::default_config_path().display()
            );
            0
        }
    }
}

#[derive(Debug, Clone)]
struct RepeatKey {
    keysym: Keysym,
    utf8: Option<String>,
}

struct MailApp {
    registry_state: RegistryState,
    #[allow(dead_code)]
    compositor_state: CompositorState,
    output_state: OutputState,
    seat_state: SeatState,
    shm: Shm,
    #[allow(dead_code)]
    xdg_shell: XdgShell,

    window: Window,
    pool: SlotPool,
    width: u32,
    height: u32,
    scale: SurfaceScale,
    configured: bool,
    dirty: bool,
    exit: bool,
    frame_pending_since: Option<Instant>,

    theme: Theme,
    follow_wm_theme: bool,
    appearance: AppearanceWatcher,

    store: MailStore,
    worker: SyncWorker,
    waker: Option<Waker>,
    syncing: bool,

    accounts: Vec<Account>,
    folders: Vec<Folder>,
    counts: MailboxCounts,
    selection: FolderSelection,
    filter: ListFilter,
    messages: Vec<(Message, usize)>,
    selected_id: Option<String>,
    selected_message: Option<Message>,
    compact: bool,

    search_input: TextInput,
    quick_reply_input: TextInput,
    compose: ComposeState,
    account_modal: AccountModalState,
    focus: FocusTarget,

    list_scroll: f32,
    reader_scroll: f32,
    status_msg: String,
    status_until: Option<Instant>,
    last_title: String,

    text_engine: TextEngine,
    renderer: MailRenderer,
    canvas: Option<Canvas>,
    shm_argb: Vec<u8>,

    pointer: Option<wl_pointer::WlPointer>,
    keyboard: Option<wl_keyboard::WlKeyboard>,
    modifiers: Modifiers,
    key_repeater: KeyRepeater<RepeatKey>,
    nav_repeater: KeyRepeater<Keysym>,
    pointer_pos: (f32, f32),
    hovered_hit: Option<UiHit>,
}

impl MailApp {
    fn set_status(&mut self, msg: impl Into<String>) {
        self.status_msg = msg.into();
        self.status_until = Some(Instant::now() + Duration::from_secs(5));
        self.dirty = true;
    }

    fn reload_from_store(&mut self) {
        self.accounts = self.store.list_accounts().unwrap_or_default();
        self.folders = self.store.list_folders().unwrap_or_default();
        self.counts = self.store.counts().unwrap_or_default();
        self.messages = self
            .store
            .query_message_headers(&self.selection, self.filter, self.search_input.text())
            .unwrap_or_default();

        let still_exists = self
            .selected_id
            .as_deref()
            .is_some_and(|id| self.messages.iter().any(|(m, _)| m.id == id));
        if !still_exists {
            self.selected_id = self.messages.first().map(|(m, _)| m.id.clone());
            self.reader_scroll = 0.0;
        }
        self.selected_message = self
            .selected_id
            .as_deref()
            .and_then(|id| self.store.get_message(id).ok().flatten());
        self.dirty = true;
    }

    fn drain_worker_events(&mut self) {
        for ev in self.worker.poll_events() {
            match ev {
                WorkerEvent::SyncStarted(msg) => {
                    self.syncing = true;
                    self.set_status(msg);
                }
                WorkerEvent::SyncFinished { summary, fetched } => {
                    self.syncing = false;
                    self.reload_from_store();
                    self.set_status(summary);
                    if fetched > 0 {
                        let body = if fetched == 1 {
                            "1 neue E-Mail eingegangen".to_string()
                        } else {
                            format!("{fetched} neue E-Mails eingegangen")
                        };
                        send_desktop_notification("VEXEL Mail", "Neue Nachrichten", &body);
                    }
                }
                WorkerEvent::MailSent(msg) => {
                    self.syncing = false;
                    self.reload_from_store();
                    self.set_status(msg);
                }
                WorkerEvent::M365AuthPrompt { title, url, code } => {
                    if let Some(ref c) = code {
                        let _ = write_clipboard_text(c);
                    }
                    let status = if let Some(ref c) = code {
                        format!("Code {c} kopiert — {url} öffnen und bestätigen")
                    } else {
                        format!("Microsoft Anmeldung im Browser geöffnet ({url})")
                    };
                    self.account_modal.m365_prompt = Some(M365AuthUiPrompt { title, url, code });
                    self.account_modal.error_msg = None;
                    self.set_status(status);
                }
                WorkerEvent::AccountAdded { cfg, summary } => {
                    self.syncing = false;
                    self.account_modal.open = false;
                    self.account_modal.m365_prompt = None;
                    self.account_modal.error_msg = None;
                    self.focus = FocusTarget::None;
                    self.selection = FolderSelection::AccountInbox(cfg.id);
                    self.reload_from_store();
                    self.set_status(summary);
                }
                WorkerEvent::Error(err) => {
                    self.syncing = false;
                    if self.account_modal.open {
                        self.account_modal.m365_prompt = None;
                        self.account_modal.error_msg = Some(err.clone());
                    }
                    self.set_status(err);
                }
                WorkerEvent::StoreChanged => {
                    self.reload_from_store();
                }
            }
        }
    }

    fn selected_message(&self) -> Option<&Message> {
        self.selected_message.as_ref()
    }

    fn folder_remote_name(&self, folder_id: &str) -> String {
        self.folders
            .iter()
            .find(|f| f.id == folder_id)
            .map(|f| {
                if f.remote_name.is_empty() {
                    f.name.clone()
                } else {
                    f.remote_name.clone()
                }
            })
            .unwrap_or_else(|| "INBOX".into())
    }

    fn select_message_by_id(&mut self, id: String) {
        if self.selected_id.as_deref() == Some(id.as_str()) {
            return;
        }
        self.reader_scroll = 0.0;

        // Instant in-memory read state update (no full-list SQLite reload!)
        let mut imap_mark_read = None;
        if let Some((hdr, _)) = self.messages.iter_mut().find(|(m, _)| m.id == id) {
            if hdr.unread {
                hdr.unread = false;
                if hdr.folder_role == FolderRole::Inbox {
                    self.counts.unread_inbox = self.counts.unread_inbox.saturating_sub(1);
                }
                let _ = self.store.set_unread(&id, false);
                if matches!(
                    hdr.account_protocol,
                    ProtocolKind::Imap | ProtocolKind::Exchange365
                ) {
                    imap_mark_read = Some((
                        hdr.account_id.clone(),
                        hdr.folder_id.clone(),
                        hdr.remote_uid.clone(),
                    ));
                }
            }
        }
        if let Some((account_id, folder_id, remote_uid)) = imap_mark_read {
            let folder_remote = self.folder_remote_name(&folder_id);
            self.worker.send(WorkerCmd::SetRead {
                account_id,
                folder_remote,
                remote_uid,
                read: true,
            });
        }

        self.selected_id = Some(id.clone());
        self.selected_message = self.store.get_message(&id).ok().flatten();
        self.dirty = true;
    }

    fn step_selection(&mut self, delta: isize) {
        if self.messages.is_empty() {
            return;
        }
        let cur = self
            .selected_id
            .as_deref()
            .and_then(|id| self.messages.iter().position(|(m, _)| m.id == id))
            .unwrap_or(0);
        let next = (cur as isize + delta).clamp(0, (self.messages.len() - 1) as isize) as usize;
        let id = self.messages[next].0.id.clone();
        self.select_message_by_id(id);
        self.ensure_list_index_visible(next);
    }

    fn ensure_list_index_visible(&mut self, idx: usize) {
        let s = ui_layout_scale(self.scale.factor() as f32);
        let card_h = if self.compact { 68.0 * s } else { 82.0 * s };
        let stride = card_h + 4.0 * s;
        let top = 6.0 * s + (idx as f32) * stride;
        let bottom = top + card_h;
        let view_h = self.renderer.list_viewport.h.max(card_h);
        if top < self.list_scroll {
            self.list_scroll = (top - 6.0 * s).max(0.0);
        } else if bottom > self.list_scroll + view_h {
            self.list_scroll =
                (bottom - view_h + 6.0 * s).clamp(0.0, self.renderer.list_max_scroll);
        }
    }

    fn send_quick_reply(&mut self) {
        let body = self.quick_reply_input.text().trim().to_string();
        if body.is_empty() {
            return;
        }
        let Some(msg) = self.selected_message().cloned() else {
            return;
        };
        let subject = if msg.subject.starts_with("Re:") {
            msg.subject.clone()
        } else {
            format!("Re: {}", msg.subject)
        };
        let draft = OutgoingDraft {
            account_id: msg.account_id.clone(),
            to: vec![msg.sender_email.clone()],
            cc: vec![],
            subject,
            body_text: body,
            in_reply_to: Some(msg.id.clone()),
        };
        self.quick_reply_input.clear();
        self.focus = FocusTarget::None;
        self.syncing = true;
        self.set_status(format!("Sende Antwort an {}...", msg.sender_name));
        self.worker.send(WorkerCmd::SendDraft(draft));
    }

    fn send_compose(&mut self) {
        let to_raw = self.compose.to.text().trim().to_string();
        if to_raw.is_empty() {
            self.set_status("Bitte mindestens einen Empfänger angeben");
            self.focus = FocusTarget::ComposeTo;
            return;
        }
        let recipients: Vec<String> = to_raw
            .split([',', ';'])
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(String::from)
            .collect();
        let draft = OutgoingDraft {
            account_id: self.compose.account_id.clone(),
            to: recipients,
            cc: vec![],
            subject: self.compose.subject.text().to_string(),
            body_text: self.compose.body.text().to_string(),
            in_reply_to: self.compose.in_reply_to.clone(),
        };
        self.compose.open = false;
        self.focus = FocusTarget::None;
        self.syncing = true;
        self.set_status("Sende Nachricht...");
        self.worker.send(WorkerCmd::SendDraft(draft));
    }

    fn submit_account_modal(&mut self) {
        self.account_modal.error_msg = None;
        let email = self.account_modal.email.text().trim().to_string();
        let password = self.account_modal.password.text().to_string();
        if email.is_empty() || !email.contains('@') {
            self.account_modal.error_msg =
                Some("Bitte eine gültige E-Mail-Adresse eingeben.".into());
            self.set_status("Bitte eine gültige E-Mail-Adresse eingeben");
            self.focus = FocusTarget::AccountEmail;
            return;
        }
        if password.is_empty() {
            self.account_modal.error_msg =
                Some("Bitte Passwort oder App-Passwort eingeben.".into());
            self.set_status("Bitte Passwort oder App-Passwort eingeben");
            self.focus = FocusTarget::AccountPassword;
            return;
        }

        let (g_imap_h, g_imap_p, g_smtp_h, g_smtp_p) = guess_imap_smtp_hosts(&email);
        let imap_raw = self.account_modal.imap_host.text().trim();
        let (imap_host, imap_port) = if imap_raw.is_empty() {
            (g_imap_h, g_imap_p)
        } else {
            parse_host_port(imap_raw, g_imap_p)
        };
        let smtp_raw = self.account_modal.smtp_host.text().trim();
        let (smtp_host, smtp_port) = if smtp_raw.is_empty() {
            (g_smtp_h, g_smtp_p)
        } else {
            parse_host_port(smtp_raw, g_smtp_p)
        };
        let name_raw = self.account_modal.name.text().trim();
        let name = if name_raw.is_empty() {
            email.split('@').next().unwrap_or(&email).to_string()
        } else {
            name_raw.to_string()
        };

        let acc_cfg = AccountConfig::new_imap(
            slugify_account_id(&email),
            name,
            email,
            imap_host,
            imap_port,
            smtp_host,
            smtp_port,
        );
        self.syncing = true;
        self.set_status("Teste IMAP-Verbindung...");
        self.worker.send(WorkerCmd::AddImapAccount {
            cfg: acc_cfg,
            password,
        });
    }

    fn start_m365_login(&mut self, device_code: bool) {
        self.account_modal.error_msg = None;
        self.account_modal.m365_prompt = None;
        let client_id = self.account_modal.m365_client_id.text().trim().to_string();
        if client_id.is_empty() {
            self.account_modal.error_msg =
                Some("Bitte deine Entra ID Application (Client) ID eingeben.".into());
            self.set_status("Bitte Entra ID Client-ID eingeben");
            self.focus = FocusTarget::AccountM365ClientId;
            return;
        }
        let tenant_raw = self.account_modal.m365_tenant_id.text().trim();
        let tenant_id = if tenant_raw.is_empty() {
            "common".to_string()
        } else {
            tenant_raw.to_string()
        };

        self.syncing = true;
        if device_code {
            self.set_status("Fordere Microsoft Device-Code an...");
            self.worker.send(WorkerCmd::StartM365DeviceCodeLogin {
                tenant_id,
                client_id,
            });
        } else {
            self.set_status("Starte Microsoft Browser-Login (PKCE)...");
            self.worker.send(WorkerCmd::StartM365PkceLogin {
                tenant_id,
                client_id,
            });
        }
    }

    fn open_compose_new(&mut self) {
        let acc = match &self.selection {
            FolderSelection::AccountInbox(id) => self.accounts.iter().find(|a| &a.id == id),
            _ => self.accounts.first(),
        }
        .cloned();
        self.compose.open_new(acc.as_ref());
        self.focus = FocusTarget::ComposeTo;
        self.dirty = true;
    }

    fn open_compose_reply(&mut self) {
        let Some(msg) = self.selected_message().cloned() else {
            return;
        };
        let acc = self
            .accounts
            .iter()
            .find(|a| a.id == msg.account_id)
            .or_else(|| self.accounts.first())
            .cloned();
        self.compose.open_reply(&msg, acc.as_ref());
        self.focus = FocusTarget::ComposeBody;
        self.dirty = true;
    }

    fn move_selected_to_role(&mut self, target_role: FolderRole, label: &str) {
        let Some(msg) = self.selected_message().cloned() else {
            return;
        };
        let from_remote = self.folder_remote_name(&msg.folder_id);
        let to_remote = self
            .store
            .folder_by_role(&msg.account_id, target_role)
            .ok()
            .flatten()
            .map(|f| f.remote_name);

        if self
            .store
            .move_message_to_role(&msg.id, target_role)
            .is_ok()
        {
            self.reload_from_store();
            self.set_status(label);
            if matches!(
                msg.account_protocol,
                ProtocolKind::Imap | ProtocolKind::Exchange365
            ) {
                if let Some(dest) = to_remote {
                    self.worker.send(WorkerCmd::MoveMessage {
                        account_id: msg.account_id,
                        from_remote,
                        to_remote: dest,
                        remote_uid: msg.remote_uid,
                    });
                }
            }
        }
    }

    fn handle_hit(&mut self, hit: UiHit) {
        match hit {
            UiHit::ComposeBtn => self.open_compose_new(),
            UiHit::SyncBtn => {
                self.syncing = true;
                self.set_status("Synchronisiere...");
                self.worker.send(WorkerCmd::SyncAll);
            }
            UiHit::AddAccountBtn => {
                self.compose.open = false;
                self.account_modal.open_fresh();
                self.focus = match self.account_modal.tab {
                    AccountModalTab::Imap => FocusTarget::AccountEmail,
                    AccountModalTab::Exchange365 => FocusTarget::AccountM365ClientId,
                };
                self.dirty = true;
            }
            UiHit::SearchBox => {
                self.focus = FocusTarget::Search;
                self.dirty = true;
            }
            UiHit::ToggleDensity => {
                self.compact = !self.compact;
                self.dirty = true;
            }
            UiHit::CycleTheme => {
                self.follow_wm_theme = false;
                self.theme = next_builtin_theme(&self.theme.meta.id);
                self.set_status(format!("Theme: {}", self.theme.meta.name));
            }
            UiHit::SelectFolder(sel) => {
                if let FolderSelection::CustomFolder {
                    ref account_id,
                    ref folder_id,
                } = sel
                {
                    self.worker.send(WorkerCmd::SyncFolder {
                        account_id: account_id.clone(),
                        folder_id: folder_id.clone(),
                    });
                }
                self.selection = sel;
                self.list_scroll = 0.0;
                self.reader_scroll = 0.0;
                self.focus = FocusTarget::None;
                self.reload_from_store();
            }
            UiHit::SetFilter(flt) => {
                self.filter = flt;
                self.list_scroll = 0.0;
                self.reload_from_store();
            }
            UiHit::SelectMessage(id) => {
                self.focus = FocusTarget::None;
                self.select_message_by_id(id);
            }
            UiHit::ReplyBtn => self.open_compose_reply(),
            UiHit::FlagBtn => {
                if let Some(msg) = self.selected_message().cloned() {
                    if let Ok(flagged) = self.store.toggle_flagged(&msg.id) {
                        if let Some((hdr, _)) =
                            self.messages.iter_mut().find(|(m, _)| m.id == msg.id)
                        {
                            hdr.flagged = flagged;
                        }
                        if let Some(ref mut sel) = self.selected_message {
                            sel.flagged = flagged;
                        }
                        if flagged {
                            self.counts.flagged_total += 1;
                        } else {
                            self.counts.flagged_total = self.counts.flagged_total.saturating_sub(1);
                        }
                        self.set_status(if flagged {
                            "Nachricht markiert"
                        } else {
                            "Markierung entfernt"
                        });
                        if matches!(
                            msg.account_protocol,
                            ProtocolKind::Imap | ProtocolKind::Exchange365
                        ) {
                            self.worker.send(WorkerCmd::SetFlagged {
                                account_id: msg.account_id,
                                folder_remote: self.folder_remote_name(&msg.folder_id),
                                remote_uid: msg.remote_uid,
                                flagged,
                            });
                        }
                    }
                }
            }
            UiHit::ToggleUnreadBtn => {
                if let Some(msg) = self.selected_message().cloned() {
                    let next_unread = !msg.unread;
                    if self.store.set_unread(&msg.id, next_unread).is_ok() {
                        if let Some((hdr, _)) =
                            self.messages.iter_mut().find(|(m, _)| m.id == msg.id)
                        {
                            hdr.unread = next_unread;
                        }
                        if let Some(ref mut sel) = self.selected_message {
                            sel.unread = next_unread;
                        }
                        if msg.folder_role == FolderRole::Inbox {
                            if next_unread {
                                self.counts.unread_inbox += 1;
                            } else {
                                self.counts.unread_inbox =
                                    self.counts.unread_inbox.saturating_sub(1);
                            }
                        }
                        self.set_status(if next_unread {
                            "Als ungelesen markiert"
                        } else {
                            "Als gelesen markiert"
                        });
                        if matches!(
                            msg.account_protocol,
                            ProtocolKind::Imap | ProtocolKind::Exchange365
                        ) {
                            self.worker.send(WorkerCmd::SetRead {
                                account_id: msg.account_id,
                                folder_remote: self.folder_remote_name(&msg.folder_id),
                                remote_uid: msg.remote_uid,
                                read: !next_unread,
                            });
                        }
                    }
                }
            }
            UiHit::ArchiveBtn => {
                self.move_selected_to_role(FolderRole::Archive, "Nachricht archiviert")
            }
            UiHit::DeleteBtn => {
                self.move_selected_to_role(FolderRole::Trash, "In den Papierkorb verschoben")
            }
            UiHit::OpenHtmlInBrowser => {
                if let Some(msg) = self.selected_message().cloned() {
                    if let Some(ref html) = msg.body_html {
                        let preview_path = std::env::temp_dir().join("vexel-mail-preview.html");
                        let safe = sanitize_html_for_browser(&msg.subject, html);
                        if std::fs::write(&preview_path, safe).is_ok() {
                            let _ = Command::new("xdg-open")
                                .arg(&preview_path)
                                .stdin(Stdio::null())
                                .stdout(Stdio::null())
                                .stderr(Stdio::null())
                                .spawn();
                            self.set_status("Öffne HTML-Ansicht im Browser...");
                        }
                    }
                }
            }
            UiHit::OpenUrl(url) => {
                let _ = Command::new("xdg-open")
                    .arg(&url)
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .spawn();
                self.set_status(format!("Öffne Link: {url}"));
            }
            UiHit::OpenAttachment(path) => {
                let _ = Command::new("xdg-open")
                    .arg(&path)
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .spawn();
                self.set_status(format!("Öffne Anhang: {path}"));
            }
            UiHit::QuickReplyBox => {
                self.focus = FocusTarget::QuickReply;
                self.dirty = true;
            }
            UiHit::QuickReplySend => self.send_quick_reply(),
            UiHit::ComposeClose | UiHit::ComposeDiscard => {
                self.compose.open = false;
                self.focus = FocusTarget::None;
                self.dirty = true;
            }
            UiHit::ComposeFieldTo => {
                self.focus = FocusTarget::ComposeTo;
                self.dirty = true;
            }
            UiHit::ComposeFieldSubject => {
                self.focus = FocusTarget::ComposeSubject;
                self.dirty = true;
            }
            UiHit::ComposeFieldBody => {
                self.focus = FocusTarget::ComposeBody;
                let (px, py) = self.pointer_pos;
                let bs = self.scale.factor() as f32;
                if let Some((row, col)) = self.renderer.compose_click_to_caret(
                    px,
                    py,
                    &self.compose.body,
                    &mut self.text_engine,
                    &self.theme,
                    bs,
                ) {
                    if self.modifiers.shift {
                        if self.compose.body.anchor.is_none() {
                            self.compose.body.anchor =
                                Some((self.compose.body.row, self.compose.body.col));
                        }
                    } else {
                        self.compose.body.anchor = None;
                    }
                    self.compose.body.row = row;
                    self.compose.body.col = col;
                }
                self.dirty = true;
            }
            UiHit::ComposeFormatBtn(fmt) => {
                self.focus = FocusTarget::ComposeBody;
                self.compose.body.apply_format(fmt);
                self.dirty = true;
            }
            UiHit::ComposeClearField(target) => {
                match target {
                    FocusTarget::ComposeTo => self.compose.to.clear(),
                    FocusTarget::ComposeSubject => self.compose.subject.clear(),
                    _ => {}
                }
                self.focus = target;
                self.dirty = true;
            }
            UiHit::ComposeSend => self.send_compose(),
            UiHit::AccountClose | UiHit::AccountCancel => {
                self.worker.send(WorkerCmd::CancelOAuthLogin);
                self.account_modal.open = false;
                self.account_modal.m365_prompt = None;
                self.syncing = false;
                self.focus = FocusTarget::None;
                self.dirty = true;
            }
            UiHit::AccountTabSelect(tab) => {
                self.account_modal.tab = tab;
                self.account_modal.error_msg = None;
                self.focus = match tab {
                    AccountModalTab::Imap => FocusTarget::AccountEmail,
                    AccountModalTab::Exchange365 => FocusTarget::AccountM365ClientId,
                };
                self.dirty = true;
            }
            UiHit::AccountFieldEmail => {
                self.focus = FocusTarget::AccountEmail;
                self.dirty = true;
            }
            UiHit::AccountFieldName => {
                self.focus = FocusTarget::AccountName;
                self.dirty = true;
            }
            UiHit::AccountFieldImap => {
                self.focus = FocusTarget::AccountImapHost;
                self.dirty = true;
            }
            UiHit::AccountFieldSmtp => {
                self.focus = FocusTarget::AccountSmtpHost;
                self.dirty = true;
            }
            UiHit::AccountFieldPassword => {
                self.focus = FocusTarget::AccountPassword;
                self.dirty = true;
            }
            UiHit::AccountFieldM365ClientId => {
                self.focus = FocusTarget::AccountM365ClientId;
                self.dirty = true;
            }
            UiHit::AccountFieldM365TenantId => {
                self.focus = FocusTarget::AccountM365TenantId;
                self.dirty = true;
            }
            UiHit::AccountTogglePasswordReveal => {
                self.account_modal.password.toggle_reveal();
                self.focus = FocusTarget::AccountPassword;
                self.dirty = true;
            }
            UiHit::AccountClearField(target) => {
                match target {
                    FocusTarget::AccountEmail => self.account_modal.email.clear(),
                    FocusTarget::AccountName => self.account_modal.name.clear(),
                    FocusTarget::AccountImapHost => self.account_modal.imap_host.clear(),
                    FocusTarget::AccountSmtpHost => self.account_modal.smtp_host.clear(),
                    FocusTarget::AccountM365ClientId => self.account_modal.m365_client_id.clear(),
                    FocusTarget::AccountM365TenantId => self.account_modal.m365_tenant_id.clear(),
                    _ => {}
                }
                self.focus = target;
                self.dirty = true;
            }
            UiHit::AccountM365PkceLogin => self.start_m365_login(false),
            UiHit::AccountM365DeviceCodeLogin => self.start_m365_login(true),
            UiHit::AccountM365CopyCode => {
                if let Some(ref code) = self
                    .account_modal
                    .m365_prompt
                    .as_ref()
                    .and_then(|p| p.code.clone())
                {
                    let _ = write_clipboard_text(code);
                    self.set_status(format!("Device-Code {code} in Zwischenablage kopiert"));
                }
            }
            UiHit::AccountM365OpenUrl => {
                if let Some(url) = self
                    .account_modal
                    .m365_prompt
                    .as_ref()
                    .map(|p| p.url.clone())
                {
                    let _ = Command::new("xdg-open")
                        .arg(&url)
                        .stdin(Stdio::null())
                        .stdout(Stdio::null())
                        .stderr(Stdio::null())
                        .spawn();
                    self.set_status(format!("Öffne {url} im Browser..."));
                }
            }
            UiHit::AccountSave => self.submit_account_modal(),
        }
    }

    fn update_title(&mut self) {
        let title = format!(
            "VEXEL Mail — {}",
            self.selection.title(&self.accounts, &self.folders)
        );
        if title != self.last_title {
            self.window.set_title(&title);
            self.last_title = title;
        }
    }

    fn sync_theme_from_wm(&mut self) {
        if !self.follow_wm_theme {
            return;
        }
        if let Some(t) = vexel_ui::query_wm_theme() {
            self.theme = t;
            self.dirty = true;
        }
    }

    fn can_draw_now(&self) -> bool {
        if !self.configured {
            return false;
        }
        match self.frame_pending_since {
            None => true,
            Some(t) => t.elapsed() > Duration::from_millis(250),
        }
    }

    fn draw(&mut self, qh: &QueueHandle<Self>) {
        if !self.configured {
            return;
        }
        let scale = self.scale.factor() as f32;
        let (phys_w, phys_h) = self.scale.buffer_size(self.width, self.height);
        let stride = (phys_w * 4) as i32;
        let byte_len = (phys_w * phys_h * 4) as usize;

        if self.pool.len() < byte_len * 2 {
            let _ = self.pool.resize(byte_len * 2);
        }

        let (buffer, shm_canvas) = match self.pool.create_buffer(
            phys_w as i32,
            phys_h as i32,
            stride,
            wl_shm::Format::Argb8888,
        ) {
            Ok(pair) => pair,
            Err(err) => {
                warn!(error = ?err, "failed to allocate wl_shm buffer");
                return;
            }
        };

        let need_new_canvas = self
            .canvas
            .as_ref()
            .is_none_or(|c| c.width() != phys_w || c.height() != phys_h);
        if need_new_canvas {
            self.canvas = Canvas::new(phys_w, phys_h);
            self.shm_argb.resize(byte_len, 0);
        }

        if let Some(ref mut canvas) = self.canvas {
            let hovered_url = match self.hovered_hit {
                Some(UiHit::OpenUrl(ref u)) => Some(u.as_str()),
                _ => None,
            };
            let render_in = MailRenderInput {
                theme: &self.theme,
                accounts: &self.accounts,
                folders: &self.folders,
                counts: &self.counts,
                selection: &self.selection,
                filter: self.filter,
                messages: &self.messages,
                selected_id: self.selected_id.as_deref(),
                selected_message: self.selected_message.as_ref(),
                compact: self.compact,
                follow_wm_theme: self.follow_wm_theme,
                syncing: self.syncing,
                status_msg: &self.status_msg,
                hovered_url,
                list_scroll: self.list_scroll,
                reader_scroll: self.reader_scroll,
                focus: self.focus,
                pointer_pos: self.pointer_pos,
            };
            self.renderer.render(
                canvas,
                &mut self.text_engine,
                &render_in,
                &mut self.search_input,
                &mut self.quick_reply_input,
                &mut self.compose,
                &mut self.account_modal,
                scale,
            );
            canvas.write_wl_shm_argb8888(&mut self.shm_argb);
            let copy_len = shm_canvas.len().min(self.shm_argb.len());
            shm_canvas[..copy_len].copy_from_slice(&self.shm_argb[..copy_len]);
        }

        let surface = self.window.wl_surface();
        self.scale.apply(surface, self.width, self.height);
        surface.damage_buffer(0, 0, phys_w as i32, phys_h as i32);
        surface.frame(qh, surface.clone());
        if let Err(err) = buffer.attach_to(surface) {
            warn!(error = ?err, "failed to attach buffer");
            return;
        }
        surface.commit();
        self.frame_pending_since = Some(Instant::now());
        self.dirty = false;
    }

    fn poll_timeout_ms(&self) -> i32 {
        let mut timeout = self.appearance.max_sleep_ms().unwrap_or(5_000);
        if let Some(until) = self.status_until {
            let rem = until.saturating_duration_since(Instant::now()).as_millis() as i32;
            timeout = timeout.min(rem.max(16));
        }
        let t1 = self.key_repeater.poll_timeout_ms(timeout);
        self.nav_repeater.poll_timeout_ms(t1)
    }

    fn handle_key_input(&mut self, keysym: Keysym, utf8: Option<&str>) {
        let ctrl = self.modifiers.ctrl;
        let shift = self.modifiers.shift;
        let alt = self.modifiers.alt;

        if ctrl && matches!(keysym, Keysym::q | Keysym::Q) {
            self.exit = true;
            return;
        }

        // Account modal keyboard handling
        if self.account_modal.open {
            if keysym == Keysym::Escape {
                self.worker.send(WorkerCmd::CancelOAuthLogin);
                self.account_modal.open = false;
                self.account_modal.m365_prompt = None;
                self.syncing = false;
                self.focus = FocusTarget::None;
                self.dirty = true;
                return;
            }
            if keysym == Keysym::Tab || keysym == Keysym::ISO_Left_Tab {
                let backwards = shift || keysym == Keysym::ISO_Left_Tab;
                self.focus = match self.account_modal.tab {
                    AccountModalTab::Imap => {
                        if backwards {
                            match self.focus {
                                FocusTarget::AccountEmail => FocusTarget::AccountPassword,
                                FocusTarget::AccountName => FocusTarget::AccountEmail,
                                FocusTarget::AccountImapHost => FocusTarget::AccountName,
                                FocusTarget::AccountSmtpHost => FocusTarget::AccountImapHost,
                                _ => FocusTarget::AccountSmtpHost,
                            }
                        } else {
                            match self.focus {
                                FocusTarget::AccountEmail => FocusTarget::AccountName,
                                FocusTarget::AccountName => FocusTarget::AccountImapHost,
                                FocusTarget::AccountImapHost => FocusTarget::AccountSmtpHost,
                                FocusTarget::AccountSmtpHost => FocusTarget::AccountPassword,
                                _ => FocusTarget::AccountEmail,
                            }
                        }
                    }
                    AccountModalTab::Exchange365 => match self.focus {
                        FocusTarget::AccountM365ClientId => FocusTarget::AccountM365TenantId,
                        _ => FocusTarget::AccountM365ClientId,
                    },
                };
                self.dirty = true;
                return;
            }
            let key = keysym_to_input_key(keysym, utf8);
            let target = match self.account_modal.tab {
                AccountModalTab::Imap => match self.focus {
                    FocusTarget::AccountName => &mut self.account_modal.name,
                    FocusTarget::AccountImapHost => &mut self.account_modal.imap_host,
                    FocusTarget::AccountSmtpHost => &mut self.account_modal.smtp_host,
                    FocusTarget::AccountPassword => &mut self.account_modal.password,
                    _ => &mut self.account_modal.email,
                },
                AccountModalTab::Exchange365 => match self.focus {
                    FocusTarget::AccountM365TenantId => &mut self.account_modal.m365_tenant_id,
                    _ => &mut self.account_modal.m365_client_id,
                },
            };
            match target.handle_key(key, utf8, ctrl, shift, alt) {
                TextInputEvent::Submitted => match self.account_modal.tab {
                    AccountModalTab::Imap => {
                        if self.focus == FocusTarget::AccountPassword {
                            self.submit_account_modal();
                        } else {
                            self.focus = match self.focus {
                                FocusTarget::AccountEmail => FocusTarget::AccountName,
                                FocusTarget::AccountName => FocusTarget::AccountImapHost,
                                FocusTarget::AccountImapHost => FocusTarget::AccountSmtpHost,
                                _ => FocusTarget::AccountPassword,
                            };
                        }
                    }
                    AccountModalTab::Exchange365 => {
                        if self.focus == FocusTarget::AccountM365ClientId {
                            self.focus = FocusTarget::AccountM365TenantId;
                        } else {
                            self.start_m365_login(true);
                        }
                    }
                },
                TextInputEvent::Cancelled => {
                    self.worker.send(WorkerCmd::CancelOAuthLogin);
                    self.account_modal.open = false;
                    self.account_modal.m365_prompt = None;
                    self.syncing = false;
                    self.focus = FocusTarget::None;
                }
                TextInputEvent::Changed | TextInputEvent::Moved | TextInputEvent::Ignored => {}
            }
            self.dirty = true;
            return;
        }

        // Compose modal keyboard handling
        if self.compose.open {
            if keysym == Keysym::Escape {
                self.compose.open = false;
                self.focus = FocusTarget::None;
                self.dirty = true;
                return;
            }
            if keysym == Keysym::Tab || keysym == Keysym::ISO_Left_Tab {
                let backwards = shift || keysym == Keysym::ISO_Left_Tab;
                self.focus = if backwards {
                    match self.focus {
                        FocusTarget::ComposeTo => FocusTarget::ComposeBody,
                        FocusTarget::ComposeSubject => FocusTarget::ComposeTo,
                        _ => FocusTarget::ComposeSubject,
                    }
                } else {
                    match self.focus {
                        FocusTarget::ComposeTo => FocusTarget::ComposeSubject,
                        FocusTarget::ComposeSubject => FocusTarget::ComposeBody,
                        _ => FocusTarget::ComposeTo,
                    }
                };
                self.dirty = true;
                return;
            }
            if ctrl && matches!(keysym, Keysym::Return | Keysym::KP_Enter) {
                self.send_compose();
                return;
            }
            if self.focus == FocusTarget::ComposeBody {
                match keysym {
                    Keysym::Up => {
                        self.compose.body.move_up(shift);
                        self.dirty = true;
                        return;
                    }
                    Keysym::Down => {
                        self.compose.body.move_down(shift);
                        self.dirty = true;
                        return;
                    }
                    _ => {
                        let key = keysym_to_input_key(keysym, utf8);
                        if self.compose.body.handle_key(key, utf8, ctrl, shift, alt) {
                            self.dirty = true;
                        }
                        return;
                    }
                }
            }
            let key = keysym_to_input_key(keysym, utf8);
            let target = match self.focus {
                FocusTarget::ComposeSubject => &mut self.compose.subject,
                _ => &mut self.compose.to,
            };
            match target.handle_key(key, utf8, ctrl, shift, alt) {
                TextInputEvent::Submitted => {
                    if self.focus == FocusTarget::ComposeTo {
                        self.focus = FocusTarget::ComposeSubject;
                    } else {
                        self.focus = FocusTarget::ComposeBody;
                    }
                }
                TextInputEvent::Cancelled => {
                    self.compose.open = false;
                    self.focus = FocusTarget::None;
                }
                TextInputEvent::Changed | TextInputEvent::Moved | TextInputEvent::Ignored => {}
            }
            self.dirty = true;
            return;
        }

        // Search input focus
        if self.focus == FocusTarget::Search {
            let key = keysym_to_input_key(keysym, utf8);
            match self.search_input.handle_key(key, utf8, ctrl, shift, alt) {
                TextInputEvent::Changed => {
                    self.list_scroll = 0.0;
                    self.reload_from_store();
                }
                TextInputEvent::Cancelled => {
                    self.search_input.clear();
                    self.focus = FocusTarget::None;
                    self.reload_from_store();
                }
                TextInputEvent::Submitted => {
                    self.focus = FocusTarget::None;
                    self.dirty = true;
                }
                TextInputEvent::Moved => {
                    self.dirty = true;
                }
                TextInputEvent::Ignored => {}
            }
            return;
        }

        // Quick Reply input focus
        if self.focus == FocusTarget::QuickReply {
            let key = keysym_to_input_key(keysym, utf8);
            match self
                .quick_reply_input
                .handle_key(key, utf8, ctrl, shift, alt)
            {
                TextInputEvent::Submitted => self.send_quick_reply(),
                TextInputEvent::Cancelled => {
                    self.focus = FocusTarget::None;
                    self.dirty = true;
                }
                TextInputEvent::Changed | TextInputEvent::Moved => {
                    self.dirty = true;
                }
                TextInputEvent::Ignored => {}
            }
            return;
        }

        // Global power-user shortcuts when no text input is focused
        match keysym {
            Keysym::j | Keysym::Down => self.step_selection(1),
            Keysym::k | Keysym::Up => self.step_selection(-1),
            Keysym::slash => {
                self.focus = FocusTarget::Search;
                self.dirty = true;
            }
            Keysym::c => self.open_compose_new(),
            Keysym::r => self.open_compose_reply(),
            Keysym::s => self.handle_hit(UiHit::FlagBtn),
            Keysym::u => self.handle_hit(UiHit::ToggleUnreadBtn),
            Keysym::e => self.handle_hit(UiHit::ArchiveBtn),
            Keysym::t if alt => self.handle_hit(UiHit::CycleTheme),
            Keysym::F5 => self.handle_hit(UiHit::SyncBtn),
            _ => {}
        }
    }
}

fn is_repeatable_keysym(keysym: Keysym) -> bool {
    !matches!(
        keysym,
        Keysym::Escape
            | Keysym::Return
            | Keysym::KP_Enter
            | Keysym::Tab
            | Keysym::ISO_Left_Tab
            | Keysym::Shift_L
            | Keysym::Shift_R
            | Keysym::Control_L
            | Keysym::Control_R
            | Keysym::Alt_L
            | Keysym::Alt_R
            | Keysym::Super_L
            | Keysym::Super_R
            | Keysym::Caps_Lock
            | Keysym::F5
    )
}

fn keysym_to_input_key(keysym: Keysym, utf8: Option<&str>) -> InputKey {
    match keysym {
        Keysym::Left => InputKey::Left,
        Keysym::Right => InputKey::Right,
        Keysym::Home => InputKey::Home,
        Keysym::End => InputKey::End,
        Keysym::BackSpace => InputKey::BackSpace,
        Keysym::Delete => InputKey::Delete,
        Keysym::Return | Keysym::KP_Enter => InputKey::Return,
        Keysym::Escape => InputKey::Escape,
        Keysym::Tab | Keysym::ISO_Left_Tab => InputKey::Tab,
        _ => {
            if let Some(ch) = utf8.and_then(|s| s.chars().next()) {
                if !ch.is_control() {
                    return InputKey::Char(ch);
                }
            }
            let raw = keysym.raw();
            if (0x20..=0x7e).contains(&raw) {
                InputKey::Char(raw as u8 as char)
            } else {
                InputKey::Other
            }
        }
    }
}

impl CompositorHandler for MailApp {
    fn scale_factor_changed(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_surface::WlSurface,
        new_factor: i32,
    ) {
        if self.scale.set_integer_scale(new_factor) {
            self.dirty = true;
        }
    }

    fn transform_changed(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_surface::WlSurface,
        _: wl_output::Transform,
    ) {
    }

    fn frame(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_surface::WlSurface, _: u32) {
        self.frame_pending_since = None;
    }

    fn surface_enter(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_surface::WlSurface,
        _: &wl_output::WlOutput,
    ) {
    }

    fn surface_leave(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_surface::WlSurface,
        _: &wl_output::WlOutput,
    ) {
    }
}

impl FractionalScaleHandler for MailApp {
    fn fractional_scale_changed(&mut self, _surface: &wl_surface::WlSurface, _scale: f64) {
        self.dirty = true;
    }
}

impl OutputHandler for MailApp {
    fn output_state(&mut self) -> &mut OutputState {
        &mut self.output_state
    }
    fn new_output(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {}
    fn update_output(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {}
    fn output_destroyed(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {}
}

impl WindowHandler for MailApp {
    fn request_close(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &Window) {
        self.exit = true;
    }

    fn configure(
        &mut self,
        _: &Connection,
        qh: &QueueHandle<Self>,
        _: &Window,
        configure: WindowConfigure,
        _: u32,
    ) {
        let was_configured = self.configured;
        self.width = configure
            .new_size
            .0
            .map(|v| v.get())
            .unwrap_or(self.width)
            .max(680);
        self.height = configure
            .new_size
            .1
            .map(|v| v.get())
            .unwrap_or(self.height)
            .max(420);
        self.configured = true;
        self.dirty = true;
        if !was_configured {
            self.draw(qh);
        }
    }
}

impl SeatHandler for MailApp {
    fn seat_state(&mut self) -> &mut SeatState {
        &mut self.seat_state
    }
    fn new_seat(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_seat::WlSeat) {}
    fn new_capability(
        &mut self,
        _: &Connection,
        qh: &QueueHandle<Self>,
        seat: wl_seat::WlSeat,
        cap: Capability,
    ) {
        if cap == Capability::Keyboard && self.keyboard.is_none() {
            self.keyboard = self.seat_state.get_keyboard(qh, &seat, None).ok();
        }
        if cap == Capability::Pointer && self.pointer.is_none() {
            self.pointer = self.seat_state.get_pointer(qh, &seat).ok();
        }
    }
    fn remove_capability(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: wl_seat::WlSeat,
        cap: Capability,
    ) {
        if cap == Capability::Keyboard {
            if let Some(kb) = self.keyboard.take() {
                kb.release();
            }
        }
        if cap == Capability::Pointer {
            if let Some(ptr) = self.pointer.take() {
                ptr.release();
            }
        }
    }
    fn remove_seat(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_seat::WlSeat) {}
}

impl KeyboardHandler for MailApp {
    fn enter(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_keyboard::WlKeyboard,
        _: &wl_surface::WlSurface,
        _: u32,
        _: &[u32],
        _: &[Keysym],
    ) {
    }

    fn leave(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_keyboard::WlKeyboard,
        _: &wl_surface::WlSurface,
        _: u32,
    ) {
        self.key_repeater.clear();
        self.nav_repeater.clear();
    }

    fn press_key(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_keyboard::WlKeyboard,
        _: u32,
        event: KeyEvent,
    ) {
        self.handle_key_input(event.keysym, event.utf8.as_deref());
        let is_list_nav = self.focus == FocusTarget::None
            && !self.compose.open
            && !self.account_modal.open
            && matches!(
                event.keysym,
                Keysym::j | Keysym::k | Keysym::Down | Keysym::Up
            );
        let ctrl_nav_repeatable = self.modifiers.ctrl
            && !self.modifiers.alt
            && matches!(
                event.keysym,
                Keysym::Left
                    | Keysym::Right
                    | Keysym::Up
                    | Keysym::Down
                    | Keysym::BackSpace
                    | Keysym::Delete
            );
        if is_list_nav && !self.modifiers.ctrl && !self.modifiers.alt {
            self.key_repeater.clear();
            self.nav_repeater.on_press(event.keysym);
        } else if ((!self.modifiers.ctrl && !self.modifiers.alt) || ctrl_nav_repeatable)
            && is_repeatable_keysym(event.keysym)
        {
            self.nav_repeater.clear();
            self.key_repeater.on_press(RepeatKey {
                keysym: event.keysym,
                utf8: event.utf8,
            });
        } else {
            self.key_repeater.clear();
            self.nav_repeater.clear();
        }
    }

    fn release_key(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_keyboard::WlKeyboard,
        _: u32,
        event: KeyEvent,
    ) {
        self.key_repeater
            .on_release_if(|held| held.keysym == event.keysym);
        self.nav_repeater.on_release_if(|&sym| sym == event.keysym);
    }

    fn update_modifiers(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_keyboard::WlKeyboard,
        _: u32,
        modifiers: Modifiers,
        _: u32,
    ) {
        self.modifiers = modifiers;
    }
}

impl PointerHandler for MailApp {
    fn pointer_frame(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_pointer::WlPointer,
        events: &[PointerEvent],
    ) {
        let bs = self.scale.factor() as f32;
        for event in events {
            let px = (event.position.0 as f32) * bs;
            let py = (event.position.1 as f32) * bs;
            match event.kind {
                PointerEventKind::Enter { .. } | PointerEventKind::Motion { .. } => {
                    self.pointer_pos = (px, py);
                    let next_hover = self.renderer.hit_test(px, py);
                    if next_hover != self.hovered_hit {
                        self.hovered_hit = next_hover;
                        self.dirty = true;
                    }
                }
                PointerEventKind::Leave { .. } => {
                    self.pointer_pos = (-1.0, -1.0);
                    if self.hovered_hit.take().is_some() {
                        self.dirty = true;
                    }
                }
                PointerEventKind::Press {
                    button: BTN_LEFT, ..
                } => {
                    self.pointer_pos = (px, py);
                    if let Some(hit) = self.renderer.hit_test(px, py) {
                        self.handle_hit(hit);
                    } else if !self.compose.open && !self.account_modal.open {
                        self.focus = FocusTarget::None;
                        self.dirty = true;
                    }
                }
                PointerEventKind::Axis { vertical, .. } => {
                    if self.compose.open || self.account_modal.open {
                        continue;
                    }
                    let delta = if vertical.discrete != 0 {
                        (vertical.discrete as f32) * 42.0 * bs
                    } else {
                        (vertical.absolute as f32) * 2.2 * bs
                    };
                    if self.renderer.list_viewport.contains(px, py) {
                        self.list_scroll =
                            (self.list_scroll + delta).clamp(0.0, self.renderer.list_max_scroll);
                        self.dirty = true;
                    } else if self.renderer.reader_viewport.contains(px, py) {
                        self.reader_scroll = (self.reader_scroll + delta)
                            .clamp(0.0, self.renderer.reader_max_scroll);
                        self.dirty = true;
                    }
                }
                _ => {}
            }
        }
    }
}

impl ShmHandler for MailApp {
    fn shm_state(&mut self) -> &mut Shm {
        &mut self.shm
    }
}

delegate_compositor!(MailApp);
vexel_ui::delegate_fractional_scale!(MailApp);
delegate_output!(MailApp);
delegate_shm!(MailApp);
delegate_seat!(MailApp);
delegate_keyboard!(MailApp);
delegate_pointer!(MailApp);
delegate_xdg_shell!(MailApp);
delegate_xdg_window!(MailApp);
delegate_registry!(MailApp);

impl ProvidesRegistryState for MailApp {
    fn registry(&mut self) -> &mut RegistryState {
        &mut self.registry_state
    }
    registry_handlers![OutputState, SeatState];
}

fn main() {
    vexel_ui::mem::tune_allocator();
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .init();

    let cli = Cli::parse();

    if let Some(CliCommand::Account { action }) = cli.command {
        std::process::exit(run_account_cli(action));
    }

    let cfg = AppConfig::load_or_default();
    let db_path = if cli.demo {
        std::env::temp_dir().join("vexel-mail-demo.db")
    } else {
        cli.db.unwrap_or_else(|| cfg.resolved_db_path())
    };
    let attachments_dir = cfg.attachments_dir();

    let store = MailStore::open(&db_path).unwrap_or_else(|e| {
        error!(error = %e, path = %db_path.display(), "failed to open SQLite cache");
        std::process::exit(1);
    });

    let active_accounts = if cli.demo {
        Vec::new()
    } else {
        cfg.accounts.clone()
    };

    if active_accounts.is_empty() {
        if let Ok(true) = seed_demo_data_if_empty(&store) {
            info!(path = %db_path.display(), "seeded demo accounts & messages into SQLite cache");
        }
    } else {
        let _ = store.remove_demo_accounts();
        for acc in &active_accounts {
            let _ = store.upsert_account(&acc.to_account());
        }
    }

    let (theme, follow_wm_theme) =
        resolve_initial_theme(cli.theme.as_deref(), cfg.theme.as_deref());
    let compact = cli.compact || cfg.density.eq_ignore_ascii_case("compact");

    let conn = Connection::connect_to_env().unwrap_or_else(|e| {
        error!(error = %e, "failed to connect to WAYLAND_DISPLAY");
        std::process::exit(1);
    });
    let (globals, mut event_queue) = registry_queue_init(&conn).unwrap_or_else(|e| {
        error!(error = %e, "failed to initialize Wayland registry");
        std::process::exit(1);
    });
    let qh = event_queue.handle();

    let compositor_state = CompositorState::bind(&globals, &qh).expect("wl_compositor unavailable");
    let xdg_shell = XdgShell::bind(&globals, &qh).expect("xdg_wm_base unavailable");
    let shm = Shm::bind(&globals, &qh).expect("wl_shm unavailable");

    let init_w: u32 = 1220;
    let init_h: u32 = 740;
    let surface = compositor_state.create_surface(&qh);
    let scale = FractionalScaling::bind(&globals, &qh).surface(&surface, &qh);
    let window = xdg_shell.create_window(surface, WindowDecorations::RequestServer, &qh);
    window.set_title("VEXEL Mail");
    window.set_app_id("vexel-mail");
    window.set_min_size(Some((680, 420)));
    window.commit();

    let pool = SlotPool::new((init_w * init_h * 4 * 2) as usize, &shm)
        .expect("failed to allocate initial wl_shm pool");

    let waker = Waker::new();
    let worker = SyncWorker::spawn(
        db_path.clone(),
        attachments_dir,
        active_accounts.clone(),
        cfg.sync_limit,
        waker.clone(),
    );

    if !active_accounts.is_empty() {
        worker.send(WorkerCmd::SyncAll);
    }

    let mut search_input = TextInput::new();
    search_input.focused = false;
    let mut quick_reply_input = TextInput::new();
    quick_reply_input.focused = false;

    let mut app = MailApp {
        registry_state: RegistryState::new(&globals),
        compositor_state,
        output_state: OutputState::new(&globals, &qh),
        seat_state: SeatState::new(&globals, &qh),
        shm,
        xdg_shell,
        window,
        pool,
        width: init_w,
        height: init_h,
        scale,
        configured: false,
        dirty: true,
        exit: false,
        frame_pending_since: None,
        theme,
        follow_wm_theme,
        appearance: AppearanceWatcher::new(),
        store,
        worker,
        waker,
        syncing: !active_accounts.is_empty(),
        accounts: Vec::new(),
        folders: Vec::new(),
        counts: MailboxCounts::default(),
        selection: FolderSelection::UnifiedInbox,
        filter: ListFilter::All,
        messages: Vec::new(),
        selected_id: None,
        selected_message: None,
        compact,
        search_input,
        quick_reply_input,
        compose: ComposeState::new(),
        account_modal: AccountModalState::new(),
        focus: FocusTarget::None,
        list_scroll: 0.0,
        reader_scroll: 0.0,
        status_msg: String::new(),
        status_until: None,
        last_title: "VEXEL Mail".into(),
        text_engine: TextEngine::new(),
        renderer: MailRenderer::new(),
        canvas: None,
        shm_argb: Vec::new(),
        pointer: None,
        keyboard: None,
        modifiers: Modifiers::default(),
        key_repeater: KeyRepeater::desktop_default(),
        nav_repeater: KeyRepeater::new(300, 95),
        pointer_pos: (-1.0, -1.0),
        hovered_hit: None,
    };

    app.reload_from_store();

    if let Err(err) = event_queue.roundtrip(&mut app) {
        error!(error = %err, "initial Wayland roundtrip failed");
        std::process::exit(1);
    }

    info!(
        accounts = app.accounts.len(),
        messages = app.messages.len(),
        theme = %app.theme.meta.id,
        follow_wm_theme = app.follow_wm_theme,
        "vexel-mail ready"
    );

    while !app.exit {
        if let Err(err) = event_queue.dispatch_pending(&mut app) {
            error!(error = %err, "Wayland dispatch error");
            break;
        }
        if app.exit {
            break;
        }

        if let Some(ref w) = app.waker {
            w.drain();
        }
        app.drain_worker_events();
        while let Some(rk) = app.key_repeater.poll() {
            app.handle_key_input(rk.keysym, rk.utf8.as_deref());
        }
        while let Some(sym) = app.nav_repeater.poll() {
            app.handle_key_input(sym, None);
        }

        if let Some(until) = app.status_until {
            if Instant::now() >= until {
                app.status_msg.clear();
                app.status_until = None;
                app.dirty = true;
            }
        }

        if app.appearance.changed() {
            app.sync_theme_from_wm();
        }

        app.update_title();
        if app.dirty && app.can_draw_now() {
            app.draw(&qh);
        }

        if conn.flush().is_err() || app.exit {
            break;
        }

        if let Some(guard) = event_queue.prepare_read() {
            let wl_fd = guard.connection_fd().as_raw_fd();
            let mut pfds = [
                libc::pollfd {
                    fd: wl_fd,
                    events: libc::POLLIN,
                    revents: 0,
                },
                libc::pollfd {
                    fd: app.waker.as_ref().map(|w| w.fd()).unwrap_or(-1),
                    events: libc::POLLIN,
                    revents: 0,
                },
                libc::pollfd {
                    fd: app.appearance.fd().unwrap_or(-1),
                    events: libc::POLLIN,
                    revents: 0,
                },
            ];
            let poll_ms = app.poll_timeout_ms();
            let ret = unsafe { libc::poll(pfds.as_mut_ptr(), pfds.len() as libc::nfds_t, poll_ms) };
            let wl = pfds[0].revents;
            if ret > 0 {
                if (wl & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL)) != 0 {
                    drop(guard);
                    break;
                }
                if (wl & libc::POLLIN) != 0 {
                    if guard.read().is_err() {
                        break;
                    }
                } else {
                    drop(guard);
                }
            } else {
                drop(guard);
            }
        }
    }

    app.worker.shutdown();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keysym_maps_ctrl_chords_despite_control_utf8() {
        assert_eq!(
            keysym_to_input_key(Keysym::v, Some("\x16")),
            InputKey::Char('v')
        );
        assert_eq!(
            keysym_to_input_key(Keysym::a, Some("\x01")),
            InputKey::Char('a')
        );
        assert_eq!(
            keysym_to_input_key(Keysym::c, Some("\x03")),
            InputKey::Char('c')
        );
        assert_eq!(
            keysym_to_input_key(Keysym::ISO_Left_Tab, None),
            InputKey::Tab
        );
    }
}
