use chrono::{DateTime, Local, Utc};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProtocolKind {
    Imap,
    Exchange365,
    ExchangeOnPrem,
}

impl ProtocolKind {
    pub fn badge_label(self) -> &'static str {
        match self {
            Self::Imap => "IMAP",
            Self::Exchange365 => "M365",
            Self::ExchangeOnPrem => "EWS",
        }
    }

    pub fn as_db_str(self) -> &'static str {
        match self {
            Self::Imap => "imap",
            Self::Exchange365 => "exchange365",
            Self::ExchangeOnPrem => "exchange_on_prem",
        }
    }

    pub fn from_db_str(s: &str) -> Self {
        match s {
            "exchange365" => Self::Exchange365,
            "exchange_on_prem" => Self::ExchangeOnPrem,
            _ => Self::Imap,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Account {
    pub id: String,
    pub name: String,
    pub email: String,
    pub protocol: ProtocolKind,
    pub host: String,
    pub enabled: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FolderRole {
    Inbox,
    Sent,
    Drafts,
    Archive,
    Trash,
    Spam,
    Custom,
}

impl FolderRole {
    pub fn as_db_str(self) -> &'static str {
        match self {
            Self::Inbox => "inbox",
            Self::Sent => "sent",
            Self::Drafts => "drafts",
            Self::Archive => "archive",
            Self::Trash => "trash",
            Self::Spam => "spam",
            Self::Custom => "custom",
        }
    }

    pub fn from_db_str(s: &str) -> Self {
        match s {
            "inbox" => Self::Inbox,
            "sent" => Self::Sent,
            "drafts" => Self::Drafts,
            "archive" => Self::Archive,
            "trash" => Self::Trash,
            "spam" => Self::Spam,
            _ => Self::Custom,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Folder {
    pub id: String,
    pub account_id: String,
    pub name: String,
    /// Exact protocol-level mailbox name (e.g. `INBOX`, `INBOX.Sent`, `[Gmail]/All Mail`).
    #[serde(default)]
    pub remote_name: String,
    pub role: FolderRole,
    pub unread_count: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Attachment {
    pub id: String,
    pub filename: String,
    pub mime_type: String,
    pub size_bytes: u64,
    #[serde(default)]
    pub local_path: Option<String>,
}

impl Attachment {
    pub fn formatted_size(&self) -> String {
        if self.size_bytes >= 1_048_576 {
            format!("{:.1} MB", self.size_bytes as f64 / 1_048_576.0)
        } else if self.size_bytes >= 1024 {
            format!("{} KB", self.size_bytes / 1024)
        } else {
            format!("{} B", self.size_bytes)
        }
    }
}

/// Optional calendar invite summary attached to a mail (bridge for future CalendarBackend).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MeetingInvite {
    pub title: String,
    pub when_label: String,
    pub location: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Message {
    pub id: String,
    pub account_id: String,
    pub account_protocol: ProtocolKind,
    pub folder_id: String,
    pub folder_role: FolderRole,
    pub remote_uid: String,
    pub sender_name: String,
    pub sender_email: String,
    pub recipients: Vec<String>,
    pub subject: String,
    pub snippet: String,
    pub body_text: String,
    #[serde(default)]
    pub body_html: Option<String>,
    pub received_at: DateTime<Utc>,
    pub unread: bool,
    pub flagged: bool,
    pub attachments: Vec<Attachment>,
    pub invite: Option<MeetingInvite>,
}

impl Message {
    pub fn sender_initials(&self) -> String {
        let mut chars = self
            .sender_name
            .split_whitespace()
            .filter_map(|w| w.chars().next())
            .take(2)
            .collect::<String>()
            .to_uppercase();
        if chars.is_empty() {
            chars = self
                .sender_email
                .chars()
                .take(2)
                .collect::<String>()
                .to_uppercase();
        }
        chars
    }

    pub fn formatted_time(&self) -> String {
        let local = self.received_at.with_timezone(&Local);
        let today = Local::now().date_naive();
        let d = local.date_naive();
        if d == today {
            local.format("%H:%M").to_string()
        } else if today.signed_duration_since(d).num_days() == 1 {
            "Gestern".to_string()
        } else {
            local.format("%d.%m.").to_string()
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OutgoingDraft {
    pub account_id: String,
    pub to: Vec<String>,
    pub cc: Vec<String>,
    pub subject: String,
    pub body_text: String,
    pub in_reply_to: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ListFilter {
    All,
    Unread,
    Flagged,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FolderSelection {
    UnifiedInbox,
    UnifiedFlagged,
    UnifiedSent,
    UnifiedDrafts,
    UnifiedArchive,
    UnifiedTrash,
    AccountInbox(String),
    CustomFolder {
        account_id: String,
        folder_id: String,
    },
}

impl FolderSelection {
    pub fn title(&self, accounts: &[Account], folders: &[Folder]) -> String {
        match self {
            Self::UnifiedInbox => "Posteingang (Alle Konten)".to_string(),
            Self::UnifiedFlagged => "Markiert".to_string(),
            Self::UnifiedSent => "Gesendet".to_string(),
            Self::UnifiedDrafts => "Entwürfe".to_string(),
            Self::UnifiedArchive => "Archiv".to_string(),
            Self::UnifiedTrash => "Papierkorb".to_string(),
            Self::AccountInbox(acc_id) => accounts
                .iter()
                .find(|a| &a.id == acc_id)
                .map(|a| format!("Posteingang — {}", a.email))
                .unwrap_or_else(|| "Posteingang".to_string()),
            Self::CustomFolder { folder_id, .. } => folders
                .iter()
                .find(|f| &f.id == folder_id)
                .map(|f| f.name.clone())
                .unwrap_or_else(|| "Ordner".to_string()),
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MailboxCounts {
    pub unread_inbox: usize,
    pub flagged_total: usize,
    pub drafts_total: usize,
    pub sent_total: usize,
}
