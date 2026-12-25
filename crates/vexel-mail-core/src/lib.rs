pub mod backend;
pub mod config;
pub mod crypto;
pub mod dav;
pub mod discover;
mod drafts;
pub mod error;
pub mod files;
#[cfg(any(test, feature = "test-fixtures"))]
pub mod fixtures;
pub mod graph_auth;
pub mod graph_backend;
pub mod http;
pub mod i18n;
pub(crate) mod ical_edit;
pub mod imap_backend;
pub mod mime;
pub mod model;
pub mod outgoing_html;
mod recurrence;
pub mod rich_html;
pub mod secrets;
pub mod store;
pub mod threads;

pub use backend::SyncSummary;
pub use config::{
    guess_imap_smtp_hosts, AccountConfig, AppConfig, ImapAuthMode, MailRule, TlsMode,
};
pub use dav::{contact_to_vcard, contacts_to_vcards, parse_vcards, DavClient};
pub use error::{CoreError, Result};
pub use graph_auth::{
    delete_token_bundle, ensure_valid_access_token, load_token_bundle, login_pkce_loopback,
    poll_device_code, save_token_bundle, start_device_code, DeviceCodePrompt, OAuthTokenBundle,
};
pub use graph_backend::{fetch_profile, GraphBackend, GraphProfile};
pub use imap_backend::ImapBackend;
pub use mime::{html_to_reader_text, parse_rfc822, ParsedAttachment, ParsedMail};
pub use model::{
    conversation_subject, format_display_date, is_transient_send_error, outbox_backoff,
};
pub use model::{
    parse_mailto_uri, Account, Attachment, CalendarEvent, Contact, ContactSource,
    EventResponseStatus, Folder, FolderRole, FolderSelection, ListFilter, MailboxCounts,
    MailtoIntent, MeetingInvite, Message, NewEventDraft, OutboxItem, OutboxKind, OutgoingDraft,
    ProtocolKind, RecurrenceRule,
};
pub use model::{AutoReplySettings, AutoReplyStatus, ExternalAudience};
pub use rich_html::{
    count_external_images, has_markdown_formatting, link_label_mismatch, markdown_to_email_html,
    parse_html_blocks, parse_ics_invite, parse_message_blocks, parse_plain_blocks,
    sanitize_html_for_browser, RichBlock,
};
pub use secrets::{CredentialStore, SecretStorageKind};
pub use store::{FlagChange, MailStore};
pub use threads::ThreadLinks;
