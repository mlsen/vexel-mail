use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::error::Result;
use crate::model::{Account, ProtocolKind};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TlsMode {
    #[default]
    ImplicitTls,
    StartTls,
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
            smtp_host: Some(smtp_host.into()),
            smtp_port: Some(smtp_port),
            smtp_tls: Some(smtp_tls),
            tenant_id: None,
            client_id: None,
            signature: None,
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
        }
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
    /// Optional theme override when running outside VEXEL DE (`frappe`, `macchiato`, `mocha`, `latte`).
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
    /// Configured mail accounts.
    #[serde(default)]
    pub accounts: Vec<AccountConfig>,
}

fn default_density() -> String {
    "comfortable".to_string()
}

fn default_sync_limit() -> usize {
    50
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            theme: None,
            density: default_density(),
            db_path: None,
            sync_limit: default_sync_limit(),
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

    pub fn load_or_default() -> Self {
        let path = Self::default_config_path();
        Self::load_from(&path).unwrap_or_default()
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
        fs::write(path, raw)?;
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
