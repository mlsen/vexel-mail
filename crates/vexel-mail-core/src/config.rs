use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::error::{CoreError, Result};
use crate::i18n::tf;
use crate::model::{Account, ProtocolKind};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TlsMode {
    #[default]
    ImplicitTls,
    StartTls,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ImapAuthMode {
    #[default]
    Password,
    /// OAuth2 bearer token (`XOAUTH2` SASL mechanism for Gmail, Outlook.com, etc.).
    Xoauth2,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AccountConfig {
    pub id: String,
    pub name: String,
    pub email: String,
    pub protocol: ProtocolKind,
    #[serde(default)]
    pub username: Option<String>,
    #[serde(default)]
    pub password_cmd: Option<String>,
    #[serde(default)]
    pub imap_host: Option<String>,
    #[serde(default)]
    pub imap_port: Option<u16>,
    #[serde(default)]
    pub imap_tls: Option<TlsMode>,
    #[serde(default)]
    pub imap_auth: Option<ImapAuthMode>,
    #[serde(default)]
    pub smtp_host: Option<String>,
    #[serde(default)]
    pub smtp_port: Option<u16>,
    #[serde(default)]
    pub smtp_tls: Option<TlsMode>,
    #[serde(default)]
    pub tenant_id: Option<String>,
    #[serde(default)]
    pub client_id: Option<String>,
    #[serde(default)]
    pub signature: Option<String>,
    /// Address replies to this account's mails should go to (`Reply-To`), if not the
    /// account address itself.
    #[serde(default)]
    pub reply_to: Option<String>,
    /// CalDAV calendar (or DAV root) of an IMAP account, e.g.
    /// `https://cloud.example.de/remote.php/dav/`; same login as IMAP.
    #[serde(default)]
    pub caldav_url: Option<String>,
    /// OpenPGP / S/MIME for this account: `pgp` or `smime`, optionally `:<key id>` (default:
    /// the account address). Keys/certificates come from GnuPG (`gpg` / `gpgsm`).
    #[serde(default)]
    pub crypto: Option<String>,
    /// HTML signature file (images next to it or with absolute paths are embedded).
    #[serde(default)]
    pub signature_html_file: Option<String>,
    /// CardDAV address book (or DAV root) of an IMAP account.
    #[serde(default)]
    pub carddav_url: Option<String>,
    /// Name in the From of sent mails; unset: `name` (older configs used it for both).
    #[serde(default)]
    pub sender_name: Option<String>,
    /// Colour of the account in the app (`mauve`, `blue`, `yellow`, `green`, `red`); unset:
    /// by its position in the list.
    #[serde(default)]
    pub color: Option<String>,
}

impl AccountConfig {
    pub fn new_imap(
        id: impl Into<String>,
        name: impl Into<String>,
        email: impl Into<String>,
        imap_host: impl Into<String>,
        imap_port: u16,
        smtp_host: impl Into<String>,
        smtp_port: u16,
    ) -> Self {
        let email_s = email.into();
        let imap_tls = if imap_port == 143 {
            TlsMode::StartTls
        } else {
            TlsMode::ImplicitTls
        };
        let smtp_tls = if smtp_port == 465 {
            TlsMode::ImplicitTls
        } else {
            TlsMode::StartTls
        };
        Self {
            id: id.into(),
            name: name.into(),
            username: Some(email_s.clone()),
            email: email_s,
            protocol: ProtocolKind::Imap,
            password_cmd: None,
            imap_host: Some(imap_host.into()),
            imap_port: Some(imap_port),
            imap_tls: Some(imap_tls),
            imap_auth: None,
            smtp_host: Some(smtp_host.into()),
            smtp_port: Some(smtp_port),
            smtp_tls: Some(smtp_tls),
            tenant_id: None,
            client_id: None,
            signature: None,
            reply_to: None,
            caldav_url: None,
            signature_html_file: None,
            crypto: None,
            carddav_url: None,
            sender_name: None,
            color: None,
        }
    }

    pub fn new_exchange365(
        id: impl Into<String>,
        name: impl Into<String>,
        email: impl Into<String>,
        tenant_id: impl Into<String>,
        client_id: impl Into<String>,
    ) -> Self {
        let email_s = email.into();
        let tenant = tenant_id.into();
        Self {
            id: id.into(),
            name: name.into(),
            username: Some(email_s.clone()),
            email: email_s,
            protocol: ProtocolKind::Exchange365,
            password_cmd: None,
            imap_host: None,
            imap_port: None,
            imap_tls: None,
            imap_auth: None,
            smtp_host: None,
            smtp_port: None,
            smtp_tls: None,
            tenant_id: Some(if tenant.trim().is_empty() {
                "common".into()
            } else {
                tenant
            }),
            client_id: Some(client_id.into()),
            signature: None,
            reply_to: None,
            caldav_url: None,
            signature_html_file: None,
            crypto: None,
            carddav_url: None,
            sender_name: None,
            color: None,
        }
    }

    /// Display name in the From header.
    pub fn sender_display_name(&self) -> &str {
        self.sender_name
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(self.name.trim())
    }

    pub fn effective_tenant_id(&self) -> &str {
        self.tenant_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("common")
    }

    pub fn effective_username(&self) -> &str {
        self.username
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or(&self.email)
    }

    pub fn effective_imap_port(&self) -> u16 {
        self.imap_port.unwrap_or(993)
    }

    pub fn effective_imap_tls(&self) -> TlsMode {
        self.imap_tls.unwrap_or_else(|| {
            if self.effective_imap_port() == 143 {
                TlsMode::StartTls
            } else {
                TlsMode::ImplicitTls
            }
        })
    }

    pub fn effective_imap_auth(&self) -> ImapAuthMode {
        self.imap_auth.unwrap_or(ImapAuthMode::Password)
    }

    pub fn effective_smtp_port(&self) -> u16 {
        self.smtp_port.unwrap_or(587)
    }

    pub fn effective_smtp_tls(&self) -> TlsMode {
        self.smtp_tls.unwrap_or_else(|| {
            if self.effective_smtp_port() == 465 {
                TlsMode::ImplicitTls
            } else {
                TlsMode::StartTls
            }
        })
    }

    pub fn to_account(&self) -> Account {
        let host = match self.protocol {
            ProtocolKind::Imap => format!(
                "{}:{}",
                self.imap_host.as_deref().unwrap_or("localhost"),
                self.effective_imap_port()
            ),
            ProtocolKind::Exchange365 => "graph.microsoft.com".into(),
            ProtocolKind::ExchangeOnPrem => self
                .imap_host
                .clone()
                .unwrap_or_else(|| "exchange.local".into()),
        };
        Account {
            id: self.id.clone(),
            name: self.name.clone(),
            email: self.email.clone(),
            protocol: self.protocol,
            host,
            enabled: true,
        }
    }
}

/// Suggests sensible IMAP/SMTP host defaults from an email address (e.g. `user@mailbox.org`).
pub fn guess_imap_smtp_hosts(email: &str) -> (String, u16, String, u16) {
    let domain = email
        .split('@')
        .nth(1)
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    match domain.as_str() {
        "gmail.com" | "googlemail.com" => {
            ("imap.gmail.com".into(), 993, "smtp.gmail.com".into(), 587)
        }
        "mailbox.org" => (
            "imap.mailbox.org".into(),
            993,
            "smtp.mailbox.org".into(),
            587,
        ),
        "posteo.de" | "posteo.net" | "posteo.org" => {
            ("posteo.de".into(), 993, "posteo.de".into(), 587)
        }
        "fastmail.com" | "fastmail.fm" => (
            "imap.fastmail.com".into(),
            993,
            "smtp.fastmail.com".into(),
            465,
        ),
        "gmx.de" | "gmx.net" => ("imap.gmx.net".into(), 993, "mail.gmx.net".into(), 587),
        "web.de" => ("imap.web.de".into(), 993, "smtp.web.de".into(), 587),
        "icloud.com" | "me.com" => (
            "imap.mail.me.com".into(),
            993,
            "smtp.mail.me.com".into(),
            587,
        ),
        "" => (String::new(), 993, String::new(), 587),
        d => (format!("imap.{d}"), 993, format!("smtp.{d}"), 587),
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AppConfig {
    /// Colour scheme (`frappe`, `macchiato`, `mocha`, `latte`); unset: follow VEXEL DE (or
    /// Frappé outside of it).
    #[serde(default)]
    pub theme: Option<String>,
    /// UI density (`comfortable` or `compact`).
    #[serde(default = "default_density")]
    pub density: String,
    /// Optional custom path for the SQLite cache database.
    #[serde(default)]
    pub db_path: Option<PathBuf>,
    /// Maximum messages to fetch per folder during initial sync.
    #[serde(default = "default_sync_limit")]
    pub sync_limit: usize,
    /// Default reminder (minutes before a calendar event); negative turns reminders off.
    /// Exchange events bring their own Outlook setting.
    #[serde(default = "default_reminder_minutes")]
    pub reminder_minutes: i64,
    /// Configured mail accounts.
    /// Spell check language for compose (`de_DE`, `en_US`, …; `off` disables it). Default:
    /// the language of the interface.
    #[serde(default)]
    pub spell_lang: Option<String>,
    /// Desktop notification when a sync brings new mail.
    #[serde(default = "default_true")]
    pub notify_new_mail: bool,
    /// Entra ID app (client) ID for "Mit Microsoft anmelden" (e.g. set by the organisation);
    /// unset: the one VEXEL Mail was built with (`VEXEL_MAIL_M365_CLIENT_ID`), if any.
    #[serde(default)]
    pub m365_client_id: Option<String>,
    /// Sender email addresses whose remote images load automatically in the reader.
    #[serde(default)]
    pub allowed_image_senders: Vec<String>,
    /// Custom left sidebar width (logical px at 1x scale).
    #[serde(default)]
    pub sidebar_width: Option<f32>,
    /// Custom message list width (logical px at 1x scale).
    #[serde(default)]
    pub list_width: Option<f32>,
    /// Seconds to wait before actually transmitting a sent email so the user can click Undo
    /// (`0` disables the delay).
    #[serde(default = "default_undo_send_secs")]
    pub undo_send_secs: u64,
    /// Group messages belonging to the same conversation into one row in the mail list.
    #[serde(default)]
    pub group_threads: bool,
    /// Local automatic filter rules, applied once to each mail that arrives unread in an
    /// inbox. Per mail, the first enabled rule that matches applies; later ones are skipped.
    #[serde(default)]
    pub rules: Vec<MailRule>,
    /// Accounts whose events the calendar hides.
    #[serde(default)]
    pub hidden_calendar_accounts: Vec<String>,
    #[serde(default)]
    pub accounts: Vec<AccountConfig>,
}

/// Local filter rule evaluated on newly synced inbox mail (configured in `config.toml`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MailRule {
    /// Label for logs; optional, so a rule written by hand without one still parses.
    #[serde(default)]
    pub name: String,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default)]
    pub account_id: Option<String>,
    #[serde(default)]
    pub from_contains: Option<String>,
    #[serde(default)]
    pub subject_contains: Option<String>,
    #[serde(default)]
    pub mark_read: bool,
    #[serde(default)]
    pub flag: bool,
    /// Target folder role (`archive`, `trash`, `spam`) or custom folder name.
    #[serde(default)]
    pub move_to_folder: Option<String>,
}

impl MailRule {
    /// Returns true if this rule is enabled, has at least one condition, and matches `msg`.
    pub fn matches(&self, msg: &crate::model::Message) -> bool {
        if !self.enabled {
            return false;
        }
        if let Some(ref acc) = self.account_id {
            if !acc.trim().is_empty() && msg.account_id != acc.trim() {
                return false;
            }
        }
        let from_cond = self
            .from_contains
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let subj_cond = self
            .subject_contains
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        if from_cond.is_none() && subj_cond.is_none() {
            return false;
        }
        if let Some(needle) = from_cond {
            let n = needle.to_lowercase();
            let hay = format!("{} {}", msg.sender_name, msg.sender_email).to_lowercase();
            if !hay.contains(&n) {
                return false;
            }
        }
        if let Some(needle) = subj_cond {
            if !msg.subject.to_lowercase().contains(&needle.to_lowercase()) {
                return false;
            }
        }
        true
    }
}

impl AppConfig {
    /// Client ID used when the account dialog leaves it empty.
    pub fn default_m365_client_id(&self) -> Option<String> {
        self.m365_client_id
            .as_deref()
            .or(option_env!("VEXEL_MAIL_M365_CLIENT_ID"))
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    }

    pub fn is_image_sender_allowed(&self, email: &str) -> bool {
        image_sender_listed(&self.allowed_image_senders, email)
    }

    pub fn allow_image_sender(&mut self, email: &str) -> bool {
        add_image_sender(&mut self.allowed_image_senders, email)
    }
}

/// Whether `email` is in a list of senders whose remote images load automatically.
pub fn image_sender_listed(list: &[String], email: &str) -> bool {
    let needle = email.trim();
    !needle.is_empty() && list.iter().any(|s| s.trim().eq_ignore_ascii_case(needle))
}

/// Adds `email` (normalised) to such a list; `false` if it was empty or already there.
pub fn add_image_sender(list: &mut Vec<String>, email: &str) -> bool {
    let clean = email.trim().to_ascii_lowercase();
    if clean.is_empty() || image_sender_listed(list, &clean) {
        return false;
    }
    list.push(clean);
    true
}

fn default_true() -> bool {
    true
}

fn default_reminder_minutes() -> i64 {
    15
}

fn default_density() -> String {
    "comfortable".to_string()
}

fn default_sync_limit() -> usize {
    50
}

fn default_undo_send_secs() -> u64 {
    7
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            theme: None,
            density: default_density(),
            db_path: None,
            sync_limit: default_sync_limit(),
            reminder_minutes: default_reminder_minutes(),
            spell_lang: None,
            notify_new_mail: true,
            m365_client_id: None,
            allowed_image_senders: Vec::new(),
            sidebar_width: None,
            list_width: None,
            undo_send_secs: default_undo_send_secs(),
            group_threads: false,
            rules: Vec::new(),
            hidden_calendar_accounts: Vec::new(),
            accounts: Vec::new(),
        }
    }
}

impl AppConfig {
    pub fn default_config_path() -> PathBuf {
        if let Ok(xdg) = std::env::var("XDG_CONFIG_HOME") {
            if !xdg.trim().is_empty() {
                return PathBuf::from(xdg).join("vexel-mail").join("config.toml");
            }
        }
        let home = std::env::var("HOME").unwrap_or_else(|_| ".".into());
        PathBuf::from(home)
            .join(".config")
            .join("vexel-mail")
            .join("config.toml")
    }

    pub fn default_data_dir() -> PathBuf {
        if let Ok(xdg) = std::env::var("XDG_DATA_HOME") {
            if !xdg.trim().is_empty() {
                return PathBuf::from(xdg).join("vexel-mail");
            }
        }
        let home = std::env::var("HOME").unwrap_or_else(|_| ".".into());
        PathBuf::from(home)
            .join(".local")
            .join("share")
            .join("vexel-mail")
    }

    pub fn resolved_db_path(&self) -> PathBuf {
        self.db_path
            .clone()
            .unwrap_or_else(|| Self::default_data_dir().join("cache.db"))
    }

    pub fn attachments_dir(&self) -> PathBuf {
        Self::default_data_dir().join("attachments")
    }

    /// Loads the config for reading. A missing or unparsable file yields the default (an
    /// unparsable one is logged). Never use the result to write the config back: see
    /// [`AppConfig::load_for_update`].
    pub fn load_or_default() -> Self {
        let path = Self::default_config_path();
        match Self::load_from(&path) {
            Ok(cfg) => cfg,
            Err(CoreError::Io(e)) if e.kind() == std::io::ErrorKind::NotFound => Self::default(),
            Err(err) => {
                tracing::warn!(path = %path.display(), error = %err, "config unreadable, using defaults");
                Self::default()
            }
        }
    }

    /// Loads the config for a read-modify-write cycle. Only a missing file yields the default;
    /// a parse error is returned, so a typo in `config.toml` can never cause the file (and all
    /// other accounts in it) to be overwritten with a single-account default config.
    pub fn load_for_update() -> Result<Self> {
        let path = Self::default_config_path();
        match Self::load_from(&path) {
            Ok(cfg) => Ok(cfg),
            Err(CoreError::Io(e)) if e.kind() == std::io::ErrorKind::NotFound => {
                Ok(Self::default())
            }
            Err(err) => Err(CoreError::Backend(tf(
                "mail.core.config.unreadable",
                &[
                    ("path", &path.display().to_string()),
                    ("err", &err.to_string()),
                ],
            ))),
        }
    }

    pub fn load_from(path: &Path) -> Result<Self> {
        let raw = fs::read_to_string(path)?;
        let cfg: Self = toml::from_str(&raw)?;
        Ok(cfg)
    }

    pub fn save_default(&self) -> Result<()> {
        self.save_to(&Self::default_config_path())
    }

    pub fn save_to(&self, path: &Path) -> Result<()> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let raw = toml::to_string_pretty(self)?;
        write_atomic(path, raw.as_bytes(), 0o600)?;
        Ok(())
    }

    pub fn upsert_account_config(&mut self, acc: AccountConfig) {
        if let Some(existing) = self.accounts.iter_mut().find(|a| a.id == acc.id) {
            *existing = acc;
        } else {
            self.accounts.push(acc);
        }
    }

    pub fn remove_account_config(&mut self, id: &str) -> bool {
        let before = self.accounts.len();
        self.accounts.retain(|a| a.id != id);
        self.accounts.len() != before
    }
}

/// Writes `data` to `path` atomically: a temp file in the same directory (created with `mode`,
/// so secrets are never world-readable, not even briefly) is fsynced and renamed over the
/// target. A crash mid-write leaves the old file intact instead of a truncated one.
pub(crate) fn write_atomic(path: &Path, data: &[u8], mode: u32) -> Result<()> {
    use std::io::Write;
    #[cfg(unix)]
    use std::os::unix::fs::OpenOptionsExt;

    let dir = path.parent().unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(dir)?;
    let file_name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "file".into());
    let tmp = dir.join(format!(".{file_name}.tmp-{}", std::process::id()));
    let mut opts = fs::OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    opts.mode(mode);
    #[cfg(not(unix))]
    let _ = mode;
    let res = (|| {
        let mut f = opts.open(&tmp)?;
        f.write_all(data)?;
        f.sync_all()?;
        fs::rename(&tmp, path)
    })();
    if res.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    res.map_err(Into::into)
}

#[cfg(test)]
mod atomic_write_tests {
    use super::*;

    #[test]
    fn write_atomic_replaces_content_with_private_mode() {
        let dir = std::env::temp_dir().join(format!("vexel-mail-test-{}", uuid::Uuid::new_v4()));
        let path = dir.join("secrets.toml");
        write_atomic(&path, b"a = 1\n", 0o600).unwrap();
        write_atomic(&path, b"a = 2\n", 0o600).unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "a = 2\n");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
        // No temp files left behind.
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 1);
        let _ = fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod rule_and_sender_tests {
    use super::*;

    #[test]
    fn a_hand_written_rule_without_name_still_parses() {
        let cfg: AppConfig = toml::from_str(
            r#"
            [[rules]]
            from_contains = "newsletter@"
            mark_read = true
            "#,
        )
        .unwrap();
        assert_eq!(cfg.rules.len(), 1);
        assert!(cfg.rules[0].enabled && cfg.rules[0].mark_read);
        assert!(cfg.rules[0].name.is_empty());
    }

    #[test]
    fn image_senders_are_matched_case_insensitively_and_not_duplicated() {
        let mut list = Vec::new();
        assert!(add_image_sender(&mut list, " News@Example.org "));
        assert!(!add_image_sender(&mut list, "news@example.org"));
        assert!(!add_image_sender(&mut list, "  "));
        assert!(image_sender_listed(&list, "NEWS@example.ORG"));
        assert!(!image_sender_listed(&list, "other@example.org"));
        assert_eq!(list, vec!["news@example.org".to_string()]);
    }
}
