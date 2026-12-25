use std::collections::HashMap;
use std::path::Path;

use base64::engine::general_purpose::STANDARD as BASE64_STD;
use base64::Engine;
use chrono::{DateTime, Duration, NaiveDateTime, TimeZone, Utc};
use serde::Deserialize;
use serde_json::json;
use tracing::{debug, info, warn};

use crate::backend::{
    attachment_digest, attachment_dir_name, mail_arrives_in, prune_vanished_folders,
    recipient_mailbox, save_attachment, sync_limit_for_role, SyncSummary,
};
use crate::config::AccountConfig;
use crate::error::{CoreError, Result};
use crate::graph_auth::ensure_valid_access_token;
use crate::http::{self, HttpError};
use crate::i18n::{t, tf, tnf};
use crate::mime::{html_to_reader_text, sanitize_filename};
use crate::model::{
    Attachment, AutoReplySettings, AutoReplyStatus, CalendarEvent, Contact, ContactSource,
    EventResponseStatus, ExternalAudience, Folder, FolderRole, MeetingInvite, Message,
    NewEventDraft, OutgoingDraft, ProtocolKind, RecurrenceRule,
};
use crate::outgoing_html::build_outgoing_body;
use crate::rich_html::parse_ics_invite;
use crate::secrets::CredentialStore;
use crate::store::{FlagChange, MailStore};
use crate::threads::ThreadLinks;

const GRAPH_BASE: &str = "https://graph.microsoft.com/v1.0";
const MESSAGE_SELECT: &str = "id,subject,bodyPreview,body,from,toRecipients,ccRecipients,bccRecipients,replyTo,receivedDateTime,isRead,flag,hasAttachments,internetMessageId,conversationId";

#[derive(Debug, Clone)]
pub struct GraphProfile {
    pub display_name: String,
    pub email: String,
}

#[derive(Debug, Deserialize)]
struct MeResponse {
    #[serde(rename = "displayName", default)]
    display_name: Option<String>,
    #[serde(default)]
    mail: Option<String>,
    #[serde(rename = "userPrincipalName", default)]
    user_principal_name: Option<String>,
}

#[derive(Debug, Deserialize)]
struct MailFoldersResponse {
    #[serde(default)]
    value: Vec<GraphFolder>,
}

#[derive(Debug, Deserialize)]
struct GraphFolder {
    id: String,
    #[serde(rename = "displayName", default)]
    display_name: String,
    /// How many folders lie directly in this one (when it was asked for).
    #[serde(rename = "childFolderCount", default)]
    child_folder_count: Option<u32>,
}

/// A mail folder with its place in the hierarchy.
#[derive(Debug)]
struct ListedFolder {
    folder: GraphFolder,
    /// Remote id of the folder it lies in; `None` at the top.
    parent: Option<String>,
}

/// What is asked of every folder in a listing.
const FOLDER_SELECT: &str = "id,displayName,childFolderCount";
/// Bounds for walking the folder tree: a mailbox deeper or larger than this is listed as
/// far as these go (and then counts as not completely listed).
const MAX_FOLDER_DEPTH: usize = 12;
const MAX_FOLDERS: usize = 2000;

/// Every mail folder of the mailbox: the top-level ones, and below each folder that has
/// children its `childFolders`, level by level, every listing with its `@odata.nextLink`
/// pages. The flag tells whether the whole tree was listed: only then is a folder that is
/// missing from it gone on the server.
fn list_mail_folders(base: &str, token: &str) -> Result<(Vec<ListedFolder>, bool)> {
    let (top, mut complete): (Vec<GraphFolder>, _) = graph_get_all(
        &format!("{base}/me/mailFolders?$top=100&$select={FOLDER_SELECT}"),
        token,
        false,
        10,
    )?;
    let mut out: Vec<ListedFolder> = top
        .into_iter()
        .map(|folder| ListedFolder {
            folder,
            parent: None,
        })
        .collect();
    // (index of the parent in `out`, its depth)
    let mut queue: std::collections::VecDeque<(usize, usize)> = (0..out.len())
        .filter(|&i| out[i].folder.child_folder_count.unwrap_or(0) > 0)
        .map(|i| (i, 1))
        .collect();
    while let Some((parent_idx, depth)) = queue.pop_front() {
        if depth > MAX_FOLDER_DEPTH || out.len() >= MAX_FOLDERS {
            complete = false;
            break;
        }
        let parent_id = out[parent_idx].folder.id.clone();
        let listed: Result<(Vec<GraphFolder>, bool)> = graph_get_all(
            &format!(
                "{base}/me/mailFolders/{parent_id}/childFolders?$top=100&$select={FOLDER_SELECT}"
            ),
            token,
            false,
            10,
        );
        match listed {
            Ok((children, all)) => {
                complete &= all;
                for folder in children {
                    // A folder listed twice (it cannot be, but the walk must end).
                    if out.iter().any(|f| f.folder.id == folder.id) {
                        continue;
                    }
                    let has_children = folder.child_folder_count.unwrap_or(0) > 0;
                    out.push(ListedFolder {
                        folder,
                        parent: Some(parent_id.clone()),
                    });
                    if has_children {
                        queue.push_back((out.len() - 1, depth + 1));
                    }
                }
            }
            Err(err) => {
                warn!(parent = %out[parent_idx].folder.display_name, error = %err, "could not list child folders");
                complete = false;
            }
        }
    }
    Ok((out, complete))
}

#[derive(Debug, Deserialize)]
struct MessagesListResponse {
    #[serde(default)]
    value: Vec<GraphMessage>,
    #[serde(rename = "@odata.nextLink", default)]
    next_link: Option<String>,
    #[serde(rename = "@odata.deltaLink", default)]
    delta_link: Option<String>,
}

#[derive(Debug, Deserialize)]
struct GraphMessage {
    id: String,
    #[serde(rename = "@removed", default)]
    removed: Option<serde_json::Value>,
    #[serde(default)]
    subject: Option<String>,
    #[serde(rename = "bodyPreview", default)]
    body_preview: Option<String>,
    #[serde(default)]
    body: Option<GraphItemBody>,
    #[serde(default)]
    from: Option<GraphRecipient>,
    #[serde(rename = "toRecipients", default)]
    to_recipients: Vec<GraphRecipient>,
    #[serde(rename = "ccRecipients", default)]
    cc_recipients: Vec<GraphRecipient>,
    /// Only given for our own mails; `None` if it was not asked for (an old delta link).
    #[serde(rename = "bccRecipients", default)]
    bcc_recipients: Option<Vec<GraphRecipient>>,
    #[serde(rename = "replyTo", default)]
    reply_to: Vec<GraphRecipient>,
    #[serde(rename = "receivedDateTime", default)]
    received_date_time: Option<String>,
    #[serde(rename = "isRead", default)]
    is_read: Option<bool>,
    #[serde(default)]
    flag: Option<GraphFlag>,
    #[serde(rename = "hasAttachments", default)]
    has_attachments: Option<bool>,
    #[serde(rename = "parentFolderId", default)]
    parent_folder_id: Option<String>,
    #[serde(rename = "internetMessageId", default)]
    internet_message_id: Option<String>,
    #[serde(rename = "conversationId", default)]
    conversation_id: Option<String>,
}

impl GraphFlag {
    fn is_set(&self) -> bool {
        self.flag_status.eq_ignore_ascii_case("flagged")
    }
}

/// MIME type and file extension of an Outlook item handed out as a file.
fn item_file_type(content: &[u8]) -> (&'static str, &'static str) {
    if content.starts_with(b"BEGIN:VCALENDAR") {
        ("text/calendar", ".ics")
    } else if content.starts_with(b"BEGIN:VCARD") {
        ("text/vcard", ".vcf")
    } else {
        ("message/rfc822", ".eml")
    }
}

impl GraphMessage {
    /// Whether this is not the whole mail but an entry of a delta answer with what changed.
    fn is_partial(&self) -> bool {
        self.body.is_none() || self.received_date_time.is_none()
    }

    /// Whether a partial entry says nothing beyond read and flagged.
    fn has_only_flags(&self) -> bool {
        self.subject.is_none()
            && self.body.is_none()
            && self.body_preview.is_none()
            && self.from.is_none()
            && self.to_recipients.is_empty()
            && self.cc_recipients.is_empty()
            && self.bcc_recipients.is_none()
            && self.reply_to.is_empty()
            && self.received_date_time.is_none()
            && self.has_attachments.is_none()
    }

    fn received(&self) -> Option<DateTime<Utc>> {
        self.received_date_time
            .as_deref()
            .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
            .map(|dt| dt.with_timezone(&Utc))
    }
}

/// What Graph says about a mail's conversation: its `Message-ID` and Exchange's own
/// conversation id. `None` when the answer carried neither (a delta link from before both
/// were asked for).
fn graph_thread_links(
    internet_message_id: Option<&str>,
    conversation_id: Option<&str>,
) -> Option<ThreadLinks> {
    let message_id = internet_message_id
        .map(|id| id.trim().trim_start_matches('<').trim_end_matches('>'))
        .filter(|id| !id.is_empty() && !id.contains(char::is_whitespace))
        .unwrap_or_default()
        .to_string();
    let conversation = conversation_id
        .map(str::trim)
        .filter(|c| !c.is_empty())
        .map(str::to_string);
    (!message_id.is_empty() || conversation.is_some()).then_some(ThreadLinks {
        message_id,
        references: String::new(),
        conversation,
    })
}

#[derive(Debug, Deserialize)]
struct GraphItemBody {
    #[serde(rename = "contentType", default)]
    content_type: String,
    #[serde(default)]
    content: String,
}

#[derive(Debug, Deserialize)]
struct GraphRecipient {
    #[serde(rename = "emailAddress", default)]
    email_address: Option<GraphEmailAddress>,
}

#[derive(Debug, Deserialize)]
struct GraphEmailAddress {
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    address: Option<String>,
}

#[derive(Debug, Deserialize)]
struct GraphFlag {
    #[serde(rename = "flagStatus", default)]
    flag_status: String,
}

#[derive(Debug, Deserialize)]
struct AttachmentsResponse {
    #[serde(default)]
    value: Vec<GraphAttachment>,
    #[serde(rename = "@odata.nextLink", default)]
    next_link: Option<String>,
}

#[derive(Debug, Deserialize)]
struct GraphAttachment {
    /// `#microsoft.graph.fileAttachment`, `…itemAttachment` or `…referenceAttachment`.
    #[serde(rename = "@odata.type", default)]
    odata_type: String,
    #[serde(default)]
    id: String,
    #[serde(default)]
    name: Option<String>,
    #[serde(rename = "contentType", default)]
    content_type: Option<String>,
    #[serde(default)]
    size: Option<u64>,
    #[serde(rename = "isInline", default)]
    is_inline: Option<bool>,
    #[serde(rename = "contentBytes", default)]
    content_bytes: Option<String>,
}

/// Consume one attachment page at a time: file contents can be large, and
/// a failure on any page means that the mail must be retried as a whole.
fn cache_graph_attachments(
    url: &str,
    local_msg_id: &str,
    attachments_dir: &Path,
    is_draft: bool,
    mut page: impl FnMut(&str) -> std::result::Result<AttachmentsResponse, GraphError>,
    mut download: impl FnMut(&str) -> std::result::Result<Vec<u8>, GraphError>,
) -> std::result::Result<(Vec<Attachment>, Option<MeetingInvite>), GraphError> {
    let mut out = Vec::new();
    let mut invite: Option<MeetingInvite> = None;
    let dir = attachment_dir_name(local_msg_id);
    let mut next = Some(url.to_string());
    let mut pages = 0;
    while let Some(page_url) = next.take() {
        pages += 1;
        if pages > 100 {
            return Err(GraphError {
                status: None,
                message: "incomplete attachment listing".into(),
            });
        }
        let resp = page(&page_url)?;
        next = resp.next_link;
        for ga in resp.value {
            let idx = out.len();
            if ga.is_inline.unwrap_or(false) {
                continue;
            }
            let mut filename = ga
                .name
                .as_deref()
                .map(sanitize_filename)
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| {
                    tf(
                        "mail.core.attachment_numbered_name",
                        &[("n", &(idx + 1).to_string())],
                    )
                });
            let mut mime_type = ga
                .content_type
                .filter(|ct| !ct.is_empty())
                .unwrap_or_else(|| "application/octet-stream".into());
            let mut size_bytes = ga.size.unwrap_or(0);
            let mut local_path = None;

            let content = match ga.content_bytes {
                Some(b64) => BASE64_STD.decode(b64.trim()).ok(),
                // A link to a file in the cloud: there is nothing to download.
                None if ga.odata_type.ends_with("referenceAttachment") => None,
                // A forwarded mail, appointment or contact: its content is only given out
                // as a file.
                None => {
                    let url = format!("{url}/{}/$value", ga.id);
                    match download(&url) {
                        Ok(bytes) => {
                            if ga.odata_type.ends_with("itemAttachment") {
                                let (mime, ext) = item_file_type(&bytes);
                                mime_type = mime.into();
                                if !filename.to_ascii_lowercase().ends_with(ext) {
                                    filename = sanitize_filename(&format!("{filename}{ext}"));
                                }
                            }
                            Some(bytes)
                        }
                        Err(err) if err.is_final() => {
                            warn!(error = %err.message, "attachment content is not available");
                            None
                        }
                        Err(err) => return Err(err),
                    }
                }
            };
            if let Some(bytes) = content {
                size_bytes = bytes.len() as u64;
                if invite.is_none()
                    && (mime_type.eq_ignore_ascii_case("text/calendar")
                        || filename.to_ascii_lowercase().ends_with(".ics"))
                {
                    if let Ok(ics_str) = std::str::from_utf8(&bytes) {
                        invite = parse_ics_invite(ics_str);
                    }
                }
                // Keep the files used by an open compose window unchanged when a
                // draft is refreshed with a different version of the same file.
                let path = if is_draft {
                    attachments_dir.join(format!("{dir}:{}", attachment_digest(&bytes)))
                } else {
                    attachments_dir.join(&dir)
                };
                local_path = save_attachment(&path, idx, &filename, &bytes);
            }

            out.push(Attachment {
                id: format!("{local_msg_id}:att:{idx}"),
                filename,
                mime_type,
                size_bytes,
                local_path,
            });
        }
    }
    Ok((out, invite))
}

/// Fetches the signed-in user's profile (`displayName` & email) via `GET /v1.0/me`.
pub fn fetch_profile(access_token: &str) -> Result<GraphProfile> {
    let url = format!("{GRAPH_BASE}/me?$select=displayName,mail,userPrincipalName");
    let me: MeResponse = graph_get_json(&url, access_token)?;
    let email = me
        .mail
        .filter(|s| !s.trim().is_empty())
        .or(me.user_principal_name)
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| CoreError::Backend(t("mail.core.graph.profile_without_email")))?;
    let display_name = me
        .display_name
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| email.split('@').next().unwrap_or(&email).to_string());
    Ok(GraphProfile {
        display_name,
        email,
    })
}

pub struct GraphBackend {
    cfg: AccountConfig,
    access_token: String,
    /// Where the API lives: [`GRAPH_BASE`], in tests a local server.
    base: String,
}

impl GraphBackend {
    pub fn from_config(cfg: &AccountConfig, secrets: &CredentialStore) -> Result<Self> {
        if cfg.protocol != ProtocolKind::Exchange365 {
            return Err(CoreError::Backend(tf(
                "mail.core.graph.not_m365_account",
                &[("account", &cfg.id)],
            )));
        }
        let access_token = ensure_valid_access_token(cfg, secrets)?;
        Ok(Self {
            cfg: cfg.clone(),
            access_token,
            base: GRAPH_BASE.into(),
        })
    }

    pub fn with_token(cfg: AccountConfig, access_token: String) -> Self {
        Self {
            cfg,
            access_token,
            base: GRAPH_BASE.into(),
        }
    }

    pub fn test_connection(&self) -> Result<String> {
        let base = self.base.as_str();
        let profile = fetch_profile(&self.access_token)?;
        let folders: MailFoldersResponse = graph_get_json(
            &format!("{base}/me/mailFolders?$top=50&$select=id,displayName"),
            &self.access_token,
        )?;
        Ok(tnf(
            "mail.core.graph.connected",
            folders.value.len(),
            &[("email", &profile.email)],
        ))
    }

    /// Reads the out-of-office settings (needs `MailboxSettings.ReadWrite`).
    pub fn get_auto_reply(&self) -> Result<AutoReplySettings> {
        let base = self.base.as_str();
        let raw: GraphAutoReply = graph_get_json(
            &format!("{base}/me/mailboxSettings/automaticRepliesSetting"),
            &self.access_token,
        )
        .map_err(mailbox_settings_hint)?;
        Ok(AutoReplySettings {
            status: AutoReplyStatus::from_graph_str(&raw.status),
            internal_message: html_to_reader_text(&raw.internal_reply_message)
                .trim()
                .to_string(),
            external_message: html_to_reader_text(&raw.external_reply_message)
                .trim()
                .to_string(),
            external_audience: ExternalAudience::from_graph_str(&raw.external_audience),
            start: raw
                .scheduled_start_date_time
                .as_ref()
                .and_then(graph_zoned_time),
            end: raw
                .scheduled_end_date_time
                .as_ref()
                .and_then(graph_zoned_time),
        })
    }

    pub fn set_auto_reply(&self, settings: &AutoReplySettings) -> Result<()> {
        let base = self.base.as_str();
        let mut inner = json!({
            "status": settings.status.as_graph_str(),
            "externalAudience": settings.external_audience.as_graph_str(),
            "internalReplyMessage": text_to_reply_html(&settings.internal_message),
            "externalReplyMessage": text_to_reply_html(&settings.external_message),
        });
        if settings.status == AutoReplyStatus::Scheduled {
            let (Some(start), Some(end)) = (settings.start, settings.end) else {
                return Err(CoreError::Backend(t(
                    "mail.core.graph.auto_reply_needs_range",
                )));
            };
            let fmt = |d: DateTime<Utc>| json!({ "dateTime": d.format("%Y-%m-%dT%H:%M:%S").to_string(), "timeZone": "UTC" });
            inner["scheduledStartDateTime"] = fmt(start);
            inner["scheduledEndDateTime"] = fmt(end);
        }
        graph_patch_json(
            &format!("{base}/me/mailboxSettings"),
            &self.access_token,
            &json!({ "automaticRepliesSetting": inner }),
        )
        .map_err(mailbox_settings_hint)
    }

    /// Creates a top-level mail folder; returns it for the local cache.
    pub fn create_folder(&self, name: &str) -> Result<Folder> {
        let base = self.base.as_str();
        let name = name.trim();
        if name.is_empty() {
            return Err(CoreError::Backend(t("mail.core.folder_name_missing")));
        }
        let created: GraphFolder = graph_post_json_returning(
            &format!("{base}/me/mailFolders"),
            &self.access_token,
            &json!({ "displayName": name }),
        )?;
        Ok(Folder {
            id: graph_folder_id(&self.cfg.id, &created.id),
            account_id: self.cfg.id.clone(),
            name: created.display_name,
            remote_name: created.id,
            role: FolderRole::Custom,
            unread_count: 0,
        })
    }

    pub fn rename_folder(&self, remote_id: &str, new_name: &str) -> Result<()> {
        let base = self.base.as_str();
        let new_name = new_name.trim();
        if new_name.is_empty() {
            return Err(CoreError::Backend(t("mail.core.folder_name_missing")));
        }
        graph_patch_json(
            &format!("{base}/me/mailFolders/{remote_id}"),
            &self.access_token,
            &json!({ "displayName": new_name }),
        )
    }

    /// Deletes a folder (Exchange moves it to "Gelöschte Elemente").
    pub fn delete_folder(&self, remote_id: &str) -> Result<()> {
        let base = self.base.as_str();
        graph_request(
            "DELETE",
            &format!("{base}/me/mailFolders/{remote_id}"),
            &self.access_token,
            None,
            false,
        )?;
        Ok(())
    }

    /// Synchronizes folders and messages (with incremental `@odata.deltaLink` when available).
    pub fn sync_account(
        &self,
        store: &MailStore,
        attachments_dir: &Path,
        max_per_folder: usize,
    ) -> Result<SyncSummary> {
        store.upsert_account(&self.cfg.to_account())?;

        let folders = self.sync_folder_list(store)?;

        // Every folder, custom ones and junk included: server rules file mail into them. After
        // the first round each one costs a single cheap delta request.
        let mut total = SyncSummary::default();
        for folder in &folders {
            let limit = sync_limit_for_role(folder.role, max_per_folder.max(15));
            match self.sync_folder(store, attachments_dir, folder, limit) {
                Ok(s) => {
                    // New junk is not "new mail" for the notification.
                    if folder.role != FolderRole::Spam {
                        total.fetched += s.fetched;
                    }
                    total.updated += s.updated;
                    total.new_mail += s.new_mail;
                }
                Err(err) => {
                    warn!(
                        account = %self.cfg.id,
                        folder = %folder.name,
                        error = %err,
                        "failed to sync Exchange 365 folder"
                    );
                }
            }
        }

        info!(
            account = %self.cfg.id,
            fetched = total.fetched,
            updated = total.updated,
            "Exchange 365 Graph sync complete"
        );
        Ok(total)
    }

    /// Brings the cached folder list up to date with the server's: every folder
    /// of the tree, nested ones included, each with the folder it lies in. Folders that are
    /// gone on the server are dropped with their mails, but only when the whole tree could
    /// be listed: a child listing that failed must not look like deleted folders.
    fn sync_folder_list(&self, store: &MailStore) -> Result<Vec<Folder>> {
        let base = self.base.as_str();
        // Resolve well-known folder IDs so German/English/localized mailboxes map 100% accurately
        let mut well_known_roles: Vec<(String, FolderRole)> = Vec::new();
        for (wk_name, role) in [
            ("inbox", FolderRole::Inbox),
            ("sentitems", FolderRole::Sent),
            ("drafts", FolderRole::Drafts),
            ("archive", FolderRole::Archive),
            ("deleteditems", FolderRole::Trash),
            ("junkemail", FolderRole::Spam),
        ] {
            if let Ok(gf) = graph_get_json::<GraphFolder>(
                &format!("{base}/me/mailFolders/{wk_name}?$select=id,displayName"),
                &self.access_token,
            ) {
                well_known_roles.push((gf.id, role));
            }
        }

        let (listed, complete) = list_mail_folders(base, &self.access_token)?;

        let mut folders = Vec::new();
        for ListedFolder { folder: gf, parent } in listed {
            let role = well_known_roles
                .iter()
                .find(|(id, _)| id == &gf.id)
                .map(|(_, r)| *r)
                .unwrap_or_else(|| match parent {
                    // By its name only at the top: "Archiv" inside another folder is the
                    // user's own folder, not the mailbox's archive.
                    None => classify_graph_folder(&gf.display_name),
                    Some(_) => FolderRole::Custom,
                });

            let folder = Folder {
                id: graph_folder_id(&self.cfg.id, &gf.id),
                account_id: self.cfg.id.clone(),
                name: gf.display_name.clone(),
                remote_name: gf.id,
                role,
                unread_count: 0,
            };
            store.upsert_folder(&folder)?;
            let parent_id = parent.map(|p| graph_folder_id(&self.cfg.id, &p));
            store.set_folder_parent(&folder.id, parent_id.as_deref())?;
            folders.push(folder);
        }
        if complete {
            let vanished = prune_vanished_folders(store, &self.cfg.id, &folders)?;
            if vanished > 0 {
                info!(account = %self.cfg.id, vanished, "dropped folders that are gone on the server");
            }
        }
        Ok(folders)
    }

    pub fn sync_folder(
        &self,
        store: &MailStore,
        attachments_dir: &Path,
        folder: &Folder,
        max_messages: usize,
    ) -> Result<SyncSummary> {
        let existing = store.existing_remote_uids(&self.cfg.id, &folder.id)?;
        let stored_delta = store.get_delta_link(&self.cfg.id, &folder.id)?;
        let mut summary = SyncSummary::default();

        if let Some(delta_url) = stored_delta {
            // Fast incremental delta sync!
            let mut next_url = Some(delta_url);
            let mut pages = 0usize;
            while let Some(url) = next_url.take() {
                pages += 1;
                if pages > 8 {
                    // Bound the work per tick, but persist the resume point: a `nextLink` is a
                    // valid continuation, so the next tick picks up exactly here instead of
                    // replaying the same pages forever.
                    let _ = store.set_delta_link(&self.cfg.id, &folder.id, &url);
                    break;
                }
                let page: MessagesListResponse = match graph_get_json_status(
                    &url,
                    &self.access_token,
                ) {
                    Ok(p) => p,
                    Err(err) if err.needs_resync() => {
                        warn!(folder = %folder.name, error = %err.message, "delta token expired, falling back to full page sync");
                        // What was deleted or moved away since the last delta round is not
                        // reported any more, and the page sync below never removes anything:
                        // without this, such mails would stay in the list for good. Mails
                        // that exist only here (a draft kept locally) are not the server's.
                        for (remote_uid, (local_id, ..)) in &existing {
                            if !is_local_only_uid(remote_uid) {
                                store.delete_message(local_id)?;
                            }
                        }
                        return self.sync_folder_recent(
                            store,
                            attachments_dir,
                            folder,
                            max_messages,
                        );
                    }
                    // Network errors / throttling: keep the delta link and retry next tick.
                    Err(err) => return Err(err.into()),
                };
                for gm in page.value {
                    let msg_id = graph_message_id(&self.cfg.id, &gm.id);
                    if gm.removed.is_some() {
                        let _ = store.delete_message(&msg_id);
                        summary.updated += 1;
                        continue;
                    }
                    let is_existing = existing.contains_key(&gm.id);
                    // Graph only promises the id and what changed (a mail read on the phone
                    // may come as id and `isRead`): the rest must not count as empty.
                    let gm = if gm.is_partial() {
                        if is_existing && gm.has_only_flags() {
                            store.change_flags(
                                &msg_id,
                                gm.is_read.map(|read| !read),
                                gm.flag.as_ref().map(GraphFlag::is_set),
                            )?;
                            summary.updated += 1;
                            continue;
                        }
                        match self.fetch_message(&gm.id) {
                            Ok(full) => full,
                            Err(err) if err.is_final() => {
                                debug!(error = %err.message, "changed mail is not there any more");
                                continue;
                            }
                            Err(err) => return Err(err.into()),
                        }
                    } else {
                        gm
                    };
                    let unread = !gm.is_read.unwrap_or(true);
                    self.store_graph_message(store, attachments_dir, folder, gm)?;
                    if is_existing {
                        summary.updated += 1;
                    } else {
                        summary.fetched += 1;
                        summary.new_mail += usize::from(unread && mail_arrives_in(folder.role));
                    }
                }
                if let Some(dl) = page.delta_link {
                    let _ = store.set_delta_link(&self.cfg.id, &folder.id, &dl);
                }
                next_url = page.next_link;
            }
            summary.updated += self.retry_attachments(store, attachments_dir, folder)?;
            return Ok(summary);
        }

        self.sync_folder_recent(store, attachments_dir, folder, max_messages)
    }

    /// Message-ID and References (space-joined) of a mail, for an answer to it.
    fn thread_headers(
        &self,
        remote_id: &str,
    ) -> std::result::Result<Option<(String, String)>, GraphError> {
        #[derive(Deserialize)]
        struct Header {
            name: String,
            value: String,
        }
        #[derive(Deserialize)]
        struct Headers {
            #[serde(rename = "internetMessageId", default)]
            message_id: Option<String>,
            /// Missing for mails that never went over the internet (our own drafts).
            #[serde(rename = "internetMessageHeaders", default)]
            headers: Vec<Header>,
        }
        let base = self.base.as_str();
        let mail: Headers = graph_get_json_status(
            &format!(
                "{base}/me/messages/{remote_id}?$select=internetMessageId,internetMessageHeaders"
            ),
            &self.access_token,
        )?;
        let one_line = |v: &str| v.split_whitespace().collect::<Vec<_>>().join(" ");
        let mut raw = String::new();
        if let Some(id) = &mail.message_id {
            raw.push_str(&format!("Message-ID: {}\r\n", one_line(id)));
        }
        for h in &mail.headers {
            if h.name.eq_ignore_ascii_case("References")
                || h.name.eq_ignore_ascii_case("In-Reply-To")
            {
                raw.push_str(&format!("{}: {}\r\n", h.name, one_line(&h.value)));
            }
        }
        raw.push_str("\r\n");
        Ok(crate::mime::parse_thread_headers(raw.as_bytes()))
    }

    fn fetch_message(&self, remote_id: &str) -> std::result::Result<GraphMessage, GraphError> {
        let base = self.base.as_str();
        graph_get_json_status(
            &format!("{base}/me/messages/{remote_id}?$select={MESSAGE_SELECT}"),
            &self.access_token,
        )
    }

    /// Downloads the attachments that could not be loaded when their mail was stored.
    /// Returns how many mails are complete now.
    fn retry_attachments(
        &self,
        store: &MailStore,
        attachments_dir: &Path,
        folder: &Folder,
    ) -> Result<usize> {
        let mut completed = 0;
        for (msg_id, remote_id) in store.attachments_missing(&folder.id)? {
            match self.fetch_and_cache_attachments(
                &remote_id,
                &msg_id,
                attachments_dir,
                folder.role == FolderRole::Drafts,
            ) {
                Ok((attachments, invite)) => {
                    let crypto = crate::crypto::crypto_hint_from_attachments(&attachments);
                    store.complete_attachments(
                        &msg_id,
                        &attachments,
                        invite.as_ref(),
                        crypto.as_ref(),
                    )?;
                    completed += 1;
                }
                Err(err) => {
                    warn!(error = %err.message, "attachments could not be loaded again");
                    store.attachments_failed(&msg_id)?;
                }
            }
        }
        Ok(completed)
    }

    fn sync_folder_recent(
        &self,
        store: &MailStore,
        attachments_dir: &Path,
        folder: &Folder,
        max_messages: usize,
    ) -> Result<SyncSummary> {
        let base = self.base.as_str();
        let existing = store.existing_remote_uids(&self.cfg.id, &folder.id)?;
        let select = MESSAGE_SELECT;

        // Prime a `@odata.deltaLink` via `$deltatoken=latest` BEFORE the full fetch so mail
        // arriving while we download is replayed by the first delta round instead of being lost.
        // Future background ticks then fetch only new, modified or deleted messages.
        let primed_delta = {
            let delta_init = format!(
                "{base}/me/mailFolders/{}/messages/delta?$deltatoken=latest&$select={}",
                folder.remote_name, select
            );
            graph_get_json::<MessagesListResponse>(&delta_init, &self.access_token)
                .ok()
                .and_then(|resp| resp.delta_link)
        };

        let url = format!(
            "{base}/me/mailFolders/{}/messages?$top={}&$orderby=receivedDateTime%20desc&$select={}",
            folder.remote_name, max_messages, select
        );
        let page: MessagesListResponse = graph_get_json(&url, &self.access_token)?;
        let reached = page.value.iter().filter_map(GraphMessage::received).min();
        let mut summary = SyncSummary::default();

        for gm in page.value {
            let unread = !gm.is_read.unwrap_or(true);
            let flagged = gm.flag.as_ref().is_some_and(GraphFlag::is_set);
            if let Some((local_id, prev_unread, prev_flagged, html_synced)) = existing.get(&gm.id) {
                if *html_synced && folder.role != FolderRole::Drafts {
                    if *prev_unread != unread || *prev_flagged != flagged {
                        let _ = store.update_flags(local_id, unread, flagged);
                        summary.updated += 1;
                    }
                    continue;
                }
            }
            let is_existing = existing.contains_key(&gm.id);
            self.store_graph_message(store, attachments_dir, folder, gm)?;
            if is_existing {
                summary.updated += 1;
            } else {
                summary.fetched += 1;
                summary.new_mail += usize::from(unread && mail_arrives_in(folder.role));
            }
        }

        store.set_folder_loaded_from(&folder.id, reached)?;
        if let Some(dl) = primed_delta {
            store.set_delta_link(&self.cfg.id, &folder.id, &dl)?;
        }

        debug!(
            account = %self.cfg.id,
            folder = %folder.name,
            fetched = summary.fetched,
            updated = summary.updated,
            "synced Graph folder"
        );
        Ok(summary)
    }

    /// Loads up to `count` more mails of `folder`, going on where the gapless part of the
    /// cache ends. Single older mails from a server search do not count as "loaded up to".
    pub fn load_older(
        &self,
        store: &MailStore,
        attachments_dir: &Path,
        folder: &Folder,
        count: usize,
    ) -> Result<SyncSummary> {
        let base = self.base.as_str();
        let existing = store.existing_remote_uids(&self.cfg.id, &folder.id)?;
        let mut summary = SyncSummary::default();
        let from = match store.folder_loaded_from(&folder.id)? {
            Some(from) => from,
            // A cache from before this was recorded: look where the first gap is.
            None => match self.first_missing(folder, &existing)? {
                Some(from) => from,
                None => return Ok(summary),
            },
        };
        // "Up to and including": several mails can have arrived in the same second.
        let mut next = Some(format!(
            "{base}/me/mailFolders/{}/messages?$top={}&$orderby=receivedDateTime%20desc&$select={MESSAGE_SELECT}&$filter=receivedDateTime%20le%20{}",
            folder.remote_name,
            count.clamp(1, 100),
            from.format("%Y-%m-%dT%H:%M:%SZ")
        ));
        // A page may hold nothing but mails that are cached already: go on to the next one.
        while let Some(url) = next.take().filter(|_| summary.fetched == 0) {
            let page: MessagesListResponse = graph_get_json(&url, &self.access_token)?;
            let reached = page.value.iter().filter_map(GraphMessage::received).min();
            for gm in page.value {
                if existing.contains_key(&gm.id) {
                    continue;
                }
                self.store_graph_message(store, attachments_dir, folder, gm)?;
                summary.fetched += 1;
            }
            if reached.is_some() {
                store.set_folder_loaded_from(&folder.id, reached)?;
            }
            next = page.next_link;
        }
        Ok(summary)
    }

    /// Receive time of the newest mail of `folder` that is not cached; `None` if all are.
    fn first_missing(
        &self,
        folder: &Folder,
        existing: &HashMap<String, (String, bool, bool, bool)>,
    ) -> Result<Option<DateTime<Utc>>> {
        let base = self.base.as_str();
        let mut next = Some(format!(
            "{base}/me/mailFolders/{}/messages?$top=500&$orderby=receivedDateTime%20desc&$select=id,receivedDateTime",
            folder.remote_name
        ));
        while let Some(url) = next.take() {
            let page: MessagesListResponse = graph_get_json(&url, &self.access_token)?;
            let missing = page
                .value
                .iter()
                .filter(|gm| !existing.contains_key(&gm.id))
                .find_map(GraphMessage::received);
            if missing.is_some() {
                return Ok(missing);
            }
            next = page.next_link;
        }
        Ok(None)
    }

    /// Full-text search over the whole mailbox (`$search`); hits that are not cached yet are
    /// stored in their folder, so the local search shows them.
    pub fn search_server(
        &self,
        store: &MailStore,
        attachments_dir: &Path,
        query: &str,
        top: usize,
    ) -> Result<SyncSummary> {
        let base = self.base.as_str();
        // Graph's $search speaks KQL: sender, recipient and subject operators carry over.
        let terms = crate::store::ServerSearchTerms::parse(query);
        if terms.is_empty() {
            return Ok(SyncSummary::default());
        }
        let clean = |v: &str| v.replace('"', " ").trim().to_string();
        let mut kql = vec![clean(&terms.text)];
        for (key, values) in [
            ("from", &terms.from),
            ("to", &terms.to),
            ("subject", &terms.subject),
        ] {
            for v in values {
                // A value with spaces cannot be quoted inside $search: search it as text.
                let v = clean(v);
                kql.push(if v.contains(char::is_whitespace) {
                    v
                } else {
                    format!("{key}:{v}")
                });
            }
        }
        kql.retain(|p| !p.is_empty());
        let q = kql.join(" ");
        let encoded: String = format!("\"{q}\"")
            .bytes()
            .map(|b| match b {
                b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                    (b as char).to_string()
                }
                _ => format!("%{b:02X}"),
            })
            .collect();
        let url = format!(
            "{base}/me/messages?$search={encoded}&$top={}&$select={MESSAGE_SELECT},parentFolderId",
            top.clamp(1, 250)
        );
        let page: MessagesListResponse = graph_get_json(&url, &self.access_token)?;
        let folders: Vec<Folder> = store
            .list_folders()?
            .into_iter()
            .filter(|f| f.account_id == self.cfg.id)
            .collect();
        let mut summary = SyncSummary::default();
        for gm in page.value {
            let Some(folder) = gm
                .parent_folder_id
                .as_deref()
                .and_then(|pid| folders.iter().find(|f| f.remote_name == pid))
            else {
                continue;
            };
            if store
                .get_message(&graph_message_id(&self.cfg.id, &gm.id))?
                .is_some()
            {
                continue;
            }
            self.store_graph_message(store, attachments_dir, folder, gm)?;
            summary.fetched += 1;
        }
        Ok(summary)
    }

    fn store_graph_message(
        &self,
        store: &MailStore,
        attachments_dir: &Path,
        folder: &Folder,
        mut gm: GraphMessage,
    ) -> Result<()> {
        let is_draft = folder.role == FolderRole::Drafts;
        if is_draft && gm.bcc_recipients.is_none() {
            if let Ok(full) = self.fetch_message(&gm.id) {
                gm = full;
            }
        }
        let msg_id = graph_message_id(&self.cfg.id, &gm.id);
        let received_at = gm.received().unwrap_or_else(Utc::now);
        let links = graph_thread_links(
            gm.internet_message_id.as_deref(),
            gm.conversation_id.as_deref(),
        );

        let (sender_name, sender_email) = gm
            .from
            .and_then(|r| r.email_address)
            .map(|ea| {
                let addr = ea.address.unwrap_or_else(|| "unknown@invalid".into());
                let name = ea
                    .name
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or_else(|| addr.clone());
                (name, addr)
            })
            .unwrap_or_else(|| (t("mail.core.unknown_sender"), "unknown@invalid".into()));

        let addresses = |list: Vec<GraphRecipient>| -> Vec<String> {
            list.into_iter()
                .filter_map(|r| r.email_address.and_then(|a| a.address))
                .collect()
        };
        let reply_to = addresses(gm.reply_to);
        let to = addresses(gm.to_recipients);
        let cc = addresses(gm.cc_recipients);
        // To + Cc: "Allen antworten" needs both.
        let recipients: Vec<String> = to.iter().chain(&cc).cloned().collect();
        // Without the Bcc list the draft is not known in full.
        let draft_fields = gm
            .bcc_recipients
            .filter(|_| is_draft)
            .map(|bcc| OutgoingDraft {
                to,
                cc,
                bcc: addresses(bcc),
                reply_to: reply_to.first().cloned(),
                ..Default::default()
            });

        let subject = gm
            .subject
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(crate::model::no_subject_label);

        let (body_text, body_html) = match gm.body {
            Some(b) if b.content_type.eq_ignore_ascii_case("html") => {
                let text = html_to_reader_text(&b.content);
                let html = if b.content.trim().is_empty() {
                    None
                } else {
                    Some(b.content)
                };
                (text, html)
            }
            Some(b) => (b.content, None),
            None => (gm.body_preview.clone().unwrap_or_default(), None),
        };

        let snippet = gm
            .body_preview
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| body_text.chars().take(140).collect());

        let unread = !gm.is_read.unwrap_or(true);
        let flagged = gm.flag.as_ref().is_some_and(GraphFlag::is_set);

        let mut attachments = Vec::new();
        let mut attachments_failed = false;
        let mut invite: Option<MeetingInvite> = None;
        if gm.has_attachments.unwrap_or(false) {
            // A draft edited on another device keeps its Graph id while its files
            // change. Only received and sent messages can reuse the old attachments.
            let cached = if is_draft {
                None
            } else {
                store
                    .get_message(&msg_id)?
                    .filter(|m| !m.attachments.is_empty())
            };
            if let Some(prev) = cached {
                attachments = prev.attachments;
                invite = prev.invite;
            } else {
                match self.fetch_and_cache_attachments(&gm.id, &msg_id, attachments_dir, is_draft) {
                    Ok((atts, parsed_inv)) => {
                        attachments = atts;
                        invite = parsed_inv;
                    }
                    // The mail itself is shown; the next syncs try again.
                    Err(err) => {
                        warn!(error = %err.message, "attachments could not be loaded");
                        attachments_failed = true;
                    }
                }
            }
        }

        let msg = Message {
            id: msg_id,
            account_id: self.cfg.id.clone(),
            account_protocol: ProtocolKind::Exchange365,
            folder_id: folder.id.clone(),
            folder_role: folder.role,
            remote_uid: gm.id,
            sender_name,
            sender_email,
            // A draft without recipients must reopen with an empty "An" field.
            recipients: if recipients.is_empty() && folder.role != FolderRole::Drafts {
                vec![self.cfg.email.clone()]
            } else {
                recipients
            },
            subject,
            snippet,
            body_text,
            body_html,
            received_at,
            unread,
            flagged,
            crypto: crate::crypto::crypto_hint_from_attachments(&attachments),
            attachments,
            invite,
            reply_to,
            list_unsubscribe: None,
            raw_headers: None,
        };
        store.upsert_message_details(
            &msg,
            links.as_ref(),
            draft_fields.as_ref(),
            attachments_failed,
        )
    }

    fn fetch_and_cache_attachments(
        &self,
        remote_msg_id: &str,
        local_msg_id: &str,
        attachments_dir: &Path,
        is_draft: bool,
    ) -> std::result::Result<(Vec<Attachment>, Option<MeetingInvite>), GraphError> {
        let base = self.base.as_str();
        let url = format!("{base}/me/messages/{remote_msg_id}/attachments");
        cache_graph_attachments(
            &url,
            local_msg_id,
            attachments_dir,
            is_draft,
            |page| graph_get_json_status(page, &self.access_token),
            |item| graph_get_bytes(item, &self.access_token),
        )
    }

    /// Sends read and flagged states set here to the server and notes in `store` which of them
    /// it has taken. `Err` only without a connection; what failed otherwise stays for the next
    /// time, unless the server will never take it (the mail is gone).
    pub fn send_flags(&self, store: &MailStore, changes: &[FlagChange]) -> Result<()> {
        let base = self.base.as_str();
        for c in changes {
            let mut payload = serde_json::Map::new();
            if let Some(unread) = c.unread {
                payload.insert("isRead".into(), json!(!unread));
            }
            if let Some(flagged) = c.flagged {
                let status = if flagged { "flagged" } else { "notFlagged" };
                payload.insert("flag".into(), json!({ "flagStatus": status }));
            }
            let url = format!("{base}/me/messages/{}", c.remote_uid);
            let payload = serde_json::Value::Object(payload);
            match graph_request("PATCH", &url, &self.access_token, Some(&payload), false) {
                Ok(_) => {}
                Err(err) if err.status.is_none() => return Err(err.into()),
                Err(err) => {
                    warn!(message = %c.message_id, error = %err.message, "flags not taken");
                    if !err.is_final() {
                        continue;
                    }
                }
            }
            store.flags_sent(&c.message_id, c.unread, c.flagged)?;
        }
        Ok(())
    }

    /// Moves a message on the server and replaces the local row: Graph assigns the moved
    /// message a new id, so the old one must not be used for further actions.
    pub fn move_message(
        &self,
        store: &MailStore,
        attachments_dir: &Path,
        local_id: &str,
        remote_id: &str,
        dest: &Folder,
    ) -> Result<()> {
        let base = self.base.as_str();
        let url = format!("{base}/me/messages/{remote_id}/move");
        let moved: GraphMessage = graph_post_json_returning(
            &url,
            &self.access_token,
            &json!({ "destinationId": dest.remote_name }),
        )?;
        store.delete_message(local_id)?;
        self.store_graph_message(store, attachments_dir, dest, moved)
    }

    /// Sends `draft`. With `reply_to_remote` (the Graph id of the mail being answered) the
    /// mail goes out via `createReply`, so Exchange sets In-Reply-To/References and keeps the
    /// conversation together; if the original is gone, it falls back to a plain `sendMail`.
    pub fn send_mail(&self, draft: &OutgoingDraft, reply_to_remote: Option<&str>) -> Result<()> {
        let base = self.base.as_str();
        if !draft.has_recipients() {
            return Err(CoreError::Backend(t("mail.core.no_recipient")));
        }
        let replied = self.replied_mail(draft, reply_to_remote);
        if draft.sign || draft.encrypt {
            // Graph can't sign/encrypt; it sends a ready-made MIME message as is.
            return self.send_mime(draft, replied.as_deref());
        }
        let (msg_obj, attachments) = draft_payload(draft, false)?;
        if let Some(remote_id) = &replied {
            match self.send_as_reply(remote_id, &msg_obj, &attachments) {
                Ok(()) => {
                    info!(account = %self.cfg.id, to = ?draft.to, "Exchange 365 reply sent");
                    return Ok(());
                }
                Err(ReplyError::NoDraft(err)) => {
                    warn!(%err, "createReply failed, sending as new mail");
                }
                Err(ReplyError::Failed(err)) => return Err(err),
            }
        }
        if let Some(payload) = direct_mail_payload(&msg_obj, &attachments)? {
            graph_request_bytes(
                "POST",
                &format!("{base}/me/sendMail"),
                &self.access_token,
                Some(&payload),
                false,
            )?;
        } else {
            // Too much for one request: build the mail as a draft, file by file.
            let id = self.create_draft(&msg_obj, &attachments)?;
            self.send_created(&id)?;
        }
        info!(account = %self.cfg.id, to = ?draft.to, attachments = draft.attachments.len(), "Exchange 365 Graph mail sent");
        Ok(())
    }

    /// Sends `draft` as a MIME message built here (OpenPGP / S/MIME): `POST /me/sendMail`
    /// with the base64 MIME text; Exchange keeps a copy in Sent Items. `reply_to_remote` is
    /// the Graph id of the mail being answered.
    fn send_mime(&self, draft: &OutgoingDraft, reply_to_remote: Option<&str>) -> Result<()> {
        let base = self.base.as_str();
        let thread = reply_to_remote.and_then(|id| match self.thread_headers(id) {
            Ok(thread) => thread,
            Err(err) => {
                warn!(error = %err.message, "mail being answered not readable, sending as new mail");
                None
            }
        });
        let email = crate::imap_backend::build_mime_message(
            &self.cfg,
            draft,
            thread
                .as_ref()
                .map(|(id, refs)| (id.as_str(), refs.as_str())),
            crate::imap_backend::MimePurpose::Graph,
        )?;
        let b64 = BASE64_STD.encode(email.formatted());
        if b64.len() > GRAPH_MAX_REQUEST {
            return Err(CoreError::Backend(t("mail.core.graph.protected_too_large")));
        }
        let auth = format!("Bearer {}", self.access_token);
        let resp = http::send(
            "POST",
            &format!("{base}/me/sendMail"),
            &[("Authorization", &auth), ("Content-Type", "text/plain")],
            Some(b64.as_bytes()),
        );
        match resp {
            Ok(_) => {
                info!(account = %self.cfg.id, to = ?draft.to, "Exchange 365 MIME mail sent (signed/encrypted)");
                Ok(())
            }
            Err(HttpError::Status(code, r)) => Err(CoreError::Backend(format!(
                "Microsoft Graph POST HTTP {code}: {}",
                extract_graph_error(&http::text(r).unwrap_or_default())
            ))),
            Err(err) => Err(CoreError::Backend(tf(
                "mail.core.graph.network_error",
                &[("err", &err.to_string())],
            ))),
        }
    }

    /// Creates `draft` in the mailbox's Drafts folder (`POST /me/messages`), attachments
    /// included, so it can be continued here or in Outlook. An answer (`reply_to_remote`: the
    /// Graph id of the mail being answered) is created as one. Returns the draft's id, for
    /// [`MailStore::note_server_draft`].
    pub fn save_draft(
        &self,
        draft: &OutgoingDraft,
        reply_to_remote: Option<&str>,
    ) -> Result<String> {
        let (msg_obj, attachments) = draft_payload(draft, true)?;
        if let Some(remote_id) = self.replied_mail(draft, reply_to_remote) {
            match self.create_reply(&remote_id, &msg_obj) {
                Ok(id) => return self.attach_all(&id, &attachments).map(|()| id),
                Err(err) => warn!(%err, "createReply failed, saving as a new mail"),
            }
        }
        self.create_draft(&msg_obj, &attachments)
    }

    /// Creates the draft of an answer to `remote_id` and returns its id; Exchange connects
    /// the two.
    fn create_reply(&self, remote_id: &str, msg_obj: &serde_json::Value) -> Result<String> {
        let base = self.base.as_str();
        let created: CreatedMessage = graph_post_json_returning(
            &format!("{base}/me/messages/{remote_id}/createReply"),
            &self.access_token,
            &json!({ "message": msg_obj }),
        )?;
        Ok(created.id)
    }

    /// The Graph id of the mail `draft` answers: `known`, or looked up when the draft only
    /// has its Message-ID.
    fn replied_mail(&self, draft: &OutgoingDraft, known: Option<&str>) -> Option<String> {
        #[derive(Deserialize)]
        struct Found {
            #[serde(default)]
            value: Vec<CreatedMessage>,
        }
        if let Some(id) = known.filter(|id| !id.is_empty()) {
            return Some(id.to_string());
        }
        let message_id = draft
            .in_reply_to
            .as_deref()
            .filter(|id| id.starts_with('<'))?;
        let base = self.base.as_str();
        let filter = format!("internetMessageId eq '{}'", message_id.replace('\'', "''"));
        let filter: String = url::form_urlencoded::byte_serialize(filter.as_bytes()).collect();
        let filter = filter.replace('+', "%20");
        let found: Found = graph_get_json(
            &format!("{base}/me/messages?$select=id&$filter={filter}"),
            &self.access_token,
        )
        .map_err(|err| warn!(%err, "mail being answered not found"))
        .ok()?;
        found.value.into_iter().next().map(|m| m.id)
    }

    /// Creates a mail in Drafts with its attachments and returns its id. Nothing half-built
    /// stays behind on an error.
    fn create_draft(
        &self,
        msg_obj: &serde_json::Value,
        attachments: &[GraphUpload],
    ) -> Result<String> {
        let base = self.base.as_str();
        let created: CreatedMessage =
            graph_post_json_returning(&format!("{base}/me/messages"), &self.access_token, msg_obj)?;
        self.attach_all(&created.id, attachments)?;
        Ok(created.id)
    }

    /// Adds `attachments` to the draft `remote_id`; on an error the draft is deleted.
    fn attach_all(&self, remote_id: &str, attachments: &[GraphUpload]) -> Result<()> {
        let res = attachments
            .iter()
            .try_for_each(|att| self.attach(remote_id, att));
        if res.is_err() {
            let _ = self.delete_remote(remote_id);
        }
        res
    }

    /// Adds one attachment to a draft: small ones in one request, larger ones in pieces
    /// through an upload session (Graph refuses them otherwise).
    fn attach(&self, remote_id: &str, att: &GraphUpload) -> Result<()> {
        #[derive(Deserialize)]
        struct Session {
            #[serde(rename = "uploadUrl")]
            upload_url: String,
        }
        let base = self.base.as_str();
        let url = format!("{base}/me/messages/{remote_id}/attachments");
        if att.data.len() <= GRAPH_DIRECT_BYTES {
            return graph_post_json(&url, &self.access_token, &att.to_json());
        }
        let session: Session = graph_post_json_returning(
            &format!("{url}/createUploadSession"),
            &self.access_token,
            &json!({ "AttachmentItem": att.to_upload_item() }),
        )?;
        let total = att.data.len();
        let mut start = 0;
        for piece in att.data.chunks(GRAPH_UPLOAD_PIECE) {
            let end = start + piece.len();
            upload_piece(
                &session.upload_url,
                piece,
                &format!("bytes {start}-{}/{total}", end - 1),
            )?;
            start = end;
        }
        Ok(())
    }

    /// Sends the draft `remote_id`; if that fails, the draft is deleted (the caller still
    /// has the mail and may send it again).
    fn send_created(&self, remote_id: &str) -> Result<()> {
        let base = self.base.as_str();
        let res = graph_post_json(
            &format!("{base}/me/messages/{remote_id}/send"),
            &self.access_token,
            &serde_json::Value::Null,
        );
        if res.is_err() {
            let _ = self.delete_remote(remote_id);
        }
        res
    }

    /// Permanently deletes one message (e.g. a draft that was sent or replaced).
    pub fn delete_remote(&self, remote_id: &str) -> Result<()> {
        let base = self.base.as_str();
        let url = format!("{base}/me/messages/{remote_id}");
        graph_request("DELETE", &url, &self.access_token, None, false)?;
        Ok(())
    }

    fn send_as_reply(
        &self,
        remote_id: &str,
        msg_obj: &serde_json::Value,
        attachments: &[GraphUpload],
    ) -> std::result::Result<(), ReplyError> {
        let id = self
            .create_reply(remote_id, msg_obj)
            .map_err(ReplyError::NoDraft)?;
        self.attach_all(&id, attachments)
            .and_then(|()| self.send_created(&id))
            .map_err(ReplyError::Failed)
    }

    // -----------------------------------------------------------------------
    // Microsoft Graph Calendar & Contacts
    // -----------------------------------------------------------------------

    /// Synchronizes calendar events for the window `[now - 60d, now + 365d]` into SQLite.
    pub fn sync_calendar(&self, store: &MailStore) -> Result<usize> {
        let base = self.base.as_str();
        let window_start = (Utc::now() - Duration::days(60))
            .date_naive()
            .and_hms_opt(0, 0, 0)
            .unwrap_or_default()
            .and_utc();
        let window_end = (Utc::now() + Duration::days(366))
            .date_naive()
            .and_hms_opt(0, 0, 0)
            .unwrap_or_default()
            .and_utc();
        let start = window_start.format("%Y-%m-%dT%H:%M:%SZ").to_string();
        let end = window_end.format("%Y-%m-%dT%H:%M:%SZ").to_string();
        let url = format!(
            "{base}/me/calendarView?startDateTime={start}&endDateTime={end}&$top=250&$orderby=start/dateTime&$select=id,subject,start,end,location,organizer,isAllDay,responseStatus,bodyPreview,onlineMeeting,onlineMeetingUrl,isReminderOn,reminderMinutesBeforeStart"
        );
        let (items, complete): (Vec<GraphEventItem>, _) =
            graph_get_all(&url, &self.access_token, true, 20)?;
        let mut count = 0usize;
        let mut seen = std::collections::HashSet::new();
        for ge in items {
            let start_at = ge
                .start
                .as_ref()
                .and_then(|d| parse_graph_datetime(&d.date_time))
                .unwrap_or_else(Utc::now);
            let end_at = ge
                .end
                .as_ref()
                .and_then(|d| parse_graph_datetime(&d.date_time))
                .unwrap_or_else(|| start_at + Duration::hours(1));
            let (org_name, org_email) = ge
                .organizer
                .and_then(|o| o.email_address)
                .map(|ea| {
                    let email = ea.address.unwrap_or_default();
                    let name = ea
                        .name
                        .filter(|s| !s.trim().is_empty())
                        .unwrap_or_else(|| email.clone());
                    (name, email)
                })
                .unwrap_or_default();
            let meeting_url = ge
                .online_meeting
                .and_then(|m| m.join_url)
                .or(ge.online_meeting_url)
                .filter(|u| !u.trim().is_empty());
            let status = ge
                .response_status
                .and_then(|r| r.response)
                .map(|s| EventResponseStatus::from_db_str(&s))
                .unwrap_or(EventResponseStatus::None);
            // Outlook's own per-event reminder setting wins over our default.
            let reminder_minutes = match ge.is_reminder_on {
                Some(false) => Some(-1),
                _ => ge.reminder_minutes_before_start,
            };
            let ev = CalendarEvent {
                id: graph_event_id(&self.cfg.id, &ge.id),
                account_id: self.cfg.id.clone(),
                remote_id: ge.id,
                title: ge
                    .subject
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or_else(|| t("mail.core.untitled")),
                start_at,
                end_at,
                location: ge.location.and_then(|l| l.display_name).unwrap_or_default(),
                organizer_name: org_name,
                organizer_email: org_email,
                is_all_day: ge.is_all_day.unwrap_or(false),
                response_status: status,
                body_preview: ge.body_preview.unwrap_or_default(),
                meeting_url,
                reminder_minutes,
            };
            seen.insert(ev.id.clone());
            store.upsert_event(&ev)?;
            count += 1;
        }
        if complete {
            // Events cancelled or deleted on the server vanish from calendarView.
            let removed =
                store.prune_remote_events(&self.cfg.id, window_start, window_end, &seen)?;
            if removed > 0 {
                debug!(account = %self.cfg.id, removed, "pruned deleted Graph events");
            }
        }
        info!(account = %self.cfg.id, events = count, "synced Graph calendar events");
        Ok(count)
    }

    pub fn create_event(&self, store: &MailStore, draft: &NewEventDraft) -> Result<CalendarEvent> {
        let base = self.base.as_str();
        let attendees: Vec<serde_json::Value> = draft
            .attendees
            .iter()
            .map(|addr| {
                json!({
                    "emailAddress": { "address": addr },
                    "type": "required"
                })
            })
            .collect();
        let url = format!("{base}/me/events");
        // A series is anchored in this machine's time zone so it keeps its wall-clock time
        // across DST switches; should Graph not know the zone's name, it goes in UTC.
        let zone = (draft.recurrence != RecurrenceRule::None && !draft.all_day)
            .then(crate::ical_edit::local_tz_name)
            .flatten();
        let payload = |zone: Option<&str>| {
            let (start, end) = graph_event_times(draft, zone);
            let mut p = json!({
                "subject": draft.title.trim(),
                "body": { "contentType": "Text", "content": draft.body },
                "start": start,
                "end": end,
                "isAllDay": draft.all_day,
                "location": { "displayName": draft.location.trim() },
                "attendees": attendees
            });
            if let Some(rec) = graph_recurrence_json(draft, zone) {
                p["recurrence"] = rec;
            }
            p
        };
        let resp = match graph_request(
            "POST",
            &url,
            &self.access_token,
            Some(&payload(zone.as_deref())),
            false,
        ) {
            Err(e) if e.status == Some(400) && zone.is_some() => {
                warn!(error = %e.message, "Graph rejected the local time zone, creating the series in UTC");
                graph_request(
                    "POST",
                    &url,
                    &self.access_token,
                    Some(&payload(None)),
                    false,
                )
            }
            other => other,
        }?;
        let created: GraphEventItem = parse_graph_json(resp)?;
        let ev = CalendarEvent {
            id: graph_event_id(&self.cfg.id, &created.id),
            account_id: self.cfg.id.clone(),
            remote_id: created.id,
            title: draft.title.trim().to_string(),
            start_at: draft.start_at,
            end_at: draft.end_at,
            location: draft.location.trim().to_string(),
            organizer_name: self.cfg.sender_display_name().to_string(),
            organizer_email: self.cfg.email.clone(),
            is_all_day: draft.all_day,
            response_status: EventResponseStatus::Organizer,
            body_preview: draft.body.clone(),
            meeting_url: created.online_meeting.and_then(|m| m.join_url),
            reminder_minutes: None,
        };
        store.upsert_event(&ev)?;
        Ok(ev)
    }

    /// Writes an edit of `original` back, sending only what changed: the body only when the
    /// notes were edited (the cache holds Outlook's short plain-text preview, which must not
    /// replace the real body), attendees typed in are added to the existing ones.
    pub fn update_event(
        &self,
        store: &MailStore,
        original: &CalendarEvent,
        draft: &NewEventDraft,
    ) -> Result<CalendarEvent> {
        let base = self.base.as_str();
        let url = format!("{base}/me/events/{}", original.remote_id);
        let mut payload = serde_json::Map::new();
        if draft.title.trim() != original.title.trim() {
            payload.insert("subject".into(), json!(draft.title.trim()));
        }
        if draft.location.trim() != original.location.trim() {
            payload.insert(
                "location".into(),
                json!({ "displayName": draft.location.trim() }),
            );
        }
        let body_changed = !draft.body_appends && draft.body.trim() != original.body_preview.trim();
        if draft.body_appends && !draft.body.trim().is_empty() {
            // Only the beginning of the description is known here: add to the real one.
            #[derive(Deserialize)]
            struct WithBody {
                body: GraphItemBody,
            }
            let current: WithBody =
                graph_get_json(&format!("{url}?$select=body"), &self.access_token)?;
            payload.insert(
                "body".into(),
                appended_body(current.body, draft.body.trim()),
            );
        } else if body_changed {
            payload.insert(
                "body".into(),
                json!({ "contentType": "Text", "content": draft.body }),
            );
        }
        if draft.start_at != original.start_at
            || draft.end_at != original.end_at
            || draft.all_day != original.is_all_day
        {
            let (start, end) = graph_event_times(draft, None);
            payload.insert("start".into(), start);
            payload.insert("end".into(), end);
            payload.insert("isAllDay".into(), json!(draft.all_day));
        }
        if !draft.attendees.is_empty() {
            #[derive(Deserialize)]
            struct Attendees {
                #[serde(default)]
                attendees: Vec<serde_json::Value>,
            }
            let current: Attendees =
                graph_get_json(&format!("{url}?$select=attendees"), &self.access_token)?;
            let mut all = current.attendees;
            for addr in &draft.attendees {
                let known = all.iter().any(|a| {
                    a["emailAddress"]["address"]
                        .as_str()
                        .is_some_and(|x| x.eq_ignore_ascii_case(addr.trim()))
                });
                if !known {
                    all.push(json!({
                        "emailAddress": { "address": addr.trim() },
                        "type": "required"
                    }));
                }
            }
            payload.insert("attendees".into(), serde_json::Value::Array(all));
        }
        if !payload.is_empty() {
            graph_patch_json(
                &url,
                &self.access_token,
                &serde_json::Value::Object(payload),
            )?;
        }
        let ev = CalendarEvent {
            title: draft.title.trim().to_string(),
            start_at: draft.start_at,
            end_at: draft.end_at,
            location: draft.location.trim().to_string(),
            is_all_day: draft.all_day,
            body_preview: if body_changed {
                draft.body.clone()
            } else {
                original.body_preview.clone()
            },
            ..original.clone()
        };
        store.upsert_event(&ev)?;
        Ok(ev)
    }

    pub fn delete_event(&self, store: &MailStore, event_id: &str, remote_id: &str) -> Result<()> {
        let base = self.base.as_str();
        let url = format!("{base}/me/events/{remote_id}");
        graph_request("DELETE", &url, &self.access_token, None, false)?;
        store.delete_event(event_id)?;
        Ok(())
    }

    pub fn respond_to_event(
        &self,
        remote_event_id: &str,
        status: EventResponseStatus,
    ) -> Result<()> {
        let base = self.base.as_str();
        let action = match status {
            EventResponseStatus::Accepted => "accept",
            EventResponseStatus::Tentative => "tentativelyAccept",
            EventResponseStatus::Declined => "decline",
            _ => return Ok(()),
        };
        let url = format!("{base}/me/events/{remote_event_id}/{action}");
        graph_post_json(&url, &self.access_token, &json!({ "sendResponse": true }))
    }

    /// Synchronizes personal contacts (`GET /me/contacts`) into SQLite.
    pub fn sync_contacts(&self, store: &MailStore) -> Result<usize> {
        let base = self.base.as_str();
        let url = format!(
            "{base}/me/contacts?$top=200&$select=id,displayName,emailAddresses,mobilePhone,businessPhones,companyName,jobTitle,personalNotes"
        );
        let (items, complete): (Vec<GraphContactItem>, _) =
            graph_get_all(&url, &self.access_token, false, 20)?;
        let mut count = 0usize;
        let mut seen = std::collections::HashSet::new();
        for gc in items {
            seen.insert(graph_contact_id(&self.cfg.id, &gc.id));
            let email = gc
                .email_addresses
                .into_iter()
                .filter_map(|e| e.address)
                .find(|s| !s.trim().is_empty())
                .unwrap_or_default();
            let display_name = gc
                .display_name
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| email.clone());
            if display_name.is_empty() && email.is_empty() {
                continue;
            }
            let phone = gc
                .mobile_phone
                .filter(|s| !s.trim().is_empty())
                .or_else(|| {
                    gc.business_phones
                        .into_iter()
                        .find(|s| !s.trim().is_empty())
                })
                .unwrap_or_default();
            let ct = Contact {
                id: graph_contact_id(&self.cfg.id, &gc.id),
                account_id: self.cfg.id.clone(),
                remote_id: gc.id,
                display_name,
                email,
                phone,
                company: gc.company_name.unwrap_or_default(),
                job_title: gc.job_title.unwrap_or_default(),
                notes: gc.personal_notes.unwrap_or_default(),
                source: ContactSource::Graph,
            };
            store.upsert_contact(&ct)?;
            count += 1;
        }
        if complete {
            store.prune_graph_contacts(&self.cfg.id, &seen)?;
        }
        info!(account = %self.cfg.id, contacts = count, "synced Graph contacts");
        Ok(count)
    }

    /// Creates a contact in Microsoft 365, or writes an edit of `original` back with only the
    /// changed fields: the edited address replaces just that entry of `emailAddresses`, the
    /// edited number just the field (mobile or business) it came from.
    pub fn upsert_contact(
        &self,
        store: &MailStore,
        ct: &Contact,
        original: Option<&Contact>,
    ) -> Result<Contact> {
        let base = self.base.as_str();
        let (given, surname) = split_person_name(ct.display_name.trim());
        let saved = if ct.source == ContactSource::Graph && !ct.remote_id.is_empty() {
            let original = original.unwrap_or(ct);
            let url = format!("{base}/me/contacts/{}", ct.remote_id);
            let changed = |a: &str, b: &str| a.trim() != b.trim();
            let mut payload = serde_json::Map::new();
            if changed(&original.display_name, &ct.display_name) {
                payload.insert("displayName".into(), json!(ct.display_name.trim()));
                payload.insert("givenName".into(), json!(given));
                payload.insert("surname".into(), json!(surname));
            }
            for (old, new, key) in [
                (&original.company, &ct.company, "companyName"),
                (&original.job_title, &ct.job_title, "jobTitle"),
                (&original.notes, &ct.notes, "personalNotes"),
            ] {
                if changed(old, new) {
                    payload.insert(key.into(), json!(new.trim()));
                }
            }
            let email_changed = changed(&original.email, &ct.email);
            let phone_changed = changed(&original.phone, &ct.phone);
            if email_changed || phone_changed {
                let current: GraphContactItem = graph_get_json(
                    &format!("{url}?$select=id,emailAddresses,mobilePhone,businessPhones"),
                    &self.access_token,
                )?;
                if email_changed {
                    let mut emails: Vec<serde_json::Value> = current
                        .email_addresses
                        .into_iter()
                        .map(|e| json!({ "address": e.address, "name": e.name }))
                        .collect();
                    let old = original.email.trim();
                    let pos = emails.iter().position(|e| {
                        !old.is_empty()
                            && e["address"]
                                .as_str()
                                .is_some_and(|a| a.trim().eq_ignore_ascii_case(old))
                    });
                    let entry =
                        json!({ "address": ct.email.trim(), "name": ct.display_name.trim() });
                    match (pos, ct.email.trim().is_empty()) {
                        (Some(i), true) => {
                            emails.remove(i);
                        }
                        (Some(i), false) => emails[i] = entry,
                        (None, false) => emails.insert(0, entry),
                        (None, true) => {}
                    }
                    payload.insert("emailAddresses".into(), serde_json::Value::Array(emails));
                }
                if phone_changed {
                    let old = original.phone.trim();
                    let mut business = current.business_phones;
                    let in_mobile = current
                        .mobile_phone
                        .as_deref()
                        .is_some_and(|m| !old.is_empty() && m.trim() == old);
                    match business
                        .iter()
                        .position(|b| !old.is_empty() && b.trim() == old)
                    {
                        Some(i) if !in_mobile => {
                            if ct.phone.trim().is_empty() {
                                business.remove(i);
                            } else {
                                business[i] = ct.phone.trim().to_string();
                            }
                            payload.insert("businessPhones".into(), json!(business));
                        }
                        _ => {
                            payload.insert("mobilePhone".into(), json!(ct.phone.trim()));
                        }
                    }
                }
            }
            if !payload.is_empty() {
                graph_patch_json(
                    &url,
                    &self.access_token,
                    &serde_json::Value::Object(payload),
                )?;
            }
            ct.clone()
        } else {
            let emails = if ct.email.trim().is_empty() {
                Vec::new()
            } else {
                vec![json!({
                    "address": ct.email.trim(),
                    "name": ct.display_name.trim(),
                })]
            };
            let payload = json!({
                "displayName": ct.display_name.trim(),
                "givenName": given,
                "surname": surname,
                "emailAddresses": emails,
                "mobilePhone": ct.phone.trim(),
                "companyName": ct.company.trim(),
                "jobTitle": ct.job_title.trim(),
                "personalNotes": ct.notes.trim(),
            });
            let url = format!("{base}/me/contacts");
            let created: GraphContactItem =
                graph_post_json_returning(&url, &self.access_token, &payload)?;
            Contact {
                id: graph_contact_id(&self.cfg.id, &created.id),
                account_id: self.cfg.id.clone(),
                remote_id: created.id,
                source: ContactSource::Graph,
                ..ct.clone()
            }
        };
        store.upsert_contact(&saved)?;
        Ok(saved)
    }

    /// Deletes a contact in Microsoft 365 (`DELETE /me/contacts/{remote_id}`).
    pub fn delete_contact(
        &self,
        store: &MailStore,
        contact_id: &str,
        remote_id: &str,
    ) -> Result<()> {
        let base = self.base.as_str();
        if !remote_id.is_empty() {
            let url = format!("{base}/me/contacts/{remote_id}");
            graph_request("DELETE", &url, &self.access_token, None, false)?;
        }
        store.delete_contact(contact_id)?;
        Ok(())
    }
}

#[derive(Debug, Deserialize)]
struct GraphEventItem {
    id: String,
    #[serde(default)]
    subject: Option<String>,
    #[serde(default)]
    start: Option<GraphDateTime>,
    #[serde(default)]
    end: Option<GraphDateTime>,
    #[serde(default)]
    location: Option<GraphLocation>,
    #[serde(default)]
    organizer: Option<GraphRecipient>,
    #[serde(rename = "isAllDay", default)]
    is_all_day: Option<bool>,
    #[serde(rename = "responseStatus", default)]
    response_status: Option<GraphResponseStatus>,
    #[serde(rename = "bodyPreview", default)]
    body_preview: Option<String>,
    #[serde(rename = "onlineMeeting", default)]
    online_meeting: Option<GraphOnlineMeeting>,
    #[serde(rename = "onlineMeetingUrl", default)]
    online_meeting_url: Option<String>,
    #[serde(rename = "isReminderOn", default)]
    is_reminder_on: Option<bool>,
    #[serde(rename = "reminderMinutesBeforeStart", default)]
    reminder_minutes_before_start: Option<i64>,
}

#[derive(Debug, Deserialize)]
struct GraphDateTime {
    #[serde(rename = "dateTime", default)]
    date_time: String,
}

#[derive(Debug, Deserialize)]
struct GraphLocation {
    #[serde(rename = "displayName", default)]
    display_name: Option<String>,
}

#[derive(Debug, Deserialize)]
struct GraphResponseStatus {
    #[serde(default)]
    response: Option<String>,
}

#[derive(Debug, Deserialize)]
struct GraphOnlineMeeting {
    #[serde(rename = "joinUrl", default)]
    join_url: Option<String>,
}

#[derive(Debug, Deserialize)]
struct GraphContactItem {
    id: String,
    #[serde(rename = "displayName", default)]
    display_name: Option<String>,
    #[serde(rename = "emailAddresses", default)]
    email_addresses: Vec<GraphEmailAddress>,
    #[serde(rename = "mobilePhone", default)]
    mobile_phone: Option<String>,
    #[serde(rename = "businessPhones", default)]
    business_phones: Vec<String>,
    #[serde(rename = "companyName", default)]
    company_name: Option<String>,
    #[serde(rename = "jobTitle", default)]
    job_title: Option<String>,
    #[serde(rename = "personalNotes", default)]
    personal_notes: Option<String>,
}

/// The id of a message Graph just created.
#[derive(Debug, Deserialize)]
struct CreatedMessage {
    id: String,
}

/// What goes into one request at most (Graph refuses more than 4 MB, files count with their
/// base64 form, a third larger, and the text comes on top): the files of a mail sent in one
/// piece, or one file.
const GRAPH_DIRECT_BYTES: usize = 2_700_000;
const GRAPH_MAX_REQUEST: usize = 4_000_000;
/// The largest file an upload session takes.
const GRAPH_MAX_ATTACHMENT: usize = 150_000_000;
/// How much one request of an upload session carries (below 4 MB, a multiple of 320 KiB).
const GRAPH_UPLOAD_PIECE: usize = 10 * 320 * 1024;

/// Skip base64 entirely for large files. Otherwise check the exact wire size:
/// text, escaped characters and inline image metadata count towards the same
/// limit. Borrow the message so a fallback draft never includes the files twice.
fn direct_mail_payload(
    message: &serde_json::Value,
    attachments: &[GraphUpload],
) -> Result<Option<Vec<u8>>> {
    #[derive(serde::Serialize)]
    struct Message<'a> {
        #[serde(flatten)]
        fields: &'a serde_json::Value,
        #[serde(skip_serializing_if = "Vec::is_empty")]
        attachments: Vec<serde_json::Value>,
    }
    #[derive(serde::Serialize)]
    #[serde(rename_all = "camelCase")]
    struct SendMail<'a> {
        message: Message<'a>,
        save_to_sent_items: bool,
    }

    if attachments.iter().map(|a| a.data.len()).sum::<usize>() > GRAPH_DIRECT_BYTES {
        return Ok(None);
    }
    let bytes = graph_json_bytes(&SendMail {
        message: Message {
            fields: message,
            attachments: attachments.iter().map(GraphUpload::to_json).collect(),
        },
        save_to_sent_items: true,
    })?;
    Ok((bytes.len() <= GRAPH_MAX_REQUEST).then_some(bytes))
}

/// A file on its way into a mail.
struct GraphUpload {
    name: String,
    data: Vec<u8>,
    /// Type and content id of a picture the HTML body shows.
    inline: Option<(String, String)>,
}

impl GraphUpload {
    /// As `fileAttachment` with its content.
    fn to_json(&self) -> serde_json::Value {
        let mut v = json!({
            "@odata.type": "#microsoft.graph.fileAttachment",
            "name": self.name,
        });
        v["contentBytes"] = serde_json::Value::String(BASE64_STD.encode(&self.data));
        if let Some((mime, cid)) = &self.inline {
            v["contentType"] = json!(mime);
            v["isInline"] = json!(true);
            v["contentId"] = json!(cid);
        }
        v
    }

    /// As the `attachmentItem` an upload session is opened with.
    fn to_upload_item(&self) -> serde_json::Value {
        let mut v = json!({
            "attachmentType": "file",
            "name": self.name,
            "size": self.data.len()
        });
        if let Some((mime, cid)) = &self.inline {
            v["contentType"] = json!(mime);
            v["isInline"] = json!(true);
            v["contentId"] = json!(cid);
        }
        v
    }
}

/// `PUT`s one piece of a file to an upload session. The address itself is the permission:
/// it may lie on another host, so the access token is not sent along.
fn upload_piece(url: &str, piece: &[u8], range: &str) -> Result<()> {
    let headers = [
        ("Content-Type", "application/octet-stream"),
        ("Content-Range", range),
    ];
    let mut attempt = 0;
    loop {
        attempt += 1;
        match http::send("PUT", url, &headers, Some(piece)) {
            Ok(_) => return Ok(()),
            Err(HttpError::Status(code, r)) => {
                if let Some(wait) = retry_wait(code, &r, attempt) {
                    std::thread::sleep(wait);
                    continue;
                }
                return Err(CoreError::Backend(format!(
                    "Microsoft Graph PUT HTTP {code}: {}",
                    extract_graph_error(&http::text(r).unwrap_or_default())
                )));
            }
            Err(err) => {
                return Err(CoreError::Backend(tf(
                    "mail.core.graph.network_error",
                    &[("err", &err.to_string())],
                )))
            }
        }
    }
}

/// How long to wait before attempt `attempt + 1` when Graph is throttling or briefly
/// unavailable; `None` when trying again is no use.
fn retry_wait(code: u16, resp: &http::Response, attempt: u32) -> Option<std::time::Duration> {
    if !matches!(code, 429 | 503 | 504) || attempt >= GRAPH_MAX_ATTEMPTS {
        return None;
    }
    let secs = http::header(resp, "Retry-After")
        .and_then(|v| v.trim().parse::<u64>().ok())
        .unwrap_or(2u64.pow(attempt))
        .min(GRAPH_MAX_RETRY_WAIT_SECS);
    warn!(code, wait = secs, "Microsoft Graph throttled, retrying");
    Some(std::time::Duration::from_secs(secs))
}

/// Graph `message` JSON (subject, body, recipients) and the files of a draft.
fn draft_payload(
    draft: &OutgoingDraft,
    for_draft: bool,
) -> Result<(serde_json::Value, Vec<GraphUpload>)> {
    let recipients = |list: &[String], error_key: &str| {
        list.iter()
            .map(|addr| {
                let mailbox = recipient_mailbox(addr, error_key)?;
                let mut email = json!({ "address": mailbox.email.to_string() });
                if let Some(name) = mailbox.name {
                    email["name"] = name.into();
                }
                Ok(json!({ "emailAddress": email }))
            })
            .collect::<Result<Vec<_>>>()
    };
    let to_recipients = recipients(&draft.to, "mail.core.imap.invalid_to")?;
    let cc_recipients = recipients(&draft.cc, "mail.core.imap.invalid_cc")?;
    let bcc_recipients = recipients(&draft.bcc, "mail.core.imap.invalid_bcc")?;
    let reply_to = match draft.reply_to.as_ref() {
        Some(addr) if !addr.trim().is_empty() => recipients(
            std::slice::from_ref(addr),
            "mail.core.imap.invalid_reply_to",
        )?,
        _ => Vec::new(),
    };

    let body = build_outgoing_body(draft, for_draft)?;
    let (content_type, content) = match body.html {
        Some(html) => ("HTML", html),
        None => ("Text", body.plain),
    };

    let mut attachments: Vec<GraphUpload> = body
        .images
        .into_iter()
        .map(|img| GraphUpload {
            name: img.filename,
            data: img.data,
            inline: Some((img.mime.to_string(), img.cid)),
        })
        .collect();
    for path_str in &draft.attachments {
        let p = Path::new(path_str);
        let name = p
            .file_name()
            .and_then(|n| n.to_str())
            .map(sanitize_filename)
            .unwrap_or_else(|| t("mail.core.attachment_fallback_name"));
        let data = crate::files::read_file(p, GRAPH_MAX_ATTACHMENT as u64).map_err(|e| {
            if e.kind() == std::io::ErrorKind::FileTooLarge {
                CoreError::Backend(tf(
                    "mail.core.graph.attachment_too_large",
                    &[("name", &name)],
                ))
            } else {
                CoreError::Backend(tf(
                    "mail.core.attachment_unreadable",
                    &[("path", path_str), ("err", &e.to_string())],
                ))
            }
        })?;
        attachments.push(GraphUpload {
            name,
            data,
            inline: None,
        });
    }

    let msg_obj = json!({
        "subject": draft.subject.trim(),
        "body": {
            "contentType": content_type,
            "content": content
        },
        "toRecipients": to_recipients,
        "ccRecipients": cc_recipients,
        "bccRecipients": bcc_recipients,
        "replyTo": reply_to
    });
    Ok((msg_obj, attachments))
}

#[derive(Debug, Deserialize)]
struct GraphAutoReply {
    #[serde(default)]
    status: String,
    #[serde(rename = "externalAudience", default)]
    external_audience: String,
    #[serde(rename = "internalReplyMessage", default)]
    internal_reply_message: String,
    #[serde(rename = "externalReplyMessage", default)]
    external_reply_message: String,
    #[serde(rename = "scheduledStartDateTime", default)]
    scheduled_start_date_time: Option<GraphZonedTime>,
    #[serde(rename = "scheduledEndDateTime", default)]
    scheduled_end_date_time: Option<GraphZonedTime>,
}

#[derive(Debug, Deserialize)]
struct GraphZonedTime {
    #[serde(rename = "dateTime", default)]
    date_time: String,
    #[serde(rename = "timeZone", default)]
    time_zone: String,
}

/// Graph `recurrence` of a new series (no end), anchored in `zone` when given.
fn graph_recurrence_json(draft: &NewEventDraft, zone: Option<&str>) -> Option<serde_json::Value> {
    use chrono::Datelike;
    // The day the event starts on where `zone` applies, as in [`graph_event_times`].
    let start = if zone.is_some() && !draft.all_day {
        draft.start_at.with_timezone(&chrono::Local).date_naive()
    } else {
        draft.start_at.date_naive()
    };
    let day_name = match start.weekday() {
        chrono::Weekday::Mon => "monday",
        chrono::Weekday::Tue => "tuesday",
        chrono::Weekday::Wed => "wednesday",
        chrono::Weekday::Thu => "thursday",
        chrono::Weekday::Fri => "friday",
        chrono::Weekday::Sat => "saturday",
        chrono::Weekday::Sun => "sunday",
    };
    let pattern = match draft.recurrence {
        RecurrenceRule::None => return None,
        RecurrenceRule::Daily => json!({ "type": "daily", "interval": 1 }),
        RecurrenceRule::Weekly => json!({
            "type": "weekly",
            "interval": 1,
            "daysOfWeek": [day_name],
        }),
        RecurrenceRule::Monthly => json!({
            "type": "absoluteMonthly",
            "interval": 1,
            "dayOfMonth": start.day(),
        }),
        RecurrenceRule::Yearly => json!({
            "type": "absoluteYearly",
            "interval": 1,
            "dayOfMonth": start.day(),
            "month": start.month(),
        }),
    };
    let mut range = json!({
        "type": "noEnd",
        "startDate": start.format("%Y-%m-%d").to_string(),
    });
    if let Some(zone) = zone {
        range["recurrenceTimeZone"] = json!(zone);
    }
    Some(json!({ "pattern": pattern, "range": range }))
}

/// Graph `start`/`end` of a new or edited event: all-day events as midnights of their dates,
/// timed ones in UTC, or as wall-clock time in `zone` (an IANA name) when given.
fn graph_event_times(
    draft: &NewEventDraft,
    zone: Option<&str>,
) -> (serde_json::Value, serde_json::Value) {
    let at = |t: DateTime<Utc>| match (draft.all_day, zone) {
        (true, _) => {
            json!({ "dateTime": t.format("%Y-%m-%dT00:00:00").to_string(), "timeZone": "UTC" })
        }
        (false, Some(z)) => json!({
            "dateTime": t.with_timezone(&chrono::Local).format("%Y-%m-%dT%H:%M:%S").to_string(),
            "timeZone": z,
        }),
        (false, None) => {
            json!({ "dateTime": t.format("%Y-%m-%dT%H:%M:%S").to_string(), "timeZone": "UTC" })
        }
    };
    (at(draft.start_at), at(draft.end_at))
}

/// Given name and surname for Outlook from a display name: the last word is the surname.
fn split_person_name(full: &str) -> (String, String) {
    let words: Vec<&str> = full.split_whitespace().collect();
    match words.split_last() {
        Some((last, rest)) if !rest.is_empty() => (rest.join(" "), last.to_string()),
        Some((only, _)) => (only.to_string(), String::new()),
        None => (String::new(), String::new()),
    }
}

/// Graph answers in the mailbox's time zone (often "W. Europe Standard Time"): UTC as is,
/// anything else is taken as this machine's local time.
fn graph_zoned_time(t: &GraphZonedTime) -> Option<DateTime<Utc>> {
    if t.time_zone.is_empty() || t.time_zone.eq_ignore_ascii_case("UTC") {
        return parse_graph_datetime(&t.date_time);
    }
    let clean = t.date_time.split('.').next().unwrap_or(&t.date_time);
    let naive = NaiveDateTime::parse_from_str(clean, "%Y-%m-%dT%H:%M:%S").ok()?;
    chrono::Local
        .from_local_datetime(&naive)
        .earliest()
        .map(|d| d.with_timezone(&Utc))
}

/// Plain text → the small HTML Outlook shows for automatic replies.
fn text_to_reply_html(text: &str) -> String {
    format!("<html><body>{}</body></html>", text_to_html(text))
}

fn text_to_html(text: &str) -> String {
    text.trim()
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('\n', "<br>")
}

/// The body of an event with `text` added below it, in the format it has.
fn appended_body(body: GraphItemBody, text: &str) -> serde_json::Value {
    let old = body.content;
    if !body.content_type.eq_ignore_ascii_case("html") {
        let content = format!("{}\n\n{text}", old.trim_end());
        return json!({ "contentType": "Text", "content": content });
    }
    // ASCII only, so positions stay the same.
    let end = old
        .to_ascii_lowercase()
        .rfind("</body")
        .unwrap_or(old.len());
    let content = format!(
        "{}<p>{}</p>{}",
        &old[..end],
        text_to_html(text),
        &old[end..]
    );
    json!({ "contentType": "HTML", "content": content })
}

/// A 403 on mailbox settings means the login predates the `MailboxSettings` permission.
fn mailbox_settings_hint(err: CoreError) -> CoreError {
    let msg = err.to_string();
    if msg.contains("HTTP 403") || msg.contains("AccessDenied") {
        CoreError::Backend(tf(
            "mail.core.graph.mailbox_settings_permission",
            &[("err", &msg)],
        ))
    } else {
        err
    }
}

fn parse_graph_datetime(raw: &str) -> Option<DateTime<Utc>> {
    if let Ok(dt) = DateTime::parse_from_rfc3339(raw) {
        return Some(dt.with_timezone(&Utc));
    }
    let clean = raw.split('.').next().unwrap_or(raw).trim_end_matches('Z');
    NaiveDateTime::parse_from_str(clean, "%Y-%m-%dT%H:%M:%S")
        .ok()
        .map(|ndt| DateTime::from_naive_utc_and_offset(ndt, Utc))
}

fn graph_event_id(account_id: &str, remote_id: &str) -> String {
    let mut h: u64 = 0xcbf29ce484222325;
    for b in remote_id.as_bytes() {
        h ^= *b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    format!("{account_id}:ge-{h:016x}")
}

fn graph_contact_id(account_id: &str, remote_id: &str) -> String {
    let mut h: u64 = 0xcbf29ce484222325;
    for b in remote_id.as_bytes() {
        h ^= *b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    format!("{account_id}:gc-{h:016x}")
}

/// Error of a single Graph request: the HTTP status (if any) is kept so callers can react to
/// specific codes (e.g. 410 Gone for an expired delta token).
#[derive(Debug)]
struct GraphError {
    status: Option<u16>,
    message: String,
}

impl GraphError {
    /// The delta token can no longer be used and a full resync is required.
    fn needs_resync(&self) -> bool {
        self.status == Some(410)
            || self.message.contains("syncStateNotFound")
            || self.message.contains("resyncRequired")
            || self.message.contains("SyncStateInvalid")
    }

    /// Whether asking again gives the same answer: refused or gone, not a network problem,
    /// an expired login, throttling or a server error.
    fn is_final(&self) -> bool {
        self.status
            .is_some_and(|code| (400..500).contains(&code) && !matches!(code, 401 | 408 | 429))
    }
}

impl From<GraphError> for CoreError {
    fn from(e: GraphError) -> Self {
        CoreError::Backend(e.message)
    }
}

const GRAPH_MAX_ATTEMPTS: u32 = 3;
const GRAPH_MAX_RETRY_WAIT_SECS: u64 = 30;

enum ReplyError {
    /// The reply draft could not be created (original deleted/moved): nothing was sent.
    NoDraft(CoreError),
    /// The draft existed but sending failed.
    Failed(CoreError),
}

fn graph_json_bytes(value: &impl serde::Serialize) -> std::result::Result<Vec<u8>, GraphError> {
    serde_json::to_vec(value).map_err(|e| GraphError {
        status: None,
        message: tf("mail.core.graph.json_error", &[("err", &e.to_string())]),
    })
}

fn graph_request(
    method: &str,
    url: &str,
    token: &str,
    body: Option<&serde_json::Value>,
    prefer_utc: bool,
) -> std::result::Result<http::Response, GraphError> {
    let body = match body {
        // Actions without a body (`/send`) still need `Content-Length: 0` or Graph answers 411.
        Some(serde_json::Value::Null) => Some(Vec::new()),
        Some(b) => Some(graph_json_bytes(b)?),
        None => None,
    };
    graph_request_bytes(method, url, token, body.as_deref(), prefer_utc)
}

/// Sends one Graph request, retrying on throttling (429) and transient 503/504 responses with
/// the server's `Retry-After` (bounded), as Microsoft asks clients to do.
fn graph_request_bytes(
    method: &str,
    url: &str,
    token: &str,
    body: Option<&[u8]>,
    prefer_utc: bool,
) -> std::result::Result<http::Response, GraphError> {
    let auth = format!("Bearer {token}");
    let mut headers = vec![
        ("Authorization", auth.as_str()),
        ("Accept", "application/json"),
    ];
    if prefer_utc {
        headers.push(("Prefer", "outlook.timezone=\"UTC\""));
    }
    if body.is_some_and(|b| !b.is_empty()) {
        headers.push(("Content-Type", "application/json"));
    }
    let mut attempt = 0;
    loop {
        attempt += 1;
        match http::send(method, url, &headers, body) {
            Ok(ok) => return Ok(ok),
            Err(HttpError::Status(code, r)) => {
                if let Some(wait) = retry_wait(code, &r, attempt) {
                    std::thread::sleep(wait);
                    continue;
                }
                let txt = http::text(r).unwrap_or_default();
                let verb = if method == "GET" {
                    String::new()
                } else {
                    format!("{method} ")
                };
                return Err(GraphError {
                    status: Some(code),
                    message: format!(
                        "Microsoft Graph {verb}HTTP {code}: {}",
                        extract_graph_error(&txt)
                    ),
                });
            }
            Err(err) => {
                return Err(GraphError {
                    status: None,
                    message: tf(
                        "mail.core.graph.network_error",
                        &[("err", &err.to_string())],
                    ),
                })
            }
        }
    }
}

fn parse_graph_json<T: for<'de> Deserialize<'de>>(resp: http::Response) -> Result<T> {
    http::json(resp).map_err(|e| {
        CoreError::Backend(tf("mail.core.graph.json_error", &[("err", &e.to_string())]))
    })
}

fn graph_post_json_returning<T: for<'de> Deserialize<'de>>(
    url: &str,
    token: &str,
    body: &serde_json::Value,
) -> Result<T> {
    parse_graph_json(graph_request("POST", url, token, Some(body), false)?)
}

fn graph_get_json<T: for<'de> Deserialize<'de>>(url: &str, token: &str) -> Result<T> {
    parse_graph_json(graph_request("GET", url, token, None, false)?)
}

/// Like [`graph_get_json`] but keeps the HTTP status of a failure.
fn graph_get_json_status<T: for<'de> Deserialize<'de>>(
    url: &str,
    token: &str,
) -> std::result::Result<T, GraphError> {
    let resp = graph_request("GET", url, token, None, false)?;
    http::json(resp).map_err(|e| GraphError {
        status: None,
        message: tf("mail.core.graph.json_error", &[("err", &e.to_string())]),
    })
}

/// The raw content behind a `/$value` address.
fn graph_get_bytes(url: &str, token: &str) -> std::result::Result<Vec<u8>, GraphError> {
    let resp = graph_request("GET", url, token, None, false)?;
    http::bytes(resp).map_err(|e| GraphError {
        status: None,
        message: tf("mail.core.graph.network_error", &[("err", &e.to_string())]),
    })
}

fn graph_patch_json(url: &str, token: &str, body: &serde_json::Value) -> Result<()> {
    graph_request("PATCH", url, token, Some(body), false)?;
    Ok(())
}

fn graph_post_json(url: &str, token: &str, body: &serde_json::Value) -> Result<()> {
    graph_request("POST", url, token, Some(body), false)?;
    Ok(())
}

/// Follows `@odata.nextLink` up to `max_pages` pages and collects all items. The flag tells
/// whether the listing is complete (no page was left out), i.e. safe to prune against.
fn graph_get_all<T: for<'de> Deserialize<'de>>(
    url: &str,
    token: &str,
    prefer_utc: bool,
    max_pages: usize,
) -> Result<(Vec<T>, bool)> {
    #[derive(Deserialize)]
    struct Page<T> {
        #[serde(default = "Vec::new")]
        value: Vec<T>,
        #[serde(rename = "@odata.nextLink", default)]
        next_link: Option<String>,
    }
    let mut out = Vec::new();
    let mut next = Some(url.to_string());
    let mut pages = 0;
    while let Some(u) = next.take() {
        pages += 1;
        let page: Page<T> = parse_graph_json(graph_request("GET", &u, token, None, prefer_utc)?)?;
        out.extend(page.value);
        if page.next_link.is_some() && pages >= max_pages {
            return Ok((out, false));
        }
        next = page.next_link;
    }
    Ok((out, true))
}

/// A cached mail the server does not know under this id: kept only locally (`LOCAL-…`) or
/// with a move still in flight (`PENDING-…`), see `MailStore::begin_remote_move`.
fn is_local_only_uid(remote_uid: &str) -> bool {
    remote_uid.starts_with("LOCAL-") || remote_uid.starts_with("PENDING-")
}

fn extract_graph_error(body: &str) -> String {
    if let Ok(v) = serde_json::from_str::<serde_json::Value>(body) {
        if let Some(msg) = v
            .get("error")
            .and_then(|e| e.get("message"))
            .and_then(|m| m.as_str())
        {
            return msg.to_string();
        }
    }
    body.chars().take(180).collect()
}

fn graph_folder_id(account_id: &str, remote_id: &str) -> String {
    // Keep ID compact & filesystem-safe using a short hash of the long Graph folder ID
    let mut h: u64 = 0xcbf29ce484222325;
    for b in remote_id.as_bytes() {
        h ^= *b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    format!("{account_id}:gf-{h:016x}")
}

fn graph_message_id(account_id: &str, remote_id: &str) -> String {
    let mut h: u64 = 0xcbf29ce484222325;
    for b in remote_id.as_bytes() {
        h ^= *b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    format!("{account_id}:gm-{h:016x}")
}

pub fn classify_graph_folder(display_name: &str) -> FolderRole {
    match display_name.trim().to_ascii_lowercase().as_str() {
        "inbox" | "posteingang" => FolderRole::Inbox,
        "sent items" | "sent" | "gesendete elemente" | "gesendet" => FolderRole::Sent,
        "drafts" | "entwürfe" | "entwuerfe" => FolderRole::Drafts,
        "archive" | "archiv" => FolderRole::Archive,
        "deleted items" | "trash" | "gelöschte elemente" | "papierkorb" => FolderRole::Trash,
        "junk email" | "junk-e-mail" | "spam" => FolderRole::Spam,
        _ => FolderRole::Custom,
    }
}

#[cfg(test)]
mod auto_reply_tests {
    use super::*;

    #[test]
    fn auto_reply_text_and_times() {
        assert_eq!(
            text_to_reply_html("Bin weg <bis Montag>\nGruß"),
            "<html><body>Bin weg &lt;bis Montag&gt;<br>Gruß</body></html>"
        );
        let utc = GraphZonedTime {
            date_time: "2026-12-24T08:00:00.0000000".into(),
            time_zone: "UTC".into(),
        };
        assert_eq!(
            graph_zoned_time(&utc).unwrap().to_rfc3339(),
            "2026-12-24T08:00:00+00:00"
        );
        let raw: GraphAutoReply = serde_json::from_str(
            r#"{"status":"scheduled","externalAudience":"contactsOnly",
                "internalReplyMessage":"<p>Hallo</p>","externalReplyMessage":""}"#,
        )
        .unwrap();
        assert_eq!(
            AutoReplyStatus::from_graph_str(&raw.status),
            AutoReplyStatus::Scheduled
        );
        assert_eq!(
            ExternalAudience::from_graph_str(&raw.external_audience),
            ExternalAudience::ContactsOnly
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn classifies_german_and_english_m365_folders() {
        assert_eq!(classify_graph_folder("Posteingang"), FolderRole::Inbox);
        assert_eq!(classify_graph_folder("Inbox"), FolderRole::Inbox);
        assert_eq!(
            classify_graph_folder("Gesendete Elemente"),
            FolderRole::Sent
        );
        assert_eq!(classify_graph_folder("Sent Items"), FolderRole::Sent);
        assert_eq!(classify_graph_folder("Entwürfe"), FolderRole::Drafts);
        assert_eq!(
            classify_graph_folder("Gelöschte Elemente"),
            FolderRole::Trash
        );
        assert_eq!(classify_graph_folder("Junk-E-Mail"), FolderRole::Spam);
        assert_eq!(classify_graph_folder("Projekte"), FolderRole::Custom);
    }

    #[test]
    fn conversation_links_come_from_message_id_and_conversation_id() {
        let gm: GraphMessage = serde_json::from_str(
            r#"{"id":"AAMk1","internetMessageId":"<abc@mail.example.org>","conversationId":"AAQkConv="}"#,
        )
        .unwrap();
        let links = graph_thread_links(
            gm.internet_message_id.as_deref(),
            gm.conversation_id.as_deref(),
        )
        .unwrap();
        assert_eq!(links.message_id, "abc@mail.example.org");
        assert_eq!(links.conversation.as_deref(), Some("AAQkConv="));
        assert!(links.references.is_empty());
        // An answer to a delta link from before these were asked for carries neither.
        let old: GraphMessage = serde_json::from_str(r#"{"id":"AAMk2"}"#).unwrap();
        assert_eq!(
            graph_thread_links(
                old.internet_message_id.as_deref(),
                old.conversation_id.as_deref()
            ),
            None
        );
        assert!(MESSAGE_SELECT.contains("internetMessageId,conversationId"));
    }

    #[test]
    fn a_resync_keeps_mails_that_only_exist_locally() {
        assert!(is_local_only_uid("LOCAL-0b0e7f0c"));
        assert!(is_local_only_uid("PENDING-AAMkAD1001"));
        assert!(!is_local_only_uid("AAMkAD1001"));
        let expired = GraphError {
            status: Some(410),
            message: "Microsoft Graph HTTP 410: gone".into(),
        };
        assert!(expired.needs_resync());
        let throttled = GraphError {
            status: Some(429),
            message: "Microsoft Graph HTTP 429: slow down".into(),
        };
        assert!(!throttled.needs_resync(), "the cache stays on other errors");
    }

    /// A JSON answer of the scripted Graph server.
    fn json_answer(body: &str) -> String {
        crate::http::tests::answer("200 OK", "Content-Type: application/json\r\n", body)
    }

    fn folder_json(id: &str, name: &str, children: u32) -> String {
        format!(r#"{{"id":"{id}","displayName":"{name}","childFolderCount":{children}}}"#)
    }

    /// One page of a folder listing; `next` is the path of the next page on `base`.
    fn folder_page(base: &str, folders: &[String], next: Option<&str>) -> String {
        let next = next
            .map(|path| format!(r#","@odata.nextLink":"{base}{path}""#))
            .unwrap_or_default();
        json_answer(&format!(r#"{{"value":[{}]{next}}}"#, folders.join(",")))
    }

    #[test]
    fn child_folders_are_listed_level_by_level_with_their_pages() {
        let (base, server) = crate::http::tests::serve_with(|base| {
            vec![
                // Top level, two pages.
                folder_page(
                    base,
                    &[
                        folder_json("IN", "Posteingang", 2),
                        folder_json("AR", "Archiv", 0),
                    ],
                    Some("/top-page-2"),
                ),
                folder_page(base, &[folder_json("PR", "Projekte", 1)], None),
                // Children of the inbox, two pages.
                folder_page(
                    base,
                    &[folder_json("KU", "Kunden", 1)],
                    Some("/inbox-children-page-2"),
                ),
                folder_page(base, &[folder_json("RE", "Rechnungen", 0)], None),
                // Children of "Projekte", then of "Kunden" (a third level).
                folder_page(base, &[folder_json("AL", "Alt", 0)], None),
                folder_page(base, &[folder_json("K24", "2024", 0)], None),
            ]
        });
        let (folders, complete) = list_mail_folders(&base, "token").unwrap();
        assert!(complete);
        let tree: Vec<(&str, Option<&str>)> = folders
            .iter()
            .map(|f| (f.folder.id.as_str(), f.parent.as_deref()))
            .collect();
        assert_eq!(
            tree,
            [
                ("IN", None),
                ("AR", None),
                ("PR", None),
                ("KU", Some("IN")),
                ("RE", Some("IN")),
                ("AL", Some("PR")),
                ("K24", Some("KU")),
            ]
        );
        let seen = server.join().unwrap();
        let paths: Vec<&str> = seen.iter().map(|r| r.split(' ').nth(1).unwrap()).collect();
        assert_eq!(
            paths,
            [
                "/me/mailFolders?$top=100&$select=id,displayName,childFolderCount",
                "/top-page-2",
                "/me/mailFolders/IN/childFolders?$top=100&$select=id,displayName,childFolderCount",
                "/inbox-children-page-2",
                "/me/mailFolders/PR/childFolders?$top=100&$select=id,displayName,childFolderCount",
                "/me/mailFolders/KU/childFolders?$top=100&$select=id,displayName,childFolderCount",
            ]
        );
        assert!(seen
            .iter()
            .all(|r| r.to_lowercase().contains("authorization: bearer token")));
    }

    #[test]
    fn nested_folders_are_cached_with_their_parent_and_pruned_only_after_a_complete_listing() {
        use crate::http::tests::answer;
        let not_found = || answer("404 Not Found", "", r#"{"error":{"message":"gone"}}"#);
        // The six well-known folders: only the inbox answers.
        let well_known = || {
            let mut v = vec![json_answer(&folder_json("IN", "Posteingang", 1))];
            v.extend((0..5).map(|_| not_found()));
            v
        };
        let (base, server) = crate::http::tests::serve_with(|base| {
            let mut answers = well_known();
            answers.push(folder_page(
                base,
                &[
                    folder_json("IN", "Posteingang", 1),
                    folder_json("AR", "Archiv", 0),
                ],
                None,
            ));
            answers.push(folder_page(base, &[folder_json("SUB", "Archiv", 0)], None));
            // Second round: the inbox's children cannot be listed.
            answers.extend(well_known());
            answers.push(folder_page(
                base,
                &[
                    folder_json("IN", "Posteingang", 1),
                    folder_json("AR", "Archiv", 0),
                ],
                None,
            ));
            answers.push(answer(
                "500 Internal Server Error",
                "",
                r#"{"error":{"message":"try later"}}"#,
            ));
            answers
        });

        let cfg = AccountConfig::new_exchange365("m", "Me", "me@example.org", "tenant", "client");
        let mut backend = GraphBackend::with_token(cfg.clone(), "token".into());
        backend.base = base;
        let store = MailStore::open_in_memory().unwrap();
        store.upsert_account(&cfg.to_account()).unwrap();
        let cached = |remote: &str, name: &str| Folder {
            id: graph_folder_id("m", remote),
            account_id: "m".into(),
            name: name.into(),
            remote_name: remote.into(),
            role: FolderRole::Custom,
            unread_count: 0,
        };
        // Known from before: the nested "Archiv" (with a mail and a delta link), a nested
        // folder that was deleted on the server since, and the local stand-in for Sent.
        let sub = cached("SUB", "Archiv");
        let old = cached("OLD", "Altlast");
        let local_sent = Folder {
            id: "m-sent".into(),
            role: FolderRole::Sent,
            ..cached("Sent", "Sent")
        };
        for f in [&sub, &old, &local_sent] {
            store.upsert_folder(f).unwrap();
        }
        store
            .set_folder_parent(&old.id, Some(&graph_folder_id("m", "IN")))
            .unwrap();
        let mail = |id: &str, folder: &Folder| Message {
            id: id.into(),
            account_id: "m".into(),
            account_protocol: ProtocolKind::Exchange365,
            folder_id: folder.id.clone(),
            folder_role: folder.role,
            remote_uid: id.into(),
            sender_name: "Anna".into(),
            sender_email: "anna@example.com".into(),
            recipients: vec!["me@example.org".into()],
            subject: "Hallo".into(),
            snippet: String::new(),
            body_text: "text".into(),
            body_html: None,
            received_at: Utc::now(),
            unread: true,
            flagged: false,
            attachments: Vec::new(),
            invite: None,
            reply_to: Vec::new(),
            crypto: None,
            list_unsubscribe: None,
            raw_headers: None,
        };
        store.upsert_message(&mail("in-sub", &sub)).unwrap();
        store.upsert_message(&mail("in-old", &old)).unwrap();
        store
            .set_delta_link("m", &sub.id, "https://graph.example/delta")
            .unwrap();

        let folders = backend.sync_folder_list(&store).unwrap();
        let listed: Vec<(&str, FolderRole)> = folders
            .iter()
            .map(|f| (f.remote_name.as_str(), f.role))
            .collect();
        assert_eq!(
            listed,
            [
                ("IN", FolderRole::Inbox),
                // "Archiv" at the top is the archive, the one inside the inbox is not.
                ("AR", FolderRole::Archive),
                ("SUB", FolderRole::Custom),
            ]
        );
        let ids = |store: &MailStore| -> Vec<String> {
            store
                .list_folders()
                .unwrap()
                .into_iter()
                .map(|f| f.id)
                .collect()
        };
        let after = ids(&store);
        assert!(after.contains(&sub.id) && after.contains(&local_sent.id));
        assert!(
            !after.contains(&old.id),
            "the deleted nested folder is gone"
        );
        assert!(store.get_message("in-old").unwrap().is_none());
        assert!(store.get_message("in-sub").unwrap().is_some());
        assert_eq!(
            store.get_delta_link("m", &sub.id).unwrap().as_deref(),
            Some("https://graph.example/delta")
        );
        let parents = store.folder_parents("m").unwrap();
        assert_eq!(parents.len(), 1);
        assert_eq!(parents[&sub.id], graph_folder_id("m", "IN"));

        // Round 2: the child listing fails. What it would have named is not "deleted".
        let folders = backend.sync_folder_list(&store).unwrap();
        assert_eq!(folders.len(), 2, "only what could be listed is synced");
        assert!(ids(&store).contains(&sub.id));
        assert!(store.get_message("in-sub").unwrap().is_some());
        assert_eq!(
            store.folder_parents("m").unwrap()[&sub.id],
            graph_folder_id("m", "IN")
        );
        assert_eq!(server.join().unwrap().len(), 16);
    }

    /// A backend that talks to the scripted server at `base`.
    fn backend_at(base: String) -> GraphBackend {
        let cfg = AccountConfig::new_exchange365("m", "Me", "me@example.org", "tenant", "client");
        GraphBackend {
            base,
            ..GraphBackend::with_token(cfg, "token".into())
        }
    }

    /// Method and path of each request.
    fn request_lines(seen: &[String]) -> Vec<String> {
        seen.iter()
            .map(|r| r.split(' ').take(2).collect::<Vec<_>>().join(" "))
            .collect()
    }

    fn draft_with_file(name: &str, size: usize) -> (std::path::PathBuf, OutgoingDraft) {
        let dir = std::env::temp_dir().join(format!("vexel-graph-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join(name);
        fs::write(&file, vec![b'x'; size]).unwrap();
        let draft = OutgoingDraft {
            account_id: "m".into(),
            to: vec!["bob@example.de".into()],
            subject: "Plan".into(),
            body_text: "Anbei".into(),
            attachments: vec![file.to_string_lossy().into_owned()],
            ..Default::default()
        };
        (dir, draft)
    }

    #[test]
    fn direct_mail_keeps_message_fields_and_encodes_inline_images_once() {
        let message = json!({"subject": "Grüße", "bccRecipients": [{"name": "B"}]});
        let plain = direct_mail_payload(&message, &[]).unwrap().unwrap();
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&plain).unwrap(),
            json!({"message": message, "saveToSentItems": true})
        );
        let image = GraphUpload {
            name: "logo.png".into(),
            data: vec![1, 2],
            inline: Some(("image/png".into(), "logo".into())),
        };
        let bytes = direct_mail_payload(&message, &[image]).unwrap().unwrap();
        let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["message"]["attachments"][0]["contentBytes"], "AQI=");
        assert_eq!(body["message"]["attachments"][0]["contentId"], "logo");
        assert!(message.get("attachments").is_none());
    }

    #[test]
    fn direct_mail_counts_the_whole_serialized_request_including_escapes() {
        let files = [GraphUpload {
            name: "plan.pdf".into(),
            data: vec![0; GRAPH_DIRECT_BYTES],
            inline: None,
        }];
        let mut msg = json!({"body": {"content": ""}});
        let size = direct_mail_payload(&msg, &files).unwrap().unwrap().len();
        let room = GRAPH_MAX_REQUEST - size;
        msg["body"]["content"] = json!("x".repeat(room));
        let exact = direct_mail_payload(&msg, &files).unwrap().unwrap();
        assert_eq!(exact.len(), GRAPH_MAX_REQUEST);
        // Same raw length, but the quote takes an extra byte on the wire.
        msg["body"]["content"] = json!("x".repeat(room - 1) + "\"");
        assert!(direct_mail_payload(&msg, &files).unwrap().is_none());
        assert!(msg.get("attachments").is_none());
    }

    #[test]
    fn oversized_attachments_are_rejected_before_upload_or_allocation() {
        let (dir, draft) = draft_with_file("large.zip", 0);
        fs::File::create(&draft.attachments[0])
            .unwrap()
            .set_len(GRAPH_MAX_ATTACHMENT as u64 + 1)
            .unwrap();
        let err = draft_payload(&draft, false).err().unwrap().to_string();
        assert!(err.contains("large.zip") && err.contains("150 MB"), "{err}");
        fs::remove_dir_all(dir).unwrap();
    }

    /// One mail as Graph lists it, received on `day` December 2026.
    fn mail_json(id: &str, day: u32) -> String {
        format!(
            r#"{{"id":"{id}","subject":"Mail {id}","bodyPreview":"hi","body":{{"contentType":"text","content":"hi"}},"from":{{"emailAddress":{{"name":"Anna","address":"anna@example.com"}}}},"toRecipients":[{{"emailAddress":{{"address":"me@example.org"}}}}],"receivedDateTime":"2026-12-{day:02}T08:00:00Z","isRead":true,"hasAttachments":false}}"#
        )
    }

    fn mail_page(mails: &[String]) -> String {
        json_answer(&format!(r#"{{"value":[{}]}}"#, mails.join(",")))
    }

    /// A cache with the account of [`backend_at`] and its inbox.
    fn graph_inbox() -> (MailStore, Folder) {
        let store = MailStore::open_in_memory().unwrap();
        let cfg = AccountConfig::new_exchange365("m", "Me", "me@example.org", "tenant", "client");
        store.upsert_account(&cfg.to_account()).unwrap();
        let folder = Folder {
            id: graph_folder_id("m", "IN"),
            account_id: "m".into(),
            name: "Posteingang".into(),
            remote_name: "IN".into(),
            role: FolderRole::Inbox,
            unread_count: 0,
        };
        store.upsert_folder(&folder).unwrap();
        (store, folder)
    }

    #[test]
    fn loading_older_mail_does_not_skip_what_lies_above_a_search_hit() {
        let dir = std::env::temp_dir();
        let (store, folder) = graph_inbox();
        let (base, server) = crate::http::tests::serve(vec![
            // First sync (no delta link to be had): the newest two.
            json_answer("{}"),
            mail_page(&[mail_json("J", 20), mail_json("I", 19)]),
            // Load older: I again, and the next two.
            mail_page(&[mail_json("I", 19), mail_json("H", 18), mail_json("G", 17)]),
            // Nothing new on the last page.
            mail_page(&[mail_json("G", 17), mail_json("A", 1)]),
        ]);
        let backend = backend_at(base);
        backend.sync_folder(&store, &dir, &folder, 2).unwrap();
        // A server search caches a mail from far back.
        let hit: GraphMessage = serde_json::from_str(&mail_json("A", 1)).unwrap();
        backend
            .store_graph_message(&store, &dir, &folder, hit)
            .unwrap();
        let older = backend.load_older(&store, &dir, &folder, 3).unwrap();
        assert_eq!(older.fetched, 2);
        let done = backend.load_older(&store, &dir, &folder, 3).unwrap();
        assert_eq!(done.fetched, 0);
        let seen = server.join().unwrap();
        assert!(seen[2].contains("le%202026-12-19T08:00:00Z"), "{}", seen[2]);
        assert!(seen[3].contains("le%202026-12-17T08:00:00Z"), "{}", seen[3]);
    }

    #[test]
    fn a_cache_without_a_recorded_bound_is_searched_for_its_first_gap() {
        let dir = std::env::temp_dir();
        let (store, folder) = graph_inbox();
        let (base, server) = crate::http::tests::serve(vec![
            mail_page(&[mail_json("J", 20), mail_json("I", 19), mail_json("A", 1)]),
            mail_page(&[mail_json("I", 19), mail_json("A", 1)]),
        ]);
        let backend = backend_at(base);
        for (id, day) in [("J", 20), ("A", 1)] {
            let gm: GraphMessage = serde_json::from_str(&mail_json(id, day)).unwrap();
            backend
                .store_graph_message(&store, &dir, &folder, gm)
                .unwrap();
        }
        let older = backend.load_older(&store, &dir, &folder, 50).unwrap();
        assert_eq!(older.fetched, 1);
        assert!(server.join().unwrap()[1].contains("le%202026-12-19T08:00:00Z"));
    }

    #[test]
    fn flags_are_sent_until_the_server_has_them() {
        use crate::http::tests::answer;
        let dir = std::env::temp_dir();
        let (store, folder) = graph_inbox();
        let (base, server) = crate::http::tests::serve(vec![
            answer("200 OK", "", "{}"),
            answer("500 Internal Server Error", "", "{}"),
            answer("404 Not Found", "", "{}"),
        ]);
        let backend = backend_at(base);
        for id in ["A", "B", "C"] {
            let gm: GraphMessage = serde_json::from_str(&mail_json(id, 12)).unwrap();
            backend
                .store_graph_message(&store, &dir, &folder, gm)
                .unwrap();
            store.set_unread(&graph_message_id("m", id), true).unwrap();
        }
        store
            .set_flagged(&graph_message_id("m", "A"), true)
            .unwrap();
        let changes = store.unsent_flags("m").unwrap();
        assert_eq!(changes.len(), 3);
        backend.send_flags(&store, &changes).unwrap();
        let seen = server.join().unwrap();
        for (request, change) in seen.iter().zip(&changes) {
            let path = format!("PATCH /me/messages/{} ", change.remote_uid);
            assert!(request.starts_with(&path), "{request}");
            assert!(request.contains(r#""isRead":false"#));
        }
        let left = store.unsent_flags("m").unwrap();
        assert_eq!(left, changes[1..2]);
    }

    #[test]
    fn a_partial_delta_entry_leaves_the_rest_of_the_mail_alone() {
        use crate::http::tests::answer;
        let dir = std::env::temp_dir();
        let (store, folder) = graph_inbox();
        let (base, server) = crate::http::tests::serve(vec![
            json_answer(
                r#"{"value":[
                    {"id":"A","isRead":false},
                    {"id":"A","flag":{"flagStatus":"flagged"}},
                    {"id":"B","subject":"Neu"},
                    {"id":"GONE","isRead":true}]}"#,
            ),
            json_answer(&mail_json("B", 12).replace("Mail B", "Neuer Betreff")),
            answer("404 Not Found", "", r#"{"error":{"message":"gone"}}"#),
        ]);
        let backend = backend_at(base.clone());
        for id in ["A", "B"] {
            let gm: GraphMessage = serde_json::from_str(&mail_json(id, 12)).unwrap();
            backend
                .store_graph_message(&store, &dir, &folder, gm)
                .unwrap();
        }
        store
            .set_delta_link("m", &folder.id, &format!("{base}/delta"))
            .unwrap();
        let cached = |id: &str| store.get_message(&graph_message_id("m", id)).unwrap();
        let before = cached("A").unwrap();
        let summary = backend.sync_folder(&store, &dir, &folder, 10).unwrap();
        assert_eq!((summary.fetched, summary.updated), (0, 3));
        assert_eq!(
            cached("A").unwrap(),
            Message {
                unread: true,
                flagged: true,
                ..before
            }
        );
        let b = cached("B").unwrap();
        assert_eq!((&b.subject[..], &b.body_text[..]), ("Neuer Betreff", "hi"));
        assert_eq!(b.sender_email, "anna@example.com");
        assert!(cached("GONE").is_none());
        assert_eq!(server.join().unwrap().len(), 3);
    }

    #[test]
    fn all_attachment_pages_are_cached_and_edited_drafts_get_separate_copies() {
        let dir = std::env::temp_dir().join(format!("vexel-graph-{}", uuid::Uuid::new_v4()));
        let fetch = |text: &str, fail_late: bool| {
            cache_graph_attachments(
                "page-1",
                "m:draft",
                &dir,
                true,
                |url| {
                    let value = match url {
                        "page-1" => json!({
                            "value": [{"id":"a", "name":"plan.pdf", "contentBytes": BASE64_STD.encode(text)}],
                            "@odata.nextLink": "page-2"
                        }),
                        "page-2" if fail_late => {
                            return Err(GraphError {
                                status: Some(503),
                                message: "offline".into(),
                            })
                        }
                        "page-2" => json!({
                            "value": [{"id":"b", "name":"plan.pdf"}],
                        }),
                        _ => panic!("unexpected page {url}"),
                    };
                    Ok(serde_json::from_value(value).unwrap())
                },
                |url| {
                    assert_eq!(url, "page-1/b/$value");
                    Ok(b"other".to_vec())
                },
            )
        };
        let (before, _) = fetch("old", false).unwrap();
        let (after, _) = fetch("new", false).unwrap();
        assert_eq!((before.len(), after.len()), (2, 2));
        assert_ne!(before[0].id, before[1].id);
        assert!(fetch("changed again", true).is_err());
        let text =
            |file: &Attachment| fs::read_to_string(file.local_path.as_ref().unwrap()).unwrap();
        assert_eq!(text(&before[0]), "old");
        assert_eq!(text(&after[0]), "new");
        assert_eq!(text(&after[1]), "other");
        assert_eq!(after[0].filename, "plan.pdf");
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_mail_attached_to_a_mail_is_saved_as_a_file_and_a_failed_download_is_repeated() {
        use crate::http::tests::answer;
        let dir = std::env::temp_dir().join(format!("vexel-graph-{}", uuid::Uuid::new_v4()));
        let (store, folder) = graph_inbox();
        let (base, server) = crate::http::tests::serve(vec![
            json_answer(&format!(
                r#"{{"value":[{}]}}"#,
                mail_json("A", 12).replace(r#""hasAttachments":false"#, r#""hasAttachments":true"#)
            )),
            // The first try fails (and is not worth waiting for in this round), the next
            // one, in the same sync, works.
            answer("500 Internal Server Error", "", ""),
            json_answer(
                r##"{"value":[
                    {"@odata.type":"#microsoft.graph.itemAttachment","id":"X1","name":"Angebot","contentType":null,"size":900},
                    {"@odata.type":"#microsoft.graph.referenceAttachment","id":"X2","name":"Plan.xlsx","size":5}]}"##,
            ),
            answer(
                "200 OK",
                "",
                "From: a@example.com\r\nSubject: Angebot\r\n\r\nhi",
            ),
        ]);
        store
            .set_delta_link("m", &folder.id, &format!("{base}/delta"))
            .unwrap();
        let backend = backend_at(base);
        backend.sync_folder(&store, &dir, &folder, 10).unwrap();
        let seen = server.join().unwrap();
        assert_eq!(
            request_lines(&seen)[3],
            "GET /me/messages/A/attachments/X1/$value"
        );
        let mail = store
            .get_message(&graph_message_id("m", "A"))
            .unwrap()
            .unwrap();
        let [item, link] = &mail.attachments[..] else {
            panic!("{:?}", mail.attachments)
        };
        assert_eq!(item.filename, "Angebot.eml");
        assert_eq!(item.mime_type, "message/rfc822");
        let saved = fs::read_to_string(item.local_path.as_ref().unwrap()).unwrap();
        assert!(saved.contains("Subject: Angebot"));
        assert_eq!((&link.filename[..], &link.local_path), ("Plan.xlsx", &None));
        assert!(store.attachments_missing(&folder.id).unwrap().is_empty());
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn a_reply_sent_as_mime_belongs_to_its_conversation() {
        use crate::http::tests::answer;
        let draft = OutgoingDraft {
            account_id: "m".into(),
            to: vec!["anna@example.com".into()],
            subject: "Re: Plan".into(),
            body_text: "ok".into(),
            ..Default::default()
        };
        let sent = |answers: Vec<String>| {
            let (base, server) = crate::http::tests::serve(answers);
            backend_at(base).send_mime(&draft, Some("A1")).unwrap();
            let seen = server.join().unwrap();
            assert_eq!(
                request_lines(&seen)[0],
                "GET /me/messages/A1?$select=internetMessageId,internetMessageHeaders"
            );
            let body = seen[1].split("\r\n\r\n").nth(1).unwrap();
            String::from_utf8(BASE64_STD.decode(body).unwrap()).unwrap()
        };
        let mail = sent(vec![
            json_answer(
                r#"{"internetMessageId":"<two@x.de>","internetMessageHeaders":[{"name":"References","value":"<one@x.de>\r\n <mid@x.de>"},{"name":"Subject","value":"Plan"}]}"#,
            ),
            answer("202 Accepted", "", ""),
        ]);
        assert!(mail.contains("In-Reply-To: <two@x.de>\r\n"), "{mail}");
        assert!(mail.contains("References: <one@x.de> <mid@x.de> <two@x.de>\r\n"));
        // The original is gone: the answer still goes out.
        let mail = sent(vec![
            answer("404 Not Found", "", "{}"),
            answer("202 Accepted", "", ""),
        ]);
        assert!(!mail.contains("In-Reply-To"));
    }

    #[test]
    fn a_note_added_to_a_long_description_keeps_the_rest_of_it() {
        use crate::http::tests::answer;
        let (store, _) = graph_inbox();
        let start = Utc.with_ymd_and_hms(2026, 1, 5, 9, 0, 0).unwrap();
        let original = CalendarEvent {
            id: graph_event_id("m", "E1"),
            account_id: "m".into(),
            remote_id: "E1".into(),
            title: "Team".into(),
            start_at: start,
            end_at: start + chrono::Duration::hours(1),
            location: String::new(),
            organizer_name: String::new(),
            organizer_email: String::new(),
            is_all_day: false,
            response_status: EventResponseStatus::Organizer,
            body_preview: "x".repeat(255),
            meeting_url: None,
            reminder_minutes: None,
        };
        assert!(original.notes_may_be_cut());
        let draft = NewEventDraft {
            account_id: "m".into(),
            title: "Team".into(),
            start_at: original.start_at,
            end_at: original.end_at,
            location: String::new(),
            attendees: Vec::new(),
            body: "A < B".into(),
            body_appends: true,
            recurrence: RecurrenceRule::None,
            all_day: false,
        };
        let (base, server) = crate::http::tests::serve(vec![
            json_answer(
                r#"{"body":{"contentType":"html","content":"<html><body><p>Agenda</p><a href=\"https://teams.example/j\">Join</a></body></html>"}}"#,
            ),
            answer("200 OK", "", "{}"),
        ]);
        let saved = backend_at(base)
            .update_event(&store, &original, &draft)
            .unwrap();
        let seen = server.join().unwrap();
        assert!(
            seen[1].contains(
                r#"<p>Agenda</p><a href=\"https://teams.example/j\">Join</a><p>A &lt; B</p></body></html>"#
            ),
            "{}",
            seen[1]
        );
        assert_eq!(saved.body_preview, original.body_preview);
        // Nothing typed: the description is not touched.
        let quiet = NewEventDraft {
            title: "Team 2".into(),
            body: String::new(),
            ..draft
        };
        let (base, server) = crate::http::tests::serve(vec![answer("200 OK", "", "{}")]);
        backend_at(base)
            .update_event(&store, &original, &quiet)
            .unwrap();
        assert!(!server.join().unwrap()[0].contains("\"body\""));
    }

    #[test]
    fn a_series_starts_on_the_day_its_first_event_does() {
        let monday = Utc.with_ymd_and_hms(2026, 1, 5, 0, 30, 0).unwrap();
        for hour in 0..24 {
            let mut draft = NewEventDraft {
                account_id: "m".into(),
                title: "Team".into(),
                start_at: monday + chrono::Duration::hours(hour),
                end_at: monday + chrono::Duration::hours(hour + 1),
                location: String::new(),
                attendees: Vec::new(),
                body: String::new(),
                body_appends: false,
                recurrence: RecurrenceRule::Weekly,
                all_day: false,
            };
            for zone in [Some("Europe/Berlin"), None] {
                for all_day in [false, true] {
                    draft.all_day = all_day;
                    let (start, _) = graph_event_times(&draft, zone);
                    let first = start["dateTime"].as_str().unwrap();
                    let rec = graph_recurrence_json(&draft, zone).unwrap();
                    assert_eq!(rec["range"]["startDate"], first[..10]);
                    let day = chrono::NaiveDate::parse_from_str(&first[..10], "%Y-%m-%d").unwrap();
                    assert_eq!(
                        rec["pattern"]["daysOfWeek"][0],
                        day.format("%A").to_string().to_lowercase()
                    );
                }
            }
        }
    }

    #[test]
    fn graph_separates_display_names_from_addresses_for_every_recipient_field() {
        let mut draft = OutgoingDraft {
            to: vec![r#""Weber, Anna" <anna@example.org>"#.into()],
            cc: vec!["Bob <bob@example.org>".into()],
            bcc: vec!["hidden@example.org".into()],
            reply_to: Some("Support <help@example.org>".into()),
            ..Default::default()
        };
        let (payload, _) = draft_payload(&draft, false).unwrap();
        assert_eq!(
            payload["toRecipients"][0]["emailAddress"],
            json!({ "name": "Weber, Anna", "address": "anna@example.org" })
        );
        assert_eq!(
            payload["ccRecipients"][0]["emailAddress"]["address"],
            "bob@example.org"
        );
        assert_eq!(
            payload["bccRecipients"][0]["emailAddress"],
            json!({ "address": "hidden@example.org" })
        );
        assert_eq!(
            payload["replyTo"][0]["emailAddress"]["address"],
            "help@example.org"
        );
        draft.bcc.push("unfinished@".into());
        assert!(draft_payload(&draft, true).is_err());
    }

    #[test]
    fn a_draft_on_the_server_comes_back_with_its_recipients_and_reply() {
        use crate::http::tests::answer;
        let dir = std::env::temp_dir();
        let (store, mut folder) = graph_inbox();
        folder.role = FolderRole::Drafts;
        store.upsert_folder(&folder).unwrap();
        let addr = |a: &str| format!(r#"[{{"emailAddress":{{"address":"{a}"}}}}]"#);
        let old =
            mail_json("D1", 12).replacen('{', &format!(r#"{{"replyTo":{},"#, addr("team@x.de")), 1);
        let full = old.replacen(
            '{',
            &format!(r#"{{"bccRecipients":{},"#, addr("bcc@x.de")),
            1,
        );
        let (base, server) = crate::http::tests::serve(vec![
            // The mail being answered is not cached: found by its Message-ID.
            json_answer(r#"{"value":[{"id":"O1"}]}"#),
            json_answer(r#"{"id":"D1"}"#),
            // A delta link from before Bcc was asked for.
            json_answer(&full),
            // The original is gone: saved all the same.
            json_answer(r#"{"value":[]}"#),
            json_answer(r#"{"id":"D2"}"#),
            answer("500 Internal Server Error", "", ""),
        ]);
        let backend = backend_at(base);
        let draft = OutgoingDraft {
            account_id: "m".into(),
            to: vec!["me@example.org".into()],
            bcc: vec!["bcc@x.de".into()],
            in_reply_to: Some("<o'1@x.de>".into()),
            sign: true,
            ..Default::default()
        };
        let key = backend.save_draft(&draft, None).unwrap();
        assert_eq!(key, "D1");
        store.note_server_draft("m", &key, &draft).unwrap();
        let gm: GraphMessage = serde_json::from_str(&old).unwrap();
        backend
            .store_graph_message(&store, &dir, &folder, gm)
            .unwrap();
        let id = graph_message_id("m", "D1");
        let back = store.saved_draft(&id).unwrap().unwrap();
        assert_eq!(back.to, ["me@example.org"]);
        assert_eq!(back.bcc, ["bcc@x.de"]);
        assert_eq!(back.reply_to.as_deref(), Some("team@x.de"));
        assert_eq!(back.in_reply_to.as_deref(), Some("<o'1@x.de>"));
        assert!(back.sign);
        assert_eq!(backend.save_draft(&draft, None).unwrap(), "D2");
        // Without an answer about Bcc the draft is stored, and our note fills in.
        let gm: GraphMessage = serde_json::from_str(&old.replace("\"D1\"", "\"D3\"")).unwrap();
        store.note_server_draft("m", "D3", &draft).unwrap();
        backend
            .store_graph_message(&store, &dir, &folder, gm)
            .unwrap();
        let back = store
            .saved_draft(&graph_message_id("m", "D3"))
            .unwrap()
            .unwrap();
        assert_eq!(back.bcc, ["bcc@x.de"]);
        let seen = server.join().unwrap();
        let lines = request_lines(&seen);
        assert_eq!(
            lines[0],
            "GET /me/messages?$select=id&$filter=internetMessageId%20eq%20%27%3Co%27%271%40x.de%3E%27"
        );
        assert_eq!(lines[1], "POST /me/messages/O1/createReply");
        assert_eq!(lines[4], "POST /me/messages");
    }

    #[test]
    fn a_large_attachment_goes_up_in_pieces() {
        use crate::http::tests::answer;
        let size = GRAPH_UPLOAD_PIECE + 1000;
        let (dir, draft) = draft_with_file("plan.pdf", size);
        let (base, server) = crate::http::tests::serve_with(|base| {
            vec![
                json_answer(r#"{"id":"D1"}"#),
                json_answer(&format!(r#"{{"uploadUrl":"{base}/upload?t=1"}}"#)),
                json_answer("{}"),
                answer("201 Created", "", ""),
                answer("202 Accepted", "", ""),
            ]
        });
        backend_at(base).send_mail(&draft, None).unwrap();
        let seen = server.join().unwrap();
        assert_eq!(
            request_lines(&seen),
            [
                "POST /me/messages",
                "POST /me/messages/D1/attachments/createUploadSession",
                "PUT /upload?t=1",
                "PUT /upload?t=1",
                "POST /me/messages/D1/send",
            ]
        );
        assert!(!seen[0].contains("attachments"), "not in the first request");
        assert!(seen[1].contains(&format!(r#""size":{size}"#)));
        let first = seen[2].to_ascii_lowercase();
        assert!(first.contains(&format!(
            "content-range: bytes 0-{}/{size}",
            GRAPH_UPLOAD_PIECE - 1
        )));
        assert!(!first.contains("authorization"), "the address is enough");
        assert!(seen[3].to_ascii_lowercase().contains(&format!(
            "content-range: bytes {GRAPH_UPLOAD_PIECE}-{}/{size}",
            size - 1
        )));
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn a_small_attachment_goes_along_and_a_failed_upload_leaves_no_draft() {
        use crate::http::tests::answer;
        let (dir, draft) = draft_with_file("plan.pdf", 1000);
        let (base, server) = crate::http::tests::serve(vec![answer("202 Accepted", "", "")]);
        backend_at(base).send_mail(&draft, None).unwrap();
        let seen = server.join().unwrap();
        assert_eq!(request_lines(&seen), ["POST /me/sendMail"]);
        assert!(seen[0].contains("contentBytes"));
        let _ = fs::remove_dir_all(dir);

        let (dir, draft) = draft_with_file("plan.pdf", GRAPH_DIRECT_BYTES + 1);
        let (base, server) = crate::http::tests::serve(vec![
            json_answer(r#"{"id":"D1"}"#),
            answer("403 Forbidden", "", r#"{"error":{"message":"no"}}"#),
            answer("204 No Content", "", ""),
        ]);
        assert!(backend_at(base).save_draft(&draft, None).is_err());
        assert_eq!(
            request_lines(&server.join().unwrap())[2],
            "DELETE /me/messages/D1"
        );
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn parses_graph_delta_response_json() {
        let sample = r#"{
            "@odata.deltaLink": "https://graph.microsoft.com/v1.0/me/mailFolders/inbox/messages/delta?$deltatoken=xyz",
            "value": [
                {
                    "id": "AAMk123",
                    "subject": "Q1 Sync",
                    "bodyPreview": "Hallo Team",
                    "body": { "contentType": "html", "content": "<p>Hallo <b>Team</b></p>" },
                    "from": { "emailAddress": { "name": "Anna", "address": "anna@firma.example" } },
                    "toRecipients": [ { "emailAddress": { "address": "jb@firma.example" } } ],
                    "receivedDateTime": "2026-12-18T17:00:00Z",
                    "isRead": false,
                    "flag": { "flagStatus": "flagged" },
                    "hasAttachments": false
                },
                {
                    "id": "AAMkOld",
                    "@removed": { "reason": "deleted" }
                }
            ]
        }"#;
        let parsed: MessagesListResponse = serde_json::from_str(sample).unwrap();
        assert!(parsed.delta_link.is_some());
        assert_eq!(parsed.value.len(), 2);
        assert_eq!(parsed.value[0].subject.as_deref(), Some("Q1 Sync"));
        assert!(parsed.value[1].removed.is_some());
    }
}
