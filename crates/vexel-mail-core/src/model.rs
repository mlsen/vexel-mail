use chrono::{DateTime, Datelike, Local, Utc};
use serde::{Deserialize, Serialize};

use crate::i18n::{current_locale, format_time, t, tf};

/// `t` for the few APIs that hand out `&'static str`: each text is allocated once per
/// language and kept for the rest of the run (a handful of short labels).
pub(crate) fn t_static(key: &'static str) -> &'static str {
    use std::collections::BTreeMap;
    use std::sync::Mutex;
    type Cache = BTreeMap<(String, &'static str), &'static str>;
    static CACHE: Mutex<Cache> = Mutex::new(BTreeMap::new());
    let locale = current_locale();
    let mut cache = CACHE.lock().unwrap_or_else(|e| e.into_inner());
    cache
        .entry((locale, key))
        .or_insert_with(|| Box::leak(t(key).into_boxed_str()))
}

/// `dd.mm.` as the language writes a day of the year (`12/17` in English).
pub(crate) fn format_day_month(date: chrono::NaiveDate) -> String {
    tf(
        "mail.core.date.day_month",
        &[
            ("day", &format!("{:02}", date.day())),
            ("month", &format!("{:02}", date.month())),
        ],
    )
}

/// `dd.mm.yy`: a date with a two-digit year, where room is short (`12/17/25` in English).
pub(crate) fn format_day_month_short_year(date: chrono::NaiveDate) -> String {
    tf(
        "mail.core.date.day_month_short_year",
        &[
            ("day", &format!("{:02}", date.day())),
            ("month", &format!("{:02}", date.month())),
            ("year", &format!("{:02}", date.year().rem_euclid(100))),
        ],
    )
}

/// A full date as the language shows it in text: `19.12.2026`, `Dec 19, 2026`. (Text fields
/// that are read back use `i18n::format_date`, which the parsers understand.)
pub fn format_display_date(date: chrono::NaiveDate) -> String {
    tf(
        "mail.core.date.pattern.display",
        &[
            ("dd", &format!("{:02}", date.day())),
            ("mm", &format!("{:02}", date.month())),
            ("d", &date.day().to_string()),
            ("yyyy", &date.year().to_string()),
            ("mon", &crate::i18n::month_short(date.month())),
        ],
    )
}

/// Weekday as written in front of a date: `Sa` / `Sat` (the desktop's short names are two
/// letters, made for calendar grids).
pub(crate) fn weekday_abbr(date: chrono::NaiveDate) -> String {
    t(match date.weekday() {
        chrono::Weekday::Mon => "mail.core.date.weekday.mon",
        chrono::Weekday::Tue => "mail.core.date.weekday.tue",
        chrono::Weekday::Wed => "mail.core.date.weekday.wed",
        chrono::Weekday::Thu => "mail.core.date.weekday.thu",
        chrono::Weekday::Fri => "mail.core.date.weekday.fri",
        chrono::Weekday::Sat => "mail.core.date.weekday.sat",
        chrono::Weekday::Sun => "mail.core.date.weekday.sun",
    })
}

/// Time of day of `dt` in the language's clock.
pub(crate) fn format_clock<T: chrono::Timelike>(dt: &T) -> String {
    format_time(dt.hour(), dt.minute())
}

/// Placeholder subject for a mail without one, e.g. "(Kein Betreff)".
pub fn no_subject_label() -> String {
    t("mail.core.no_subject")
}

/// Whether `subject` is the placeholder of a mail without subject, in any language the app
/// has written it in (it is stored with the mail).
pub fn is_no_subject_label(subject: &str) -> bool {
    let s = subject.trim();
    s.eq_ignore_ascii_case("(Kein Betreff)")
        || s.eq_ignore_ascii_case("(No subject)")
        || s.to_lowercase() == no_subject_label().to_lowercase()
}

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

impl Account {
    /// Name to show for the account: its configured name, else the address.
    pub fn display_name(&self) -> &str {
        if self.name.trim().is_empty() {
            &self.email
        } else {
            &self.name
        }
    }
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

    /// Name the app shows for a special folder, in the user's language, whatever the server
    /// calls it; `None` for a folder of the user's own.
    pub fn label(self) -> Option<String> {
        let key = match self {
            Self::Inbox => "mail.folder.inbox",
            Self::Sent => "mail.folder.sent",
            Self::Drafts => "mail.folder.drafts",
            Self::Archive => "mail.folder.archive",
            Self::Trash => "mail.folder.trash",
            Self::Spam => "mail.folder.spam",
            Self::Custom => return None,
        };
        Some(t(key))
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

impl Folder {
    /// What the app shows: the translated name of a special folder (`name` holds what the
    /// server calls it, e.g. `INBOX` or `Gesendete Elemente`), else `name`.
    pub fn display_name(&self) -> String {
        self.role.label().unwrap_or_else(|| self.name.clone())
    }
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

/// Response state for calendar events & meeting invites.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EventResponseStatus {
    #[default]
    None,
    Accepted,
    Tentative,
    Declined,
    Organizer,
}

impl EventResponseStatus {
    pub fn as_db_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Accepted => "accepted",
            Self::Tentative => "tentative",
            Self::Declined => "declined",
            Self::Organizer => "organizer",
        }
    }

    pub fn from_db_str(s: &str) -> Self {
        match s.trim().to_ascii_lowercase().as_str() {
            "accepted" => Self::Accepted,
            "tentativelyaccepted" | "tentative" => Self::Tentative,
            "declined" => Self::Declined,
            "organizer" => Self::Organizer,
            _ => Self::None,
        }
    }

    /// The response as the calendar shows it, in the user's language.
    pub fn label(self) -> String {
        self.label_de().to_string()
    }

    /// Like [`Self::label`] (kept for existing callers; despite the name in the user's
    /// language).
    pub fn label_de(self) -> &'static str {
        t_static(match self {
            Self::None => "mail.core.response.none",
            Self::Accepted => "mail.core.response.accepted",
            Self::Tentative => "mail.core.response.tentative",
            Self::Declined => "mail.core.response.declined",
            Self::Organizer => "mail.core.response.organizer",
        })
    }
}

/// Optional calendar invite summary attached to a mail.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MeetingInvite {
    pub title: String,
    pub when_label: String,
    pub location: String,
    #[serde(default)]
    pub event_id: Option<String>,
    #[serde(default)]
    pub meeting_url: Option<String>,
    #[serde(default)]
    pub status: EventResponseStatus,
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
    /// `Reply-To` addresses: answers go there instead of to the sender (mailing lists,
    /// no-reply senders with a support address).
    #[serde(default)]
    pub reply_to: Vec<String>,
    /// OpenPGP / S/MIME state (signature check, encryption), if the mail uses either.
    #[serde(default)]
    pub crypto: Option<CryptoInfo>,
    /// RFC 2369 `List-Unsubscribe` target (`https://...` or `mailto:...`).
    #[serde(default)]
    pub list_unsubscribe: Option<String>,
    /// Raw RFC 822 headers (when synced from IMAP/MIME) for source inspection.
    #[serde(default)]
    pub raw_headers: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CryptoKind {
    Pgp,
    Smime,
}

impl CryptoKind {
    pub fn label(self) -> &'static str {
        match self {
            Self::Pgp => "OpenPGP",
            Self::Smime => "S/MIME",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SignatureStatus {
    /// Good signature by a trusted key/certificate.
    Valid,
    /// Mathematically good, but the key is not certified/trusted (or expired).
    ValidUntrusted,
    /// The content was changed after signing.
    Invalid,
    /// The signer's key/certificate is not available.
    UnknownKey,
    /// Could not be checked (gpg missing, error).
    Unchecked,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SignatureCheck {
    pub status: SignatureStatus,
    /// User id / certificate subject of the signer (may be empty).
    #[serde(default)]
    pub signer: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CryptoInfo {
    pub kind: CryptoKind,
    /// The content is wrapped (encrypted, or S/MIME opaque-signed) and has to be opened.
    #[serde(default)]
    pub wrapped: bool,
    #[serde(default)]
    pub encrypted: bool,
    #[serde(default)]
    pub signature: Option<SignatureCheck>,
}

impl CryptoInfo {
    /// One-line summary for the reader in the user's language, e.g.
    /// "🔒 Verschlüsselt · ✔ Signiert von …".
    pub fn summary(&self, sender_email: &str) -> String {
        self.summary_de(sender_email)
    }

    /// Like [`Self::summary`] (kept for existing callers; despite the name in the user's
    /// language).
    pub fn summary_de(&self, sender_email: &str) -> String {
        let kind = self.kind.label();
        let mut parts = Vec::new();
        if self.encrypted {
            parts.push(tf("mail.core.crypto.encrypted", &[("kind", kind)]));
        }
        if let Some(sig) = &self.signature {
            let who = if sig.signer.trim().is_empty() {
                String::new()
            } else {
                tf("mail.core.crypto.by", &[("signer", sig.signer.trim())])
            };
            let who = who.as_str();
            let mismatch = !sender_email.is_empty()
                && !sig.signer.is_empty()
                && !sig
                    .signer
                    .to_ascii_lowercase()
                    .contains(&sender_email.to_ascii_lowercase());
            parts.push(match sig.status {
                SignatureStatus::Valid if !mismatch => {
                    tf("mail.core.crypto.signed", &[("who", who)])
                }
                SignatureStatus::Valid | SignatureStatus::ValidUntrusted if mismatch => {
                    tf("mail.core.crypto.signed_not_sender", &[("who", who)])
                }
                SignatureStatus::Valid | SignatureStatus::ValidUntrusted => {
                    tf("mail.core.crypto.signed_untrusted", &[("who", who)])
                }
                SignatureStatus::Invalid => t("mail.core.crypto.signature_invalid"),
                SignatureStatus::UnknownKey => {
                    tf("mail.core.crypto.signed_unknown_key", &[("kind", kind)])
                }
                SignatureStatus::Unchecked => {
                    tf("mail.core.crypto.signed_unchecked", &[("kind", kind)])
                }
            });
        }
        if parts.is_empty() && self.wrapped {
            parts.push(tf("mail.core.crypto.signed_wrapped", &[("kind", kind)]));
        }
        parts.join(" · ")
    }

    /// Whether the line should be shown as a warning.
    pub fn is_warning(&self) -> bool {
        self.signature
            .as_ref()
            .is_some_and(|s| s.status == SignatureStatus::Invalid)
    }
}

impl Message {
    /// Full inspectable source view (RFC 822 headers if available, else synthesized headers,
    /// followed by raw HTML or plain body).
    pub fn formatted_source(&self) -> String {
        let mut out = String::new();
        if let Some(ref hdrs) = self.raw_headers {
            out.push_str(hdrs.trim_end());
        } else {
            out.push_str(&format!(
                "From: {} <{}>\n",
                self.sender_name, self.sender_email
            ));
            if !self.recipients.is_empty() {
                out.push_str(&format!("To: {}\n", self.recipients.join(", ")));
            }
            if !self.reply_to.is_empty() {
                out.push_str(&format!("Reply-To: {}\n", self.reply_to.join(", ")));
            }
            out.push_str(&format!("Subject: {}\n", self.subject));
            out.push_str(&format!("Date: {}\n", self.received_at.to_rfc2822()));
            if let Some(ref unsub) = self.list_unsubscribe {
                out.push_str(&format!("List-Unsubscribe: <{unsub}>\n"));
            }
            out.push_str(&format!("X-Remote-UID: {}", self.remote_uid));
        }
        out.push_str("\n\n");
        if let Some(ref html) = self.body_html {
            out.push_str(html);
        } else {
            out.push_str(&self.body_text);
        }
        out
    }

    /// Where "Antworten" sends to: the `Reply-To` addresses if the sender set any; for a mail
    /// we sent ourselves (Gesendet, Entwürfe), its recipients rather than our own address.
    pub fn reply_addresses(&self) -> Vec<String> {
        if self.is_own_mail() && !self.recipients.is_empty() {
            self.recipients.clone()
        } else if self.reply_to.is_empty() {
            vec![self.sender_email.clone()]
        } else {
            self.reply_to.clone()
        }
    }

    /// A mail from us (Sent or Drafts folder): lists show who it went to, not who wrote it.
    pub fn is_own_mail(&self) -> bool {
        matches!(self.folder_role, FolderRole::Sent | FolderRole::Drafts)
    }

    /// Mail list name column: the sender, or "An: …" for our own mail.
    pub fn list_party(&self) -> String {
        if !self.is_own_mail() || self.recipients.is_empty() {
            return self.sender_name.clone();
        }
        let first = self.recipients[0].trim();
        // "Anna Weber <a@b.de>" → "Anna Weber"
        let first = match first.find('<') {
            Some(pos) if pos > 0 => first[..pos].trim().trim_matches('"'),
            _ => first,
        };
        match self.recipients.len() {
            1 => tf("mail.core.list.to", &[("name", first)]),
            n => tf(
                "mail.core.list.to_more",
                &[("name", first), ("more", &(n - 1).to_string())],
            ),
        }
    }

    pub fn sender_initials(&self) -> String {
        // Only words that start with a letter/digit: "IT-Betrieb (On-Prem)" → "IO", not "I(";
        // quoted names ("'Max Mustermann'") skip the quote.
        let mut chars = self
            .sender_name
            .split_whitespace()
            .filter_map(|w| w.chars().find(|c| c.is_alphanumeric()))
            .take(2)
            .collect::<String>()
            .to_uppercase();
        if chars.is_empty() {
            chars = self
                .sender_email
                .chars()
                .filter(|c| c.is_alphanumeric())
                .take(2)
                .collect::<String>()
                .to_uppercase();
        }
        if chars.is_empty() {
            chars.push('?');
        }
        chars
    }

    pub fn formatted_time(&self) -> String {
        let local = self.received_at.with_timezone(&Local);
        let today = Local::now().date_naive();
        let d = local.date_naive();
        if d == today {
            format_clock(&local)
        } else if today.signed_duration_since(d).num_days() == 1 {
            t("mail.core.date.yesterday")
        } else if d.year() == today.year() {
            format_day_month(d)
        } else {
            // "03.01." for a mail from last January would read as this January.
            format_day_month_short_year(d)
        }
    }

    /// Reader header: day and time, e.g. "Heute 10:14", "Gestern 14:20", "Do 17.12. 09:12",
    /// "17.12.25 09:12" (the list only has room for one of the two).
    pub fn formatted_reader_time(&self) -> String {
        let local = self.received_at.with_timezone(&Local);
        let today = Local::now().date_naive();
        let d = local.date_naive();
        let time = format_clock(&local);
        if d == today {
            tf("mail.core.date.today_at", &[("time", &time)])
        } else if today.signed_duration_since(d).num_days() == 1 {
            tf("mail.core.date.yesterday_at", &[("time", &time)])
        } else if d.year() == today.year() {
            format!("{} {} {time}", weekday_abbr(d), format_day_month(d))
        } else {
            format!("{} {time}", format_day_month_short_year(d))
        }
    }

    /// Full local date and time, e.g. "18.12.2026 um 09:41" for "Am … schrieb …".
    pub fn formatted_datetime(&self) -> String {
        let local = self.received_at.with_timezone(&Local);
        let date = format_display_date(local.date_naive());
        tf(
            "mail.core.date.date_at_time",
            &[("date", &date), ("time", &format_clock(&local))],
        )
    }

    /// "Name <mail>" or just the address if there is no display name.
    pub fn sender_display(&self) -> String {
        let name = self.sender_name.trim();
        if name.is_empty() || name.eq_ignore_ascii_case(self.sender_email.trim()) {
            self.sender_email.clone()
        } else {
            format!("{name} <{}>", self.sender_email)
        }
    }
}

fn has_prefix_ci(subject: &str, prefixes: &[&str]) -> bool {
    let trimmed = subject.trim_start();
    prefixes.iter().any(|p| {
        trimmed
            .get(..p.len())
            .is_some_and(|head| head.eq_ignore_ascii_case(p))
    })
}

/// Subject without reply/forward prefixes ("AW: WG: Re[2]: Angebot" → "angebot"), lowercased:
/// mails with the same one belong to the same conversation.
pub fn conversation_subject(subject: &str) -> String {
    let mut s = subject.trim();
    loop {
        let lower = s.to_ascii_lowercase();
        let prefix_len = ["re", "aw", "antw", "sv", "fwd", "fw", "wg", "tr"]
            .iter()
            .find_map(|p| {
                let rest = lower.strip_prefix(p)?;
                // "Re:", "Re[2]:", "Re(3):"
                let rest_trim = rest
                    .strip_prefix(|c| c == '[' || c == '(')
                    .map(|r| r.trim_start_matches(|c: char| c.is_ascii_digit()))
                    .and_then(|r| r.strip_prefix(|c| c == ']' || c == ')'))
                    .unwrap_or(rest);
                rest_trim
                    .strip_prefix(':')
                    .map(|after| lower.len() - after.len())
            });
        match prefix_len {
            Some(n) => s = s[n..].trim_start(),
            None => break,
        }
    }
    s.to_lowercase()
}

/// The key under which mails without reference headers may be put into a conversation by
/// subject, and whether `subject` is a reply or forward (had a Re:/AW:/Fwd:/WG: prefix).
/// The key is empty when the subject says too little to go by: missing or very short.
pub fn subject_thread_key(subject: &str) -> (String, bool) {
    let core = conversation_subject(subject);
    let is_reply = core != subject.trim().to_lowercase();
    if core.chars().count() < 4 || is_no_subject_label(&core) {
        (String::new(), is_reply)
    } else {
        (core, is_reply)
    }
}

/// Whether a recipient as typed ("a@b.de" or "Name <a@b.de>") holds a usable address:
/// one `@` with something on both sides and no blanks. Catches typos like "anna" or
/// "anna@" before the server rejects the mail.
pub fn is_plausible_recipient(raw: &str) -> bool {
    let raw = raw.trim();
    let addr = match (raw.rfind('<'), raw.rfind('>')) {
        (Some(open), Some(close)) if open < close => &raw[open + 1..close],
        _ => raw,
    };
    let addr = addr.trim();
    match addr.split_once('@') {
        Some((local, domain)) => {
            !local.is_empty()
                && !domain.is_empty()
                && !domain.contains('@')
                && !domain.starts_with('.')
                && !domain.ends_with('.')
                && !addr.chars().any(char::is_whitespace)
        }
        None => false,
    }
}

/// Subject for a reply: no "Re: AW: Re:" chains; German/Nordic clients use AW:/SV:.
/// A new prefix is the language's (`Re:` in German and English alike).
pub fn reply_subject(subject: &str) -> String {
    let own = t("mail.core.subject.reply_prefix");
    if has_prefix_ci(subject, &["re:", "aw:", "antw:", "sv:", own.as_str()]) {
        subject.trim().to_string()
    } else {
        format!("{own} {}", subject.trim())
    }
}

/// Subject for a forward (Outlook-DE uses "WG:", others "Fw:"/"Fwd:"); a new prefix is the
/// language's (`Fwd:` in German and English alike).
pub fn forward_subject(subject: &str) -> String {
    let own = t("mail.core.subject.forward_prefix");
    if has_prefix_ci(subject, &["fwd:", "fw:", "wg:", own.as_str()]) {
        subject.trim().to_string()
    } else {
        format!("{own} {}", subject.trim())
    }
}

/// Out-of-office state (Exchange "automatische Antworten").
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum AutoReplyStatus {
    #[default]
    Disabled,
    AlwaysEnabled,
    Scheduled,
}

impl AutoReplyStatus {
    pub fn as_graph_str(self) -> &'static str {
        match self {
            Self::Disabled => "disabled",
            Self::AlwaysEnabled => "alwaysEnabled",
            Self::Scheduled => "scheduled",
        }
    }

    pub fn from_graph_str(s: &str) -> Self {
        match s {
            "alwaysEnabled" => Self::AlwaysEnabled,
            "scheduled" => Self::Scheduled,
            _ => Self::Disabled,
        }
    }
}

/// Who outside the organisation gets the external reply.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ExternalAudience {
    None,
    ContactsOnly,
    #[default]
    All,
}

impl ExternalAudience {
    pub fn as_graph_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::ContactsOnly => "contactsOnly",
            Self::All => "all",
        }
    }

    pub fn from_graph_str(s: &str) -> Self {
        match s {
            "none" => Self::None,
            "contactsOnly" => Self::ContactsOnly,
            _ => Self::All,
        }
    }

    pub fn label(self) -> &'static str {
        t_static(match self {
            Self::None => "mail.core.auto_reply.external_none",
            Self::ContactsOnly => "mail.core.auto_reply.external_contacts",
            Self::All => "mail.core.auto_reply.external_all",
        })
    }

    pub fn next(self) -> Self {
        match self {
            Self::None => Self::ContactsOnly,
            Self::ContactsOnly => Self::All,
            Self::All => Self::None,
        }
    }
}

/// Automatic replies (out of office) of an account; messages as plain text.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct AutoReplySettings {
    pub status: AutoReplyStatus,
    pub internal_message: String,
    pub external_message: String,
    pub external_audience: ExternalAudience,
    pub start: Option<DateTime<Utc>>,
    pub end: Option<DateTime<Utc>>,
}

/// A mail waiting in the outbox because it could not be sent (no connection).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutboxItem {
    pub id: String,
    pub draft: OutgoingDraft,
    pub created_at: DateTime<Utc>,
    pub attempts: u32,
    pub last_error: String,
    pub next_attempt_at: DateTime<Utc>,
    pub kind: OutboxKind,
}

/// Why a mail sits in the outbox.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutboxKind {
    /// Could not be sent (offline); retried automatically.
    Retry,
    /// Waits for its send time (scheduled send, or the undo-send window).
    Scheduled,
    /// Rejected by the server; waits for the user to edit or delete it.
    Held,
}

impl OutboxKind {
    pub fn as_db_str(self) -> &'static str {
        match self {
            OutboxKind::Retry => "retry",
            OutboxKind::Scheduled => "scheduled",
            OutboxKind::Held => "held",
        }
    }

    pub fn from_db_str(s: &str) -> Self {
        match s {
            "scheduled" => OutboxKind::Scheduled,
            "held" => OutboxKind::Held,
            _ => OutboxKind::Retry,
        }
    }
}

impl OutboxItem {
    /// Whether a flush at `now` should send it: due and not waiting for the user. `force`
    /// ("send now") also retries offline failures early, but never sends a scheduled mail
    /// before its time.
    pub fn should_send(&self, now: DateTime<Utc>, force: bool) -> bool {
        match self.kind {
            OutboxKind::Held => false,
            OutboxKind::Scheduled => self.next_attempt_at <= now,
            OutboxKind::Retry => force || self.next_attempt_at <= now,
        }
    }
}

/// Wait before the next automatic send attempt: 1, 2, 5, 10, then 30 minutes.
pub fn outbox_backoff(attempts: u32) -> chrono::Duration {
    let minutes = match attempts {
        0 | 1 => 1,
        2 => 2,
        3 => 5,
        4 => 10,
        _ => 30,
    };
    chrono::Duration::minutes(minutes)
}

/// Whether a send error looks like a connection problem (worth retrying from the outbox)
/// rather than a rejection (wrong address, authentication, mail too large).
pub fn is_transient_send_error(error: &str) -> bool {
    let e = error.to_lowercase();
    // GnuPG problems (missing key, cancelled passphrase) don't go away by retrying later.
    if e.contains("permanent")
        || e.contains("authentication")
        || e.contains("ungültig")
        || e.contains("invalid")
        || e.contains("gnupg")
    {
        return false;
    }
    [
        "netzwerk",
        "network",
        "connection",
        "verbindung",
        "timed out",
        "timeout",
        "zeitüberschreitung",
        "dns",
        "lookup",
        "resolve",
        "unreachable",
        "refused",
        "no route",
        "temporar",
        "transient",
        "http 429",
        "http 500",
        "http 502",
        "http 503",
        "http 504",
        "broken pipe",
        "reset by peer",
        "tls",
    ]
    .iter()
    .any(|needle| e.contains(needle))
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct OutgoingDraft {
    pub account_id: String,
    pub to: Vec<String>,
    pub cc: Vec<String>,
    pub subject: String,
    pub body_text: String,
    pub in_reply_to: Option<String>,
    /// Local filesystem paths of files attached to this outgoing draft.
    #[serde(default)]
    pub attachments: Vec<String>,
    /// Local message id of the saved draft this mail continues: replaced when the draft is
    /// saved again, deleted once the mail is sent.
    #[serde(default)]
    pub draft_id: Option<String>,
    /// Blind copies: delivered, but not listed in the headers the recipients see.
    #[serde(default)]
    pub bcc: Vec<String>,
    /// `Reply-To` of the outgoing mail (the account's configured reply address).
    #[serde(default)]
    pub reply_to: Option<String>,
    /// Sign / encrypt with the account's OpenPGP or S/MIME key (never for saved drafts).
    #[serde(default)]
    pub sign: bool,
    #[serde(default)]
    pub encrypt: bool,
    /// HTML signature file of the account: shown in the HTML part in place of its plain-text
    /// rendering, if that is still in the body.
    #[serde(default)]
    pub html_signature: Option<String>,
    /// Scheduling field while editing, including unfinished input. Only
    /// an explicit send action converts this into an outbox deadline.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub schedule_input: Option<String>,
}

impl OutgoingDraft {
    pub fn has_recipients(&self) -> bool {
        !self.to.is_empty() || !self.cc.is_empty() || !self.bcc.is_empty()
    }

    /// Whether there is anything worth keeping (an empty compose window is not a draft).
    pub fn has_content(&self) -> bool {
        self.has_recipients()
            || !self.subject.trim().is_empty()
            || !self.body_text.trim().is_empty()
            || !self.attachments.is_empty()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CalendarEvent {
    pub id: String,
    pub account_id: String,
    pub remote_id: String,
    pub title: String,
    pub start_at: DateTime<Utc>,
    pub end_at: DateTime<Utc>,
    pub location: String,
    pub organizer_name: String,
    pub organizer_email: String,
    pub is_all_day: bool,
    pub response_status: EventResponseStatus,
    pub body_preview: String,
    #[serde(default)]
    pub meeting_url: Option<String>,
    /// Minutes before the start to remind: `None` = the configured default, negative = off.
    #[serde(default)]
    pub reminder_minutes: Option<i64>,
}

/// Length of the description a CalDAV event is cached with.
pub(crate) const DAV_NOTES_CHARS: usize = 2000;
/// Microsoft's `bodyPreview` ends after 255 characters; a little less, as blanks at its end
/// may be missing.
const GRAPH_NOTES_CHARS: usize = 240;

impl CalendarEvent {
    /// Whether `body_preview` may be only the beginning of the description on the server. It
    /// must then not be written back in place of it.
    pub fn notes_may_be_cut(&self) -> bool {
        let limit = if self.id.starts_with("dav-") {
            DAV_NOTES_CHARS
        } else {
            GRAPH_NOTES_CHARS
        };
        !self.remote_id.is_empty() && self.body_preview.chars().count() >= limit
    }

    /// When the desktop reminder for this event is due, or `None` (all-day, declined, off).
    pub fn reminder_at(&self, default_minutes: i64) -> Option<DateTime<Utc>> {
        if self.is_all_day || self.response_status == EventResponseStatus::Declined {
            return None;
        }
        let minutes = self.reminder_minutes.unwrap_or(default_minutes);
        (minutes >= 0).then(|| self.start_at - chrono::Duration::minutes(minutes))
    }

    pub fn formatted_day_header(&self) -> String {
        let local = self.start_at.with_timezone(&Local);
        let today = Local::now().date_naive();
        let d = local.date_naive();
        let diff = d.signed_duration_since(today).num_days();
        let wday = weekday_abbr(d);
        let date_s = format_display_date(d);
        let args = [("weekday", wday.as_str()), ("date", date_s.as_str())];
        match diff {
            0 => tf("mail.core.date.today_header", &args),
            1 => tf("mail.core.date.tomorrow_header", &args),
            -1 => tf("mail.core.date.yesterday_header", &args),
            _ => tf("mail.core.date.day_header", &args),
        }
    }

    /// First and last calendar day (inclusive) the event occupies in local time. All-day events
    /// are date-based (midnight-to-midnight in UTC), so they are not shifted by the local offset.
    pub fn day_span(&self) -> (chrono::NaiveDate, chrono::NaiveDate) {
        let last_instant = if self.end_at > self.start_at {
            self.end_at - chrono::Duration::seconds(1)
        } else {
            self.start_at
        };
        let (first, last) = if self.is_all_day {
            (self.start_at.date_naive(), last_instant.date_naive())
        } else {
            (
                self.start_at.with_timezone(&Local).date_naive(),
                last_instant.with_timezone(&Local).date_naive(),
            )
        };
        (first, last.max(first))
    }

    /// Whether the event takes place (at least partly) on `day`: multi-day events count on
    /// every day they span, not only on their start day.
    pub fn covers_day(&self, day: chrono::NaiveDate) -> bool {
        let (first, last) = self.day_span();
        first <= day && day <= last
    }

    pub fn formatted_time_range(&self) -> String {
        let (first, last) = self.day_span();
        if self.is_all_day {
            return if first == last {
                t("mail.core.date.all_day")
            } else {
                tf(
                    "mail.core.date.all_day_until",
                    &[("date", &format_day_month(last))],
                )
            };
        }
        let s = self.start_at.with_timezone(&Local);
        let e = self.end_at.with_timezone(&Local);
        if first == last {
            format!("{} – {}", format_clock(&s), format_clock(&e))
        } else {
            // "09:00 – 11:00" for a three-day event hid the end date.
            format!(
                "{} – {} {}",
                format_clock(&s),
                format_day_month(e.date_naive()),
                format_clock(&e)
            )
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RecurrenceRule {
    #[default]
    None,
    Daily,
    Weekly,
    Monthly,
    Yearly,
}

impl RecurrenceRule {
    pub fn rrule_str(self) -> Option<&'static str> {
        match self {
            Self::None => None,
            Self::Daily => Some("FREQ=DAILY"),
            Self::Weekly => Some("FREQ=WEEKLY"),
            Self::Monthly => Some("FREQ=MONTHLY"),
            Self::Yearly => Some("FREQ=YEARLY"),
        }
    }

    pub fn next(self) -> Self {
        match self {
            Self::None => Self::Daily,
            Self::Daily => Self::Weekly,
            Self::Weekly => Self::Monthly,
            Self::Monthly => Self::Yearly,
            Self::Yearly => Self::None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NewEventDraft {
    pub account_id: String,
    pub title: String,
    pub start_at: DateTime<Utc>,
    pub end_at: DateTime<Utc>,
    pub location: String,
    pub attendees: Vec<String>,
    pub body: String,
    /// `body` is added to the end of the event's description instead of replacing it
    /// ([`CalendarEvent::notes_may_be_cut`]).
    #[serde(default)]
    pub body_appends: bool,
    #[serde(default)]
    pub recurrence: RecurrenceRule,
    /// All-day: `start_at`/`end_at` are UTC midnights of the first day and of the day after
    /// the last one (like synced all-day events).
    #[serde(default)]
    pub all_day: bool,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ContactSource {
    Graph,
    #[default]
    Local,
    Harvested,
    /// Address book of an IMAP account's CardDAV server.
    CardDav,
}

impl ContactSource {
    pub fn as_db_str(self) -> &'static str {
        match self {
            Self::Graph => "graph",
            Self::Local => "local",
            Self::Harvested => "harvested",
            Self::CardDav => "carddav",
        }
    }

    pub fn from_db_str(s: &str) -> Self {
        match s {
            "graph" => Self::Graph,
            "harvested" => Self::Harvested,
            "carddav" => Self::CardDav,
            _ => Self::Local,
        }
    }

    pub fn badge_label(self) -> &'static str {
        match self {
            Self::Graph => "M365",
            Self::Local => t_static("mail.core.contact_source.local"),
            Self::Harvested => "Mail",
            Self::CardDav => "CardDAV",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Contact {
    pub id: String,
    pub account_id: String,
    pub remote_id: String,
    pub display_name: String,
    pub email: String,
    pub phone: String,
    pub company: String,
    pub job_title: String,
    pub notes: String,
    pub source: ContactSource,
}

impl Contact {
    pub fn initials(&self) -> String {
        let mut chars = self
            .display_name
            .split_whitespace()
            .filter_map(|w| w.chars().next())
            .take(2)
            .collect::<String>()
            .to_uppercase();
        if chars.is_empty() {
            chars = self
                .email
                .chars()
                .take(2)
                .collect::<String>()
                .to_uppercase();
        }
        chars
    }
}

/// Parsed `mailto:` URI intent (RFC 6068) for OS desktop integration.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MailtoIntent {
    pub to: Vec<String>,
    pub cc: Vec<String>,
    pub subject: String,
    pub body: String,
}

/// Parses a `mailto:alice@example.com?subject=Hallo&cc=bob@example.com&body=Text` URI.
pub fn parse_mailto_uri(raw: &str) -> Option<MailtoIntent> {
    let trimmed = raw.trim();
    let lower = trimmed.to_ascii_lowercase();
    if !lower.starts_with("mailto:") {
        return None;
    }
    let rest = &trimmed["mailto:".len()..];
    let (addr_part, query_part) = match rest.split_once('?') {
        Some((a, q)) => (a, Some(q)),
        None => (rest, None),
    };

    let mut intent = MailtoIntent::default();
    let decoded_addr = percent_decode(addr_part);
    for a in decoded_addr.split([',', ';']) {
        let s = a.trim();
        if !s.is_empty() {
            intent.to.push(s.to_string());
        }
    }

    if let Some(q) = query_part {
        for pair in q.split('&') {
            if pair.is_empty() {
                continue;
            }
            let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
            let val = percent_decode(v);
            match k.to_ascii_lowercase().as_str() {
                "to" => {
                    for a in val.split([',', ';']) {
                        let s = a.trim();
                        if !s.is_empty() && !intent.to.iter().any(|x| x.eq_ignore_ascii_case(s)) {
                            intent.to.push(s.to_string());
                        }
                    }
                }
                "cc" => {
                    for a in val.split([',', ';']) {
                        let s = a.trim();
                        if !s.is_empty() {
                            intent.cc.push(s.to_string());
                        }
                    }
                }
                "subject" => intent.subject = val,
                "body" => intent.body = val,
                _ => {}
            }
        }
    }
    Some(intent)
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        // RFC 6068: `+` is a literal character in mailto URIs (plus-addressing like
        // `name+tag@host`); only %XX escapes are decoded.
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && bytes[i + 1].is_ascii_hexdigit()
            && bytes[i + 2].is_ascii_hexdigit()
        {
            if let Ok(hex_str) = std::str::from_utf8(&bytes[i + 1..i + 3]) {
                if let Ok(val) = u8::from_str_radix(hex_str, 16) {
                    out.push(val);
                    i += 3;
                    continue;
                }
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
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
            Self::UnifiedInbox => t("mail.folder.unified_inbox"),
            Self::UnifiedFlagged => t("mail.folder.flagged"),
            Self::UnifiedSent => t("mail.folder.sent"),
            Self::UnifiedDrafts => t("mail.folder.drafts"),
            Self::UnifiedArchive => t("mail.folder.archive"),
            Self::UnifiedTrash => t("mail.folder.trash"),
            Self::AccountInbox(acc_id) => accounts
                .iter()
                .find(|a| &a.id == acc_id)
                .map(|a| tf("mail.folder.account_inbox", &[("email", &a.email)]))
                .unwrap_or_else(|| t("mail.folder.inbox")),
            Self::CustomFolder { folder_id, .. } => folders
                .iter()
                .find(|f| &f.id == folder_id)
                .map(Folder::display_name)
                .unwrap_or_else(|| t("mail.common.folder")),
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

#[cfg(test)]
mod subject_tests {
    use super::*;

    #[test]
    fn plausible_recipients() {
        for ok in [
            "a@b.de",
            " Anna Weber <a.weber@acme-corp.example> ",
            "root@localhost",
        ] {
            assert!(is_plausible_recipient(ok), "{ok}");
        }
        for bad in [
            "an",
            "anna@",
            "@b.de",
            "a b@c.de",
            "a@b@c",
            "Anna <anna>",
            "a@b.",
        ] {
            assert!(!is_plausible_recipient(bad), "{bad}");
        }
    }

    #[test]
    fn special_folders_show_their_role_not_the_server_name() {
        let folder = |name: &str, role| Folder {
            id: "f".into(),
            account_id: "a".into(),
            name: name.into(),
            remote_name: name.into(),
            role,
            unread_count: 0,
        };
        assert_eq!(
            folder("INBOX", FolderRole::Inbox).display_name(),
            "Posteingang"
        );
        assert_eq!(
            folder("Sent Items", FolderRole::Sent).display_name(),
            "Gesendet"
        );
        assert_eq!(
            folder("Rechnungen", FolderRole::Custom).display_name(),
            "Rechnungen"
        );
    }

    #[test]
    fn multi_day_and_all_day_event_spans() {
        use chrono::{NaiveDate, TimeZone};
        let mut ev = CalendarEvent {
            id: "e".into(),
            account_id: "a".into(),
            remote_id: String::new(),
            title: "t".into(),
            start_at: Utc.with_ymd_and_hms(2026, 12, 20, 0, 0, 0).unwrap(),
            end_at: Utc.with_ymd_and_hms(2026, 12, 22, 0, 0, 0).unwrap(),
            location: String::new(),
            organizer_name: String::new(),
            organizer_email: String::new(),
            is_all_day: true,
            response_status: EventResponseStatus::None,
            body_preview: String::new(),
            meeting_url: None,
            reminder_minutes: None,
        };
        let d = |day| NaiveDate::from_ymd_opt(2026, 12, day).unwrap();
        assert_eq!(ev.day_span(), (d(20), d(21)));
        assert_eq!(ev.reminder_at(15), None, "all-day events get no reminder");
        assert!(ev.covers_day(d(21)));
        assert!(!ev.covers_day(d(22)), "exclusive end at midnight");
        ev.end_at = ev.start_at;
        assert_eq!(ev.day_span(), (d(20), d(20)));
    }

    #[test]
    fn conversation_subjects_drop_prefixes() {
        assert_eq!(
            conversation_subject("AW: WG: Re[2]: Angebot Q1"),
            "angebot q1"
        );
        assert_eq!(conversation_subject("Re: re: Fwd: Ärger"), "ärger");
        assert_eq!(conversation_subject("Review: Plan"), "review: plan");
        assert_eq!(conversation_subject("  Angebot "), "angebot");
        assert_eq!(
            subject_thread_key("AW: Angebot Q1"),
            ("angebot q1".into(), true)
        );
        assert_eq!(
            subject_thread_key(" Angebot Q1 "),
            ("angebot q1".into(), false)
        );
        assert_eq!(subject_thread_key("Re: Hi"), (String::new(), true));
        assert_eq!(subject_thread_key("(Kein Betreff)"), (String::new(), false));
    }

    #[test]
    fn send_errors_are_classified_for_the_outbox() {
        assert!(is_transient_send_error(
            "SMTP-Fehler: Connection error: Network is unreachable (os error 101)"
        ));
        assert!(is_transient_send_error(
            "M365-Versandfehler: Graph Netzwerkfehler: dns failed"
        ));
        assert!(is_transient_send_error(
            "M365-Versandfehler: Microsoft Graph POST HTTP 503: busy"
        ));
        assert!(!is_transient_send_error(
            "SMTP-Fehler: permanent error (550): mailbox unavailable"
        ));
        assert!(!is_transient_send_error(
            "SMTP-Fehler: permanent error (535): authentication failed"
        ));
        assert!(!is_transient_send_error(
            "Konto 'x' ist nicht (mehr) konfiguriert"
        ));
        assert!(!is_transient_send_error(
            "gpg (GnuPG): keine Antwort – Passphrase-Dialog abgelaufen?"
        ));
        assert_eq!(outbox_backoff(1), chrono::Duration::minutes(1));
        assert_eq!(outbox_backoff(9), chrono::Duration::minutes(30));
    }

    #[test]
    fn replies_go_to_reply_to_when_set() {
        let mut m = Message {
            id: "m".into(),
            account_id: "a".into(),
            account_protocol: ProtocolKind::Imap,
            folder_id: "f".into(),
            folder_role: FolderRole::Inbox,
            remote_uid: "1".into(),
            sender_name: "Shop".into(),
            sender_email: "noreply@shop.de".into(),
            recipients: vec![],
            subject: String::new(),
            snippet: String::new(),
            body_text: String::new(),
            body_html: None,
            received_at: Utc::now(),
            unread: false,
            flagged: false,
            attachments: vec![],
            invite: None,
            reply_to: vec![],
            crypto: None,
            list_unsubscribe: None,
            raw_headers: None,
        };
        assert_eq!(m.reply_addresses(), vec!["noreply@shop.de"]);
        m.reply_to = vec!["support@shop.de".into()];
        assert_eq!(m.reply_addresses(), vec!["support@shop.de"]);
        let d = OutgoingDraft {
            bcc: vec!["x@y.de".into()],
            ..Default::default()
        };
        assert!(d.has_content());
        assert!(!OutgoingDraft::default().has_content());
    }

    #[test]
    fn reply_and_forward_prefixes_are_not_stacked() {
        assert_eq!(reply_subject("Hallo"), "Re: Hallo");
        assert_eq!(reply_subject("AW: Hallo"), "AW: Hallo");
        assert_eq!(reply_subject("re: Hallo"), "re: Hallo");
        assert_eq!(reply_subject("RE: Hallo"), "RE: Hallo");
        assert_eq!(reply_subject("Rechnung"), "Re: Rechnung");
        assert_eq!(forward_subject("WG: Hallo"), "WG: Hallo");
        assert_eq!(forward_subject("Fw: Hallo"), "Fw: Hallo");
        assert_eq!(forward_subject("AW: Hallo"), "Fwd: AW: Hallo");
        assert_eq!(reply_subject("Ä"), "Re: Ä");
    }
}
