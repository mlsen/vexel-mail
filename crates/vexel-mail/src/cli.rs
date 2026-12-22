use std::io::{self, Write};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::AtomicBool;

use clap::{Parser, Subcommand};
use vexel_mail_core::i18n::{t, tf};
use vexel_mail_core::{
    delete_token_bundle, fetch_profile, guess_imap_smtp_hosts, login_pkce_loopback,
    poll_device_code, save_token_bundle, start_device_code, AccountConfig, AppConfig,
    CredentialStore, GraphBackend, ImapBackend, MailStore, ProtocolKind, SecretStorageKind,
};

#[derive(Debug, Parser)]
#[command(
    name = "vexel-mail",
    about = "VEXEL Mail — Lightweight Wayland Mail Client (IMAP, Microsoft 365)"
)]
pub(crate) struct Cli {
    /// Theme override when running standalone (frappe, macchiato, mocha, latte)
    #[arg(long)]
    pub(crate) theme: Option<String>,

    /// Path to SQLite cache database (defaults to ~/.local/share/vexel-mail/cache.db)
    #[arg(long)]
    pub(crate) db: Option<PathBuf>,

    /// Start in compact density mode
    #[arg(long)]
    pub(crate) compact: bool,

    /// Force demo data mode (uses an isolated in-memory/temp cache)
    #[arg(long)]
    pub(crate) demo: bool,

    /// Optional mailto: URI (e.g. `mailto:user@example.com?subject=Hi`)
    pub(crate) mailto_uri: Option<String>,

    #[command(subcommand)]
    pub(crate) command: Option<CliCommand>,
}

#[derive(Debug, Subcommand)]
pub(crate) enum CliCommand {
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
    /// Run headless background sync daemon (IMAP IDLE, scheduled sends, reminders & notifications)
    Daemon,
}

#[derive(Debug, Subcommand)]
pub(crate) enum DesktopCommand {
    /// Install ~/.local/share/applications/vexel-mail.desktop, icon & mailto: handler
    Install {
        /// Optional explicit executable path (defaults to current executable)
        #[arg(long)]
        exec: Option<String>,
    },
}

const EMBEDDED_SVG_ICON: &str = include_str!("../../../assets/vexel-mail.svg");
/// The shipped desktop entry (English with `[de]` variants), run as `vexel-mail %u`.
pub(crate) const DESKTOP_ENTRY_TEMPLATE: &str = include_str!("../../../assets/vexel-mail.desktop");
pub(crate) const DESKTOP_ENTRY_EXEC: &str = "Exec=vexel-mail %u";

/// The desktop entry for `desktop install`, starting `exec` (already quoted for `Exec=`).
pub(crate) fn desktop_entry(exec: &str) -> String {
    DESKTOP_ENTRY_TEMPLATE.replace(DESKTOP_ENTRY_EXEC, &format!("Exec={exec} %u"))
}

pub(crate) fn run_desktop_cli(action: DesktopCommand) -> i32 {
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
pub(crate) enum AccountCommand {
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

pub(crate) fn slugify_account_id(email: &str) -> String {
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

pub(crate) fn parse_host_port(raw: &str, default_port: u16) -> (String, u16) {
    let trimmed = raw.trim();
    if let Some((h, p)) = trimmed.rsplit_once(':') {
        if let Ok(port) = p.parse::<u16>() {
            return (h.trim().to_string(), port);
        }
    }
    (trimmed.to_string(), default_port)
}

pub(crate) fn run_account_cli(action: AccountCommand) -> i32 {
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
                match read_password_line() {
                    Ok(pw) => pw,
                    Err(_) => {
                        eprintln!("{}", t("mail.app.cli.password_read_failed"));
                        return 1;
                    }
                }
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

/// Reads one line from stdin; on a terminal the typed password is not echoed (and so does
/// not end up on screen or in the scrollback).
fn read_password_line() -> io::Result<String> {
    let fd = libc::STDIN_FILENO;
    // SAFETY: an all-zero termios is a valid buffer for tcgetattr to fill.
    let mut shown: libc::termios = unsafe { std::mem::zeroed() };
    // SAFETY: `shown` is valid for writes; fails (not a terminal) for pipes and files.
    let is_tty = unsafe { libc::tcgetattr(fd, &mut shown) } == 0;
    if is_tty {
        let mut hidden = shown;
        hidden.c_lflag &= !libc::ECHO;
        // The Enter still moves to the next line.
        hidden.c_lflag |= libc::ECHONL;
        // SAFETY: `hidden` is a termios read from this descriptor.
        unsafe { libc::tcsetattr(fd, libc::TCSANOW, &hidden) };
    }
    let mut line = String::new();
    let read = io::stdin().read_line(&mut line);
    if is_tty {
        // SAFETY: restores what tcgetattr returned.
        unsafe { libc::tcsetattr(fd, libc::TCSANOW, &shown) };
    }
    read.map(|_| line.trim_end_matches(['\r', '\n']).to_string())
}

/// Quotes a path for a .desktop `Exec=` key (Desktop Entry spec): paths with spaces or reserved
/// characters must be double-quoted with `"`, `` ` ``, `$` and `\` escaped; `%` is doubled.
pub(crate) fn desktop_exec_quote(path: &str) -> String {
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

#[cfg(test)]
mod tests {
    use super::{desktop_entry, desktop_exec_quote, DESKTOP_ENTRY_EXEC, DESKTOP_ENTRY_TEMPLATE};

    #[test]
    fn desktop_entry_gets_the_exec_path() {
        assert!(DESKTOP_ENTRY_TEMPLATE.contains(DESKTOP_ENTRY_EXEC));
        let entry = desktop_entry("/opt/vm");
        assert!(entry.contains("\nExec=/opt/vm %u\n"), "{entry}");
        assert!(entry.contains("\nComment[de]="), "{entry}");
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
}
