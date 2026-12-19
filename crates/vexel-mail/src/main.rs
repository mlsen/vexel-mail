mod print;
mod save;
mod settings;
mod spell;
mod textarea;
mod theme;
mod ui;
mod views;
mod waker;
mod wizard;
mod worker;

use std::collections::{HashMap, HashSet};
use std::io::{self, Write};
use std::os::fd::AsRawFd;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

use chrono::{Datelike, Local, NaiveDate, NaiveDateTime, NaiveTime, TimeZone, Timelike, Utc};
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
use vexel_mail_core::i18n::{format_date, format_time, t, tf, tn, tnf};
use vexel_mail_core::store::DEFAULT_LIST_LIMIT;
use vexel_mail_core::{
    delete_token_bundle, fetch_profile, guess_imap_smtp_hosts, login_pkce_loopback,
    parse_mailto_uri, poll_device_code, sanitize_html_for_browser, save_token_bundle,
    seed_demo_data_if_empty, start_device_code, Account, AccountConfig, AppConfig,
    AutoReplySettings, AutoReplyStatus, CalendarEvent, Contact, ContactSource, CredentialStore,
    Folder, FolderRole, FolderSelection, GraphBackend, ImapBackend, ListFilter, MailStore,
    MailboxCounts, Message, NewEventDraft, OutboxItem, OutgoingDraft, ProtocolKind,
    SecretStorageKind,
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

use crate::settings::{
    account_color_slot, CryptoChoice, SettingsChange, SettingsPage, SettingsState, SettingsView,
    ACCOUNT_COLOR_KEYS,
};
use crate::textarea::AreaKey;
use crate::theme::{load_builtin_theme, resolve_initial_theme};
use crate::ui::{
    AccountModalState, AccountModalTab, ComposeState, FocusTarget, M365AuthUiPrompt,
    MailRenderInput, MailRenderer, UiHit,
};
use crate::views::{
    AppMode, ContactFilter, FolderModalState, MoveFolderModalState, NewContactModalState,
    NewEventModalState,
};
use crate::waker::Waker;
use crate::wizard::{default_label, explain_error, finished_config, host_port, WizardStep};
use crate::worker::{spawn_detached, PendingMove, SyncWorker, WorkerCmd, WorkerEvent};

const BTN_LEFT: u32 = 0x110;
const REMINDER_CHECK_INTERVAL: Duration = Duration::from_secs(20);
const OUTBOX_RETRY_INTERVAL: Duration = Duration::from_secs(60);
/// How long a delete/archive/move can be undone before it is carried out on the server.
const UNDO_WINDOW: Duration = Duration::from_secs(7);

/// Moves staged for the undo window: `(message id, target folder id)`.
struct UndoBatch {
    moves: Vec<(String, String)>,
    label: String,
    deadline: Instant,
}
const COMPOSE_AUTOSAVE_INTERVAL: Duration = Duration::from_secs(10);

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

    /// Optional mailto: URI (e.g. `mailto:user@example.com?subject=Hi`)
    mailto_uri: Option<String>,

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
    /// Desktop integration (.desktop entry, SVG icon, mailto: URI handler)
    Desktop {
        #[command(subcommand)]
        action: DesktopCommand,
    },
}

#[derive(Debug, Subcommand)]
enum DesktopCommand {
    /// Install ~/.local/share/applications/vexel-mail.desktop, icon & mailto: handler
    Install {
        /// Optional explicit executable path (defaults to current executable)
        #[arg(long)]
        exec: Option<String>,
    },
}

const EMBEDDED_SVG_ICON: &str = include_str!("../../../assets/vexel-mail.svg");
/// The shipped desktop entry (English with `[de]` variants), run as `vexel-mail %u`.
const DESKTOP_ENTRY_TEMPLATE: &str = include_str!("../../../assets/vexel-mail.desktop");
const DESKTOP_ENTRY_EXEC: &str = "Exec=vexel-mail %u";

/// The desktop entry for `desktop install`, starting `exec` (already quoted for `Exec=`).
fn desktop_entry(exec: &str) -> String {
    DESKTOP_ENTRY_TEMPLATE.replace(DESKTOP_ENTRY_EXEC, &format!("Exec={exec} %u"))
}

fn run_desktop_cli(action: DesktopCommand) -> i32 {
    match action {
        DesktopCommand::Install { exec } => {
            let home = match std::env::var("HOME") {
                Ok(h) if !h.is_empty() => PathBuf::from(h),
                _ => {
                    eprintln!("{}", t("mail.app.cli.home_unset"));
                    return 1;
                }
            };
            let exe_path = exec.unwrap_or_else(|| {
                std::env::current_exe()
                    .ok()
                    .and_then(|p| p.to_str().map(String::from))
                    .unwrap_or_else(|| "vexel-mail".into())
            });

            let app_dir = home.join(".local/share/applications");
            let icon_dir = home.join(".local/share/icons/hicolor/scalable/apps");
            if let Err(err) = std::fs::create_dir_all(&app_dir) {
                eprintln!(
                    "{}",
                    tf(
                        "mail.app.cli.create_dir_failed",
                        &[
                            ("path", &app_dir.display().to_string()),
                            ("err", &err.to_string())
                        ]
                    )
                );
                return 1;
            }
            if let Err(err) = std::fs::create_dir_all(&icon_dir) {
                eprintln!(
                    "{}",
                    tf(
                        "mail.app.cli.create_dir_failed",
                        &[
                            ("path", &icon_dir.display().to_string()),
                            ("err", &err.to_string())
                        ]
                    )
                );
                return 1;
            }

            let icon_path = icon_dir.join("vexel-mail.svg");
            if let Err(err) = std::fs::write(&icon_path, EMBEDDED_SVG_ICON) {
                eprintln!(
                    "{}",
                    tf(
                        "mail.app.cli.icon_write_failed",
                        &[("err", &err.to_string())]
                    )
                );
                return 1;
            }

            let exec = desktop_exec_quote(&exe_path);
            let desktop_content = desktop_entry(&exec);
            let desktop_path = app_dir.join("vexel-mail.desktop");
            if let Err(err) = std::fs::write(&desktop_path, desktop_content) {
                eprintln!(
                    "{}",
                    tf(
                        "mail.app.cli.desktop_write_failed",
                        &[("err", &err.to_string())]
                    )
                );
                return 1;
            }

            let mime_ok = Command::new("xdg-mime")
                .args(["default", "vexel-mail.desktop", "x-scheme-handler/mailto"])
                .status()
                .is_ok_and(|st| st.success());
            if !mime_ok {
                eprintln!("{}", t("mail.app.cli.xdg_mime_hint"));
            }
            let _ = Command::new("update-desktop-database")
                .arg(&app_dir)
                .status();

            println!("{}", t("mail.app.cli.desktop_installed"));
            println!("  .desktop : {}", desktop_path.display());
            println!("  Icon     : {}", icon_path.display());
            println!("  Exec     : {exe_path} %u");
            println!("  mailto:  : x-scheme-handler/mailto -> vexel-mail.desktop");
            0
        }
    }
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
    let mut cfg = match AppConfig::load_for_update() {
        Ok(cfg) => cfg,
        Err(err) => {
            eprintln!("{}", tf("mail.app.cli.error", &[("err", &err.to_string())]));
            return 1;
        }
    };
    let secrets = CredentialStore::new();

    match action {
        AccountCommand::List => {
            if cfg.accounts.is_empty() {
                let path = AppConfig::default_config_path().display().to_string();
                println!("{}", tf("mail.app.cli.no_accounts", &[("path", &path)]));
                println!("{}", t("mail.app.cli.tip_add"));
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
                eprintln!("{}", tf("mail.app.cli.account_not_found", &[("id", &id)]));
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
                    eprintln!("{}", t("mail.app.cli.ews_not_implemented"));
                    return 1;
                }
            };
            match result {
                Ok(msg) => {
                    println!("OK: {msg}");
                    0
                }
                Err(err) => {
                    eprintln!(
                        "{}",
                        tf("mail.app.cli.test_error", &[("err", &err.to_string())])
                    );
                    1
                }
            }
        }

        AccountCommand::Remove { id } => {
            if !cfg.remove_account_config(&id) {
                eprintln!("{}", tf("mail.app.cli.account_not_found", &[("id", &id)]));
                return 1;
            }
            if let Err(err) = cfg.save_default() {
                eprintln!(
                    "{}",
                    tf(
                        "mail.app.cli.config_save_failed",
                        &[("err", &err.to_string())]
                    )
                );
                return 1;
            }
            secrets.delete_password(&id);
            delete_token_bundle(&secrets, &id);
            if let Ok(store) = MailStore::open(&cfg.resolved_db_path()) {
                let _ = store.remove_account(&id);
            }
            println!("{}", tf("mail.app.cli.account_removed", &[("id", &id)]));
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
                println!(
                    "{}",
                    tf(
                        "mail.app.cli.device_code_starting",
                        &[("tenant", &tenant_id)]
                    )
                );
                let prompt = match start_device_code(&tenant_id, &client_id) {
                    Ok(p) => p,
                    Err(err) => {
                        eprintln!(
                            "{}",
                            tf(
                                "mail.app.cli.device_code_start_failed",
                                &[("err", &err.to_string())]
                            )
                        );
                        return 1;
                    }
                };
                println!("\n  URL : {}", prompt.verification_uri);
                println!("  Code: {}\n", prompt.user_code);
                println!("{}", t("mail.app.cli.waiting_for_browser"));
                match poll_device_code(&tenant_id, &client_id, &prompt, &stop) {
                    Ok(b) => b,
                    Err(err) => {
                        eprintln!(
                            "{}",
                            tf(
                                "mail.app.cli.device_code_failed",
                                &[("err", &err.to_string())]
                            )
                        );
                        return 1;
                    }
                }
            } else {
                println!(
                    "{}",
                    tf("mail.app.cli.pkce_starting", &[("tenant", &tenant_id)])
                );
                match login_pkce_loopback(&tenant_id, &client_id, &stop, |auth_url| {
                    println!(
                        "{}",
                        tf("mail.app.cli.open_in_browser", &[("url", auth_url)])
                    );
                    let _ = Command::new("xdg-open")
                        .arg(auth_url)
                        .stdin(Stdio::null())
                        .stdout(Stdio::null())
                        .stderr(Stdio::null())
                        .spawn();
                }) {
                    Ok(b) => b,
                    Err(err) => {
                        eprintln!(
                            "{}",
                            tf("mail.app.cli.pkce_failed", &[("err", &err.to_string())])
                        );
                        return 1;
                    }
                }
            };

            let profile = match fetch_profile(&bundle.access_token) {
                Ok(p) => p,
                Err(err) => {
                    eprintln!(
                        "{}",
                        tf("mail.app.cli.profile_failed", &[("err", &err.to_string())])
                    );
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
                    println!("{}", t("mail.app.cli.tokens_keyring"));
                }
                Ok(SecretStorageKind::LocalProtectedFile) => {
                    println!("{}", t("mail.app.cli.tokens_file"));
                }
                Err(err) => {
                    eprintln!(
                        "{}",
                        tf("mail.app.cli.tokens_failed", &[("err", &err.to_string())])
                    );
                    return 1;
                }
            }

            cfg.upsert_account_config(acc_cfg.clone());
            if let Err(err) = cfg.save_default() {
                eprintln!(
                    "{}",
                    tf(
                        "mail.app.cli.config_save_failed",
                        &[("err", &err.to_string())]
                    )
                );
                return 1;
            }
            if let Ok(store) = MailStore::open(&cfg.resolved_db_path()) {
                let _ = store.remove_demo_accounts();
                let _ = store.upsert_account(&acc_cfg.to_account());
            }

            let path = AppConfig::default_config_path().display().to_string();
            println!(
                "{}",
                tf(
                    "mail.app.cli.m365_saved",
                    &[("id", &acc_id), ("email", &email), ("path", &path)]
                )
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
                        eprintln!(
                            "{}",
                            tf(
                                "mail.app.cli.password_cmd_failed",
                                &[("err", &err.to_string())]
                            )
                        );
                        return 1;
                    }
                }
            } else {
                print!(
                    "{}",
                    tf("mail.app.cli.password_prompt", &[("email", &email)])
                );
                let _ = io::stdout().flush();
                let mut line = String::new();
                if io::stdin().read_line(&mut line).is_err() {
                    eprintln!("{}", t("mail.app.cli.password_read_failed"));
                    return 1;
                }
                line.trim_end_matches(['\r', '\n']).to_string()
            };

            if !skip_test {
                println!(
                    "{}",
                    tf(
                        "mail.app.cli.testing_imap",
                        &[
                            ("host", acc_cfg.imap_host.as_deref().unwrap_or("")),
                            ("port", &acc_cfg.effective_imap_port().to_string())
                        ]
                    )
                );
                let backend = ImapBackend::with_password(acc_cfg.clone(), password.clone());
                match backend.test_connection() {
                    Ok(msg) => println!("OK: {msg}"),
                    Err(err) => {
                        eprintln!(
                            "{}",
                            tf(
                                "mail.app.cli.connection_failed",
                                &[("err", &err.to_string())]
                            )
                        );
                        return 1;
                    }
                }
            }

            if password_cmd.is_none() {
                match secrets.store_password(&acc_id, &password) {
                    Ok(SecretStorageKind::SecretService) => {
                        println!("{}", t("mail.app.cli.password_keyring"));
                    }
                    Ok(SecretStorageKind::LocalProtectedFile) => {
                        println!("{}", t("mail.app.cli.password_file"));
                    }
                    Err(err) => {
                        eprintln!(
                            "{}",
                            tf(
                                "mail.app.cli.password_save_failed",
                                &[("err", &err.to_string())]
                            )
                        );
                        return 1;
                    }
                }
            }

            cfg.upsert_account_config(acc_cfg.clone());
            if let Err(err) = cfg.save_default() {
                eprintln!(
                    "{}",
                    tf(
                        "mail.app.cli.config_save_failed",
                        &[("err", &err.to_string())]
                    )
                );
                return 1;
            }
            if let Ok(store) = MailStore::open(&cfg.resolved_db_path()) {
                let _ = store.remove_demo_accounts();
                let _ = store.upsert_account(&acc_cfg.to_account());
            }

            let path = AppConfig::default_config_path().display().to_string();
            println!(
                "{}",
                tf(
                    "mail.app.cli.account_saved",
                    &[("id", &acc_id), ("email", &email), ("path", &path)]
                )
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
    /// "10:14" of the last finished sync, for the sync button.
    last_sync: Option<String>,

    accounts: Vec<Account>,
    account_configs: Vec<AccountConfig>,
    /// Account colours chosen in the settings (palette slot by account id).
    account_colors: HashMap<String, usize>,
    /// File picker for the HTML signature (Einstellungen › Konten), runs on its own thread.
    sig_picker: Option<std::sync::mpsc::Receiver<PickerResult>>,
    /// "Konto hinzufügen": provider lookup of the address, runs on its own thread.
    discover_rx: Option<std::sync::mpsc::Receiver<vexel_mail_core::discover::Discovery>>,
    account_unread: HashMap<String, usize>,
    folders: Vec<Folder>,
    counts: MailboxCounts,
    mode: AppMode,
    selection: FolderSelection,
    filter: ListFilter,
    messages: Vec<(Message, usize)>,
    /// Rows the mail list loads from the cache; "Ältere laden" raises it.
    list_limit: usize,
    /// Server folders where "Ältere Nachrichten laden" found nothing more (this session).
    older_exhausted: HashSet<String>,
    /// Whether the list footer still offers "Ältere Nachrichten laden".
    older_available: bool,
    selected_id: Option<String>,
    selected_message: Option<Message>,
    /// List index of the selection when it was last seen in `messages`; used to pick the
    /// neighbour after the selected mail left the list (deleted, archived, filtered out).
    selected_idx: usize,
    /// Mails picked with Ctrl/Shift-click, Shift+↑/↓ or Ctrl+A; actions apply to all of them.
    multi_selected: HashSet<String>,
    /// Range start (list index) of a Shift selection, and its moving end.
    multi_anchor: Option<usize>,
    multi_cursor: Option<usize>,
    /// Delete/archive/move that can still be undone: hidden from the list, not yet moved.
    undo: Option<UndoBatch>,
    /// Drafts whose sending failed, waiting to be reopened in compose.
    failed_drafts: std::collections::VecDeque<Box<OutgoingDraft>>,
    /// Last crash-protection snapshot of the open compose window (time, content hash).
    compose_autosave: Option<(Instant, u64)>,
    /// Horizontal caret position kept across consecutive Up/Down presses in the compose body.
    compose_goal_x: Option<f32>,
    /// Destructive button waiting for its confirming second click.
    armed_delete: Option<UiHit>,
    /// Result channel of a running native file picker.
    attach_picker: Option<std::sync::mpsc::Receiver<PickerResult>>,
    /// The open picker inserts images into the text instead of attaching files.
    attach_picker_inline: bool,
    /// Default reminder lead time in minutes (config `reminder_minutes`; negative = off).
    reminder_default: i64,
    next_reminder_check: Instant,
    /// Status line of a running "Anhang speichern unter" job.
    save_job: Option<std::sync::mpsc::Receiver<String>>,
    /// Running "Drucken / PDF" conversion (status line when done).
    print_job: Option<std::sync::mpsc::Receiver<String>>,
    /// Spell checker for compose, started when compose first opens.
    spell: Option<spell::SpellChecker>,
    spell_enabled: bool,
    spell_lang: String,
    spell_error_shown: bool,
    /// Opened (decrypted) mails of this session, by id: only in memory, never stored.
    decrypted: HashMap<String, Message>,
    decrypt_job: Option<std::sync::mpsc::Receiver<std::result::Result<Message, String>>>,
    events: Vec<CalendarEvent>,
    selected_event_id: Option<String>,
    cal_year: i32,
    cal_month: u32,
    cal_scroll: f32,
    /// Day the agenda should scroll to on the next frame (view switch, month navigation, a
    /// click in the mini month). Kept until events are loaded so a first sync still lands there.
    cal_scroll_target: Option<NaiveDate>,
    /// Day last clicked in the mini month: "+ Termin" proposes it.
    cal_picked_day: Option<NaiveDate>,
    contacts: Vec<Contact>,
    contact_filter: ContactFilter,
    selected_contact_id: Option<String>,
    contacts_scroll: f32,
    compact: bool,
    settings: SettingsState,
    /// Desktop notification for new mail (config `notify_new_mail`).
    notify_new_mail: bool,
    /// Mails fetched per folder (config `sync_limit`).
    sync_limit: usize,

    search_input: TextInput,
    quick_reply_input: TextInput,
    compose: ComposeState,
    account_modal: AccountModalState,
    move_modal: MoveFolderModalState,
    folder_modal: FolderModalState,
    /// Mails waiting in the outbox, and whether its dialog is open.
    outbox: Vec<OutboxItem>,
    outbox_open: bool,
    next_outbox_flush: Instant,
    /// Other mails of the open mail's thread, and the mail (and its cache revision) they
    /// were looked up for.
    conversation: Vec<Message>,
    conversation_for: Option<(String, u64)>,
    store_revision: u64,
    event_modal: NewEventModalState,
    contact_modal: NewContactModalState,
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
    fn any_modal_open(&self) -> bool {
        self.compose.open
            || self.account_modal.open
            || self.move_modal.open
            || self.folder_modal.open
            || self.outbox_open
            || self.event_modal.open
            || self.contact_modal.open
            || self.settings.open
    }

    fn set_status(&mut self, msg: impl Into<String>) {
        self.status_msg = msg.into();
        self.status_until = Some(Instant::now() + Duration::from_secs(5));
        self.dirty = true;
    }

    fn reload_from_store(&mut self) {
        self.accounts = self.store.list_accounts().unwrap_or_default();
        self.account_configs = AppConfig::load_or_default().accounts;
        self.account_colors = self
            .account_configs
            .iter()
            .filter_map(|c| Some((c.id.clone(), account_color_slot(c.color.as_deref())?)))
            .collect();
        self.account_unread = self.store.account_unread_counts().unwrap_or_default();
        self.folders = self.store.list_folders().unwrap_or_default();
        self.counts = self.store.counts().unwrap_or_default();
        self.outbox = self.store.outbox_list().unwrap_or_default();
        // A sync may have brought new replies: look the conversation up again.
        self.store_revision += 1;
        if self.outbox.is_empty() {
            self.outbox_open = false;
        }
        if let Some(idx) = self.selected_list_position() {
            self.selected_idx = idx;
        }
        self.messages = self
            .store
            .query_message_headers_limited(
                &self.selection,
                self.filter,
                self.search_input.text(),
                self.list_limit,
            )
            .unwrap_or_default();
        if let Some(undo) = &self.undo {
            let hidden: HashSet<&str> = undo.moves.iter().map(|(id, _)| id.as_str()).collect();
            self.messages
                .retain(|(m, _)| !hidden.contains(m.id.as_str()));
        }
        self.update_older_available();
        if !self.multi_selected.is_empty() {
            let listed: HashSet<&str> = self.messages.iter().map(|(m, _)| m.id.as_str()).collect();
            self.multi_selected
                .retain(|id| listed.contains(id.as_str()));
        }

        let had_selection = self.selected_id.is_some();
        let fresh = self
            .selected_id
            .as_deref()
            .and_then(|id| self.load_full(id));
        match self.selected_list_position() {
            Some(idx) => {
                self.selected_idx = idx;
                self.selected_message = fresh;
            }
            None => {
                // The selected mail left the list. If it still sits in the same folder it was
                // merely filtered out (e.g. read under the "Ungelesen" filter by a background
                // sync): keep showing it instead of silently switching the reader to another
                // mail. Otherwise (deleted, archived, moved) select its neighbour, not the top.
                let staged = self.undo.as_ref().is_some_and(|u| {
                    self.selected_id
                        .as_deref()
                        .is_some_and(|id| u.moves.iter().any(|(m, _)| m == id))
                });
                let gone = staged
                    || match (&fresh, &self.selected_message) {
                        (Some(new), Some(old)) => new.folder_id != old.folder_id,
                        _ => true,
                    };
                if !gone && self.search_input.text().is_empty() {
                    self.selected_message = fresh;
                } else {
                    // Search narrowed the list: start at its top; a removed mail: neighbour.
                    let idx = if gone { self.selected_idx } else { 0 }
                        .min(self.messages.len().saturating_sub(1));
                    self.selected_id = self.messages.get(idx).map(|(m, _)| m.id.clone());
                    self.selected_idx = idx;
                    self.reader_scroll = 0.0;
                    self.quick_reply_input.clear();
                    self.selected_message = self
                        .selected_id
                        .as_deref()
                        .and_then(|id| self.load_full(id));
                    if had_selection && gone {
                        // Moving on to the neighbour after delete/archive reads it, like a
                        // click would; the initial auto-selection on a view switch does not.
                        self.mark_selected_read();
                    }
                }
            }
        }

        let search_q = self.search_input.text();
        self.events = self
            .store
            .list_events(if self.mode == AppMode::Calendar {
                search_q
            } else {
                ""
            })
            .unwrap_or_default();
        if !self
            .selected_event_id
            .as_deref()
            .is_some_and(|id| self.events.iter().any(|e| e.id == id))
        {
            self.selected_event_id = self.events.first().map(|e| e.id.clone());
        }

        self.contacts = self
            .store
            .list_contacts(if self.mode == AppMode::Contacts {
                search_q
            } else {
                ""
            })
            .unwrap_or_default();
        if !self
            .selected_contact_id
            .as_deref()
            .is_some_and(|id| self.contacts.iter().any(|c| c.id == id))
        {
            self.selected_contact_id = self.contacts.first().map(|c| c.id.clone());
        }

        self.dirty = true;
    }

    /// Text compose inserts as signature: the plain rendering of the HTML signature (swapped
    /// back for the HTML when the mail is built), else the text signature.
    fn signature_for(&self, account_id: &str) -> Option<String> {
        let cfg = self.account_configs.iter().find(|a| a.id == account_id)?;
        if let Some(path) = cfg.signature_html_file.as_deref() {
            match vexel_mail_core::outgoing_html::load_html_signature(path) {
                Ok(sig) if !sig.plain.is_empty() => return Some(sig.plain),
                Ok(_) => {}
                Err(err) => warn!(error = %err, "HTML signature unavailable"),
            }
        }
        cfg.signature.clone()
    }

    fn html_signature_for(&self, account_id: &str) -> Option<String> {
        self.account_configs
            .iter()
            .find(|a| a.id == account_id)
            .and_then(|a| a.signature_html_file.clone())
    }

    /// First click on a destructive button arms it ("Wirklich?"), the second one confirms.
    fn save_auto_reply(&mut self) {
        let ar = &mut self.account_modal.auto_reply;
        if ar.loading {
            return;
        }
        let text = |t: &TextInput| t.text().trim().replace("\\n", "\n");
        let internal = text(&ar.internal);
        let external = text(&ar.external);
        let (mut start, mut end) = (None, None);
        if ar.status == AutoReplyStatus::Scheduled {
            let parse = |t: &TextInput| parse_local_datetime(t.text()).map(local_to_utc);
            match (parse(&ar.start), parse(&ar.end)) {
                (Some(a), Some(b)) if b > a => {
                    start = Some(a);
                    end = Some(b);
                }
                (Some(_), Some(_)) => {
                    ar.error_msg = Some(t("mail.app.auto_reply.end_before_start"));
                    self.dirty = true;
                    return;
                }
                _ => {
                    ar.error_msg = Some(t("mail.app.auto_reply.dates_format"));
                    self.dirty = true;
                    return;
                }
            }
        }
        if ar.status != AutoReplyStatus::Disabled && internal.is_empty() {
            ar.error_msg = Some(t("mail.app.auto_reply.text_missing"));
            self.focus = FocusTarget::AutoReplyInternal;
            self.dirty = true;
            return;
        }
        let settings = AutoReplySettings {
            status: ar.status,
            external_message: if external.is_empty() {
                internal.clone()
            } else {
                external
            },
            internal_message: internal,
            external_audience: ar.audience,
            start,
            end,
        };
        let account_id = ar.account_id.clone();
        ar.open = false;
        self.focus = FocusTarget::None;
        self.worker.send(WorkerCmd::SaveAutoReply {
            account_id,
            settings,
        });
        self.set_status(t("mail.app.auto_reply.saving"));
    }

    fn open_folder_modal(&mut self) {
        let is_remote = |id: &str, accounts: &[Account]| {
            accounts.iter().any(|a| {
                a.id == id && matches!(a.protocol, ProtocolKind::Imap | ProtocolKind::Exchange365)
            })
        };
        // Start with the account the user is looking at.
        let preferred = match &self.selection {
            FolderSelection::CustomFolder { account_id, .. } => Some(account_id.clone()),
            _ => self.selected_message().map(|m| m.account_id.clone()),
        };
        let account_id = preferred
            .filter(|id| is_remote(id, &self.accounts))
            .or_else(|| {
                self.accounts
                    .iter()
                    .find(|a| is_remote(&a.id, &self.accounts))
                    .map(|a| a.id.clone())
            });
        let Some(account_id) = account_id else {
            self.set_status(t("mail.app.folder.no_remote_account"));
            return;
        };
        self.folder_modal.account_id = account_id;
        self.folder_modal.name.clear();
        self.folder_modal.renaming = None;
        self.folder_modal.error_msg = None;
        self.folder_modal.open = true;
        self.focus = FocusTarget::FolderName;
        self.dirty = true;
    }

    fn submit_folder_modal(&mut self) {
        let name = self.folder_modal.name.text().trim().to_string();
        if name.is_empty() {
            self.folder_modal.error_msg = Some(t("mail.app.folder.name_missing"));
            self.focus = FocusTarget::FolderName;
            self.dirty = true;
            return;
        }
        let account_id = self.folder_modal.account_id.clone();
        let renaming = self.folder_modal.renaming.clone();
        let taken = self.folders.iter().any(|f| {
            f.account_id == account_id
                && (f.name.eq_ignore_ascii_case(&name)
                    || f.display_name().eq_ignore_ascii_case(&name))
                && renaming.as_deref() != Some(f.id.as_str())
        });
        if taken {
            self.folder_modal.error_msg =
                Some(tf("mail.app.folder.name_taken", &[("name", &name)]));
            self.dirty = true;
            return;
        }
        match renaming {
            Some(folder_id) => {
                self.worker.send(WorkerCmd::RenameFolder {
                    folder_id,
                    new_name: name,
                });
                self.set_status(t("mail.app.folder.renaming"));
            }
            None => {
                self.worker
                    .send(WorkerCmd::CreateFolder { account_id, name });
                self.set_status(t("mail.app.folder.creating"));
            }
        }
        self.folder_modal.renaming = None;
        self.folder_modal.error_msg = None;
        self.folder_modal.name.clear();
        self.dirty = true;
    }

    fn confirm_destructive(&mut self, hit: UiHit) -> bool {
        self.dirty = true;
        if self.armed_delete.as_ref() == Some(&hit) {
            self.armed_delete = None;
            true
        } else {
            self.armed_delete = Some(hit);
            self.set_status(t("mail.app.status.confirm_click_again"));
            false
        }
    }

    fn close_compose(&mut self) {
        self.compose.open = false;
        self.focus = FocusTarget::None;
        self.compose_autosave = None;
        remove_compose_autosave();
        self.dirty = true;
    }

    /// Esc / ✕: a stray Esc must not throw away a half-written mail, so a compose window with
    /// content needs a second Esc (the explicit "Verwerfen" button closes immediately).
    /// Month navigation in the mini calendar also moves the agenda: to today in the current
    /// month, otherwise to the first of the shown month.
    fn scroll_calendar_to_month(&mut self) {
        let today = Local::now().date_naive();
        self.cal_scroll_target = if today.year() == self.cal_year && today.month() == self.cal_month
        {
            Some(today)
        } else {
            NaiveDate::from_ymd_opt(self.cal_year, self.cal_month, 1)
        };
    }

    /// Puts a suggested address in place of the recipient being typed, ready for the next one.
    fn pick_autocomplete(&mut self, ft: FocusTarget, email: &str) {
        let input = match ft {
            FocusTarget::ComposeCc => &mut self.compose.cc,
            FocusTarget::ComposeBcc => &mut self.compose.bcc,
            _ => &mut self.compose.to,
        };
        let existing = input.text().to_string();
        let next_val = match existing.rfind([',', ';']) {
            Some(pos) => format!("{}, {email}, ", existing[..pos].trim_end()),
            None => format!("{email}, "),
        };
        input.set_text(next_val);
        self.compose.ac_index = None;
        self.compose.ac_dismissed = false;
        self.focus = ft;
        self.dirty = true;
    }

    /// ↑/↓ walk the recipient suggestions, Enter/Tab take the highlighted one, Esc hides them.
    /// Returns whether the key was used.
    fn handle_autocomplete_key(&mut self, keysym: Keysym, shift: bool) -> bool {
        let raw = match self.focus {
            FocusTarget::ComposeTo => self.compose.to.text(),
            FocusTarget::ComposeCc => self.compose.cc.text(),
            FocusTarget::ComposeBcc => self.compose.bcc.text(),
            _ => return false,
        };
        if self.compose.ac_dismissed {
            return false;
        }
        let emails: Vec<String> = ui::autocomplete_matches(&self.contacts, raw)
            .into_iter()
            .map(|c| c.email.clone())
            .collect();
        if emails.is_empty() {
            self.compose.ac_index = None;
            return false;
        }
        let n = emails.len();
        let current = self.compose.ac_index.filter(|&i| i < n);
        match keysym {
            Keysym::Down => {
                self.compose.ac_index = Some(current.map_or(0, |i| (i + 1) % n));
            }
            Keysym::Up => {
                self.compose.ac_index = Some(current.map_or(n - 1, |i| (i + n - 1) % n));
            }
            Keysym::Return | Keysym::KP_Enter | Keysym::Tab if !shift => {
                let Some(i) = current else {
                    return false;
                };
                let ft = self.focus;
                self.pick_autocomplete(ft, &emails[i]);
            }
            Keysym::Escape => {
                self.compose.ac_dismissed = true;
                self.compose.ac_index = None;
            }
            _ => return false,
        }
        self.dirty = true;
        true
    }

    fn request_close_compose(&mut self) {
        let draft = self.compose_to_draft();
        if draft.has_content() && !draft.account_id.is_empty() && !self.compose.is_unchanged() {
            self.worker.send(WorkerCmd::SaveDraft(draft));
            self.set_status(t("mail.app.compose.draft_saving"));
        }
        self.close_compose();
    }

    /// The compose window's current content as a draft (also used to send it).
    fn compose_to_draft(&self) -> OutgoingDraft {
        let split = |raw: &str| -> Vec<String> {
            raw.split([',', ';'])
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(String::from)
                .collect()
        };
        OutgoingDraft {
            account_id: self.compose.account_id.clone(),
            to: split(self.compose.to.text()),
            cc: split(self.compose.cc.text()),
            bcc: split(self.compose.bcc.text()),
            subject: self.compose.subject.text().to_string(),
            body_text: self.compose.body.text(),
            in_reply_to: self.compose.in_reply_to.clone(),
            attachments: self.compose.attachments.clone(),
            draft_id: self.compose.draft_id.clone(),
            reply_to: self
                .account_configs
                .iter()
                .find(|a| a.id == self.compose.account_id)
                .and_then(|a| a.reply_to.clone()),
            html_signature: self.html_signature_for(&self.compose.account_id),
            sign: self.compose.sign,
            encrypt: self.compose.encrypt,
        }
    }

    /// Writes the open compose window to disk every few seconds while it changes, so a crash
    /// or a killed session doesn't lose a long mail; restored on the next start.
    fn autosave_compose(&mut self) {
        if !self.compose.open {
            return;
        }
        if self
            .compose_autosave
            .is_some_and(|(at, _)| at.elapsed() < COMPOSE_AUTOSAVE_INTERVAL)
        {
            return;
        }
        let draft = self.compose_to_draft();
        let hash = {
            use std::hash::{Hash, Hasher};
            let mut h = std::collections::hash_map::DefaultHasher::new();
            serde_json::to_string(&draft)
                .unwrap_or_default()
                .hash(&mut h);
            h.finish()
        };
        let unchanged = self.compose_autosave.is_some_and(|(_, prev)| prev == hash);
        self.compose_autosave = Some((Instant::now(), hash));
        if unchanged || !draft.has_content() {
            return;
        }
        if let Err(err) = write_compose_autosave(&draft) {
            warn!(error = %err, "compose autosave failed");
        }
    }

    /// Opens a saved draft (server or local) in compose to continue it.
    fn open_compose_edit_draft(&mut self) {
        let Some(msg) = self.selected_message().cloned() else {
            return;
        };
        let account = self
            .accounts
            .iter()
            .find(|a| a.id == msg.account_id)
            .cloned();
        let draft = OutgoingDraft {
            account_id: msg.account_id.clone(),
            to: msg.recipients.clone(),
            cc: vec![],
            subject: msg.subject.trim().to_string(),
            body_text: msg.body_text.clone(),
            in_reply_to: None,
            bcc: vec![],
            reply_to: None,
            html_signature: None,
            sign: false,
            encrypt: false,
            attachments: msg
                .attachments
                .iter()
                .filter_map(|a| a.local_path.clone())
                .filter(|p| std::path::Path::new(p).is_file())
                .collect(),
            draft_id: Some(msg.id.clone()),
        };
        self.compose.restore_draft(&draft, account.as_ref());
        if vexel_mail_core::model::is_no_subject_label(&draft.subject) {
            self.compose.subject.clear();
        }
        self.focus = if draft.to.is_empty() {
            FocusTarget::ComposeTo
        } else {
            FocusTarget::ComposeBody
        };
        self.compose.mark_pristine();
        self.dirty = true;
    }

    fn open_mailto_intent(&mut self, intent: &vexel_mail_core::MailtoIntent) {
        let acc = self.default_compose_account();
        let sig = acc.as_ref().and_then(|a| self.signature_for(&a.id));
        self.compose
            .open_mailto(intent, acc.as_ref(), sig.as_deref());
        self.focus = if intent.to.is_empty() {
            FocusTarget::ComposeTo
        } else if intent.subject.is_empty() {
            FocusTarget::ComposeSubject
        } else {
            FocusTarget::ComposeBody
        };
        self.compose.mark_pristine();
        self.dirty = true;
    }

    fn restore_failed_draft(&mut self) {
        if self.compose.open {
            return;
        }
        let Some(draft) = self.failed_drafts.pop_front() else {
            return;
        };
        let account = self
            .accounts
            .iter()
            .find(|a| a.id == draft.account_id)
            .cloned();
        self.compose.restore_draft(&draft, account.as_ref());
        self.focus = FocusTarget::ComposeBody;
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
                    let now = Local::now();
                    self.last_sync = Some(format_time(now.hour(), now.minute()));
                    self.reload_from_store();
                    if !self.outbox.is_empty() {
                        // A sync got through, so the connection is back: don't wait for the
                        // back-off.
                        self.worker.send(WorkerCmd::FlushOutbox {
                            force: true,
                            report: false,
                        });
                        self.next_outbox_flush = Instant::now() + OUTBOX_RETRY_INTERVAL;
                    }
                    self.set_status(summary);
                    if fetched > 0 && self.notify_new_mail {
                        let body = tn("mail.app.notify.new_mail", fetched);
                        send_desktop_notification(
                            &t("mail.common.app_name"),
                            &t("mail.app.notify.new_mail_title"),
                            &body,
                        );
                    }
                }
                WorkerEvent::MailSent(msg) => {
                    self.syncing = false;
                    self.reload_from_store();
                    self.set_status(msg);
                }
                WorkerEvent::SendFailed { draft, error } => {
                    self.syncing = false;
                    // Reopened by `restore_failed_draft` as soon as compose is free (the user
                    // may already be writing another mail, which must not be clobbered).
                    self.failed_drafts.push_back(draft);
                    self.set_status(tf(
                        "mail.app.compose.send_failed_reopen",
                        &[("error", &error)],
                    ));
                }
                WorkerEvent::Info(msg) => {
                    self.syncing = false;
                    self.set_status(msg);
                }
                WorkerEvent::M365AuthPrompt { url, code } => {
                    if let Some(ref c) = code {
                        let _ = write_clipboard_text(c);
                    }
                    let status = if let Some(ref c) = code {
                        tf(
                            "mail.app.account.m365_code_copied",
                            &[("code", c), ("url", &url)],
                        )
                    } else {
                        tf("mail.app.account.m365_browser_opened", &[("url", &url)])
                    };
                    self.account_modal.m365_prompt = Some(M365AuthUiPrompt { url, code });
                    self.account_modal.error_msg = None;
                    self.set_status(status);
                }
                WorkerEvent::AccountAdded { cfg, summary } => {
                    self.syncing = false;
                    let m = &mut self.account_modal;
                    m.m365_prompt = None;
                    m.error_msg = None;
                    m.busy = false;
                    if m.open {
                        // Last step: name and colour.
                        m.step = WizardStep::Name;
                        m.label
                            .set_text(default_label(&cfg.email, m.discovery.as_ref()));
                        m.color = None;
                        m.added = Some((*cfg).clone());
                        self.focus = FocusTarget::AccountLabel;
                    } else {
                        self.focus = FocusTarget::None;
                    }
                    self.selection = FolderSelection::AccountInbox(cfg.id);
                    self.reset_selection();
                    self.reload_from_store();
                    self.set_status(summary);
                }
                WorkerEvent::AccountRemoved(acc_id) => {
                    self.syncing = false;
                    let name = self
                        .accounts
                        .iter()
                        .find(|a| a.id == acc_id)
                        .map(|a| a.display_name().to_string())
                        .unwrap_or(acc_id.clone());
                    if self.settings.form.account_id.as_deref() == Some(acc_id.as_str()) {
                        self.settings.form.clear();
                        if self.focus.is_account_form() {
                            self.focus = FocusTarget::None;
                        }
                    }
                    self.selection = FolderSelection::UnifiedInbox;
                    self.reset_selection();
                    self.reload_from_store();
                    self.ensure_settings_account();
                    self.set_status(tf("mail.app.status.account_removed", &[("name", &name)]));
                }
                WorkerEvent::AutoReplyLoaded {
                    account_id,
                    settings,
                } => {
                    let ar = &mut self.account_modal.auto_reply;
                    if ar.open && ar.account_id == account_id {
                        ar.loading = false;
                        ar.status = settings.status;
                        ar.audience = settings.external_audience;
                        let show = |t: &str| t.replace('\n', "\\n");
                        ar.internal.set_text(show(&settings.internal_message));
                        ar.external.set_text(show(&settings.external_message));
                        let fmt = |d: chrono::DateTime<Utc>| {
                            datetime_field_text(d.with_timezone(&Local).naive_local())
                        };
                        ar.start
                            .set_text(settings.start.map(fmt).unwrap_or_default());
                        ar.end.set_text(settings.end.map(fmt).unwrap_or_default());
                        self.focus = FocusTarget::AutoReplyInternal;
                        self.dirty = true;
                    }
                }
                WorkerEvent::Error(err) => {
                    self.syncing = false;
                    if self.account_modal.auto_reply.open && self.account_modal.auto_reply.loading {
                        self.account_modal.auto_reply.loading = false;
                        self.account_modal.auto_reply.error_msg = Some(err.clone());
                    }
                    if self.account_modal.open {
                        self.account_modal.m365_prompt = None;
                        self.account_modal.busy = false;
                        let msg = explain_error(&err, &self.account_modal);
                        if points_at_server_addresses(&err) {
                            self.account_modal.advanced = true;
                        }
                        self.account_modal.error_msg = Some(msg);
                    }
                    self.set_status(err);
                }
                WorkerEvent::StoreChanged => {
                    self.reload_from_store();
                }
                WorkerEvent::OlderExhausted(folder_ids) => {
                    self.older_exhausted.extend(folder_ids);
                    self.update_older_available();
                    self.dirty = true;
                }
            }
        }
    }

    fn selected_message(&self) -> Option<&Message> {
        self.selected_message.as_ref()
    }

    /// The full mail for the reader: from the store, or its opened (decrypted) version.
    fn load_full(&self, id: &str) -> Option<Message> {
        let fresh = self.store.get_message(id).ok().flatten()?;
        Some(match self.decrypted.get(id) {
            Some(d) => Message {
                unread: fresh.unread,
                flagged: fresh.flagged,
                folder_id: fresh.folder_id,
                folder_role: fresh.folder_role,
                ..d.clone()
            },
            None => fresh,
        })
    }

    fn open_encrypted(&mut self) {
        if self.decrypt_job.is_some() {
            self.set_status(t("mail.app.decrypt.running"));
            return;
        }
        let Some(msg) = self.selected_message().cloned() else {
            return;
        };
        let (tx, rx) = std::sync::mpsc::channel();
        let waker = self.waker.clone();
        std::thread::spawn(move || {
            let res = vexel_mail_core::crypto::open_wrapped(&msg)
                .map(|o| o.message)
                .map_err(|e| e.to_string());
            let _ = tx.send(res);
            if let Some(w) = waker {
                w.wake();
            }
        });
        self.decrypt_job = Some(rx);
        self.set_status(t("mail.app.decrypt.started"));
    }

    fn poll_decrypt_job(&mut self) {
        let Some(rx) = self.decrypt_job.as_ref() else {
            return;
        };
        let res = match rx.try_recv() {
            Ok(r) => r,
            Err(std::sync::mpsc::TryRecvError::Empty) => return,
            Err(std::sync::mpsc::TryRecvError::Disconnected) => Err(t("mail.app.decrypt.failed")),
        };
        self.decrypt_job = None;
        match res {
            Ok(m) => {
                let id = m.id.clone();
                let summary = m
                    .crypto
                    .as_ref()
                    .map(|c| c.summary(&m.sender_email))
                    .unwrap_or_default();
                self.decrypted.insert(id.clone(), m);
                if self.selected_id.as_deref() == Some(id.as_str()) {
                    self.selected_message = self.load_full(&id);
                    self.reader_scroll = 0.0;
                }
                self.set_status(tf("mail.app.decrypt.done", &[("summary", &summary)]));
            }
            Err(err) => self.set_status(err),
        }
    }

    /// The account's crypto kind label if it can sign/encrypt.
    fn crypto_label_for(&self, account_id: &str) -> Option<&'static str> {
        self.account_configs
            .iter()
            .find(|a| a.id == account_id)
            .and_then(vexel_mail_core::crypto::account_crypto)
            .map(|(k, _)| k.label())
    }

    /// Replying to an encrypted mail: encrypt the answer too, if the account can.
    fn inherit_encryption(&mut self, msg: &Message) {
        if msg.crypto.as_ref().is_some_and(|c| c.encrypted)
            && self.crypto_label_for(&msg.account_id).is_some()
        {
            self.compose.encrypt = true;
            self.compose.sign = true;
        }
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

    /// Forget the current selection on an explicit view change (folder, filter, account) so
    /// the reload shows the first mail of the new list.
    fn reset_selection(&mut self) {
        self.selected_id = None;
        self.selected_message = None;
        self.selected_idx = 0;
        self.quick_reply_input.clear();
    }

    fn selected_list_position(&self) -> Option<usize> {
        let id = self.selected_id.as_deref()?;
        self.messages.iter().position(|(m, _)| m.id == id)
    }

    fn select_message_by_id(&mut self, id: String) {
        if self.selected_id.as_deref() == Some(id.as_str()) {
            return;
        }
        self.reader_scroll = 0.0;
        // A half-typed quick reply belongs to the previous mail; never send it to this one.
        self.quick_reply_input.clear();
        if self.focus == FocusTarget::QuickReply {
            self.focus = FocusTarget::None;
        }
        self.selected_id = Some(id);
        if let Some(idx) = self.selected_list_position() {
            self.selected_idx = idx;
        }
        self.mark_selected_read();
        let id = self.selected_id.clone().unwrap_or_default();
        self.selected_message = self.load_full(&id);
        self.dirty = true;
    }

    /// Marks the selected mail read locally (in memory + store) and on the server.
    fn mark_selected_read(&mut self) {
        let Some(id) = self.selected_id.clone() else {
            return;
        };
        // Instant in-memory read state update (no full-list SQLite reload!)
        let mut imap_mark_read = None;
        if let Some((hdr, _)) = self.messages.iter_mut().find(|(m, _)| m.id == id) {
            if hdr.unread {
                hdr.unread = false;
                if hdr.folder_role == FolderRole::Inbox {
                    self.counts.unread_inbox = self.counts.unread_inbox.saturating_sub(1);
                    if let Some(n) = self.account_unread.get_mut(&hdr.account_id) {
                        *n = n.saturating_sub(1);
                    }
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
        if let Some(msg) = self.selected_message.as_mut().filter(|m| m.id == id) {
            msg.unread = false;
        }
    }

    fn step_selection(&mut self, delta: isize) {
        if self.messages.is_empty() {
            return;
        }
        let next = match self.selected_list_position() {
            Some(cur) => cur as isize + delta,
            // Selection was filtered out of the list: continue from where it used to be.
            None if delta > 0 => self.selected_idx as isize,
            None => self.selected_idx as isize + delta,
        };
        let next = next.clamp(0, (self.messages.len() - 1) as isize) as usize;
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

    /// Shows more cached mails and fetches older ones from the servers of the folders the
    /// current view lists.
    /// The open view's folders that can fetch older mail from a server.
    fn server_folder_ids_for_selection(&self) -> Vec<String> {
        self.store
            .folders_for_selection(&self.selection)
            .unwrap_or_default()
            .into_iter()
            .filter(|f| {
                self.accounts.iter().any(|a| {
                    a.id == f.account_id
                        && matches!(a.protocol, ProtocolKind::Imap | ProtocolKind::Exchange365)
                })
            })
            .map(|f| f.id)
            .collect()
    }

    /// More mail behind the list: cached beyond the current limit, or on a server that hasn't
    /// said "nothing older" yet.
    fn update_older_available(&mut self) {
        self.older_available = self.messages.len() >= self.list_limit
            || self
                .server_folder_ids_for_selection()
                .iter()
                .any(|id| !self.older_exhausted.contains(id));
    }

    fn load_older_mail(&mut self) {
        self.list_limit += 100;
        let folder_ids = self.server_folder_ids_for_selection();
        self.reload_from_store();
        if folder_ids.is_empty() {
            self.set_status(t("mail.app.status.no_server_folder"));
            return;
        }
        self.syncing = true;
        self.worker.send(WorkerCmd::LoadOlder { folder_ids });
    }

    fn search_on_server(&mut self) {
        let query = self.search_input.text().trim().to_string();
        if query.chars().count() < 2 {
            self.set_status(t("mail.app.status.search_too_short"));
            return;
        }
        self.syncing = true;
        self.worker.send(WorkerCmd::SearchServer { query });
    }

    fn send_quick_reply(&mut self) {
        let body = self.quick_reply_input.text().trim().to_string();
        if body.is_empty() {
            return;
        }
        let Some(msg) = self.selected_message().cloned() else {
            return;
        };
        let subject = vexel_mail_core::model::reply_subject(&msg.subject);
        let draft = OutgoingDraft {
            account_id: msg.account_id.clone(),
            to: msg.reply_addresses(),
            cc: vec![],
            subject,
            body_text: body,
            in_reply_to: Some(msg.id.clone()),
            ..Default::default()
        };
        self.quick_reply_input.clear();
        self.focus = FocusTarget::None;
        self.syncing = true;
        self.set_status(tf(
            "mail.app.compose.sending_reply",
            &[("name", &msg.sender_name)],
        ));
        self.worker.send(WorkerCmd::SendDraft(draft));
    }

    fn send_compose(&mut self) {
        if self.compose.account_id.is_empty() {
            self.set_status(t("mail.app.compose.no_sender_account"));
            return;
        }
        let draft = self.compose_to_draft();
        if draft.to.is_empty() {
            self.set_status(t("mail.app.compose.no_recipient"));
            self.focus = FocusTarget::ComposeTo;
            return;
        }
        let fields = [
            (&draft.to, FocusTarget::ComposeTo),
            (&draft.cc, FocusTarget::ComposeCc),
            (&draft.bcc, FocusTarget::ComposeBcc),
        ];
        for (list, field) in fields {
            if let Some(bad) = list
                .iter()
                .find(|r| !vexel_mail_core::model::is_plausible_recipient(r))
            {
                self.set_status(tf("mail.app.compose.invalid_address", &[("address", bad)]));
                self.focus = field;
                return;
            }
        }
        self.close_compose();
        self.syncing = true;
        self.set_status(t("mail.app.compose.sending"));
        self.worker.send(WorkerCmd::SendDraft(draft));
    }

    fn wizard_error(&mut self, msg: &str, focus: FocusTarget) {
        self.account_modal.error_msg = Some(msg.to_string());
        self.focus = focus;
        self.dirty = true;
    }

    /// "Weiter" on the address step: look the address up.
    fn wizard_next(&mut self) {
        let m = &mut self.account_modal;
        if m.detecting {
            return;
        }
        let email = m.email.text().trim().to_string();
        let domain_ok = email
            .rsplit_once('@')
            .is_some_and(|(local, d)| !local.is_empty() && d.contains('.'));
        if !domain_ok {
            return self.wizard_error(
                &t("mail.app.account.not_an_address"),
                FocusTarget::AccountEmail,
            );
        }
        if m.name.text().trim().is_empty() {
            return self.wizard_error(
                &t("mail.app.account.name_missing"),
                FocusTarget::AccountName,
            );
        }
        m.error_msg = None;
        m.detecting = true;
        let (tx, rx) = std::sync::mpsc::channel();
        let waker = self.waker.clone();
        std::thread::spawn(move || {
            let _ = tx.send(vexel_mail_core::discover::discover(&email));
            if let Some(w) = waker {
                w.wake();
            }
        });
        self.discover_rx = Some(rx);
        self.dirty = true;
    }

    fn poll_discovery(&mut self) {
        let Some(rx) = self.discover_rx.as_ref() else {
            return;
        };
        let d = match rx.try_recv() {
            Ok(d) => d,
            Err(std::sync::mpsc::TryRecvError::Empty) => return,
            Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                self.discover_rx = None;
                self.account_modal.detecting = false;
                self.dirty = true;
                return;
            }
        };
        self.discover_rx = None;
        let m = &mut self.account_modal;
        m.detecting = false;
        if !m.open || m.step != WizardStep::Address {
            return;
        }
        m.tab = match d.kind {
            vexel_mail_core::discover::DiscoveredKind::Microsoft365 => AccountModalTab::Exchange365,
            vexel_mail_core::discover::DiscoveredKind::Imap => AccountModalTab::Imap,
        };
        m.imap_host.set_text(host_port(&d.imap_host, d.imap_port));
        m.smtp_host.set_text(host_port(&d.smtp_host, d.smtp_port));
        m.discovery = Some(d);
        m.step = WizardStep::SignIn;
        self.wizard_reset_advanced();
        self.dirty = true;
    }

    /// Opens the server fields when the servers are only guessed, the app registration when
    /// there is no default; focuses what comes next.
    fn wizard_reset_advanced(&mut self) {
        let m = &mut self.account_modal;
        m.advanced = match m.tab {
            AccountModalTab::Imap => !m.discovery.as_ref().is_some_and(|d| d.confident),
            AccountModalTab::Exchange365 => !m.has_default_client_id,
        };
        self.focus = match m.tab {
            AccountModalTab::Imap => FocusTarget::AccountPassword,
            AccountModalTab::Exchange365 if m.advanced => FocusTarget::AccountM365ClientId,
            AccountModalTab::Exchange365 => FocusTarget::None,
        };
    }

    /// Stops a running Microsoft login or connection test of the wizard.
    fn wizard_abort(&mut self) {
        if self.account_modal.busy || self.account_modal.m365_prompt.is_some() {
            self.worker.send(WorkerCmd::CancelOAuthLogin);
            self.syncing = false;
        }
        self.account_modal.busy = false;
        self.account_modal.m365_prompt = None;
    }

    /// Applies name, sender and colour of the last step and closes the wizard.
    fn finish_wizard(&mut self) {
        let m = &self.account_modal;
        if let Some(cfg) = m.added.as_ref() {
            let out = finished_config(m, cfg);
            match out
                .color
                .as_deref()
                .and_then(|c| account_color_slot(Some(c)))
            {
                Some(slot) => self.account_colors.insert(out.id.clone(), slot),
                None => self.account_colors.remove(&out.id),
            };
            self.set_status(tf("mail.app.account.ready", &[("name", &out.name)]));
            self.worker.send(WorkerCmd::SaveAccountSettings {
                account_id: out.id,
                name: out.name,
                sender_name: out.sender_name,
                color: out.color,
                signature: out.signature,
                reply_to: out.reply_to,
                signature_html_file: out.signature_html_file,
                crypto: out.crypto,
                caldav_url: out.caldav_url,
                carddav_url: out.carddav_url,
            });
        }
        self.account_modal.open = false;
        self.account_modal.added = None;
        self.focus = FocusTarget::None;
        self.dirty = true;
    }

    fn close_wizard(&mut self) {
        if self.account_modal.step == WizardStep::Name {
            return self.finish_wizard();
        }
        self.wizard_abort();
        self.discover_rx = None;
        self.account_modal.detecting = false;
        self.account_modal.open = false;
        self.focus = FocusTarget::None;
        self.dirty = true;
    }

    fn submit_account_modal(&mut self) {
        if self.account_modal.busy {
            return;
        }
        self.account_modal.error_msg = None;
        let email = self.account_modal.email.text().trim().to_string();
        let password = self.account_modal.password.text().to_string();
        if password.is_empty() {
            return self.wizard_error(
                &t("mail.app.account.password_missing"),
                FocusTarget::AccountPassword,
            );
        }
        let (g_imap_h, g_imap_p, g_smtp_h, g_smtp_p) = guess_imap_smtp_hosts(&email);
        let imap_raw = self.account_modal.imap_host.text().trim();
        let (imap_host, imap_port) = if imap_raw.is_empty() {
            (g_imap_h, g_imap_p)
        } else {
            parse_host_port(imap_raw, 993)
        };
        let smtp_raw = self.account_modal.smtp_host.text().trim();
        let (smtp_host, smtp_port) = if smtp_raw.is_empty() {
            (g_smtp_h, g_smtp_p)
        } else {
            parse_host_port(smtp_raw, 587)
        };
        let label = default_label(&email, self.account_modal.discovery.as_ref());
        let mut acc_cfg = AccountConfig::new_imap(
            slugify_account_id(&email),
            label,
            email,
            imap_host,
            imap_port,
            smtp_host,
            smtp_port,
        );
        let me = self.account_modal.name.text().trim();
        acc_cfg.sender_name = (!me.is_empty()).then(|| me.to_string());
        self.account_modal.busy = true;
        self.syncing = true;
        self.set_status(t("mail.app.account.testing_imap"));
        self.worker.send(WorkerCmd::AddImapAccount {
            cfg: acc_cfg,
            password,
        });
    }

    fn start_m365_login(&mut self, device_code: bool) {
        if self.account_modal.busy {
            return;
        }
        self.account_modal.error_msg = None;
        self.account_modal.m365_prompt = None;
        let typed = self.account_modal.m365_client_id.text().trim().to_string();
        let client_id = if typed.is_empty() {
            AppConfig::load_or_default().default_m365_client_id()
        } else {
            Some(typed)
        };
        let Some(client_id) = client_id else {
            self.account_modal.advanced = true;
            return self.wizard_error(
                &t("mail.app.account.client_id_missing"),
                FocusTarget::AccountM365ClientId,
            );
        };
        let tenant_raw = self.account_modal.m365_tenant_id.text().trim();
        let tenant_id = if tenant_raw.is_empty() {
            "common".to_string()
        } else {
            tenant_raw.to_string()
        };

        self.account_modal.busy = true;
        self.syncing = true;
        if device_code {
            self.set_status(t("mail.app.account.requesting_device_code"));
            self.worker.send(WorkerCmd::StartM365DeviceCodeLogin {
                tenant_id,
                client_id,
            });
        } else {
            self.set_status(t("mail.app.account.starting_pkce"));
            self.worker.send(WorkerCmd::StartM365PkceLogin {
                tenant_id,
                client_id,
            });
        }
    }

    /// Fields of the current wizard step in Tab order.
    fn wizard_fields(&self) -> Vec<FocusTarget> {
        let m = &self.account_modal;
        match (m.step, m.tab) {
            (WizardStep::Address, _) => vec![FocusTarget::AccountName, FocusTarget::AccountEmail],
            (WizardStep::SignIn, AccountModalTab::Imap) if m.advanced => vec![
                FocusTarget::AccountPassword,
                FocusTarget::AccountImapHost,
                FocusTarget::AccountSmtpHost,
            ],
            (WizardStep::SignIn, AccountModalTab::Imap) => vec![FocusTarget::AccountPassword],
            (WizardStep::SignIn, AccountModalTab::Exchange365) if m.advanced => vec![
                FocusTarget::AccountM365ClientId,
                FocusTarget::AccountM365TenantId,
            ],
            (WizardStep::SignIn, AccountModalTab::Exchange365) => Vec::new(),
            (WizardStep::Name, _) => vec![FocusTarget::AccountLabel],
        }
    }

    fn wizard_input(&mut self, focus: FocusTarget) -> Option<&mut TextInput> {
        let m = &mut self.account_modal;
        Some(match focus {
            FocusTarget::AccountName => &mut m.name,
            FocusTarget::AccountEmail => &mut m.email,
            FocusTarget::AccountPassword => &mut m.password,
            FocusTarget::AccountImapHost => &mut m.imap_host,
            FocusTarget::AccountSmtpHost => &mut m.smtp_host,
            FocusTarget::AccountM365ClientId => &mut m.m365_client_id,
            FocusTarget::AccountM365TenantId => &mut m.m365_tenant_id,
            FocusTarget::AccountLabel => &mut m.label,
            _ => return None,
        })
    }

    /// Enter: the step's main action.
    fn wizard_primary(&mut self) {
        match (self.account_modal.step, self.account_modal.tab) {
            (WizardStep::Address, _) => self.wizard_next(),
            (WizardStep::SignIn, AccountModalTab::Imap) => self.submit_account_modal(),
            (WizardStep::SignIn, AccountModalTab::Exchange365) => self.start_m365_login(false),
            (WizardStep::Name, _) => self.finish_wizard(),
        }
    }

    fn handle_wizard_key(&mut self, keysym: Keysym, utf8: Option<&str>) {
        let (ctrl, shift, alt) = (
            self.modifiers.ctrl,
            self.modifiers.shift,
            self.modifiers.alt,
        );
        if keysym == Keysym::Escape {
            return self.close_wizard();
        }
        let order = self.wizard_fields();
        if matches!(keysym, Keysym::Tab | Keysym::ISO_Left_Tab) {
            if order.is_empty() {
                return;
            }
            let back = shift || keysym == Keysym::ISO_Left_Tab;
            self.focus = match order.iter().position(|f| *f == self.focus) {
                Some(i) if back => order[(i + order.len() - 1) % order.len()],
                Some(i) => order[(i + 1) % order.len()],
                None => order[0],
            };
            return;
        }
        let focus = self.focus;
        if !order.contains(&focus) {
            if matches!(keysym, Keysym::Return | Keysym::KP_Enter) {
                self.wizard_primary();
            }
            return;
        }
        let key = keysym_to_input_key(keysym, utf8);
        let Some(input) = self.wizard_input(focus) else {
            return;
        };
        match input.handle_key(key, utf8, ctrl, shift, alt) {
            TextInputEvent::Submitted
                if self.account_modal.step == WizardStep::Address
                    && focus == FocusTarget::AccountName =>
            {
                self.focus = FocusTarget::AccountEmail;
            }
            TextInputEvent::Submitted => self.wizard_primary(),
            TextInputEvent::Cancelled => self.close_wizard(),
            _ => {
                if self.account_modal.step == WizardStep::Address {
                    self.account_modal.error_msg = None;
                }
            }
        }
    }

    /// The account a new mail is sent from: the one whose inbox or folder is open, else the
    /// one of the mail being read, else the first that can send (on-prem Exchange can't yet).
    fn default_compose_account(&self) -> Option<Account> {
        let can_send = |a: &&Account| a.protocol != ProtocolKind::ExchangeOnPrem;
        let by_id = |id: &str| self.accounts.iter().find(|a| a.id == id).filter(can_send);
        match &self.selection {
            FolderSelection::AccountInbox(id)
            | FolderSelection::CustomFolder { account_id: id, .. } => by_id(id),
            _ => None,
        }
        .or_else(|| {
            self.selected_message()
                .filter(|_| self.mode == AppMode::Mail)
                .and_then(|m| by_id(&m.account_id))
        })
        .or_else(|| self.accounts.iter().find(can_send))
        .or_else(|| self.accounts.first())
        .cloned()
    }

    fn open_compose_new(&mut self) {
        let acc = self.default_compose_account();
        let sig = acc.as_ref().and_then(|a| self.signature_for(&a.id));
        self.mode = AppMode::Mail;
        self.compose.open_new(acc.as_ref(), sig.as_deref());
        self.focus = FocusTarget::ComposeTo;
        self.compose.mark_pristine();
        self.dirty = true;
    }

    fn open_compose_reply(&mut self) {
        let Some(msg) = self.selected_message().cloned() else {
            return;
        };
        if msg.folder_role == FolderRole::Drafts {
            self.open_compose_edit_draft();
            return;
        }
        let acc = self
            .accounts
            .iter()
            .find(|a| a.id == msg.account_id)
            .or_else(|| self.accounts.first())
            .cloned();
        let sig = acc.as_ref().and_then(|a| self.signature_for(&a.id));
        self.compose.open_reply(&msg, acc.as_ref(), sig.as_deref());
        self.inherit_encryption(&msg);
        self.focus = FocusTarget::ComposeBody;
        self.compose.mark_pristine();
        self.dirty = true;
    }

    fn open_compose_reply_all(&mut self) {
        let Some(msg) = self.selected_message().cloned() else {
            return;
        };
        let acc = self
            .accounts
            .iter()
            .find(|a| a.id == msg.account_id)
            .or_else(|| self.accounts.first())
            .cloned();
        let sig = acc.as_ref().and_then(|a| self.signature_for(&a.id));
        self.compose
            .open_reply_all(&msg, acc.as_ref(), sig.as_deref());
        self.inherit_encryption(&msg);
        self.focus = FocusTarget::ComposeBody;
        self.compose.mark_pristine();
        self.dirty = true;
    }

    fn open_compose_forward(&mut self) {
        let Some(msg) = self.selected_message().cloned() else {
            return;
        };
        let acc = self
            .accounts
            .iter()
            .find(|a| a.id == msg.account_id)
            .or_else(|| self.accounts.first())
            .cloned();
        let sig = acc.as_ref().and_then(|a| self.signature_for(&a.id));
        self.compose
            .open_forward(&msg, acc.as_ref(), sig.as_deref());
        self.inherit_encryption(&msg);
        let missing = msg.attachments.len() - self.compose.attachments.len();
        if missing > 0 {
            self.set_status(tn("mail.app.compose.forward_missing", missing));
        }
        self.focus = FocusTarget::ComposeTo;
        self.compose.mark_pristine();
        self.dirty = true;
    }

    fn open_compose_to_email(&mut self, email: &str) {
        // A contact from an account's address book is written to from that account.
        let acc = self
            .contacts
            .iter()
            .filter(|c| c.email.eq_ignore_ascii_case(email))
            .find_map(|c| {
                self.accounts
                    .iter()
                    .find(|a| a.id == c.account_id && a.protocol != ProtocolKind::ExchangeOnPrem)
            })
            .cloned()
            .or_else(|| self.default_compose_account());
        let sig = acc.as_ref().and_then(|a| self.signature_for(&a.id));
        self.mode = AppMode::Mail;
        self.compose.open_new(acc.as_ref(), sig.as_deref());
        self.compose.to.set_text(email);
        self.focus = FocusTarget::ComposeSubject;
        self.compose.mark_pristine();
        self.dirty = true;
    }

    /// Shows an account on Einstellungen › Konten; saves the one shown first. Stays on it if
    /// that fails (the error is shown in the footer).
    fn select_settings_account(&mut self, acc_id: &str) {
        if self.settings.form.account_id.as_deref() == Some(acc_id) {
            return;
        }
        if !self.save_manage_account() {
            return;
        }
        if let Some(cfg) = self.account_configs.iter().find(|a| a.id == acc_id) {
            self.settings.form.load(cfg);
        } else if let Some(acc) = self.accounts.iter().find(|a| a.id == acc_id) {
            // Not in config.toml (demo accounts): start from the stored account.
            let mut cfg = vexel_mail_core::AccountConfig::new_imap(
                acc.id.clone(),
                acc.name.clone(),
                acc.email.clone(),
                "",
                993,
                "",
                465,
            );
            cfg.protocol = acc.protocol;
            self.settings.form.load(&cfg);
            self.settings.form.read_only = true;
        }
        if self.focus.is_account_form() {
            self.focus = FocusTarget::None;
        }
        self.settings.scroll = 0.0;
        self.dirty = true;
    }

    /// On Einstellungen › Konten, shows the first account if none (or a removed one) is shown.
    fn ensure_settings_account(&mut self) {
        if !self.settings.open || self.settings.page != SettingsPage::Accounts {
            return;
        }
        let shown = self.settings.form.account_id.as_deref();
        if shown.is_some_and(|id| self.accounts.iter().any(|a| a.id == id)) {
            return;
        }
        self.settings.form.clear();
        if let Some(id) = self.accounts.first().map(|a| a.id.clone()) {
            self.select_settings_account(&id);
        }
    }

    fn account_form_error(&mut self, msg: impl Into<String>, focus: FocusTarget) -> bool {
        self.settings.form.error = Some(msg.into());
        self.focus = focus;
        self.dirty = true;
        false
    }

    /// Saves Einstellungen › Konten if changed; `false` if a value is invalid.
    fn save_manage_account(&mut self) -> bool {
        let form = &self.settings.form;
        let Some(acc_id) = form.account_id.clone() else {
            return true;
        };
        if !form.is_dirty() {
            return true;
        }
        let opt = |t: &TextInput| {
            let v = t.text().trim().to_string();
            (!v.is_empty()).then_some(v)
        };
        let Some(name) = opt(&form.name) else {
            return self.account_form_error(
                t("mail.app.account.label_missing"),
                FocusTarget::AccountManageName,
            );
        };
        // Same as the account name: not stored, so it keeps following the name.
        let sender_name = opt(&form.sender).filter(|n| *n != name);
        let reply_to = opt(&form.reply_to);
        if reply_to.as_deref().is_some_and(|r| !r.contains('@')) {
            return self.account_form_error(
                t("mail.app.account.reply_to_invalid"),
                FocusTarget::AccountManageReplyTo,
            );
        }
        let sig = form.signature.text();
        let sig = sig.trim_end();
        let signature = (!sig.trim().is_empty()).then(|| sig.to_string());
        let signature_html_file = opt(&form.sig_html);
        if let Some(path) = signature_html_file.as_deref() {
            if let Err(err) = vexel_mail_core::outgoing_html::load_html_signature(path) {
                return self.account_form_error(err.to_string(), FocusTarget::None);
            }
        }
        let crypto = form.crypto_value();
        let caldav_url = opt(&form.caldav);
        let carddav_url = opt(&form.carddav);
        for (url, ft) in [
            (&caldav_url, FocusTarget::AccountManageCalDav),
            (&carddav_url, FocusTarget::AccountManageCardDav),
        ] {
            if url.as_deref().is_some_and(|u| !u.starts_with("https://")) {
                return self.account_form_error(t("mail.app.account.dav_https"), ft);
            }
        }
        let color = form.color;
        let dav_changed = self
            .account_configs
            .iter()
            .find(|a| a.id == acc_id)
            .is_some_and(|a| a.caldav_url != caldav_url || a.carddav_url != carddav_url);
        match color {
            Some(slot) => self.account_colors.insert(acc_id.clone(), slot),
            None => self.account_colors.remove(&acc_id),
        };
        self.worker.send(WorkerCmd::SaveAccountSettings {
            account_id: acc_id,
            name,
            sender_name,
            color: color.map(|i| ACCOUNT_COLOR_KEYS[i].to_string()),
            signature,
            reply_to,
            signature_html_file,
            crypto,
            caldav_url,
            carddav_url,
        });
        if dav_changed {
            // Pick the new calendar/address book up right away.
            self.worker.send(WorkerCmd::SyncCalendarAndContacts);
        }
        self.settings.form.error = None;
        self.settings.form.mark_saved();
        self.dirty = true;
        true
    }

    /// Closes the settings window, saving the account shown; stays open if that fails.
    fn close_settings(&mut self) {
        if !self.save_manage_account() {
            return;
        }
        self.settings.open = false;
        self.settings.form.confirm_remove = false;
        if self.focus.is_account_form() {
            self.focus = FocusTarget::None;
        }
        self.dirty = true;
    }

    fn pick_signature_file(&mut self) {
        if self.sig_picker.is_some() {
            return;
        }
        let (tx, rx) = std::sync::mpsc::channel();
        let waker = self.waker.clone();
        std::thread::spawn(move || {
            let title = t("mail.app.picker.signature_title");
            let _ = tx.send(run_native_file_picker(&title, false));
            if let Some(w) = waker {
                w.wake();
            }
        });
        self.sig_picker = Some(rx);
    }

    fn poll_sig_picker(&mut self) {
        let Some(rx) = self.sig_picker.as_ref() else {
            return;
        };
        let result = match rx.try_recv() {
            Ok(result) => result,
            Err(std::sync::mpsc::TryRecvError::Empty) => return,
            Err(std::sync::mpsc::TryRecvError::Disconnected) => PickerResult::Unavailable,
        };
        self.sig_picker = None;
        match result {
            PickerResult::Picked(paths) => {
                if let Some(path) = paths.into_iter().next() {
                    match vexel_mail_core::outgoing_html::load_html_signature(&path) {
                        Ok(_) => {
                            self.settings.form.sig_html.set_text(&path);
                            self.settings.form.error = None;
                        }
                        Err(err) => self.settings.form.error = Some(err.to_string()),
                    }
                }
            }
            PickerResult::Cancelled => {}
            PickerResult::Unavailable => {
                self.settings.form.error = Some(t("mail.app.picker.none_found"))
            }
        }
        self.dirty = true;
    }

    /// Keys while the settings window is open.
    fn handle_settings_key(&mut self, keysym: Keysym, utf8: Option<&str>) {
        let ctrl = self.modifiers.ctrl;
        let shift = self.modifiers.shift;
        let alt = self.modifiers.alt;
        let form_page =
            self.settings.page == SettingsPage::Accounts && self.settings.form.account_id.is_some();
        if form_page && self.settings.form.confirm_remove {
            match keysym {
                Keysym::Escape => self.settings.form.confirm_remove = false,
                Keysym::Return | Keysym::KP_Enter => self.handle_hit(UiHit::SettingsRemoveConfirm),
                _ => {}
            }
            return;
        }
        if keysym == Keysym::Escape {
            self.close_settings();
            return;
        }
        if form_page && ctrl && matches!(keysym, Keysym::s | Keysym::S) {
            if self.save_manage_account() {
                self.set_status(t("mail.app.status.account_settings_saved"));
            }
            return;
        }
        let order = self.settings.form.field_order();
        if form_page && matches!(keysym, Keysym::Tab | Keysym::ISO_Left_Tab) {
            let back = shift || keysym == Keysym::ISO_Left_Tab;
            self.focus = match order.iter().position(|f| *f == self.focus) {
                Some(i) if back => order[(i + order.len() - 1) % order.len()],
                Some(i) => order[(i + 1) % order.len()],
                None if back => order[order.len() - 1],
                None => order[0],
            };
            if self.focus == FocusTarget::AccountManageSignature {
                self.settings.form.signature.caret_to_end();
            }
            return;
        }
        if form_page && self.focus == FocusTarget::AccountManageSignature {
            let area = &mut self.settings.form.signature;
            let key = match keysym {
                Keysym::Left => Some(AreaKey::Left),
                Keysym::Right => Some(AreaKey::Right),
                Keysym::Up => Some(AreaKey::Up),
                Keysym::Down => Some(AreaKey::Down),
                Keysym::Home => Some(AreaKey::Home),
                Keysym::End => Some(AreaKey::End),
                Keysym::BackSpace => Some(AreaKey::Backspace),
                Keysym::Delete => Some(AreaKey::Delete),
                Keysym::Return | Keysym::KP_Enter => Some(AreaKey::Enter),
                _ => None,
            };
            if let Some(key) = key {
                area.key(key);
            } else if ctrl && matches!(keysym, Keysym::v | Keysym::V) {
                if let Some(clip) = vexel_ui::read_clipboard_text() {
                    area.insert_str(&clip);
                }
            } else if !ctrl && !alt {
                if let Some(t) = utf8.filter(|t| !t.chars().any(char::is_control)) {
                    area.insert_str(t);
                }
            }
            return;
        }
        if form_page && order.contains(&self.focus) {
            let focus = self.focus;
            let key = keysym_to_input_key(keysym, utf8);
            let Some(input) = self.settings.form.input_mut(focus) else {
                return;
            };
            if input.handle_key(key, utf8, ctrl, shift, alt) == TextInputEvent::Submitted {
                match order.iter().position(|f| *f == focus) {
                    Some(i) if i + 1 < order.len() => self.focus = order[i + 1],
                    _ => {
                        if self.save_manage_account() {
                            self.set_status(t("mail.app.status.account_settings_saved"));
                        }
                    }
                }
            }
            return;
        }
        match keysym {
            Keysym::Down | Keysym::Next => self.settings.scroll_by(60.0),
            Keysym::Up | Keysym::Prior => self.settings.scroll_by(-60.0),
            _ => {}
        }
    }

    fn pick_or_toggle_attachment(&mut self) {
        if self.compose.attach_path_open {
            self.compose.attach_path_open = false;
            self.focus = FocusTarget::ComposeBody;
            self.dirty = true;
            return;
        }
        if self.attach_picker.is_some() {
            self.set_status(t("mail.app.picker.already_open"));
            return;
        }
        // The native picker (zenity/kdialog) runs on its own thread: `.output()` on the UI thread
        // froze the window (no redraws, compositor "not responding") while the dialog was open.
        let (tx, rx) = std::sync::mpsc::channel();
        let waker = self.waker.clone();
        std::thread::spawn(move || {
            let title = t("mail.app.picker.attachment_title");
            let _ = tx.send(run_native_file_picker(&title, true));
            if let Some(w) = waker {
                w.wake();
            }
        });
        self.attach_picker = Some(rx);
        self.set_status(t("mail.app.picker.opened"));
    }

    /// "Speichern unter" for one attachment of the open mail (`Some(index)`) or all of them.
    fn save_attachments(&mut self, which: Option<usize>) {
        if self.save_job.is_some() {
            self.set_status(t("mail.app.save.dialog_open"));
            return;
        }
        let Some(msg) = self.selected_message() else {
            return;
        };
        let items: Vec<save::SaveItem> = msg
            .attachments
            .iter()
            .enumerate()
            .filter(|(i, _)| which.is_none_or(|w| w == *i))
            .filter_map(|(_, a)| {
                let path = PathBuf::from(a.local_path.as_ref()?);
                path.is_file().then(|| save::SaveItem {
                    source: path,
                    filename: a.filename.clone(),
                })
            })
            .collect();
        if items.is_empty() {
            self.set_status(t("mail.app.save.not_local"));
            return;
        }
        let (tx, rx) = std::sync::mpsc::channel();
        let waker = self.waker.clone();
        std::thread::spawn(move || {
            let _ = tx.send(save::run_save_job(items));
            if let Some(w) = waker {
                w.wake();
            }
        });
        self.save_job = Some(rx);
        self.set_status(t("mail.app.save.dialog_opened"));
    }

    /// Desktop notification when a calendar event's reminder is due. Each occurrence is
    /// reminded once (remembered in the cache, also across restarts); one that started more than
    /// 5 minutes ago while the app was closed is skipped.
    /// Retries the outbox every minute while mails wait in it (the worker skips the ones whose
    /// back-off hasn't passed yet).
    /// Looks up the open mail's conversation when the mail or the cache changed.
    fn ensure_conversation(&mut self) {
        let key = self
            .selected_message
            .as_ref()
            .map(|m| (m.id.clone(), self.store_revision));
        if key == self.conversation_for {
            return;
        }
        self.conversation = match &key {
            Some((id, _)) => self.store.conversation_of(id, 30).unwrap_or_default(),
            None => Vec::new(),
        };
        self.conversation_for = key;
        self.dirty = true;
    }

    fn tick_outbox(&mut self) {
        if self.outbox.is_empty() || Instant::now() < self.next_outbox_flush {
            return;
        }
        self.next_outbox_flush = Instant::now() + OUTBOX_RETRY_INTERVAL;
        self.worker.send(WorkerCmd::FlushOutbox {
            force: false,
            report: false,
        });
    }

    fn check_reminders(&mut self) {
        let now = Instant::now();
        if now < self.next_reminder_check {
            return;
        }
        self.next_reminder_check = now + REMINDER_CHECK_INTERVAL;
        let utc_now = Utc::now();
        let Ok(events) = self.store.list_events("") else {
            return;
        };
        for ev in events {
            let Some(at) = ev.reminder_at(self.reminder_default) else {
                continue;
            };
            if utc_now < at || utc_now > ev.start_at + chrono::Duration::minutes(5) {
                continue;
            }
            if self
                .store
                .reminder_fired(&ev.id, ev.start_at)
                .unwrap_or(true)
            {
                continue;
            }
            let _ = self.store.mark_reminder_fired(&ev.id, ev.start_at);
            let (summary, body) = reminder_text(&ev, utc_now);
            send_desktop_notification(&t("mail.common.app_name"), &summary, &body);
            self.set_status(format!("🔔 {summary}"));
        }
    }

    /// "Drucken / PDF" for the open mail: print view → PDF in Downloads (or the browser).
    fn print_selected(&mut self) {
        if self.print_job.is_some() {
            self.set_status(t("mail.app.print.running"));
            return;
        }
        let Some(msg) = self.selected_message().cloned() else {
            return;
        };
        let attachments = msg
            .attachments
            .iter()
            .map(|a| a.filename.clone())
            .collect::<Vec<_>>()
            .join(", ");
        let html = vexel_mail_core::rich_html::print_view_html(
            &msg.subject,
            &[
                (t("mail.app.print.from").as_str(), msg.sender_display()),
                (t("mail.app.print.to").as_str(), msg.recipients.join(", ")),
                (t("mail.app.print.date").as_str(), msg.formatted_datetime()),
                (t("mail.app.print.attachments").as_str(), attachments),
            ],
            msg.body_html.as_deref(),
            &msg.body_text,
        );
        let path = match write_private_preview(&html) {
            Ok(p) => p,
            Err(err) => {
                self.set_status(tf(
                    "mail.app.print.view_failed",
                    &[("err", &err.to_string())],
                ));
                return;
            }
        };
        let (tx, rx) = std::sync::mpsc::channel();
        let waker = self.waker.clone();
        let subject = msg.subject.clone();
        std::thread::spawn(move || {
            let _ = tx.send(print::run_print_job(path, subject));
            if let Some(w) = waker {
                w.wake();
            }
        });
        self.print_job = Some(rx);
        self.set_status(t("mail.app.print.creating"));
    }

    fn tick_spell(&mut self) {
        if !self.compose.open || !self.spell_enabled {
            return;
        }
        let lang = self.spell_lang.clone();
        let waker = self.waker.clone();
        let sp = self
            .spell
            .get_or_insert_with(|| spell::SpellChecker::start(&lang, waker));
        if sp.poll() {
            self.dirty = true;
        }
        sp.request(&self.compose.body.lines);
        if let Some(err) = sp.failed.clone() {
            if !self.spell_error_shown {
                self.spell_error_shown = true;
                self.set_status(err);
            }
        }
    }

    /// (row, byte range) of the word at the compose caret.
    fn spell_word_at_caret(&self) -> Option<(usize, usize, usize)> {
        let (row, col) = (self.compose.body.row, self.compose.body.col);
        let line = self.compose.body.lines.get(row)?;
        spell::spell_tokens(line)
            .into_iter()
            .find(|&(a, b)| a <= col && col <= b)
            .map(|(a, b)| (row, a, b))
    }

    fn spell_label(&self) -> String {
        match &self.spell {
            _ if !self.spell_enabled => t("mail.app.spell.label_off"),
            Some(sp) if sp.failed.is_some() => "ABC –".into(),
            _ => format!("ABC {}", self.spell_lang.split('_').next().unwrap_or("")),
        }
    }

    fn poll_print_job(&mut self) {
        let Some(rx) = self.print_job.as_ref() else {
            return;
        };
        let msg = match rx.try_recv() {
            Ok(msg) => msg,
            Err(std::sync::mpsc::TryRecvError::Empty) => return,
            Err(std::sync::mpsc::TryRecvError::Disconnected) => t("mail.app.print.failed"),
        };
        self.print_job = None;
        self.set_status(msg);
    }

    fn poll_save_job(&mut self) {
        let Some(rx) = self.save_job.as_ref() else {
            return;
        };
        let msg = match rx.try_recv() {
            Ok(msg) => msg,
            Err(std::sync::mpsc::TryRecvError::Empty) => return,
            Err(std::sync::mpsc::TryRecvError::Disconnected) => t("mail.app.save.failed"),
        };
        self.save_job = None;
        self.set_status(msg);
    }

    fn poll_attachment_picker(&mut self) {
        let Some(rx) = self.attach_picker.as_ref() else {
            return;
        };
        let result = match rx.try_recv() {
            Ok(result) => result,
            Err(std::sync::mpsc::TryRecvError::Empty) => return,
            Err(std::sync::mpsc::TryRecvError::Disconnected) => PickerResult::Unavailable,
        };
        self.attach_picker = None;
        if !self.compose.open {
            return;
        }
        let inline = std::mem::take(&mut self.attach_picker_inline);
        match result {
            PickerResult::Picked(paths) if inline => {
                let mut inserted = 0;
                for path in paths {
                    let p = std::path::Path::new(&path);
                    let is_image = p
                        .extension()
                        .and_then(|e| e.to_str())
                        .map(|e| e.to_ascii_lowercase())
                        .is_some_and(|e| {
                            matches!(
                                e.as_str(),
                                "png" | "jpg" | "jpeg" | "gif" | "webp" | "svg" | "bmp"
                            )
                        });
                    if is_image {
                        let name = p
                            .file_stem()
                            .and_then(|n| n.to_str())
                            .map(String::from)
                            .unwrap_or_else(|| t("mail.app.compose.image_alt"))
                            .replace([']', '['], "");
                        // Markdown can't hold `)` or line breaks in the target.
                        if path.contains(')') || path.contains('\n') {
                            self.compose.attachments.push(path);
                        } else {
                            self.compose
                                .body
                                .insert_str(&format!("![{name}]({path})\n"));
                            inserted += 1;
                        }
                    } else if !self.compose.attachments.contains(&path) {
                        self.compose.attachments.push(path);
                    }
                }
                self.focus = FocusTarget::ComposeBody;
                self.set_status(if inserted > 0 {
                    tn("mail.app.compose.images_inserted", inserted)
                } else {
                    t("mail.app.compose.no_image")
                });
            }
            PickerResult::Picked(paths) => {
                let mut added = 0;
                for path in paths {
                    if !self.compose.attachments.contains(&path) {
                        self.compose.attachments.push(path);
                        added += 1;
                    }
                }
                if added > 0 {
                    self.set_status(tn("mail.app.compose.attachments_added", added));
                } else {
                    self.set_status(t("mail.app.compose.already_attached"));
                }
            }
            PickerResult::Cancelled => self.set_status(t("mail.app.compose.no_file_selected")),
            PickerResult::Unavailable => {
                // No native dialog installed: fall back to the inline path bar.
                self.compose.attach_path_open = true;
                self.focus = FocusTarget::ComposeAttachPath;
                self.set_status(t("mail.app.compose.enter_path"));
            }
        }
        self.dirty = true;
    }

    fn confirm_attachment_path(&mut self) {
        let raw = self.compose.attach_path_input.text().trim().to_string();
        if raw.is_empty() {
            self.compose.attach_path_open = false;
            self.focus = FocusTarget::ComposeBody;
            self.dirty = true;
            return;
        }
        let expanded = if let Some(rest) = raw.strip_prefix("~/") {
            std::env::var("HOME")
                .map(|h| format!("{h}/{rest}"))
                .unwrap_or(raw)
        } else {
            raw
        };
        if !std::path::Path::new(&expanded).is_file() {
            self.set_status(tf(
                "mail.app.compose.file_not_found",
                &[("path", &expanded)],
            ));
            return;
        }
        if !self.compose.attachments.contains(&expanded) {
            self.compose.attachments.push(expanded.clone());
        }
        self.compose.attach_path_input.clear();
        self.compose.attach_path_open = false;
        self.focus = FocusTarget::ComposeBody;
        self.set_status(tf(
            "mail.app.compose.attachment_added",
            &[("path", &expanded)],
        ));
    }

    fn submit_new_event(&mut self) {
        self.event_modal.error_msg = None;
        let title = self.event_modal.title.text().trim().to_string();
        if title.is_empty() {
            self.event_modal.error_msg = Some(t("mail.app.event.title_missing"));
            self.focus = FocusTarget::EventTitle;
            self.dirty = true;
            return;
        }
        let Some(date) = parse_local_date(self.event_modal.date.text()) else {
            self.event_modal.error_msg = Some(t("mail.app.event.date_format"));
            self.focus = FocusTarget::EventDate;
            self.dirty = true;
            return;
        };
        let Ok(st) = NaiveTime::parse_from_str(self.event_modal.start_time.text().trim(), "%H:%M")
        else {
            self.event_modal.error_msg = Some(t("mail.app.event.start_format"));
            self.focus = FocusTarget::EventStart;
            self.dirty = true;
            return;
        };
        let Ok(et) = NaiveTime::parse_from_str(self.event_modal.end_time.text().trim(), "%H:%M")
        else {
            self.event_modal.error_msg = Some(t("mail.app.event.end_format"));
            self.focus = FocusTarget::EventEnd;
            self.dirty = true;
            return;
        };
        if et <= st {
            self.event_modal.error_msg = Some(t("mail.app.event.end_before_start"));
            self.focus = FocusTarget::EventEnd;
            self.dirty = true;
            return;
        }
        let start_at = local_to_utc(NaiveDateTime::new(date, st));
        let end_at = local_to_utc(NaiveDateTime::new(date, et));

        let attendees: Vec<String> = self
            .event_modal
            .attendees
            .text()
            .split([',', ';'])
            .map(str::trim)
            .filter(|s| s.contains('@'))
            .map(String::from)
            .collect();

        let draft = NewEventDraft {
            account_id: self.event_modal.account_id.clone(),
            title,
            start_at,
            end_at,
            location: self.event_modal.location.text().trim().to_string(),
            attendees,
            body: self.event_modal.notes.text().trim().to_string(),
        };
        self.event_modal.open = false;
        self.focus = FocusTarget::None;
        self.syncing = true;
        self.set_status(t("mail.app.event.saving"));
        self.worker.send(WorkerCmd::CreateEvent(draft));
    }

    fn submit_new_contact(&mut self) {
        self.contact_modal.error_msg = None;
        let name = self.contact_modal.display_name.text().trim().to_string();
        let email = self.contact_modal.email.text().trim().to_string();
        if name.is_empty() && email.is_empty() {
            self.contact_modal.error_msg = Some(t("mail.app.event.contact_missing"));
            self.focus = FocusTarget::ContactName;
            self.dirty = true;
            return;
        }
        let account_id = self
            .accounts
            .first()
            .map(|a| a.id.clone())
            .unwrap_or_else(|| "local".into());
        let display_name = if name.is_empty() { email.clone() } else { name };
        let ct = Contact {
            id: format!("local-ct-{}", uuid::Uuid::new_v4()),
            account_id,
            remote_id: String::new(),
            display_name,
            email,
            phone: self.contact_modal.phone.text().trim().to_string(),
            company: self.contact_modal.company.text().trim().to_string(),
            job_title: self.contact_modal.job_title.text().trim().to_string(),
            notes: self.contact_modal.notes.text().trim().to_string(),
            source: ContactSource::Local,
        };
        self.contact_modal.open = false;
        self.focus = FocusTarget::None;
        self.worker.send(WorkerCmd::SaveContact(ct));
    }

    /// The mails an action applies to: the multi-selection (in list order), else the open one.
    fn action_targets(&self) -> Vec<Message> {
        if !self.multi_selected.is_empty() {
            return self
                .messages
                .iter()
                .filter(|(m, _)| self.multi_selected.contains(&m.id))
                .map(|(m, _)| m.clone())
                .collect();
        }
        self.selected_message().cloned().into_iter().collect()
    }

    fn move_messages_to_folder(&mut self, message_ids: &[String], target_folder_id: &str) {
        let Some(dest) = self
            .folders
            .iter()
            .find(|f| f.id == target_folder_id)
            .cloned()
        else {
            return;
        };
        // Move exactly the mails the dialog was opened for, even if a background sync changed
        // the selection meanwhile.
        let moves: Vec<(String, String)> = message_ids
            .iter()
            .filter_map(|id| self.store.get_message(id).ok().flatten())
            .filter(|m| m.folder_id != dest.id && m.account_id == dest.account_id)
            .map(|m| (m.id, dest.id.clone()))
            .collect();
        if moves.is_empty() {
            return;
        }
        let label = tnf(
            "mail.app.move.moved_to",
            moves.len(),
            &[("folder", &dest.display_name())],
        );
        self.stage_moves(moves, label);
    }

    fn move_selected_to_role(&mut self, target_role: FolderRole) {
        let targets = self.action_targets();
        if targets.is_empty() {
            return;
        }
        let role_label = target_role.label();
        let what = role_label
            .clone()
            .unwrap_or_else(|| t("mail.app.move.target_folder"));
        let mut dests: HashMap<String, Option<Folder>> = HashMap::new();
        let mut moves = Vec::new();
        let mut already = 0usize;
        let mut no_dest = 0usize;
        for msg in &targets {
            let dest = dests
                .entry(msg.account_id.clone())
                .or_insert_with(|| {
                    self.store
                        .folder_by_role(&msg.account_id, target_role)
                        .ok()
                        .flatten()
                })
                .clone();
            match dest {
                Some(d) if d.id == msg.folder_id => already += 1,
                Some(d) => moves.push((msg.id.clone(), d.id)),
                None => no_dest += 1,
            }
        }
        if moves.is_empty() {
            self.set_status(if no_dest > 0 {
                match &role_label {
                    Some(folder) => tf("mail.app.move.no_folder", &[("folder", folder)]),
                    None => t("mail.app.move.no_target_folder"),
                }
            } else if already == 1 {
                tf("mail.app.move.already_in", &[("folder", &what)])
            } else {
                tf("mail.app.move.all_already_in", &[("folder", &what)])
            });
            return;
        }
        let n = moves.len();
        let label = match target_role {
            FolderRole::Archive => tn("mail.app.move.archived", n),
            FolderRole::Trash => tn("mail.app.move.trashed", n),
            FolderRole::Spam => tn("mail.app.move.spam", n),
            FolderRole::Inbox => tn("mail.app.move.not_spam", n),
            _ => tnf("mail.app.move.moved", n, &[("folder", &what)]),
        };
        self.stage_moves(moves, label);
    }

    /// Hides the mails right away but moves them only when the undo window has passed (or the
    /// next move/exit commits it): until then, "Rückgängig" just shows them again.
    fn stage_moves(&mut self, moves: Vec<(String, String)>, label: String) {
        self.commit_undo();
        self.multi_selected.clear();
        self.multi_anchor = None;
        self.multi_cursor = None;
        self.undo = Some(UndoBatch {
            moves,
            label,
            deadline: Instant::now() + UNDO_WINDOW,
        });
        self.reload_from_store();
        self.dirty = true;
    }

    /// Carries out the staged moves: local cache now, server via the worker.
    fn commit_undo(&mut self) -> bool {
        let Some(batch) = self.undo.take() else {
            return false;
        };
        let mut remote_moves = Vec::new();
        for (id, to_folder_id) in batch.moves {
            // Gone meanwhile (deleted by a sync) or moved elsewhere: nothing to do.
            let Some(msg) = self.store.get_message(&id).ok().flatten() else {
                continue;
            };
            let Some(tf) = self.store.folder_by_id(&to_folder_id).ok().flatten() else {
                continue;
            };
            if msg.folder_id == tf.id || self.store.move_message_to_folder(&id, &tf.id).is_err() {
                continue;
            }
            if matches!(
                msg.account_protocol,
                ProtocolKind::Imap | ProtocolKind::Exchange365
            ) {
                let _ = self.store.mark_remote_pending(&id);
                remote_moves.push(PendingMove {
                    account_id: msg.account_id,
                    message_id: msg.id,
                    from_remote: self.folder_remote_name(&msg.folder_id),
                    from_folder_id: msg.folder_id,
                    to_folder_id: tf.id,
                    to_remote: tf.remote_name,
                    remote_uid: msg.remote_uid,
                });
            }
        }
        let any_remote = !remote_moves.is_empty();
        if any_remote {
            self.worker.send(WorkerCmd::MoveMessages(remote_moves));
        }
        self.reload_from_store();
        any_remote
    }

    fn undo_last(&mut self) {
        let Some(batch) = self.undo.take() else {
            self.set_status(t("mail.app.status.undo_nothing"));
            return;
        };
        self.reload_from_store();
        let ids: Vec<String> = batch.moves.into_iter().map(|(id, _)| id).collect();
        if let Some(first) = ids.first().cloned() {
            self.selected_id = None;
            self.select_message_by_id(first);
            if ids.len() > 1 {
                self.multi_selected = ids.into_iter().collect();
            }
            if let Some(idx) = self.selected_list_position() {
                self.ensure_list_index_visible(idx);
            }
        }
        self.set_status(t("mail.app.status.undo_done"));
    }

    fn tick_undo(&mut self) {
        if self
            .undo
            .as_ref()
            .is_some_and(|u| Instant::now() >= u.deadline)
        {
            self.commit_undo();
            self.dirty = true;
        }
    }

    fn clear_multi_selection(&mut self) {
        self.multi_selected.clear();
        self.multi_anchor = None;
        self.multi_cursor = None;
        self.dirty = true;
    }

    fn list_index_of(&self, id: &str) -> Option<usize> {
        self.messages.iter().position(|(m, _)| m.id == id)
    }

    /// Ctrl-click: add/remove one mail.
    fn toggle_multi(&mut self, id: String) {
        if self.multi_selected.is_empty() {
            if let Some(cur) = self.selected_id.clone() {
                if cur != id && self.list_index_of(&cur).is_some() {
                    self.multi_selected.insert(cur);
                }
            }
        }
        if !self.multi_selected.remove(&id) {
            self.multi_selected.insert(id.clone());
        }
        self.multi_anchor = self.list_index_of(&id);
        self.multi_cursor = self.multi_anchor;
        if self.multi_selected.len() == 1 {
            // A single remaining mail is just the normal selection again.
            let only = self.multi_selected.drain().next().unwrap_or(id);
            self.clear_multi_selection();
            self.select_message_by_id(only);
        }
        self.dirty = true;
    }

    /// Shift-click / Shift+↑↓: select the range from the anchor to `idx`.
    fn select_range_to(&mut self, idx: usize) {
        if self.messages.is_empty() {
            return;
        }
        let idx = idx.min(self.messages.len() - 1);
        let anchor = self
            .multi_anchor
            .or_else(|| self.selected_list_position())
            .unwrap_or(idx);
        self.multi_anchor = Some(anchor);
        self.multi_cursor = Some(idx);
        let (lo, hi) = if anchor <= idx {
            (anchor, idx)
        } else {
            (idx, anchor)
        };
        self.multi_selected = self.messages[lo..=hi]
            .iter()
            .map(|(m, _)| m.id.clone())
            .collect();
        if self.multi_selected.len() == 1 {
            let id = self.messages[idx].0.id.clone();
            self.multi_selected.clear();
            self.select_message_by_id(id);
        }
        self.ensure_list_index_visible(idx);
        self.dirty = true;
    }

    fn extend_selection(&mut self, delta: isize) {
        if self.messages.is_empty() {
            return;
        }
        let cur = self
            .multi_cursor
            .or_else(|| self.selected_list_position())
            .unwrap_or(0);
        let next = (cur as isize + delta).clamp(0, self.messages.len() as isize - 1) as usize;
        self.select_range_to(next);
    }

    fn select_all_listed(&mut self) {
        if self.messages.len() < 2 {
            return;
        }
        self.multi_selected = self.messages.iter().map(|(m, _)| m.id.clone()).collect();
        self.multi_anchor = Some(0);
        self.multi_cursor = Some(self.messages.len() - 1);
        self.set_status(tn("mail.app.status.selected", self.multi_selected.len()));
    }

    fn set_unread_for(&mut self, msg: &Message, unread: bool) {
        if msg.unread == unread || self.store.set_unread(&msg.id, unread).is_err() {
            return;
        }
        if let Some((hdr, _)) = self.messages.iter_mut().find(|(m, _)| m.id == msg.id) {
            hdr.unread = unread;
        }
        if let Some(sel) = self.selected_message.as_mut().filter(|m| m.id == msg.id) {
            sel.unread = unread;
        }
        if msg.folder_role == FolderRole::Inbox {
            let per_account = self
                .account_unread
                .entry(msg.account_id.clone())
                .or_insert(0);
            if unread {
                self.counts.unread_inbox += 1;
                *per_account += 1;
            } else {
                self.counts.unread_inbox = self.counts.unread_inbox.saturating_sub(1);
                *per_account = per_account.saturating_sub(1);
            }
        }
        if matches!(
            msg.account_protocol,
            ProtocolKind::Imap | ProtocolKind::Exchange365
        ) {
            self.worker.send(WorkerCmd::SetRead {
                account_id: msg.account_id.clone(),
                folder_remote: self.folder_remote_name(&msg.folder_id),
                remote_uid: msg.remote_uid.clone(),
                read: !unread,
            });
        }
    }

    fn set_flagged_for(&mut self, msg: &Message, flagged: bool) {
        if msg.flagged == flagged || self.store.set_flagged(&msg.id, flagged).is_err() {
            return;
        }
        if let Some((hdr, _)) = self.messages.iter_mut().find(|(m, _)| m.id == msg.id) {
            hdr.flagged = flagged;
        }
        if let Some(sel) = self.selected_message.as_mut().filter(|m| m.id == msg.id) {
            sel.flagged = flagged;
        }
        if flagged {
            self.counts.flagged_total += 1;
        } else {
            self.counts.flagged_total = self.counts.flagged_total.saturating_sub(1);
        }
        if matches!(
            msg.account_protocol,
            ProtocolKind::Imap | ProtocolKind::Exchange365
        ) {
            self.worker.send(WorkerCmd::SetFlagged {
                account_id: msg.account_id.clone(),
                folder_remote: self.folder_remote_name(&msg.folder_id),
                remote_uid: msg.remote_uid.clone(),
                flagged,
            });
        }
    }

    fn handle_hit(&mut self, hit: UiHit) {
        if self.armed_delete.is_some()
            && !matches!(
                hit,
                UiHit::DeleteContact(_)
                    | UiHit::ComposeDiscard
                    | UiHit::FolderDelete(_)
                    | UiHit::OutboxDelete(_)
            )
        {
            self.armed_delete = None;
            self.dirty = true;
        }
        match hit {
            UiHit::ModalBackdrop => {}
            UiHit::SettingsOpen(page) => self.open_settings(page),
            UiHit::SettingsClose => self.close_settings(),
            UiHit::SettingsPage(page) => {
                if page != self.settings.page && !self.save_manage_account() {
                    return;
                }
                if self.focus.is_account_form() {
                    self.focus = FocusTarget::None;
                }
                self.settings.select_page(page);
                self.ensure_settings_account();
                self.dirty = true;
            }
            UiHit::SettingsSet(change) => self.apply_setting(change),
            UiHit::SettingsAddAccount => {
                if !self.save_manage_account() {
                    return;
                }
                self.close_settings();
                self.handle_hit(UiHit::AddAccountBtn);
            }
            UiHit::SettingsAccountColor(slot) => {
                self.settings.form.color = Some(slot);
                self.dirty = true;
            }
            UiHit::SettingsCrypto(choice) => {
                self.settings.form.crypto = choice;
                if choice == CryptoChoice::Off && self.focus == FocusTarget::AccountManageCrypto {
                    self.focus = FocusTarget::None;
                }
                self.dirty = true;
            }
            UiHit::SettingsPickSigHtml => self.pick_signature_file(),
            UiHit::SettingsClearSigHtml => {
                self.settings.form.sig_html.clear();
                self.dirty = true;
            }
            UiHit::SettingsRemoveAccount => {
                self.settings.form.confirm_remove = true;
                self.dirty = true;
            }
            UiHit::SettingsRemoveCancel => {
                self.settings.form.confirm_remove = false;
                self.dirty = true;
            }
            UiHit::SettingsRemoveConfirm => {
                self.settings.form.confirm_remove = false;
                if let Some(id) = self.settings.form.account_id.clone() {
                    self.worker.send(WorkerCmd::RemoveAccount(id));
                }
                self.dirty = true;
            }
            UiHit::ManageFolders => self.open_folder_modal(),
            UiHit::OpenConversationMessage(id) => {
                if !self.multi_selected.is_empty() {
                    self.clear_multi_selection();
                }
                self.select_message_by_id(id);
            }
            UiHit::AutoReplyOpen => {
                if let Some(id) = self.settings.form.account_id.clone() {
                    let ar = &mut self.account_modal.auto_reply;
                    ar.open = true;
                    ar.loading = true;
                    ar.account_id = id.clone();
                    ar.error_msg = None;
                    for input in [
                        &mut ar.start,
                        &mut ar.end,
                        &mut ar.internal,
                        &mut ar.external,
                    ] {
                        input.clear();
                    }
                    self.worker
                        .send(WorkerCmd::LoadAutoReply { account_id: id });
                    self.focus = FocusTarget::None;
                    self.dirty = true;
                }
            }
            UiHit::AutoReplyClose => {
                self.account_modal.auto_reply.open = false;
                self.focus = FocusTarget::None;
                self.dirty = true;
            }
            UiHit::AutoReplySetStatus(st) => {
                let ar = &mut self.account_modal.auto_reply;
                ar.status = st;
                if st == AutoReplyStatus::Scheduled && ar.start.text().trim().is_empty() {
                    // Sensible default: from now until tomorrow evening.
                    let now = Local::now();
                    ar.start.set_text(datetime_field_text(now.naive_local()));
                    let end = (now + chrono::Duration::days(1))
                        .date_naive()
                        .and_hms_opt(18, 0, 0)
                        .unwrap_or(now.naive_local());
                    ar.end.set_text(datetime_field_text(end));
                }
                self.dirty = true;
            }
            UiHit::AutoReplyCycleAudience => {
                let ar = &mut self.account_modal.auto_reply;
                ar.audience = ar.audience.next();
                self.dirty = true;
            }
            UiHit::AutoReplyField(ft) => {
                self.focus = ft;
                self.dirty = true;
            }
            UiHit::AutoReplySave => self.save_auto_reply(),
            UiHit::OpenOutbox => {
                self.outbox = self.store.outbox_list().unwrap_or_default();
                self.outbox_open = true;
                self.dirty = true;
            }
            UiHit::OutboxClose => {
                self.outbox_open = false;
                self.dirty = true;
            }
            UiHit::OutboxSendNow => {
                self.worker.send(WorkerCmd::FlushOutbox {
                    force: true,
                    report: true,
                });
                self.next_outbox_flush = Instant::now() + OUTBOX_RETRY_INTERVAL;
                self.set_status(t("mail.app.status.outbox_sending"));
            }
            UiHit::OutboxEdit(id) => {
                self.outbox_open = false;
                self.worker.send(WorkerCmd::OutboxTake { id });
                self.dirty = true;
            }
            UiHit::OutboxDelete(id) => {
                if self.confirm_destructive(UiHit::OutboxDelete(id.clone())) {
                    self.worker.send(WorkerCmd::OutboxDelete { id });
                }
            }
            UiHit::FolderModalClose => {
                self.folder_modal.open = false;
                self.focus = FocusTarget::None;
                self.dirty = true;
            }
            UiHit::FolderModalCycleAccount => {
                let remote: Vec<String> = self
                    .accounts
                    .iter()
                    .filter(|a| {
                        matches!(a.protocol, ProtocolKind::Imap | ProtocolKind::Exchange365)
                    })
                    .map(|a| a.id.clone())
                    .collect();
                if let Some(pos) = remote
                    .iter()
                    .position(|id| *id == self.folder_modal.account_id)
                {
                    self.folder_modal.account_id = remote[(pos + 1) % remote.len()].clone();
                } else if let Some(first) = remote.first() {
                    self.folder_modal.account_id = first.clone();
                }
                self.folder_modal.renaming = None;
                self.folder_modal.name.clear();
                self.folder_modal.error_msg = None;
                self.dirty = true;
            }
            UiHit::FolderFieldName => {
                self.focus = FocusTarget::FolderName;
                self.dirty = true;
            }
            UiHit::FolderRenameStart(id) => {
                if let Some(f) = self.folders.iter().find(|f| f.id == id) {
                    self.folder_modal.name.set_text(&f.name);
                    self.folder_modal.renaming = Some(id);
                    self.folder_modal.error_msg = None;
                    self.focus = FocusTarget::FolderName;
                    self.dirty = true;
                }
            }
            UiHit::FolderDelete(id) => {
                if self.confirm_destructive(UiHit::FolderDelete(id.clone())) {
                    if matches!(&self.selection, FolderSelection::CustomFolder { folder_id, .. } if *folder_id == id)
                    {
                        self.handle_hit(UiHit::SelectFolder(FolderSelection::UnifiedInbox));
                    }
                    if self.folder_modal.renaming.as_deref() == Some(id.as_str()) {
                        self.folder_modal.renaming = None;
                        self.folder_modal.name.clear();
                    }
                    self.worker.send(WorkerCmd::DeleteFolder { folder_id: id });
                    self.set_status(t("mail.app.folder.deleting"));
                }
            }
            UiHit::FolderSubmit => self.submit_folder_modal(),
            UiHit::SetMode(m) => {
                if m == AppMode::Calendar && self.mode != AppMode::Calendar {
                    let today = Local::now().date_naive();
                    self.cal_year = today.year();
                    self.cal_month = today.month();
                    self.cal_scroll_target = Some(today);
                    self.cal_picked_day = None;
                }
                self.mode = m;
                self.focus = FocusTarget::None;
                self.reload_from_store();
                if matches!(m, AppMode::Calendar | AppMode::Contacts)
                    && self.events.is_empty()
                    && self
                        .accounts
                        .iter()
                        .any(|a| a.protocol == ProtocolKind::Exchange365)
                {
                    self.worker.send(WorkerCmd::SyncCalendarAndContacts);
                }
            }
            UiHit::ComposeBtn => self.open_compose_new(),
            UiHit::NewEventBtn => {
                let default_acc = self
                    .accounts
                    .iter()
                    .find(|a| a.protocol == ProtocolKind::Exchange365)
                    .or_else(|| self.accounts.first())
                    .map(|a| a.id.clone())
                    .unwrap_or_default();
                let day = self
                    .cal_picked_day
                    .unwrap_or_else(|| Local::now().date_naive());
                self.event_modal.open_fresh(default_acc, day);
                self.focus = FocusTarget::EventTitle;
                self.dirty = true;
            }
            UiHit::NewContactBtn => {
                self.contact_modal.open_fresh();
                self.focus = FocusTarget::ContactName;
                self.dirty = true;
            }
            UiHit::SyncBtn => {
                self.syncing = true;
                self.set_status(t("mail.app.status.syncing"));
                if matches!(self.mode, AppMode::Calendar | AppMode::Contacts) {
                    self.worker.send(WorkerCmd::SyncCalendarAndContacts);
                } else {
                    self.worker.send(WorkerCmd::SyncAll);
                }
            }
            UiHit::AddAccountBtn => {
                self.compose.open = false;
                self.move_modal.open = false;
                self.account_modal.open_fresh();
                self.account_modal.has_default_client_id = AppConfig::load_or_default()
                    .default_m365_client_id()
                    .is_some();
                self.focus = FocusTarget::AccountName;
                self.dirty = true;
            }
            UiHit::SearchBox => {
                self.focus = FocusTarget::Search;
                self.dirty = true;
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
                self.list_limit = DEFAULT_LIST_LIMIT;
                self.list_scroll = 0.0;
                self.reader_scroll = 0.0;
                self.focus = FocusTarget::None;
                self.reset_selection();
                self.reload_from_store();
            }
            UiHit::SetFilter(flt) => {
                self.filter = flt;
                self.list_limit = DEFAULT_LIST_LIMIT;
                self.list_scroll = 0.0;
                self.reset_selection();
                self.reload_from_store();
            }
            UiHit::SelectMessage(id) => {
                self.focus = FocusTarget::None;
                if self.modifiers.ctrl {
                    self.toggle_multi(id);
                } else if self.modifiers.shift {
                    if let Some(idx) = self.list_index_of(&id) {
                        self.select_range_to(idx);
                    }
                } else {
                    if !self.multi_selected.is_empty() {
                        self.clear_multi_selection();
                    }
                    self.select_message_by_id(id);
                }
            }
            UiHit::LoadOlder => self.load_older_mail(),
            UiHit::SearchServer => self.search_on_server(),
            UiHit::ReplyBtn => self.open_compose_reply(),
            UiHit::ReplyAllBtn => self.open_compose_reply_all(),
            UiHit::ForwardBtn => self.open_compose_forward(),
            UiHit::MoveBtn => {
                let targets = self.action_targets();
                if let Some(first) = targets.first() {
                    let account_id = first.account_id.clone();
                    if targets.iter().any(|m| m.account_id != account_id) {
                        self.set_status(t("mail.app.move.cross_account"));
                        return;
                    }
                    let from = first.folder_id.clone();
                    self.move_modal.from_folder_id =
                        targets.iter().all(|m| m.folder_id == from).then_some(from);
                    self.move_modal.message_ids = targets.into_iter().map(|m| m.id).collect();
                    self.move_modal.account_id = account_id;
                    self.move_modal.open = true;
                    self.dirty = true;
                }
            }
            UiHit::MoveModalClose => {
                self.move_modal.open = false;
                self.dirty = true;
            }
            UiHit::MoveToFolder(folder_id) => {
                self.move_modal.open = false;
                let ids = std::mem::take(&mut self.move_modal.message_ids);
                self.move_messages_to_folder(&ids, &folder_id);
            }
            UiHit::FlagBtn => {
                let targets = self.action_targets();
                if !targets.is_empty() {
                    let flag = !targets.iter().all(|m| m.flagged);
                    for msg in &targets {
                        self.set_flagged_for(msg, flag);
                    }
                    let n = targets.len();
                    self.set_status(if flag {
                        tn("mail.app.move.flagged", n)
                    } else {
                        tn("mail.app.move.unflagged", n)
                    });
                }
            }
            UiHit::ToggleUnreadBtn => {
                let targets = self.action_targets();
                if !targets.is_empty() {
                    // Any unread among them → all read; all read → all unread.
                    let unread = !targets.iter().any(|m| m.unread);
                    for msg in &targets {
                        self.set_unread_for(msg, unread);
                    }
                    let n = targets.len();
                    self.set_status(if unread {
                        tn("mail.app.move.marked_unread", n)
                    } else {
                        tn("mail.app.move.marked_read", n)
                    });
                }
            }
            UiHit::ArchiveBtn => self.move_selected_to_role(FolderRole::Archive),
            UiHit::DeleteBtn => self.move_selected_to_role(FolderRole::Trash),
            UiHit::SpamBtn => {
                // Moving to/out of the junk folder is what the servers learn from (Exchange,
                // rspamd/Dovecot "learn on move", Gmail, mailbox.org, …).
                let targets = self.action_targets();
                if !targets.is_empty() && targets.iter().all(|m| m.folder_role == FolderRole::Spam)
                {
                    self.move_selected_to_role(FolderRole::Inbox);
                } else {
                    self.move_selected_to_role(FolderRole::Spam);
                }
            }
            UiHit::PrintBtn => self.print_selected(),
            UiHit::OpenEncrypted => self.open_encrypted(),
            UiHit::ComposeToggleSign => {
                self.compose.sign = !self.compose.sign;
                self.dirty = true;
            }
            UiHit::ComposeToggleEncrypt => {
                self.compose.encrypt = !self.compose.encrypt;
                if self.compose.encrypt && !self.compose.bcc.text().trim().is_empty() {
                    self.set_status(t("mail.app.status.bcc_hidden"));
                }
                self.dirty = true;
            }
            UiHit::AccountManageFieldCrypto => {
                self.focus = FocusTarget::AccountManageCrypto;
                self.dirty = true;
            }
            UiHit::AccountManageFieldSender => {
                self.focus = FocusTarget::AccountManageSender;
                self.dirty = true;
            }
            UiHit::SpellToggle => {
                if self.spell.as_ref().and_then(|s| s.failed.clone()).is_some() {
                    let err = self.spell.as_ref().and_then(|s| s.failed.clone());
                    self.set_status(err.unwrap_or_default());
                } else {
                    self.spell_enabled = !self.spell_enabled;
                    self.set_status(if self.spell_enabled {
                        tf("mail.app.spell.on", &[("lang", &self.spell_lang)])
                    } else {
                        t("mail.app.spell.off")
                    });
                }
                self.focus = FocusTarget::ComposeBody;
            }
            UiHit::SpellReplace(word) => {
                if let Some((row, a, b)) = self.spell_word_at_caret() {
                    let line = &mut self.compose.body.lines[row];
                    line.replace_range(a..b, &word);
                    self.compose.body.col = a + word.len();
                    self.compose.body.anchor = None;
                }
                self.focus = FocusTarget::ComposeBody;
                self.dirty = true;
            }
            UiHit::SpellAddWord => {
                if let Some((row, a, b)) = self.spell_word_at_caret() {
                    let word = self.compose.body.lines[row][a..b].to_string();
                    if let Some(sp) = self.spell.as_mut() {
                        match sp.add_to_dictionary(&word) {
                            Ok(()) => {
                                self.set_status(tf("mail.app.spell.word_added", &[("word", &word)]))
                            }
                            Err(err) => self.set_status(tf(
                                "mail.app.spell.dictionary_error",
                                &[("err", &err.to_string())],
                            )),
                        }
                    }
                }
                self.focus = FocusTarget::ComposeBody;
                self.dirty = true;
            }
            UiHit::Undo => self.undo_last(),
            UiHit::ClearSelection => self.clear_multi_selection(),
            UiHit::ToastBody => {}
            UiHit::OpenHtmlInBrowser => {
                if let Some(msg) = self.selected_message().cloned() {
                    if let Some(ref html) = msg.body_html {
                        let safe = sanitize_html_for_browser(&msg.subject, html);
                        match write_private_preview(&safe) {
                            Ok(preview_path) => {
                                spawn_detached(Command::new("xdg-open").arg(&preview_path));
                                self.set_status(t("mail.app.status.html_opening"));
                            }
                            Err(err) => self.set_status(tf(
                                "mail.app.status.html_failed",
                                &[("err", &err.to_string())],
                            )),
                        }
                    }
                }
            }
            UiHit::OpenUrl(url) if url.to_ascii_lowercase().starts_with("mailto:") => {
                // We are the mail client: handle mailto links in mails ourselves instead of
                // letting xdg-open start a second vexel-mail instance.
                match parse_mailto_uri(&url) {
                    Some(intent) if !self.compose.open => self.open_mailto_intent(&intent),
                    Some(_) => self.set_status(t("mail.app.status.mailto_close_first")),
                    None => self.set_status(tf("mail.app.status.mailto_invalid", &[("url", &url)])),
                }
            }
            UiHit::OpenUrl(url) => {
                spawn_detached(Command::new("xdg-open").arg(&url));
                self.set_status(tf("mail.app.status.opening_link", &[("url", &url)]));
            }
            UiHit::OpenAttachment(path) => {
                spawn_detached(Command::new("xdg-open").arg(&path));
                self.set_status(tf("mail.app.status.opening_attachment", &[("path", &path)]));
            }
            UiHit::SaveAttachment(idx) => self.save_attachments(Some(idx)),
            UiHit::SaveAllAttachments => self.save_attachments(None),
            UiHit::QuickReplyBox => {
                self.focus = FocusTarget::QuickReply;
                self.dirty = true;
            }
            UiHit::QuickReplySend => self.send_quick_reply(),
            UiHit::ComposeDiscard => {
                // Esc/✕ keep the text as a draft; this button throws it away, so a click on
                // a non-empty window needs a second one.
                if !self.compose_to_draft().has_content()
                    || self.confirm_destructive(UiHit::ComposeDiscard)
                {
                    self.close_compose();
                    self.set_status(t("mail.app.compose.draft_discarded"));
                }
            }
            UiHit::ComposeSaveDraft => self.request_close_compose(),
            UiHit::EditDraft => self.open_compose_edit_draft(),
            UiHit::ComposeClose => self.request_close_compose(),
            UiHit::ComposeFieldTo => {
                self.focus = FocusTarget::ComposeTo;
                self.dirty = true;
            }
            UiHit::ComposeCycleAccount => {
                if self.accounts.len() > 1 {
                    let cur = self
                        .accounts
                        .iter()
                        .position(|a| a.id == self.compose.account_id)
                        .unwrap_or(0);
                    let next = (cur + 1) % self.accounts.len();
                    let acc = self.accounts[next].clone();
                    self.compose.set_account(&acc);
                    self.set_status(tf("mail.app.compose.sender", &[("email", &acc.email)]));
                }
            }
            UiHit::ComposeFieldCc => {
                self.focus = FocusTarget::ComposeCc;
                self.dirty = true;
            }
            UiHit::ComposeFieldBcc => {
                self.focus = FocusTarget::ComposeBcc;
                self.dirty = true;
            }
            UiHit::ComposeFieldSubject => {
                self.focus = FocusTarget::ComposeSubject;
                self.dirty = true;
            }
            UiHit::ComposeAddAttachment => {
                self.attach_picker_inline = false;
                self.pick_or_toggle_attachment();
            }
            UiHit::ComposeInsertImage => {
                if self.compose.attach_path_open {
                    self.compose.attach_path_open = false;
                }
                if self.attach_picker.is_none() {
                    self.attach_picker_inline = true;
                }
                self.pick_or_toggle_attachment();
            }
            UiHit::ComposeRemoveAttachment(idx) => {
                if idx < self.compose.attachments.len() {
                    self.compose.attachments.remove(idx);
                    self.dirty = true;
                }
            }
            UiHit::ComposeAttachPathField => {
                self.focus = FocusTarget::ComposeAttachPath;
                self.dirty = true;
            }
            UiHit::ComposeAttachPathConfirm => self.confirm_attachment_path(),
            UiHit::ComposePickAutocomplete(ft, email) => self.pick_autocomplete(ft, &email),
            UiHit::ComposeFieldBody => {
                self.focus = FocusTarget::ComposeBody;
                self.compose_goal_x = None;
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
                    FocusTarget::ComposeCc => self.compose.cc.clear(),
                    FocusTarget::ComposeBcc => self.compose.bcc.clear(),
                    FocusTarget::ComposeSubject => self.compose.subject.clear(),
                    _ => {}
                }
                self.focus = target;
                self.dirty = true;
            }
            UiHit::ComposeSend => self.send_compose(),
            UiHit::AccountClose | UiHit::AccountCancel => self.close_wizard(),
            UiHit::AccountWizardNext => self.wizard_next(),
            UiHit::AccountWizardBack => {
                self.wizard_abort();
                self.account_modal.password.clear();
                self.account_modal.step = WizardStep::Address;
                self.account_modal.error_msg = None;
                self.focus = FocusTarget::AccountEmail;
                self.dirty = true;
            }
            UiHit::AccountSwitchKind => {
                self.wizard_abort();
                let m = &mut self.account_modal;
                m.tab = match m.tab {
                    AccountModalTab::Imap => AccountModalTab::Exchange365,
                    AccountModalTab::Exchange365 => AccountModalTab::Imap,
                };
                m.error_msg = None;
                self.wizard_reset_advanced();
                // Microsoft's servers don't take a password: show IMAP's fields.
                if self.account_modal.tab == AccountModalTab::Imap
                    && self.account_modal.discovery.as_ref().is_some_and(|d| {
                        d.kind == vexel_mail_core::discover::DiscoveredKind::Microsoft365
                    })
                {
                    self.account_modal.advanced = true;
                }
                self.dirty = true;
            }
            UiHit::AccountToggleAdvanced => {
                self.account_modal.advanced = !self.account_modal.advanced;
                self.dirty = true;
            }
            UiHit::AccountFieldLabel => {
                self.focus = FocusTarget::AccountLabel;
                self.dirty = true;
            }
            UiHit::AccountColor(slot) => {
                self.account_modal.color = Some(slot);
                self.dirty = true;
            }
            UiHit::AccountFinish => self.finish_wizard(),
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
                    self.set_status(tf("mail.app.account.device_code_copied", &[("code", code)]));
                }
            }
            UiHit::AccountM365OpenUrl => {
                if let Some(url) = self
                    .account_modal
                    .m365_prompt
                    .as_ref()
                    .map(|p| p.url.clone())
                {
                    spawn_detached(Command::new("xdg-open").arg(&url));
                    self.set_status(tf("mail.app.account.opening_url", &[("url", &url)]));
                }
            }
            UiHit::AccountSave => self.submit_account_modal(),
            UiHit::AccountManageSelect(id) => self.select_settings_account(&id),
            UiHit::AccountManageFieldName => {
                self.focus = FocusTarget::AccountManageName;
                self.dirty = true;
            }
            UiHit::AccountManageFieldSignature => {
                if self.focus != FocusTarget::AccountManageSignature {
                    self.settings.form.signature.caret_to_end();
                }
                self.focus = FocusTarget::AccountManageSignature;
                self.dirty = true;
            }
            UiHit::AccountManageFieldReplyTo => {
                self.focus = FocusTarget::AccountManageReplyTo;
                self.dirty = true;
            }
            UiHit::AccountManageFieldSigHtml => {
                self.focus = FocusTarget::AccountManageSigHtml;
                self.dirty = true;
            }
            UiHit::AccountManageFieldCalDav => {
                self.focus = FocusTarget::AccountManageCalDav;
                self.dirty = true;
            }
            UiHit::AccountManageFieldCardDav => {
                self.focus = FocusTarget::AccountManageCardDav;
                self.dirty = true;
            }
            UiHit::AccountManageSave => {
                if self.save_manage_account() {
                    self.set_status(t("mail.app.status.account_settings_saved"));
                }
            }
            UiHit::CalendarPrevMonth => {
                if self.cal_month == 1 {
                    self.cal_month = 12;
                    self.cal_year -= 1;
                } else {
                    self.cal_month -= 1;
                }
                self.scroll_calendar_to_month();
                self.dirty = true;
            }
            UiHit::CalendarNextMonth => {
                if self.cal_month == 12 {
                    self.cal_month = 1;
                    self.cal_year += 1;
                } else {
                    self.cal_month += 1;
                }
                self.scroll_calendar_to_month();
                self.dirty = true;
            }
            UiHit::CalendarDay(day) => {
                self.cal_scroll_target = Some(day);
                self.cal_picked_day = Some(day);
                if let Some(ev) = self.events.iter().find(|e| e.covers_day(day)) {
                    self.selected_event_id = Some(ev.id.clone());
                }
                self.dirty = true;
            }
            UiHit::SelectEvent(id) => {
                self.selected_event_id = Some(id);
                self.dirty = true;
            }
            UiHit::RespondEvent(event_id, status) => {
                if let Some(ev) = self.events.iter().find(|e| e.id == event_id).cloned() {
                    self.worker.send(WorkerCmd::RespondEvent {
                        account_id: ev.account_id,
                        event_id: ev.id,
                        remote_id: ev.remote_id,
                        status,
                    });
                }
            }
            UiHit::NewEventClose => {
                self.event_modal.open = false;
                self.focus = FocusTarget::None;
                self.dirty = true;
            }
            UiHit::NewEventCycleAccount => {
                if !self.accounts.is_empty() {
                    let cur = self
                        .accounts
                        .iter()
                        .position(|a| a.id == self.event_modal.account_id)
                        .unwrap_or(0);
                    let next = (cur + 1) % self.accounts.len();
                    self.event_modal.account_id = self.accounts[next].id.clone();
                    self.dirty = true;
                }
            }
            UiHit::NewEventSave => self.submit_new_event(),
            UiHit::EventFieldTitle => {
                self.focus = FocusTarget::EventTitle;
                self.dirty = true;
            }
            UiHit::EventFieldDate => {
                self.focus = FocusTarget::EventDate;
                self.dirty = true;
            }
            UiHit::EventFieldStart => {
                self.focus = FocusTarget::EventStart;
                self.dirty = true;
            }
            UiHit::EventFieldEnd => {
                self.focus = FocusTarget::EventEnd;
                self.dirty = true;
            }
            UiHit::EventFieldLocation => {
                self.focus = FocusTarget::EventLocation;
                self.dirty = true;
            }
            UiHit::EventFieldAttendees => {
                self.focus = FocusTarget::EventAttendees;
                self.dirty = true;
            }
            UiHit::EventFieldNotes => {
                self.focus = FocusTarget::EventNotes;
                self.dirty = true;
            }
            UiHit::SetContactFilter(flt) => {
                self.contact_filter = flt;
                self.contacts_scroll = 0.0;
                self.dirty = true;
            }
            UiHit::SelectContact(id) => {
                self.selected_contact_id = Some(id);
                self.dirty = true;
            }
            UiHit::ComposeToContact(email) => self.open_compose_to_email(&email),
            UiHit::DeleteContact(id) => {
                if self.confirm_destructive(UiHit::DeleteContact(id.clone())) {
                    self.worker.send(WorkerCmd::DeleteContact(id));
                }
            }
            UiHit::NewContactClose => {
                self.contact_modal.open = false;
                self.focus = FocusTarget::None;
                self.dirty = true;
            }
            UiHit::NewContactSave => self.submit_new_contact(),
            UiHit::ContactFieldName => {
                self.focus = FocusTarget::ContactName;
                self.dirty = true;
            }
            UiHit::ContactFieldEmail => {
                self.focus = FocusTarget::ContactEmail;
                self.dirty = true;
            }
            UiHit::ContactFieldPhone => {
                self.focus = FocusTarget::ContactPhone;
                self.dirty = true;
            }
            UiHit::ContactFieldCompany => {
                self.focus = FocusTarget::ContactCompany;
                self.dirty = true;
            }
            UiHit::ContactFieldJobTitle => {
                self.focus = FocusTarget::ContactJobTitle;
                self.dirty = true;
            }
            UiHit::ContactFieldNotes => {
                self.focus = FocusTarget::ContactNotes;
                self.dirty = true;
            }
        }
    }

    fn update_title(&mut self) {
        let title = match self.mode {
            AppMode::Mail => format!(
                "VEXEL Mail — {}",
                self.selection.title(&self.accounts, &self.folders)
            ),
            AppMode::Calendar => t("mail.app.title_calendar"),
            AppMode::Contacts => t("mail.app.title_contacts"),
        };
        if title != self.last_title {
            self.window.set_title(&title);
            self.last_title = title;
        }
    }

    fn open_settings(&mut self, page: SettingsPage) {
        let desktop = vexel_ui::query_wm_theme();
        self.settings.open_at(page, desktop.as_ref());
        self.ensure_settings_account();
        if !self.compose.open {
            self.focus = FocusTarget::None;
        }
        self.dirty = true;
    }

    /// Applies a value changed in the settings window and writes it to `config.toml`.
    fn apply_setting(&mut self, change: SettingsChange) {
        match &change {
            SettingsChange::Theme(None) => {
                let Some(t) = vexel_ui::query_wm_theme() else {
                    self.set_status(t("mail.app.status.desktop_unreachable"));
                    return;
                };
                self.theme = t;
                self.follow_wm_theme = true;
            }
            SettingsChange::Theme(Some(id)) => {
                let Some(t) = load_builtin_theme(id) else {
                    return;
                };
                self.theme = t;
                self.follow_wm_theme = false;
            }
            SettingsChange::Compact(c) => self.compact = *c,
            SettingsChange::SpellLang(lang) if lang == "off" => self.spell_enabled = false,
            SettingsChange::SpellLang(lang) => {
                self.spell_enabled = true;
                if *lang != self.spell_lang {
                    // Restarted with the new dictionary on the next check.
                    self.spell_lang = lang.clone();
                    self.spell = None;
                    self.spell_error_shown = false;
                }
            }
            SettingsChange::ReminderMinutes(m) => self.reminder_default = *m,
            SettingsChange::NotifyNewMail(on) => self.notify_new_mail = *on,
            SettingsChange::SyncLimit(n) => {
                self.sync_limit = *n;
                self.worker.set_sync_limit(*n);
            }
        }
        self.dirty = true;
        let saved = AppConfig::load_for_update().and_then(|mut cfg| {
            match change {
                SettingsChange::Theme(t) => cfg.theme = t,
                SettingsChange::Compact(c) => {
                    cfg.density = if c { "compact" } else { "comfortable" }.to_string();
                }
                SettingsChange::SpellLang(lang) => cfg.spell_lang = Some(lang),
                SettingsChange::ReminderMinutes(m) => cfg.reminder_minutes = m,
                SettingsChange::NotifyNewMail(on) => cfg.notify_new_mail = on,
                SettingsChange::SyncLimit(n) => cfg.sync_limit = n,
            }
            cfg.save_default()
        });
        if let Err(err) = saved {
            self.set_status(tf(
                "mail.app.status.setting_not_saved",
                &[("err", &err.to_string())],
            ));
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
        let spell_label = self.spell_label();
        let compose_crypto = if self.compose.open {
            self.crypto_label_for(&self.compose.account_id)
        } else {
            None
        };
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

        if self.mode == AppMode::Calendar && !self.events.is_empty() {
            if let Some(day) = self.cal_scroll_target.take() {
                let s = ui_layout_scale(self.scale.factor() as f32);
                self.cal_scroll = views::agenda_offset_for_day(&self.events, day, s);
            }
        }
        if let Some(ref mut canvas) = self.canvas {
            let hovered_url = match self.hovered_hit {
                Some(UiHit::OpenUrl(ref u)) => Some(u.as_str()),
                _ => None,
            };
            let settings_view = SettingsView {
                accounts: &self.accounts,
                account_colors: &self.account_colors,
                focus: self.focus,
                theme_id: (!self.follow_wm_theme).then_some(self.theme.meta.id.as_str()),
                compact: self.compact,
                spell_lang: if self.spell_enabled {
                    &self.spell_lang
                } else {
                    "off"
                },
                reminder_minutes: self.reminder_default,
                notify_new_mail: self.notify_new_mail,
                sync_limit: self.sync_limit,
            };
            let render_in = MailRenderInput {
                mode: self.mode,
                theme: &self.theme,
                accounts: &self.accounts,
                account_colors: &self.account_colors,
                account_unread: &self.account_unread,
                folders: &self.folders,
                counts: &self.counts,
                selection: &self.selection,
                can_load_older: self.older_available,
                filter: self.filter,
                messages: &self.messages,
                selected_id: self.selected_id.as_deref(),
                selected_message: self.selected_message.as_ref(),
                multi_selected: &self.multi_selected,
                undo_label: self.undo.as_ref().map(|u| u.label.as_str()),
                outbox: &self.outbox,
                outbox_open: self.outbox_open,
                spell: self
                    .spell
                    .as_ref()
                    .filter(|s| self.spell_enabled && s.failed.is_none())
                    .map(|s| &s.cache),
                spell_label: &spell_label,
                compose_crypto,
                conversation: &self.conversation,
                events: &self.events,
                selected_event_id: self.selected_event_id.as_deref(),
                cal_year: self.cal_year,
                cal_month: self.cal_month,
                cal_scroll: self.cal_scroll,
                contacts: &self.contacts,
                contact_filter: self.contact_filter,
                selected_contact_id: self.selected_contact_id.as_deref(),
                armed_delete: self.armed_delete.as_ref(),
                contacts_scroll: self.contacts_scroll,
                compact: self.compact,
                syncing: self.syncing,
                last_sync: self.last_sync.as_deref(),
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
                &self.move_modal,
                &mut self.folder_modal,
                &mut self.event_modal,
                &mut self.contact_modal,
                &mut self.settings,
                &settings_view,
                scale,
            );
            if self.mode == AppMode::Calendar {
                self.cal_scroll = self.cal_scroll.min(self.renderer.list_max_scroll);
            }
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
        let mut timeout = self
            .appearance
            .max_sleep_ms()
            .unwrap_or(5_000)
            .min(REMINDER_CHECK_INTERVAL.as_millis() as i32);
        if self.compose.open {
            timeout = timeout.min(COMPOSE_AUTOSAVE_INTERVAL.as_millis() as i32);
        }
        if let Some(until) = self.status_until {
            let rem = until.saturating_duration_since(Instant::now()).as_millis() as i32;
            timeout = timeout.min(rem.max(16));
        }
        if let Some(undo) = &self.undo {
            let rem = undo
                .deadline
                .saturating_duration_since(Instant::now())
                .as_millis() as i32;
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

        if ctrl && keysym == Keysym::comma && !self.account_modal.auto_reply.open {
            if self.settings.open {
                self.close_settings();
            } else {
                self.open_settings(SettingsPage::General);
            }
            return;
        }
        if self.settings.open && !self.account_modal.auto_reply.open {
            self.handle_settings_key(keysym, utf8);
            self.dirty = true;
            return;
        }

        if self.outbox_open {
            if keysym == Keysym::Escape {
                self.outbox_open = false;
                self.dirty = true;
            }
            return;
        }

        if self.folder_modal.open {
            match keysym {
                Keysym::Escape if self.folder_modal.renaming.is_some() => {
                    self.folder_modal.renaming = None;
                    self.folder_modal.name.clear();
                }
                Keysym::Escape => {
                    self.folder_modal.open = false;
                    self.focus = FocusTarget::None;
                }
                _ => {
                    let key = keysym_to_input_key(keysym, utf8);
                    match self
                        .folder_modal
                        .name
                        .handle_key(key, utf8, ctrl, shift, alt)
                    {
                        TextInputEvent::Submitted => self.submit_folder_modal(),
                        TextInputEvent::Ignored => return,
                        _ => {}
                    }
                }
            }
            self.dirty = true;
            return;
        }

        // Move-to-folder modal keyboard handling
        if self.move_modal.open {
            if keysym == Keysym::Escape {
                self.move_modal.open = false;
                self.dirty = true;
            }
            return;
        }

        // New Event modal keyboard handling
        if self.event_modal.open {
            if keysym == Keysym::Escape {
                self.event_modal.open = false;
                self.focus = FocusTarget::None;
                self.dirty = true;
                return;
            }
            if keysym == Keysym::Tab || keysym == Keysym::ISO_Left_Tab {
                let backwards = shift || keysym == Keysym::ISO_Left_Tab;
                let order = [
                    FocusTarget::EventTitle,
                    FocusTarget::EventDate,
                    FocusTarget::EventStart,
                    FocusTarget::EventEnd,
                    FocusTarget::EventLocation,
                    FocusTarget::EventAttendees,
                    FocusTarget::EventNotes,
                ];
                let idx = order.iter().position(|&f| f == self.focus).unwrap_or(0);
                let next = if backwards {
                    (idx + order.len() - 1) % order.len()
                } else {
                    (idx + 1) % order.len()
                };
                self.focus = order[next];
                self.dirty = true;
                return;
            }
            let key = keysym_to_input_key(keysym, utf8);
            let target = match self.focus {
                FocusTarget::EventDate => &mut self.event_modal.date,
                FocusTarget::EventStart => &mut self.event_modal.start_time,
                FocusTarget::EventEnd => &mut self.event_modal.end_time,
                FocusTarget::EventLocation => &mut self.event_modal.location,
                FocusTarget::EventAttendees => &mut self.event_modal.attendees,
                FocusTarget::EventNotes => &mut self.event_modal.notes,
                _ => &mut self.event_modal.title,
            };
            match target.handle_key(key, utf8, ctrl, shift, alt) {
                TextInputEvent::Submitted => {
                    if self.focus == FocusTarget::EventNotes {
                        self.submit_new_event();
                    } else {
                        self.focus = match self.focus {
                            FocusTarget::EventTitle => FocusTarget::EventDate,
                            FocusTarget::EventDate => FocusTarget::EventStart,
                            FocusTarget::EventStart => FocusTarget::EventEnd,
                            FocusTarget::EventEnd => FocusTarget::EventLocation,
                            FocusTarget::EventLocation => FocusTarget::EventAttendees,
                            _ => FocusTarget::EventNotes,
                        };
                    }
                }
                TextInputEvent::Cancelled => {
                    self.event_modal.open = false;
                    self.focus = FocusTarget::None;
                }
                _ => {}
            }
            self.dirty = true;
            return;
        }

        // New Contact modal keyboard handling
        if self.contact_modal.open {
            if keysym == Keysym::Escape {
                self.contact_modal.open = false;
                self.focus = FocusTarget::None;
                self.dirty = true;
                return;
            }
            if keysym == Keysym::Tab || keysym == Keysym::ISO_Left_Tab {
                let backwards = shift || keysym == Keysym::ISO_Left_Tab;
                let order = [
                    FocusTarget::ContactName,
                    FocusTarget::ContactEmail,
                    FocusTarget::ContactPhone,
                    FocusTarget::ContactCompany,
                    FocusTarget::ContactJobTitle,
                    FocusTarget::ContactNotes,
                ];
                let idx = order.iter().position(|&f| f == self.focus).unwrap_or(0);
                let next = if backwards {
                    (idx + order.len() - 1) % order.len()
                } else {
                    (idx + 1) % order.len()
                };
                self.focus = order[next];
                self.dirty = true;
                return;
            }
            let key = keysym_to_input_key(keysym, utf8);
            let target = match self.focus {
                FocusTarget::ContactEmail => &mut self.contact_modal.email,
                FocusTarget::ContactPhone => &mut self.contact_modal.phone,
                FocusTarget::ContactCompany => &mut self.contact_modal.company,
                FocusTarget::ContactJobTitle => &mut self.contact_modal.job_title,
                FocusTarget::ContactNotes => &mut self.contact_modal.notes,
                _ => &mut self.contact_modal.display_name,
            };
            match target.handle_key(key, utf8, ctrl, shift, alt) {
                TextInputEvent::Submitted => {
                    if self.focus == FocusTarget::ContactNotes {
                        self.submit_new_contact();
                    } else {
                        self.focus = match self.focus {
                            FocusTarget::ContactName => FocusTarget::ContactEmail,
                            FocusTarget::ContactEmail => FocusTarget::ContactPhone,
                            FocusTarget::ContactPhone => FocusTarget::ContactCompany,
                            FocusTarget::ContactCompany => FocusTarget::ContactJobTitle,
                            _ => FocusTarget::ContactNotes,
                        };
                    }
                }
                TextInputEvent::Cancelled => {
                    self.contact_modal.open = false;
                    self.focus = FocusTarget::None;
                }
                _ => {}
            }
            self.dirty = true;
            return;
        }

        if self.account_modal.auto_reply.open {
            let scheduled = self.account_modal.auto_reply.status == AutoReplyStatus::Scheduled;
            let mut order = vec![
                FocusTarget::AutoReplyInternal,
                FocusTarget::AutoReplyExternal,
            ];
            if scheduled {
                order.insert(0, FocusTarget::AutoReplyEnd);
                order.insert(0, FocusTarget::AutoReplyStart);
            }
            match keysym {
                Keysym::Escape => {
                    self.account_modal.auto_reply.open = false;
                    self.focus = FocusTarget::None;
                }
                Keysym::Tab | Keysym::ISO_Left_Tab => {
                    let back = shift || keysym == Keysym::ISO_Left_Tab;
                    let idx = order.iter().position(|f| *f == self.focus).unwrap_or(0);
                    let next = if back {
                        (idx + order.len() - 1) % order.len()
                    } else {
                        (idx + 1) % order.len()
                    };
                    self.focus = order[next];
                }
                _ => {
                    let ar = &mut self.account_modal.auto_reply;
                    let target = match self.focus {
                        FocusTarget::AutoReplyStart => &mut ar.start,
                        FocusTarget::AutoReplyEnd => &mut ar.end,
                        FocusTarget::AutoReplyExternal => &mut ar.external,
                        FocusTarget::AutoReplyInternal => &mut ar.internal,
                        _ => return,
                    };
                    let key = keysym_to_input_key(keysym, utf8);
                    if let TextInputEvent::Submitted =
                        target.handle_key(key, utf8, ctrl, shift, alt)
                    {
                        self.save_auto_reply();
                    }
                }
            }
            self.dirty = true;
            return;
        }

        // Account modal keyboard handling
        if self.account_modal.open {
            self.handle_wizard_key(keysym, utf8);
            self.dirty = true;
            return;
        }

        // Compose modal keyboard handling
        if self.compose.open {
            if !ctrl && !alt && self.handle_autocomplete_key(keysym, shift) {
                return;
            }
            if keysym == Keysym::Escape {
                self.request_close_compose();
                return;
            }
            if keysym == Keysym::Tab || keysym == Keysym::ISO_Left_Tab {
                let backwards = shift || keysym == Keysym::ISO_Left_Tab;
                self.compose.ac_index = None;
                self.compose.ac_dismissed = false;
                self.focus = if backwards {
                    match self.focus {
                        FocusTarget::ComposeTo => FocusTarget::ComposeBody,
                        FocusTarget::ComposeCc => FocusTarget::ComposeTo,
                        FocusTarget::ComposeBcc => FocusTarget::ComposeCc,
                        FocusTarget::ComposeSubject => FocusTarget::ComposeBcc,
                        _ => FocusTarget::ComposeSubject,
                    }
                } else {
                    match self.focus {
                        FocusTarget::ComposeTo => FocusTarget::ComposeCc,
                        FocusTarget::ComposeCc => FocusTarget::ComposeBcc,
                        FocusTarget::ComposeBcc => FocusTarget::ComposeSubject,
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
            if self.focus == FocusTarget::ComposeAttachPath {
                let key = keysym_to_input_key(keysym, utf8);
                match self
                    .compose
                    .attach_path_input
                    .handle_key(key, utf8, ctrl, shift, alt)
                {
                    TextInputEvent::Submitted => self.confirm_attachment_path(),
                    TextInputEvent::Cancelled => {
                        self.compose.attach_path_open = false;
                        self.focus = FocusTarget::ComposeBody;
                    }
                    _ => {}
                }
                self.dirty = true;
                return;
            }
            if self.focus == FocusTarget::ComposeBody {
                match keysym {
                    Keysym::Up | Keysym::Down => {
                        let down = keysym == Keysym::Down;
                        let bs = self.scale.factor() as f32;
                        match self.renderer.compose_vertical_target(
                            &self.compose.body,
                            down,
                            self.compose_goal_x,
                            &mut self.text_engine,
                            &self.theme,
                            bs,
                        ) {
                            Some(((row, col), x)) => {
                                self.compose.body.move_to(row, col, shift);
                                self.compose_goal_x = Some(x);
                            }
                            None => {
                                if down {
                                    self.compose.body.move_down(shift);
                                } else {
                                    self.compose.body.move_up(shift);
                                }
                                self.compose_goal_x = None;
                            }
                        }
                        self.dirty = true;
                        return;
                    }
                    _ => {
                        self.compose_goal_x = None;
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
                FocusTarget::ComposeCc => &mut self.compose.cc,
                FocusTarget::ComposeBcc => &mut self.compose.bcc,
                FocusTarget::ComposeSubject => &mut self.compose.subject,
                _ => &mut self.compose.to,
            };
            match target.handle_key(key, utf8, ctrl, shift, alt) {
                TextInputEvent::Submitted => {
                    self.focus = match self.focus {
                        FocusTarget::ComposeTo => FocusTarget::ComposeCc,
                        FocusTarget::ComposeCc => FocusTarget::ComposeBcc,
                        FocusTarget::ComposeBcc => FocusTarget::ComposeSubject,
                        _ => FocusTarget::ComposeBody,
                    };
                }
                TextInputEvent::Cancelled => self.request_close_compose(),
                TextInputEvent::Changed => {
                    self.compose.ac_index = None;
                    self.compose.ac_dismissed = false;
                }
                TextInputEvent::Moved | TextInputEvent::Ignored => {}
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
                    if self.mode == AppMode::Mail {
                        self.search_on_server();
                    }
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

        // Global power-user shortcuts when no text input is focused. Single-letter shortcuts
        // only fire without Ctrl/Alt/Super (Ctrl+C must not open compose, Ctrl+D not delete).
        let plain = !ctrl && !alt && !self.modifiers.logo;
        if !plain
            && !(alt && !ctrl && matches!(keysym, Keysym::_1 | Keysym::_2 | Keysym::_3))
            && !matches!(keysym, Keysym::F5 | Keysym::Down | Keysym::Up)
        {
            if ctrl && matches!(keysym, Keysym::f | Keysym::F) {
                self.focus = FocusTarget::Search;
                self.dirty = true;
            }
            if ctrl && self.mode == AppMode::Mail {
                match keysym {
                    Keysym::a | Keysym::A => self.select_all_listed(),
                    Keysym::z | Keysym::Z => self.undo_last(),
                    Keysym::p | Keysym::P => self.print_selected(),
                    _ => {}
                }
            }
            return;
        }
        match keysym {
            Keysym::_1 if alt => self.handle_hit(UiHit::SetMode(AppMode::Mail)),
            Keysym::_2 if alt => self.handle_hit(UiHit::SetMode(AppMode::Calendar)),
            Keysym::_3 if alt => self.handle_hit(UiHit::SetMode(AppMode::Contacts)),
            Keysym::J | Keysym::Down if self.mode == AppMode::Mail && shift => {
                self.extend_selection(1)
            }
            Keysym::K | Keysym::Up if self.mode == AppMode::Mail && shift => {
                self.extend_selection(-1)
            }
            Keysym::j | Keysym::Down if self.mode == AppMode::Mail => {
                if !self.multi_selected.is_empty() {
                    self.clear_multi_selection();
                }
                self.step_selection(1)
            }
            Keysym::k | Keysym::Up if self.mode == AppMode::Mail => {
                if !self.multi_selected.is_empty() {
                    self.clear_multi_selection();
                }
                self.step_selection(-1)
            }
            Keysym::Escape if !self.multi_selected.is_empty() => self.clear_multi_selection(),
            Keysym::Delete if self.mode == AppMode::Mail => self.handle_hit(UiHit::DeleteBtn),
            Keysym::slash => {
                self.focus = FocusTarget::Search;
                self.dirty = true;
            }
            Keysym::c => self.open_compose_new(),
            Keysym::r if self.mode == AppMode::Mail => self.open_compose_reply(),
            Keysym::a if self.mode == AppMode::Mail => self.open_compose_reply_all(),
            Keysym::f if self.mode == AppMode::Mail => self.open_compose_forward(),
            Keysym::m if self.mode == AppMode::Mail => self.handle_hit(UiHit::MoveBtn),
            Keysym::d if self.mode == AppMode::Mail => self.handle_hit(UiHit::DeleteBtn),
            Keysym::s if self.mode == AppMode::Mail => self.handle_hit(UiHit::FlagBtn),
            Keysym::u if self.mode == AppMode::Mail => self.handle_hit(UiHit::ToggleUnreadBtn),
            Keysym::e if self.mode == AppMode::Mail => self.handle_hit(UiHit::ArchiveBtn),
            Keysym::exclam if self.mode == AppMode::Mail => self.handle_hit(UiHit::SpamBtn),
            Keysym::F5 => self.handle_hit(UiHit::SyncBtn),
            Keysym::question => self.open_settings(SettingsPage::Shortcuts),
            _ => {}
        }
    }
}

/// Quotes a path for a .desktop `Exec=` key (Desktop Entry spec): paths with spaces or reserved
/// characters must be double-quoted with `"`, `` ` ``, `$` and `\` escaped; `%` is doubled.
fn desktop_exec_quote(path: &str) -> String {
    let escaped_pct = path.replace('%', "%%");
    let needs_quotes = escaped_pct.chars().any(|c| {
        c.is_whitespace()
            || matches!(
                c,
                '"' | '\''
                    | '\\'
                    | '>'
                    | '<'
                    | '~'
                    | '|'
                    | '&'
                    | ';'
                    | '$'
                    | '*'
                    | '?'
                    | '#'
                    | '('
                    | ')'
                    | '`'
            )
    });
    if !needs_quotes {
        return escaped_pct;
    }
    let mut out = String::from("\"");
    for c in escaped_pct.chars() {
        if matches!(c, '"' | '`' | '$' | '\\') {
            out.push('\\');
        }
        out.push(c);
    }
    out.push('"');
    // The string-level escape (`\\` → `\`) is applied before the quoting rules.
    out.replace('\\', "\\\\")
}

/// "24.12.2026", "24.12.26" or "2026-12-24".
fn parse_local_date(raw: &str) -> Option<NaiveDate> {
    let raw = raw.trim();
    // `%Y` would read the "26" of "24.12.26" as the year 26.
    let short_year = raw.rsplit('.').next().is_some_and(|y| y.len() == 2) && raw.contains('.');
    let fmt = if short_year {
        "%d.%m.%y"
    } else if raw.contains('-') {
        "%Y-%m-%d"
    } else {
        "%d.%m.%Y"
    };
    NaiveDate::parse_from_str(raw, fmt).ok()
}

/// A date and time as the user's language writes it in a text field ("24.12.2026 08:00",
/// "2026-12-24 08:00"); `parse_local_datetime` reads it back.
fn datetime_field_text(ndt: NaiveDateTime) -> String {
    format!(
        "{} {}",
        format_date(ndt.year(), ndt.month(), ndt.day()),
        ndt.format("%H:%M")
    )
}

/// "24.12.2026 08:00", "2026-12-24 08:00" or a bare date (midnight).
fn parse_local_datetime(raw: &str) -> Option<NaiveDateTime> {
    let raw = raw.trim();
    for fmt in ["%d.%m.%Y %H:%M", "%Y-%m-%d %H:%M", "%d.%m.%y %H:%M"] {
        if let Ok(dt) = NaiveDateTime::parse_from_str(raw, fmt) {
            return Some(dt);
        }
    }
    ["%d.%m.%Y", "%Y-%m-%d"]
        .iter()
        .find_map(|fmt| NaiveDate::parse_from_str(raw, fmt).ok())
        .and_then(|d| d.and_hms_opt(0, 0, 0))
}

/// Local wall-clock time → UTC, DST-safe. The old fallback treated times that are ambiguous
/// (autumn: 02:30 exists twice) or skipped (spring: 02:30 doesn't exist) as *UTC*, i.e. one or
/// two hours off. Ambiguous → the first occurrence; skipped → shifted past the gap.
fn local_to_utc(ndt: NaiveDateTime) -> chrono::DateTime<Utc> {
    use chrono::offset::LocalResult;
    match Local.from_local_datetime(&ndt) {
        LocalResult::Single(d) => d.with_timezone(&Utc),
        LocalResult::Ambiguous(first, _) => first.with_timezone(&Utc),
        LocalResult::None => Local
            .from_local_datetime(&(ndt + chrono::Duration::hours(1)))
            .earliest()
            .map(|d| d.with_timezone(&Utc))
            .unwrap_or_else(|| chrono::DateTime::from_naive_utc_and_offset(ndt, Utc)),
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
        // Whether this key goes to a text field / dialog, decided BEFORE handling it: a
        // single-letter shortcut that opens compose (c, r, …) must not auto-repeat into the
        // freshly focused field, and holding `d`/`e` must never delete/archive a mail per repeat.
        let typing = self.any_modal_open() || self.focus != FocusTarget::None;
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
        } else if typing
            && ((!self.modifiers.ctrl && !self.modifiers.alt) || ctrl_nav_repeatable)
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
                    if self.settings.open {
                        if self.settings.content_rect.contains(px, py) {
                            let delta = if vertical.discrete != 0 {
                                (vertical.discrete as f32) * 42.0 * bs
                            } else {
                                (vertical.absolute as f32) * 2.2 * bs
                            };
                            self.settings.scroll_by(delta);
                            self.dirty = true;
                        }
                        continue;
                    }
                    if self.compose.open
                        || self.account_modal.open
                        || self.move_modal.open
                        || self.folder_modal.open
                        || self.outbox_open
                        || self.event_modal.open
                        || self.contact_modal.open
                    {
                        continue;
                    }
                    let delta = if vertical.discrete != 0 {
                        (vertical.discrete as f32) * 42.0 * bs
                    } else {
                        (vertical.absolute as f32) * 2.2 * bs
                    };
                    if self.renderer.list_viewport.contains(px, py) {
                        match self.mode {
                            AppMode::Mail => {
                                self.list_scroll = (self.list_scroll + delta)
                                    .clamp(0.0, self.renderer.list_max_scroll);
                            }
                            AppMode::Calendar => {
                                self.cal_scroll_target = None;
                                self.cal_scroll = (self.cal_scroll + delta)
                                    .clamp(0.0, self.renderer.list_max_scroll);
                            }
                            AppMode::Contacts => {
                                self.contacts_scroll = (self.contacts_scroll + delta)
                                    .clamp(0.0, self.renderer.list_max_scroll);
                            }
                        }
                        self.dirty = true;
                    } else if self.mode == AppMode::Mail
                        && self.renderer.reader_viewport.contains(px, py)
                    {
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

    match cli.command {
        Some(CliCommand::Account { action }) => {
            std::process::exit(run_account_cli(action));
        }
        Some(CliCommand::Desktop { action }) => {
            std::process::exit(run_desktop_cli(action));
        }
        None => {}
    }

    let mailto_intent = cli.mailto_uri.as_deref().and_then(parse_mailto_uri);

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

    let today_now = Local::now().date_naive();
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
        last_sync: None,
        accounts: Vec::new(),
        account_configs: Vec::new(),
        account_colors: HashMap::new(),
        sig_picker: None,
        discover_rx: None,
        account_unread: HashMap::new(),
        folders: Vec::new(),
        counts: MailboxCounts::default(),
        mode: AppMode::Mail,
        selection: FolderSelection::UnifiedInbox,
        filter: ListFilter::All,
        messages: Vec::new(),
        list_limit: DEFAULT_LIST_LIMIT,
        older_exhausted: HashSet::new(),
        older_available: true,
        selected_id: None,
        selected_message: None,
        selected_idx: 0,
        multi_selected: HashSet::new(),
        multi_anchor: None,
        multi_cursor: None,
        undo: None,
        failed_drafts: Default::default(),
        compose_autosave: None,
        compose_goal_x: None,
        armed_delete: None,
        attach_picker: None,
        attach_picker_inline: false,
        save_job: None,
        print_job: None,
        spell: None,
        spell_enabled: !matches!(cfg.spell_lang.as_deref(), Some("off")),
        spell_lang: spell::default_lang(cfg.spell_lang.as_deref()),
        spell_error_shown: false,
        decrypted: HashMap::new(),
        decrypt_job: None,
        reminder_default: cfg.reminder_minutes,
        next_reminder_check: Instant::now(),
        settings: SettingsState::default(),
        notify_new_mail: cfg.notify_new_mail,
        sync_limit: cfg.sync_limit,
        events: Vec::new(),
        selected_event_id: None,
        cal_year: today_now.year(),
        cal_month: today_now.month(),
        cal_scroll: 0.0,
        cal_scroll_target: Some(today_now),
        cal_picked_day: None,
        contacts: Vec::new(),
        contact_filter: ContactFilter::All,
        selected_contact_id: None,
        contacts_scroll: 0.0,
        compact,
        search_input,
        quick_reply_input,
        compose: ComposeState::new(),
        account_modal: AccountModalState::new(),
        move_modal: MoveFolderModalState::new(),
        folder_modal: FolderModalState::new(),
        outbox: Vec::new(),
        outbox_open: false,
        next_outbox_flush: Instant::now() + OUTBOX_RETRY_INTERVAL,
        conversation: Vec::new(),
        conversation_for: None,
        store_revision: 0,
        event_modal: NewEventModalState::new(),
        contact_modal: NewContactModalState::new(),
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
    if let Some(draft) = read_compose_autosave() {
        // The previous session ended with an open compose window (crash, logout, kill).
        let account = app
            .accounts
            .iter()
            .find(|a| a.id == draft.account_id)
            .cloned();
        app.compose.restore_draft(&draft, account.as_ref());
        app.focus = FocusTarget::ComposeBody;
        app.set_status(t("mail.app.status.autosave_restored"));
    } else if let Some(intent) = mailto_intent {
        app.open_mailto_intent(&intent);
    }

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
        app.restore_failed_draft();
        app.tick_undo();
        app.autosave_compose();
        app.poll_attachment_picker();
        app.poll_sig_picker();
        app.poll_discovery();
        app.poll_save_job();
        app.poll_print_job();
        app.tick_spell();
        app.poll_decrypt_job();
        app.check_reminders();
        app.tick_outbox();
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
        app.ensure_conversation();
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

    // A delete/archive still inside its undo window is carried out now; give the worker a
    // moment to reach the server.
    if app.commit_undo() {
        app.worker.shutdown_after_queued(Duration::from_secs(10));
    } else {
        app.worker.shutdown();
    }
}

enum PickerResult {
    Picked(Vec<String>),
    Cancelled,
    Unavailable,
}

/// Runs zenity or kdialog (whichever exists) and returns the chosen files. Blocks: call it off
/// the UI thread.
fn run_native_file_picker(title: &str, multiple: bool) -> PickerResult {
    let zenity_title = format!("--title={title}");
    let mut zenity = vec!["--file-selection", "--separator=\n", zenity_title.as_str()];
    let mut kdialog = vec!["--getopenfilename", ".", "--title", title];
    if multiple {
        zenity.push("--multiple");
        kdialog.extend(["--multiple", "--separate-output"]);
    }
    let attempts: [(&str, &[&str]); 2] = [("zenity", &zenity), ("kdialog", &kdialog)];
    for (program, args) in attempts {
        let out = match Command::new(program)
            .args(args)
            .current_dir(std::env::var_os("HOME").unwrap_or_else(|| "/".into()))
            .stdin(std::process::Stdio::null())
            .output()
        {
            Ok(out) => out,
            // Not installed: try the next one.
            Err(_) => continue,
        };
        if !out.status.success() {
            return PickerResult::Cancelled;
        }
        let paths: Vec<String> = String::from_utf8_lossy(&out.stdout)
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .map(str::to_string)
            .collect();
        return if paths.is_empty() {
            PickerResult::Cancelled
        } else {
            PickerResult::Picked(paths)
        };
    }
    PickerResult::Unavailable
}

/// Whether a connection error is one the wizard explains with "check the server addresses"
/// (`wizard::explain_error`): then the server fields are opened. Looks at the raw error, not at
/// the translated explanation.
fn points_at_server_addresses(err: &str) -> bool {
    let lower = err.to_ascii_lowercase();
    let auth_failed = lower.contains("authenticationfailed")
        || lower.contains("invalid credentials")
        || lower.contains("login failed")
        || lower.contains("authentication failed");
    !auth_failed
        && (lower.contains("timed out")
            || lower.contains("timeout")
            || lower.contains("lookup")
            || lower.contains("resolve")
            || lower.contains("name or service not known"))
}

/// Notification title and body of an event reminder.
fn reminder_text(ev: &CalendarEvent, now: chrono::DateTime<Utc>) -> (String, String) {
    let mins = ((ev.start_at - now).num_seconds().max(0) + 59) / 60;
    let summary = if ev.start_at <= now {
        tf("mail.app.notify.reminder_now", &[("title", &ev.title)])
    } else {
        let mins = usize::try_from(mins.max(1)).unwrap_or(1);
        tnf("mail.app.notify.reminder_in", mins, &[("title", &ev.title)])
    };
    let start = ev.start_at.with_timezone(&Local);
    let end = ev.end_at.with_timezone(&Local);
    let mut body = format!(
        "{}–{}",
        format_time(start.hour(), start.minute()),
        format_time(end.hour(), end.minute())
    );
    if !ev.location.trim().is_empty() {
        body.push_str(&format!(" · {}", ev.location.trim()));
    }
    if ev.meeting_url.is_some() {
        body.push_str(" · ");
        body.push_str(&t("mail.app.notify.online_meeting"));
    }
    (summary, body)
}

fn compose_autosave_path() -> PathBuf {
    AppConfig::default_data_dir().join("compose-autosave.json")
}

/// Private (0600), atomically replaced snapshot of the open compose window.
fn write_compose_autosave(draft: &OutgoingDraft) -> std::io::Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let path = compose_autosave_path();
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let tmp = path.with_extension("json.tmp");
    let json = serde_json::to_vec(draft).map_err(std::io::Error::other)?;
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&tmp)?;
    f.write_all(&json)?;
    f.sync_all()?;
    std::fs::rename(tmp, path)
}

fn read_compose_autosave() -> Option<OutgoingDraft> {
    let raw = std::fs::read(compose_autosave_path()).ok()?;
    serde_json::from_slice::<OutgoingDraft>(&raw)
        .ok()
        .filter(OutgoingDraft::has_content)
}

fn remove_compose_autosave() {
    let _ = std::fs::remove_file(compose_autosave_path());
}

/// Writes the browser preview to a fresh, private (0600) file in `$XDG_RUNTIME_DIR` (a 0700
/// tmpfs) instead of a fixed name in the world-writable /tmp, where other local users could
/// read it or pre-create it as a symlink.
fn write_private_preview(html: &str) -> std::io::Result<PathBuf> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let base = std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .filter(|p| p.is_dir())
        .unwrap_or_else(std::env::temp_dir);
    let dir = base.join("vexel-mail");
    std::fs::create_dir_all(&dir)?;
    // Previews are one-shot: remove the earlier ones.
    if let Ok(entries) = std::fs::read_dir(&dir) {
        for e in entries.flatten() {
            let _ = std::fs::remove_file(e.path());
        }
    }
    let path = dir.join(format!("preview-{}.html", uuid::Uuid::new_v4().simple()));
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&path)?;
    f.write_all(html.as_bytes())?;
    Ok(path)
}

#[cfg(test)]
mod tests {
    #[test]
    fn local_datetimes_parse() {
        use chrono::NaiveDate;
        let d = NaiveDate::from_ymd_opt(2026, 12, 24).unwrap();
        assert_eq!(
            super::parse_local_datetime(" 24.12.2026 08:30 "),
            d.and_hms_opt(8, 30, 0)
        );
        assert_eq!(
            super::parse_local_datetime("2026-12-24 08:30"),
            d.and_hms_opt(8, 30, 0)
        );
        assert_eq!(
            super::parse_local_datetime("24.12.2026"),
            d.and_hms_opt(0, 0, 0)
        );
        assert_eq!(super::parse_local_datetime("morgen"), None);
    }

    #[test]
    fn reminder_texts() {
        use vexel_mail_core::{CalendarEvent, EventResponseStatus};
        let now = chrono::Utc::now();
        let ev = CalendarEvent {
            id: "e".into(),
            account_id: "a".into(),
            remote_id: String::new(),
            title: "Review".into(),
            start_at: now + chrono::Duration::seconds(14 * 60 + 30),
            end_at: now + chrono::Duration::minutes(45),
            location: "Raum B2".into(),
            organizer_name: String::new(),
            organizer_email: String::new(),
            is_all_day: false,
            response_status: EventResponseStatus::Accepted,
            body_preview: String::new(),
            meeting_url: None,
            reminder_minutes: None,
        };
        vexel_mail_core::i18n::set_locale("de");
        let (summary, body) = super::reminder_text(&ev, now);
        assert_eq!(summary, "In 15 Minuten: Review");
        assert!(body.ends_with(" · Raum B2"), "{body}");
        assert_eq!(
            ev.reminder_at(15),
            Some(ev.start_at - chrono::Duration::minutes(15))
        );
        let off = CalendarEvent {
            reminder_minutes: Some(-1),
            ..ev.clone()
        };
        assert_eq!(off.reminder_at(15), None);
        let (summary, _) = super::reminder_text(&ev, ev.start_at);
        assert_eq!(summary, "Jetzt: Review");
    }

    use super::*;

    #[test]
    fn event_dates_in_german_or_iso_form() {
        let d = NaiveDate::from_ymd_opt(2026, 12, 24).unwrap();
        assert_eq!(parse_local_date("24.12.2026"), Some(d));
        assert_eq!(parse_local_date(" 24.12.26 "), Some(d));
        assert_eq!(parse_local_date("2026-12-24"), Some(d));
        assert_eq!(parse_local_date("24.12."), None);
        assert_eq!(parse_local_date("morgen"), None);
    }

    #[test]
    fn desktop_entry_gets_the_exec_path() {
        assert!(DESKTOP_ENTRY_TEMPLATE.contains(DESKTOP_ENTRY_EXEC));
        let entry = desktop_entry("/opt/vm");
        assert!(entry.contains("\nExec=/opt/vm %u\n"), "{entry}");
        assert!(entry.contains("\nComment[de]="), "{entry}");
    }

    #[test]
    fn server_address_errors_are_recognised() {
        assert!(points_at_server_addresses(
            "backend error: connection timed out"
        ));
        assert!(points_at_server_addresses(
            "failed to lookup address information"
        ));
        assert!(!points_at_server_addresses(
            "NO [AUTHENTICATIONFAILED] Invalid credentials"
        ));
        assert!(!points_at_server_addresses("connection refused"));
    }

    #[test]
    fn desktop_exec_paths_are_quoted() {
        assert_eq!(
            desktop_exec_quote("/usr/bin/vexel-mail"),
            "/usr/bin/vexel-mail"
        );
        assert_eq!(
            desktop_exec_quote("/home/a b/vexel-mail"),
            "\"/home/a b/vexel-mail\""
        );
        assert_eq!(desktop_exec_quote("/opt/100%/vm"), "/opt/100%%/vm");
        assert_eq!(desktop_exec_quote("/x/$y"), "\"/x/\\\\$y\"");
    }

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
