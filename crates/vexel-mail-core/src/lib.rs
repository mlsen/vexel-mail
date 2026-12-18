pub mod backend;
pub mod config;
pub mod error;
pub mod model;
pub mod store;

pub use backend::{
    seed_demo_data_if_empty, CalendarBackend, ContactsBackend, MailBackend, SyncSummary,
};
pub use config::{AccountConfig, AppConfig};
pub use error::{CoreError, Result};
pub use model::{
    Account, Attachment, Folder, FolderRole, FolderSelection, ListFilter, MailboxCounts,
    MeetingInvite, Message, OutgoingDraft, ProtocolKind,
};
pub use store::MailStore;
