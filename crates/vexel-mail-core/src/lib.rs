pub mod backend;
pub mod config;
pub mod error;
pub mod imap_backend;
pub mod mime;
pub mod model;
pub mod rich_html;
pub mod secrets;
pub mod store;

pub use backend::{
    seed_demo_data_if_empty, CalendarBackend, ContactsBackend, MailBackend, SyncSummary,
};
pub use config::{guess_imap_smtp_hosts, AccountConfig, AppConfig, TlsMode};
pub use error::{CoreError, Result};
pub use imap_backend::ImapBackend;
pub use mime::{html_to_reader_text, parse_rfc822, ParsedAttachment, ParsedMail};
pub use model::{
    Account, Attachment, Folder, FolderRole, FolderSelection, ListFilter, MailboxCounts,
    MeetingInvite, Message, OutgoingDraft, ProtocolKind,
};
pub use rich_html::{
    has_markdown_formatting, markdown_to_email_html, parse_html_blocks, parse_message_blocks,
    parse_plain_blocks, sanitize_html_for_browser, RichBlock,
};
pub use secrets::{CredentialStore, SecretStorageKind};
pub use store::MailStore;
