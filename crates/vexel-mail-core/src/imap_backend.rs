use std::collections::{HashMap, HashSet};
use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use imap::extensions::idle::{SetReadTimeout, WaitOutcome};
use imap::types::{Flag, NameAttribute, StatusAttribute, UnsolicitedResponse};
use lettre::message::header::{ContentDisposition, ContentTransferEncoding, ContentType};
use lettre::message::{Attachment as LettreAttachment, Mailbox, MultiPart, SinglePart};
use lettre::transport::smtp::authentication::{Credentials, Mechanism};
use lettre::{Message as LettreMessage, SmtpTransport, Transport};
use native_tls::{TlsConnector, TlsStream};
use tracing::{debug, info, warn};
use uuid::Uuid;

use crate::backend::{
    attachment_dir_name, mail_arrives_in, prune_vanished_folders, recipient_mailbox,
    save_attachment, sync_limit_for_role, SyncSummary,
};
use crate::config::{AccountConfig, ImapAuthMode, TlsMode};
use crate::error::{CoreError, Result};
use crate::i18n::{t, tf, tnf};
use crate::mime::{parse_rfc822, sanitize_filename};
use crate::model::CryptoKind;
use crate::model::{Attachment, Folder, FolderRole, Message, OutgoingDraft, ProtocolKind};
use crate::outgoing_html::{build_outgoing_body, OutgoingBody};
use crate::secrets::CredentialStore;
use crate::store::{FlagChange, FolderFlagSync, MailStore};
use crate::threads::ThreadLinks;

type ImapSession = imap::Session<ImapStream<TlsStream<TcpStream>>>;

/// The stream of an IMAP session. It exists for one reason: the `imap` crate removes the
/// socket's read timeout after every IDLE wait (`set_read_timeout(None)`), and from then on a
/// server that stops answering (or a connection that died without a FIN) blocks the thread
/// for good, whether it waits for the answer to `DONE` or to the next `IDLE`. Here "no
/// timeout" means the regular I/O timeout.
struct ImapStream<S> {
    io: S,
    /// A second handle to the socket below `io`, for its timeouts.
    sock: TcpStream,
    io_timeout: Duration,
}

impl<S: Read> Read for ImapStream<S> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        self.io.read(buf)
    }
}

impl<S: Write> Write for ImapStream<S> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.io.write(buf)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.io.flush()
    }
}

impl<S> SetReadTimeout for ImapStream<S> {
    fn set_read_timeout(&mut self, timeout: Option<Duration>) -> imap::error::Result<()> {
        self.sock
            .set_read_timeout(Some(timeout.unwrap_or(self.io_timeout)))
            .map_err(imap::Error::Io)
    }
}

/// Idle timeout after which a cached IMAP session is discarded instead of reused.
const SESSION_POOL_TTL: Duration = Duration::from_secs(45);

struct PooledSession {
    session: ImapSession,
    /// Wall-clock time: `Instant` stands still during suspend, so after a resume a long dead
    /// connection would look fresh.
    returned_at: std::time::SystemTime,
}

fn session_pool() -> &'static Mutex<HashMap<String, PooledSession>> {
    static POOL: OnceLock<Mutex<HashMap<String, PooledSession>>> = OnceLock::new();
    POOL.get_or_init(|| Mutex::new(HashMap::new()))
}

/// SASL `XOAUTH2` authenticator (RFC 7628 / Google / Microsoft IMAP).
struct XOAuth2Auth {
    user: String,
    access_token: String,
}

impl XOAuth2Auth {
    fn response_string(&self) -> String {
        format!(
            "user={}\x01auth=Bearer {}\x01\x01",
            self.user, self.access_token
        )
    }
}

impl imap::Authenticator for XOAuth2Auth {
    type Response = String;

    /// The first (empty) challenge gets the credentials. A non-empty one is the server's
    /// error report (RFC 7628 §3.2.3), which must be answered with an empty response to get
    /// the final NO, instead of sending the token again.
    fn process(&self, data: &[u8]) -> Self::Response {
        if data.is_empty() {
            self.response_string()
        } else {
            debug!(error = %String::from_utf8_lossy(data), "XOAUTH2 rejected by the server");
            String::new()
        }
    }
}

pub struct ImapBackend {
    cfg: AccountConfig,
    password: String,
}

impl ImapBackend {
    pub fn from_config(cfg: &AccountConfig, secrets: &CredentialStore) -> Result<Self> {
        if cfg.protocol != ProtocolKind::Imap {
            return Err(CoreError::Backend(tf(
                "mail.core.imap.not_imap_account",
                &[("account", &cfg.id)],
            )));
        }
        let password = secrets.resolve_password(&cfg.id, cfg.password_cmd.as_deref())?;
        Ok(Self {
            cfg: cfg.clone(),
            password,
        })
    }

    pub fn with_password(cfg: AccountConfig, password: String) -> Self {
        Self { cfg, password }
    }

    fn imap_host(&self) -> Result<&str> {
        self.cfg
            .imap_host
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                CoreError::Backend(tf(
                    "mail.core.imap.no_imap_host",
                    &[("account", &self.cfg.id)],
                ))
            })
    }

    fn smtp_host(&self) -> Result<&str> {
        self.cfg
            .smtp_host
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                CoreError::Backend(tf(
                    "mail.core.imap.no_smtp_host",
                    &[("account", &self.cfg.id)],
                ))
            })
    }

    fn connect(&self) -> Result<ImapSession> {
        let host = self.imap_host()?;
        let port = self.cfg.effective_imap_port();
        let tls = TlsConnector::builder()
            .build()
            .map_err(|e| CoreError::Backend(format!("TLS init failed: {e}")))?;

        // Build the TCP stream ourselves: `imap::connect` uses a bare `TcpStream::connect`
        // without timeouts, so a stalled server or a dead NAT path after suspend would block
        // the single sync worker thread indefinitely.
        let failed =
            |e: String| CoreError::Backend(format!("IMAP connect {host}:{port} failed: {e}"));
        let mut tcp = open_tcp(host, port).map_err(|e| failed(e.to_string()))?;
        let sock = tcp.try_clone().map_err(|e| failed(e.to_string()))?;
        let starttls = self.cfg.effective_imap_tls() == TlsMode::StartTls;
        if starttls {
            imap_starttls(&mut tcp).map_err(|e| failed(e.to_string()))?;
        }
        let io = tls.connect(host, tcp).map_err(|e| failed(e.to_string()))?;
        let mut client = imap::Client::new(ImapStream {
            io,
            sock,
            io_timeout: IMAP_IO_TIMEOUT,
        });
        if !starttls {
            // With STARTTLS the greeting came before the handshake.
            client.read_greeting().map_err(|e| failed(e.to_string()))?;
        }

        let session = match self.cfg.effective_imap_auth() {
            ImapAuthMode::Password => client
                .login(self.cfg.effective_username(), &self.password)
                .map_err(|(e, _)| CoreError::Backend(format!("IMAP login failed: {e}")))?,
            ImapAuthMode::Xoauth2 => {
                let auth = XOAuth2Auth {
                    user: self.cfg.effective_username().to_string(),
                    access_token: self.password.clone(),
                };
                client
                    .authenticate("XOAUTH2", &auth)
                    .map_err(|(e, _)| CoreError::Backend(format!("IMAP XOAUTH2 failed: {e}")))?
            }
        };
        Ok(session)
    }

    /// Reuses a recently cached authenticated IMAP session for this account (verified with
    /// `NOOP`), or opens a fresh one. Healthy sessions are returned to the short-lived pool
    /// so sequential flag/move/header actions avoid redundant TLS handshakes.
    fn with_session<T, F>(&self, op: F) -> Result<T>
    where
        F: FnOnce(&mut ImapSession) -> Result<T>,
    {
        // Keyed by everything the session depends on: after the account's server or login
        // changed, the old session is not reused.
        let key = format!(
            "{}\u{1}{}\u{1}{}\u{1}{}\u{1}{:?}\u{1}{:?}",
            self.cfg.id,
            self.imap_host()?,
            self.cfg.effective_imap_port(),
            self.cfg.effective_username(),
            self.cfg.effective_imap_tls(),
            self.cfg.effective_imap_auth(),
        );
        let cached = session_pool()
            .lock()
            .ok()
            .and_then(|mut map| map.remove(&key));
        let fresh = |p: &PooledSession| {
            p.returned_at
                .elapsed()
                .is_ok_and(|age| age <= SESSION_POOL_TTL)
        };
        let mut session = match cached {
            Some(mut p) if fresh(&p) => {
                if p.session.noop().is_ok() {
                    p.session
                } else {
                    self.connect()?
                }
            }
            // Expired: most likely dead (NAT timeout, suspend); a LOGOUT would only wait for
            // the read timeout. Dropping it closes the socket.
            Some(_) => self.connect()?,
            None => self.connect()?,
        };
        let res = op(&mut session);
        if res.is_ok() {
            if let Ok(mut map) = session_pool().lock() {
                map.insert(
                    key,
                    PooledSession {
                        session,
                        returned_at: std::time::SystemTime::now(),
                    },
                );
            }
        }
        res
    }

    /// Tests IMAP authentication and returns a short human-readable summary.
    pub fn test_connection(&self) -> Result<String> {
        let mut session = self.connect()?;
        let names = session
            .list(None, Some("*"))
            .map_err(|e| CoreError::Backend(format!("IMAP LIST failed: {e}")))?;
        let count = names.len();
        let _ = session.logout();
        Ok(tnf(
            "mail.core.imap.connected",
            count,
            &[
                ("host", self.imap_host()?),
                ("port", &self.cfg.effective_imap_port().to_string()),
            ],
        ))
    }

    /// Synchronizes folders and recent messages into the local SQLite cache.
    pub fn sync_account(
        &self,
        store: &MailStore,
        attachments_dir: &Path,
        max_per_folder: usize,
    ) -> Result<SyncSummary> {
        store.upsert_account(&self.cfg.to_account())?;

        let mut session = self.connect()?;
        let mailboxes = session
            .list(None, Some("*"))
            .map_err(|e| CoreError::Backend(format!("IMAP LIST failed: {e}")))?;

        let mut listed: Vec<ListedMailbox<'_>> = Vec::new();
        for mb in mailboxes.iter() {
            if mb
                .attributes()
                .iter()
                .any(|a| matches!(a, NameAttribute::NoSelect))
                || listed.iter().any(|l| l.remote_name == mb.name())
            {
                continue;
            }
            listed.push(ListedMailbox {
                remote_name: mb.name(),
                // Folder names arrive in modified UTF-7 (`Entw&APw-rfe`); decode for
                // classification & display, keep the raw name for SELECT/MOVE.
                name: decode_modified_utf7(mb.name()),
                delimiter: mb.delimiter(),
                attributes: mb.attributes(),
            });
        }
        let folders = self.cache_folders(store, &listed)?;
        let vanished = prune_vanished_folders(store, &self.cfg.id, &folders)?;
        if vanished > 0 {
            info!(account = %self.cfg.id, vanished, "dropped folders that are gone on the server");
        }

        // Primary folders (Inbox, Sent, Drafts, Archive, Trash) every time; secondary ones
        // (custom folders, spam) only when their STATUS changed since the last sync, so server
        // rules that file mail into sub-folders are noticed without re-SELECTing dozens of
        // folders on every IDLE wake-up.
        let condstore = supports_condstore(&mut session);
        let mut total = SyncSummary::default();
        for folder in &folders {
            let limit = sync_limit_for_role(folder.role, max_per_folder);
            let mut new_status_key = None;
            let mut flags_due = false;
            if matches!(folder.role, FolderRole::Spam | FolderRole::Custom) {
                // No key (STATUS failed or was not understood): sync the folder to be safe.
                if let Some(key) = folder_status_key(&mut session, &folder.remote_name, condstore) {
                    let unchanged =
                        store.folder_status_key(&folder.id)?.as_deref() == Some(key.as_str());
                    // With mod-sequences the key changes with every flag. Without them it
                    // does not tell a flag set elsewhere (only read/unread): look now and then.
                    let overdue = !condstore
                        && flags_listed_before(
                            store.folder_flag_sync(&folder.id)?.flags_synced_at,
                            SECONDARY_FLAG_SYNC_SECS,
                        );
                    if unchanged && !overdue {
                        continue;
                    }
                    // Something changed in there: its older mails are looked at right away.
                    flags_due = true;
                    new_status_key = Some(key);
                }
            }
            match self.sync_folder_with_session(
                &mut session,
                store,
                attachments_dir,
                folder,
                limit,
                FlagSyncMode {
                    condstore,
                    flags_due,
                },
            ) {
                Ok((s, complete)) => {
                    // New mail in spam is not "new mail" for the notification.
                    if folder.role != FolderRole::Spam {
                        total.fetched += s.fetched;
                    }
                    total.updated += s.updated;
                    total.new_mail += s.new_mail;
                    // With new mail left for the next round the folder is not up to date yet.
                    if let Some(key) = new_status_key.filter(|_| complete) {
                        store.set_folder_status_key(&folder.id, &key)?;
                    }
                }
                Err(err) => {
                    warn!(
                        account = %self.cfg.id,
                        folder = %folder.remote_name,
                        error = %err,
                        "failed to sync IMAP folder"
                    );
                }
            }
        }

        let _ = session.logout();
        info!(
            account = %self.cfg.id,
            fetched = total.fetched,
            updated = total.updated,
            "IMAP sync complete"
        );
        Ok(total)
    }

    /// Puts the server's folder list into the cache, each folder with its own id and role.
    fn cache_folders(
        &self,
        store: &MailStore,
        listed: &[ListedMailbox<'_>],
    ) -> Result<Vec<Folder>> {
        let cached = server_folders(store, &self.cfg.id)?;
        let names: Vec<&str> = listed.iter().map(|l| l.remote_name).collect();
        let ids = folder_ids(&self.cfg.id, &cached, &names);
        let roles = folder_roles(listed);
        let mut folders = Vec::new();
        for ((mb, id), role) in listed.iter().zip(ids).zip(roles) {
            // Another folder went by this folder's id so far: earlier versions kept the
            // mails of both in it. Which mail is whose cannot be told, so load them again.
            let plain_id = folder_id_for(&self.cfg.id, mb.remote_name);
            if id != plain_id
                && !cached.iter().any(|f| f.id == id)
                && cached.iter().any(|f| f.id == plain_id)
            {
                info!(account = %self.cfg.id, folder = %mb.name, "folder shared its cache with another one");
                forget_server_mails(store, &self.cfg.id, &plain_id)?;
            }
            let folder = Folder {
                id,
                account_id: self.cfg.id.clone(),
                name: display_name_for_folder(&mb.name, mb.delimiter),
                remote_name: mb.remote_name.to_string(),
                role,
                unread_count: 0,
            };
            store.upsert_folder(&folder)?;
            folders.push(folder);
        }
        Ok(folders)
    }

    pub fn sync_single_folder(
        &self,
        store: &MailStore,
        attachments_dir: &Path,
        folder: &Folder,
        max_messages: usize,
    ) -> Result<SyncSummary> {
        let mut session = self.connect()?;
        let mode = FlagSyncMode {
            condstore: supports_condstore(&mut session),
            flags_due: false,
        };
        let res = self.sync_folder_with_session(
            &mut session,
            store,
            attachments_dir,
            folder,
            max_messages,
            mode,
        );
        let _ = session.logout();
        res.map(|(summary, _)| summary)
    }

    /// Syncs one folder: the newest `max_messages` mails completely (new mails, flags,
    /// removals), whatever else arrived since the last round, however much that is, and of
    /// the older cached mails the flags and removals (see [`Self::reconcile_older`]).
    ///
    /// The flag tells whether all new mail is in the cache now. A round downloads at most
    /// [`MAX_NEW_PER_SYNC`] mails, newest first; the next one goes on from there.
    fn sync_folder_with_session<T: Read + Write>(
        &self,
        session: &mut imap::Session<T>,
        store: &MailStore,
        attachments_dir: &Path,
        folder: &Folder,
        max_messages: usize,
        mode: FlagSyncMode,
    ) -> Result<(SyncSummary, bool)> {
        let mailbox = select_folder(session, &folder.remote_name, mode.condstore)?;
        // UIDs are only meaningful together with UIDVALIDITY: after a server migration or a
        // recreated folder the same UID can name a different mail, so drop the stale cache.
        if let Some(validity) = mailbox.uid_validity {
            match store.folder_uid_validity(&folder.id)? {
                Some(prev) if prev != validity => {
                    warn!(
                        account = %self.cfg.id,
                        folder = %folder.remote_name,
                        prev,
                        validity,
                        "IMAP UIDVALIDITY changed, dropping cached folder"
                    );
                    forget_server_mails(store, &self.cfg.id, &folder.id)?;
                    store.set_folder_uid_validity(&folder.id, validity)?;
                }
                Some(_) => {}
                None => store.set_folder_uid_validity(&folder.id, validity)?,
            }
        } else {
            check_cache_validity(store, folder, None)?;
        }

        let exists = mailbox.exists;
        let existing = store.existing_remote_uids(&self.cfg.id, &folder.id)?;
        if exists == 0 {
            // Folder emptied on the server (e.g. Trash emptied in another client).
            for (uid_s, (msg_id, ..)) in &existing {
                if uid_s.parse::<u32>().is_ok() {
                    store.delete_message(msg_id)?;
                }
            }
            store.set_folder_flag_sync(
                &folder.id,
                &FolderFlagSync {
                    highest_modseq: mailbox.highest_modseq,
                    exists: Some(0),
                    uid_next: mailbox.uid_next,
                    flags_synced_at: Some(chrono::Utc::now().timestamp()),
                },
            )?;
            return Ok((SyncSummary::default(), true));
        }

        let start = exists
            .saturating_sub(max_messages.saturating_sub(1) as u32)
            .max(1);
        let seq_range = format!("{start}:{exists}");
        let headers = session
            .fetch(&seq_range, "(UID FLAGS)")
            .map_err(|e| CoreError::Backend(format!("IMAP FETCH flags failed: {e}")))?;

        let mut missing_uids: Vec<u32> = Vec::new();
        let mut summary = SyncSummary::default();
        let mut server_uids: HashSet<u32> = HashSet::new();
        let mut min_uid = u32::MAX;
        // Every UID the window lists, those flagged \Deleted included.
        let mut window_uids: Vec<u32> = Vec::new();

        // A server can interleave unrelated flag updates with the requested
        // sequence range. Only a complete, unambiguous window proves which
        // messages have disappeared. Do not advance the cursor on a gap.
        let mut by_sequence = std::collections::BTreeMap::new();
        for item in headers
            .iter()
            .filter(|item| (start..=exists).contains(&item.message))
        {
            let Some(uid) = item.uid else { continue };
            if by_sequence
                .insert(item.message, (uid, item))
                .is_some_and(|(previous, _)| previous != uid)
            {
                return Ok((summary, false));
            }
        }
        if by_sequence.len() != (exists - start + 1) as usize
            || !by_sequence
                .values()
                .map(|(uid, _)| *uid)
                .is_sorted_by(|a, b| a < b)
        {
            return Ok((summary, false));
        }
        for (uid, item) in by_sequence.into_values() {
            min_uid = min_uid.min(uid);
            window_uids.push(uid);
            if item.flags().iter().any(|f| matches!(f, Flag::Deleted)) {
                // Flagged for expunge (e.g. by a client in "mark as deleted" mode): treat as gone.
                continue;
            }
            server_uids.insert(uid);
            let uid_s = uid.to_string();
            let (unread, flagged) = parse_imap_flags(item.flags());
            if let Some((msg_id, old_unread, old_flagged, html_synced)) = existing.get(&uid_s) {
                if !html_synced {
                    missing_uids.push(uid);
                } else if *old_unread != unread || *old_flagged != flagged {
                    store.update_flags(msg_id, unread, flagged)?;
                    summary.updated += 1;
                }
            } else {
                missing_uids.push(uid);
            }
        }

        // Every server UID >= min_uid is in `headers`, so cached UIDs in that range which the
        // server no longer lists were deleted or moved away by another client.
        for (uid_s, (msg_id, ..)) in &existing {
            if let Ok(uid) = uid_s.parse::<u32>() {
                if uid >= min_uid && !server_uids.contains(&uid) {
                    store.delete_message(msg_id)?;
                    summary.updated += 1;
                }
            }
        }

        // The cached mails below the window: the window above never looks at them.
        let mut older: Vec<OlderMail<'_>> = existing
            .iter()
            .filter_map(|(uid_s, (msg_id, unread, flagged, _))| {
                let uid = uid_s.parse::<u32>().ok()?;
                (uid < min_uid).then_some(OlderMail {
                    uid,
                    id: msg_id,
                    unread: *unread,
                    flagged: *flagged,
                })
            })
            .collect();
        older.sort_unstable_by_key(|m| m.uid);
        let (updated, synced_state) = self.reconcile_older(
            session,
            store,
            folder,
            &mailbox,
            &Window {
                min_uid,
                uids: &window_uids,
            },
            &older,
            mode,
        )?;
        summary.updated += updated;

        // More may have arrived since the last round than the window shows.
        let previous = store.folder_flag_sync(&folder.id)?;
        let first_new = match previous.uid_next {
            Some(next) => Some(next),
            // Not recorded yet: what is newer than the newest cached mail.
            None => existing
                .keys()
                .filter_map(|uid| uid.parse::<u32>().ok())
                .max()
                .map(|uid| uid.saturating_add(1)),
        };
        if let Some(first_new) = first_new.filter(|n| *n < min_uid && !window_uids.is_empty()) {
            missing_uids.extend(
                session
                    .uid_search(format!("UID {first_new}:{} NOT DELETED", min_uid - 1))
                    .map_err(|e| CoreError::Backend(format!("IMAP UID SEARCH failed: {e}")))?
                    .into_iter()
                    .filter(|uid| *uid < min_uid && !existing.contains_key(&uid.to_string())),
            );
        }
        missing_uids.sort_unstable_by(|a, b| b.cmp(a));
        // A first sync or an older cache has no UIDNEXT yet. Save the oldest
        // gap before writing any newer mail, even if this round stops midway
        // through a batch or is capped at MAX_NEW_PER_SYNC.
        if previous.uid_next.is_none() && !missing_uids.is_empty() {
            store.set_folder_flag_sync(
                &folder.id,
                &FolderFlagSync {
                    uid_next: missing_uids.last().copied(),
                    ..previous
                },
            )?;
        }
        let round = max_messages.max(MAX_NEW_PER_SYNC);
        let requested = missing_uids.len();
        missing_uids.truncate(round);

        let stored = self.fetch_and_store(
            session,
            store,
            attachments_dir,
            folder,
            &existing,
            &missing_uids,
        )?;
        // A successful FETCH can still omit a body (e.g. expunged after
        // SEARCH). Check again next round before advancing the cursor.
        let complete = stored.len() == requested;
        summary.fetched += stored.len();
        if mail_arrives_in(folder.role) {
            let is_new = |uid: &u32| !existing.contains_key(&uid.to_string());
            summary.new_mail += stored
                .iter()
                .filter(|(u, unread)| *unread && is_new(u))
                .count();
        }
        // Only now: UIDNEXT says up to where all mail was fetched, so after a failure (or with
        // mails left over) the next round has to start from the old one.
        if complete {
            let uid_next = synced_state
                .uid_next
                .or_else(|| window_uids.iter().max().map(|uid| uid.saturating_add(1)));
            store.set_folder_flag_sync(
                &folder.id,
                &FolderFlagSync {
                    uid_next,
                    ..synced_state
                },
            )?;
        }

        debug!(
            account = %self.cfg.id,
            folder = %folder.remote_name,
            fetched = summary.fetched,
            updated = summary.updated,
            "synced IMAP folder"
        );
        Ok((summary, complete))
    }

    /// Brings the cached mails below the sync window (`older`, ascending by UID) up to date:
    /// flags changed and mails removed on another device.
    ///
    /// Flags: with CONDSTORE one `UID FETCH … (CHANGEDSINCE <stored HIGHESTMODSEQ>)` returns
    /// just what changed, and nothing is asked when HIGHESTMODSEQ did not move. Without it
    /// the flags of exactly the cached UIDs are listed, in batches, at most every
    /// [`FULL_FLAG_SYNC_SECS`] per folder (or when `mode.flags_due` says so): not on every
    /// IDLE wake-up.
    ///
    /// Removals: a listing of the cached UIDs shows which are gone. When none was made this
    /// round, `EXISTS`/`UIDNEXT` against the values of the last round tell whether any mail
    /// was removed at all; only then the cached UIDs are checked with `UID SEARCH`.
    ///
    /// Returns how many mails changed and the state to record for the next round.
    #[allow(clippy::too_many_arguments)]
    fn reconcile_older<T: Read + Write>(
        &self,
        session: &mut imap::Session<T>,
        store: &MailStore,
        folder: &Folder,
        mailbox: &Selected,
        window: &Window<'_>,
        older: &[OlderMail<'_>],
        mode: FlagSyncMode,
    ) -> Result<(usize, FolderFlagSync)> {
        let prev = store.folder_flag_sync(&folder.id)?;
        let now = chrono::Utc::now().timestamp();
        let mut updated = 0usize;
        let mut listed_all = older.is_empty();
        let mut gone: HashSet<u32> = HashSet::new();

        if let (Some(first), Some(last)) = (older.first(), older.last()) {
            let plan = match (mailbox.highest_modseq, prev.highest_modseq) {
                (Some(current), Some(seen)) if current == seen => FlagPlan::Nothing,
                (Some(_), Some(seen)) => FlagPlan::ChangedSince(seen),
                (Some(_), None) => FlagPlan::All,
                (None, _) => {
                    if mode.flags_due
                        || flags_listed_before(prev.flags_synced_at, FULL_FLAG_SYNC_SECS)
                    {
                        FlagPlan::All
                    } else {
                        FlagPlan::Nothing
                    }
                }
            };
            let mut apply = |mail: &OlderMail<'_>, flags: &[Flag<'_>]| -> Result<()> {
                if flags.iter().any(|f| matches!(f, Flag::Deleted)) {
                    // Flagged for expunge: gone, as in the window.
                    if gone.insert(mail.uid) {
                        store.delete_message(mail.id)?;
                        updated += 1;
                    }
                    return Ok(());
                }
                let (unread, flagged) = parse_imap_flags(flags);
                if unread != mail.unread || flagged != mail.flagged {
                    store.update_flags(mail.id, unread, flagged)?;
                    updated += 1;
                }
                Ok(())
            };
            match plan {
                FlagPlan::Nothing => {}
                FlagPlan::ChangedSince(seen) => {
                    let fetched = session
                        .uid_fetch(
                            format!("{}:{}", first.uid, last.uid),
                            format!("(FLAGS) (CHANGEDSINCE {seen})"),
                        )
                        .map_err(|e| {
                            CoreError::Backend(format!("IMAP FETCH CHANGEDSINCE failed: {e}"))
                        })?;
                    for item in fetched.iter() {
                        let cached = item.uid.and_then(|uid| {
                            older
                                .binary_search_by_key(&uid, |m| m.uid)
                                .ok()
                                .map(|i| &older[i])
                        });
                        if let Some(mail) = cached {
                            apply(mail, item.flags())?;
                        }
                    }
                }
                FlagPlan::All => {
                    // Collect every batch first: a failure halfway must not look like
                    // "the rest was deleted".
                    let mut listed: HashSet<u32> = HashSet::new();
                    let uids: Vec<u32> = older.iter().map(|m| m.uid).collect();
                    let mut batches = Vec::new();
                    for set in uid_sets(&uids) {
                        batches.push(session.uid_fetch(&set, "(FLAGS)").map_err(|e| {
                            CoreError::Backend(format!("IMAP UID FETCH flags failed: {e}"))
                        })?);
                    }
                    for batch in &batches {
                        for item in batch.iter() {
                            let Some(uid) = item.uid else { continue };
                            if let Ok(i) = older.binary_search_by_key(&uid, |m| m.uid) {
                                listed.insert(uid);
                                apply(&older[i], item.flags())?;
                            }
                        }
                    }
                    for mail in older.iter().filter(|m| !listed.contains(&m.uid)) {
                        // The server no longer has it: expunged or moved away.
                        store.delete_message(mail.id)?;
                        updated += 1;
                    }
                    listed_all = true;
                }
            }

            if !listed_all && mails_were_removed(&prev, mailbox, window) {
                let uids: Vec<u32> = older
                    .iter()
                    .map(|m| m.uid)
                    .filter(|uid| !gone.contains(uid))
                    .collect();
                let mut present: HashSet<u32> = HashSet::new();
                for set in uid_sets(&uids) {
                    present.extend(
                        session
                            .uid_search(format!("UID {set} NOT DELETED"))
                            .map_err(|e| {
                                CoreError::Backend(format!("IMAP UID SEARCH failed: {e}"))
                            })?,
                    );
                }
                for mail in older
                    .iter()
                    .filter(|m| !gone.contains(&m.uid) && !present.contains(&m.uid))
                {
                    store.delete_message(mail.id)?;
                    updated += 1;
                }
            }
        }

        let state = FolderFlagSync {
            // As of SELECT: what changes while we work has a higher mod-sequence and
            // comes with the next round.
            highest_modseq: mailbox.highest_modseq,
            exists: Some(mailbox.exists),
            uid_next: mailbox.uid_next,
            flags_synced_at: if listed_all {
                Some(now)
            } else {
                prev.flags_synced_at
            },
        };
        Ok((updated, state))
    }

    /// Downloads the full mails `uids` of the selected `folder` (BODY.PEEK, \\Seen untouched)
    /// and stores them with their attachments. Returns the UIDs of those stored and whether
    /// they are unread.
    fn fetch_and_store<T: Read + Write>(
        &self,
        session: &mut imap::Session<T>,
        store: &MailStore,
        attachments_dir: &Path,
        folder: &Folder,
        existing: &HashMap<String, (String, bool, bool, bool)>,
        uids: &[u32],
    ) -> Result<Vec<(u32, bool)>> {
        let mut stored = Vec::new();
        if uids.is_empty() {
            return Ok(stored);
        }
        let validity = store.folder_uid_validity(&folder.id)?;
        for chunk in uids.chunks(12) {
            let uid_set = chunk
                .iter()
                .map(u32::to_string)
                .collect::<Vec<_>>()
                .join(",");
            let fetches = session
                .uid_fetch(&uid_set, "(UID FLAGS BODY.PEEK[])")
                .map_err(|e| CoreError::Backend(format!("IMAP UID FETCH failed: {e}")))?;

            let mut pending: HashSet<_> = chunk.iter().copied().collect();
            for fetch in fetches.iter() {
                let Some(uid) = fetch.uid else {
                    continue;
                };
                let Some(raw_body) = fetch.body() else {
                    continue;
                };
                if !pending.remove(&uid) {
                    // Neither a repeated nor an unsolicited body fills another UID's gap.
                    continue;
                }
                // BODY.PEEK[] leaves \Seen untouched, so these flags reflect the server state.
                let (unread, flagged) = parse_imap_flags(fetch.flags());
                let parsed = parse_rfc822(raw_body);
                // Signatures are checked once, here (no secret key needed); encrypted mails
                // are only marked and opened on request.
                let crypto = crate::crypto::analyze_incoming(raw_body);
                // Undo, open drafts and queued replies keep local ids beyond a
                // sync. A reused UID in a recreated mailbox must get a new id.
                // Preserve older ids when backfilling HTML in an existing row.
                let remote_uid = uid.to_string();
                let msg_id = match existing.get(&remote_uid) {
                    Some((id, ..)) => id.clone(),
                    None => match validity {
                        Some(v) => format!("{}:{}:{v}:{uid}", self.cfg.id, folder.id),
                        None => format!("{}:{}:{uid}", self.cfg.id, folder.id),
                    },
                };

                let mut saved_attachments = Vec::new();
                if !parsed.attachments.is_empty() {
                    let msg_att_dir = attachments_dir.join(attachment_dir_name(&msg_id));
                    for (idx, att) in parsed.attachments.into_iter().enumerate() {
                        let local_path =
                            save_attachment(&msg_att_dir, idx, &att.filename, &att.data);
                        saved_attachments.push(Attachment {
                            id: format!("{msg_id}:att:{idx}"),
                            filename: att.filename,
                            mime_type: att.mime_type,
                            size_bytes: att.data.len() as u64,
                            local_path,
                        });
                    }
                }

                // Even without a Message-ID the references say which conversation it is.
                let links =
                    (parsed.message_id.is_some() || !parsed.references.is_empty()).then(|| {
                        ThreadLinks {
                            message_id: parsed.message_id.clone().unwrap_or_default(),
                            references: parsed.references.join(" "),
                            conversation: None,
                        }
                    });
                let msg = Message {
                    id: msg_id,
                    account_id: self.cfg.id.clone(),
                    account_protocol: ProtocolKind::Imap,
                    folder_id: folder.id.clone(),
                    folder_role: folder.role,
                    remote_uid,
                    sender_name: parsed.sender_name,
                    sender_email: parsed.sender_email,
                    // A draft without recipients must reopen with an empty "An" field.
                    recipients: if parsed.recipients.is_empty() && folder.role != FolderRole::Drafts
                    {
                        vec![self.cfg.email.clone()]
                    } else {
                        parsed.recipients
                    },
                    subject: parsed.subject,
                    snippet: parsed.snippet,
                    body_text: parsed.body_text,
                    body_html: parsed.body_html,
                    received_at: parsed.received_at,
                    unread,
                    flagged,
                    attachments: saved_attachments,
                    invite: parsed.invite,
                    reply_to: parsed.reply_to,
                    crypto,
                    list_unsubscribe: parsed.list_unsubscribe,
                    raw_headers: parsed.raw_headers,
                };
                store.upsert_message_linked(&msg, links.as_ref())?;
                stored.push((uid, unread));
            }
        }

        Ok(stored)
    }

    /// Loads up to `count` more mails of `folder`: the newest ones that are not cached yet.
    /// Not simply those older than the oldest cached mail: a server search caches single old
    /// mails, and everything between them and the rest would be skipped.
    pub fn load_older(
        &self,
        store: &MailStore,
        attachments_dir: &Path,
        folder: &Folder,
        count: usize,
    ) -> Result<SyncSummary> {
        let mut session = self.connect()?;
        let res = self.load_older_with_session(&mut session, store, attachments_dir, folder, count);
        let _ = session.logout();
        res
    }

    fn load_older_with_session<T: Read + Write>(
        &self,
        session: &mut imap::Session<T>,
        store: &MailStore,
        attachments_dir: &Path,
        folder: &Folder,
        count: usize,
    ) -> Result<SyncSummary> {
        let mailbox = session
            .select(&folder.remote_name)
            .map_err(|e| CoreError::Backend(format!("IMAP SELECT {}: {e}", folder.remote_name)))?;
        check_cache_validity(store, folder, mailbox.uid_validity)?;
        let existing = store.existing_remote_uids(&self.cfg.id, &folder.id)?;
        let mut uids: Vec<u32> = session
            .uid_search("NOT DELETED")
            .map_err(|e| CoreError::Backend(format!("IMAP UID SEARCH failed: {e}")))?
            .into_iter()
            .filter(|u| !existing.contains_key(&u.to_string()))
            .collect();
        uids.sort_unstable_by(|a, b| b.cmp(a));
        uids.truncate(count);
        let stored =
            self.fetch_and_store(session, store, attachments_dir, folder, &existing, &uids)?;
        Ok(SyncSummary {
            fetched: stored.len(),
            ..Default::default()
        })
    }

    /// Searches `query` on the server (subject, sender, body) in every folder except trash and
    /// spam and caches up to `per_folder` of the newest hits per folder, so the local full-text
    /// search finds mails that were never synced.
    pub fn search_server(
        &self,
        store: &MailStore,
        attachments_dir: &Path,
        query: &str,
        per_folder: usize,
    ) -> Result<SyncSummary> {
        // Operators become IMAP criteria (ANDed); is:/before:/in: only narrow the local list.
        let terms = crate::store::ServerSearchTerms::parse(query);
        if terms.is_empty() {
            return Ok(SyncSummary::default());
        }
        let mut parts = Vec::new();
        if terms.text.trim().chars().count() >= 2 {
            let needle = imap_quote(terms.text.trim());
            parts.push(format!(
                "OR OR SUBJECT {needle} FROM {needle} BODY {needle}"
            ));
        }
        for (key, values) in [
            ("FROM", &terms.from),
            ("TO", &terms.to),
            ("SUBJECT", &terms.subject),
        ] {
            for v in values {
                parts.push(format!("{key} {}", imap_quote(v)));
            }
        }
        let criteria = parts.join(" ");
        let folders: Vec<Folder> = store
            .list_folders()?
            .into_iter()
            .filter(|f| f.account_id == self.cfg.id)
            .filter(|f| !matches!(f.role, FolderRole::Trash | FolderRole::Spam))
            .collect();
        let mut session = self.connect()?;
        let mut total = SyncSummary::default();
        for folder in &folders {
            let res = (|| -> Result<Vec<(u32, bool)>> {
                let mailbox = session.examine(&folder.remote_name).map_err(|e| {
                    CoreError::Backend(format!("IMAP EXAMINE {}: {e}", folder.remote_name))
                })?;
                check_cache_validity(store, folder, mailbox.uid_validity)?;
                // Servers that reject 8-bit search strings without CHARSET get a second try.
                let hits = session
                    .uid_search(format!("CHARSET UTF-8 {criteria}"))
                    .or_else(|_| session.uid_search(&criteria))
                    .map_err(|e| CoreError::Backend(format!("IMAP UID SEARCH failed: {e}")))?;
                let existing = store.existing_remote_uids(&self.cfg.id, &folder.id)?;
                let mut uids: Vec<u32> = hits
                    .into_iter()
                    .filter(|u| !existing.contains_key(&u.to_string()))
                    .collect();
                uids.sort_unstable_by(|a, b| b.cmp(a));
                uids.truncate(per_folder);
                if uids.is_empty() {
                    return Ok(Vec::new());
                }
                // fetch_and_store needs a read-write SELECT only for flags; EXAMINE suffices
                // because BODY.PEEK never sets \\Seen.
                self.fetch_and_store(
                    &mut session,
                    store,
                    attachments_dir,
                    folder,
                    &existing,
                    &uids,
                )
            })();
            match res {
                Ok(stored) => total.fetched += stored.len(),
                Err(err) => {
                    warn!(folder = %folder.remote_name, error = %err, "IMAP server search failed")
                }
            }
        }
        let _ = session.logout();
        Ok(total)
    }

    /// Sends read and flagged states set here to the server and notes in `store` which of them
    /// it has taken. One it refuses stays for the next time.
    pub fn send_flags(&self, store: &MailStore, changes: &[FlagChange]) -> Result<()> {
        self.with_session(|session| send_flags_with_session(session, store, changes))
    }

    /// Fetches Message-ID/References of one mail (header block only, without setting \\Seen).
    pub fn fetch_thread_headers(
        &self,
        folder_remote: &str,
        uid_validity: Option<u32>,
        remote_uid: &str,
    ) -> Result<Option<(String, String)>> {
        self.with_session(|session| {
            let mailbox = session
                .examine(folder_remote)
                .map_err(|e| CoreError::Backend(format!("IMAP EXAMINE {folder_remote}: {e}")))?;
            check_uid_validity(folder_remote, uid_validity, mailbox.uid_validity)?;
            let fetches = session
                .uid_fetch(remote_uid, "(UID BODY.PEEK[HEADER])")
                .map_err(|e| CoreError::Backend(format!("IMAP UID FETCH failed: {e}")))?;
            let ids = fetches
                .iter()
                .find_map(|f| f.header().and_then(crate::mime::parse_thread_headers));
            Ok(ids)
        })
    }

    pub fn move_remote(
        &self,
        from_folder: &str,
        uid_validity: Option<u32>,
        to_folder: &str,
        remote_uid: &str,
    ) -> Result<()> {
        self.with_session(|session| {
            select_for_uid(session, from_folder, uid_validity)?;
            move_selected_uid(session, to_folder, remote_uid)
        })
    }

    /// Hierarchy delimiter and the prefix new top-level folders need (`INBOX.` on servers
    /// that keep every folder below the inbox, e.g. Courier or some Dovecot setups).
    fn folder_layout(session: &mut ImapSession) -> Result<(String, String)> {
        let names = session
            .list(None, Some("*"))
            .map_err(|e| CoreError::Backend(format!("IMAP LIST failed: {e}")))?;
        let delim = names
            .iter()
            .find_map(|n| n.delimiter().map(str::to_string))
            .unwrap_or_else(|| "/".into());
        let inbox_prefix = format!("INBOX{delim}");
        let others: Vec<&str> = names
            .iter()
            .map(|n| n.name())
            .filter(|n| !n.eq_ignore_ascii_case("INBOX"))
            .collect();
        let under_inbox =
            !others.is_empty() && others.iter().all(|n| is_below_prefix(n, &inbox_prefix));
        Ok((
            delim,
            if under_inbox {
                inbox_prefix
            } else {
                String::new()
            },
        ))
    }

    fn folder_for(&self, id: String, remote_name: String, delim: &str) -> Folder {
        let decoded = decode_modified_utf7(&remote_name);
        Folder {
            id,
            account_id: self.cfg.id.clone(),
            name: display_name_for_folder(&decoded, Some(delim)),
            remote_name,
            role: FolderRole::Custom,
            unread_count: 0,
        }
    }

    /// Creates (and subscribes) a top-level folder; returns it for the local cache.
    pub fn create_folder(&self, store: &MailStore, name: &str) -> Result<Folder> {
        let mut session = self.connect()?;
        let res = (|| {
            let (delim, prefix) = Self::folder_layout(&mut session)?;
            let name = validate_folder_name(name, &delim)?;
            let remote = format!("{prefix}{}", encode_modified_utf7(&name));
            session
                .create(&remote)
                .map_err(|e| CoreError::Backend(format!("IMAP CREATE {name}: {e}")))?;
            let _ = session.subscribe(&remote);
            let cached = server_folders(store, &self.cfg.id)?;
            let mut names: Vec<&str> = cached.iter().map(|f| f.remote_name.as_str()).collect();
            names.push(&remote);
            let id = folder_ids(&self.cfg.id, &cached, &names)
                .pop()
                .unwrap_or_else(|| folder_id_for(&self.cfg.id, &remote));
            Ok(self.folder_for(id, remote, &delim))
        })();
        let _ = session.logout();
        res
    }

    /// Renames a folder in place (same parent); returns the folder under its new name. It
    /// keeps its id: that only has to be unique, not to match the name.
    pub fn rename_folder(&self, folder: &Folder, new_name: &str) -> Result<Folder> {
        let old_remote = folder.remote_name.as_str();
        let mut session = self.connect()?;
        let res = (|| {
            let (delim, _) = Self::folder_layout(&mut session)?;
            let new_name = validate_folder_name(new_name, &delim)?;
            let parent = old_remote
                .rfind(delim.as_str())
                .map(|i| &old_remote[..i + delim.len()])
                .unwrap_or("");
            let remote = format!("{parent}{}", encode_modified_utf7(&new_name));
            session
                .rename(old_remote, &remote)
                .map_err(|e| CoreError::Backend(format!("IMAP RENAME: {e}")))?;
            let _ = session.unsubscribe(old_remote);
            let _ = session.subscribe(&remote);
            Ok(self.folder_for(folder.id.clone(), remote, &delim))
        })();
        let _ = session.logout();
        res
    }

    /// Deletes a folder on the server, including the mails in it.
    pub fn delete_folder(&self, remote: &str) -> Result<()> {
        let mut session = self.connect()?;
        let _ = session.unsubscribe(remote);
        let res = session
            .delete(remote)
            .map_err(|e| CoreError::Backend(format!("IMAP DELETE: {e}")));
        let _ = session.logout();
        res
    }

    /// Stores `draft` in the server's Drafts folder (`IMAP APPEND` with `\\Draft`), so it can
    /// be continued here or in any other client. `thread` as in [`Self::send_smtp`]. Returns
    /// the draft's Message-ID, for [`MailStore::note_server_draft`].
    pub fn save_draft(
        &self,
        draft: &OutgoingDraft,
        drafts_remote: &str,
        thread: Option<(&str, &str)>,
    ) -> Result<String> {
        let email = build_mime_message(&self.cfg, draft, thread, MimePurpose::Draft)?;
        let raw = email.formatted();
        let mut sess = self.connect()?;
        let res = sess
            .append_with_flags(drafts_remote, &raw, &[Flag::Seen, Flag::Draft])
            .map_err(|e| CoreError::Backend(format!("IMAP APPEND {drafts_remote}: {e}")));
        let _ = sess.logout();
        res?;
        Ok(crate::mime::parse_thread_headers(&raw)
            .map(|(message_id, _)| message_id)
            .unwrap_or_default())
    }

    /// Permanently removes one mail (`\\Deleted` + `UID EXPUNGE` where supported).
    pub fn delete_remote(
        &self,
        folder_remote: &str,
        uid_validity: Option<u32>,
        remote_uid: &str,
    ) -> Result<()> {
        let mut session = self.connect()?;
        let res = (|| {
            select_for_uid(&mut session, folder_remote, uid_validity)?;
            let has_uidplus = session
                .capabilities()
                .map(|c| c.has_str("UIDPLUS"))
                .unwrap_or(false);
            session
                .uid_store(remote_uid, "+FLAGS.SILENT (\\Deleted)")
                .map_err(|e| CoreError::Backend(format!("IMAP UID STORE Deleted failed: {e}")))?;
            if has_uidplus {
                session
                    .uid_expunge(remote_uid)
                    .map_err(|e| CoreError::Backend(format!("IMAP UID EXPUNGE failed: {e}")))?;
            }
            Ok(())
        })();
        let _ = session.logout();
        res
    }

    /// Sends an outgoing draft via SMTP (TLS on 465 or STARTTLS on 587) and optionally
    /// appends a copy to the IMAP `Sent` folder (`sent_remote_name`). Returns whether the
    /// server now holds a copy in its Sent folder (APPEND succeeded or Gmail saves it itself),
    /// so the caller knows whether a local copy is needed.
    /// `thread`: `(Message-ID, References)` of the mail being replied to (ids without brackets),
    /// so the reply lands in the same thread in the recipient's client.
    /// `accepted` is called as soon as the mail is on its way: from then on it must not be
    /// sent again, whatever becomes of the copy.
    pub fn send_smtp(
        &self,
        draft: &OutgoingDraft,
        sent_remote_name: Option<&str>,
        thread: Option<(&str, &str)>,
        accepted: impl FnOnce(),
    ) -> Result<bool> {
        let smtp_host = self.smtp_host()?;
        let smtp_port = self.cfg.effective_smtp_port();
        let email = build_mime_message(&self.cfg, draft, thread, MimePurpose::Smtp)?;
        let raw_rfc822 = email.formatted();

        let creds = Credentials::new(
            self.cfg.effective_username().to_string(),
            self.password.clone(),
        );

        let mut builder = match self.cfg.effective_smtp_tls() {
            TlsMode::ImplicitTls => SmtpTransport::relay(smtp_host)
                .map_err(|e| CoreError::Backend(format!("SMTP relay init failed: {e}")))?
                .port(smtp_port)
                .credentials(creds),
            TlsMode::StartTls => SmtpTransport::starttls_relay(smtp_host)
                .map_err(|e| CoreError::Backend(format!("SMTP STARTTLS init failed: {e}")))?
                .port(smtp_port)
                .credentials(creds),
        };
        if self.cfg.effective_imap_auth() == ImapAuthMode::Xoauth2 {
            builder = builder.authentication(vec![Mechanism::Xoauth2]);
        }
        let transport = builder.build();

        let resp = transport.send(&email).map_err(|e| {
            CoreError::Backend(tf("mail.core.imap.smtp_failed", &[("err", &e.to_string())]))
        })?;
        accepted();
        let smtp_reply: String = resp.message().collect::<Vec<_>>().join(" ");
        info!(
            account = %self.cfg.id,
            to = ?draft.to,
            code = %resp.code(),
            reply = %smtp_reply,
            "SMTP mail sent"
        );

        // Append sent copy to IMAP Sent folder (skip Gmail since Gmail auto-saves via SMTP)
        let is_gmail = self
            .cfg
            .imap_host
            .as_deref()
            .is_some_and(|h| h.to_ascii_lowercase().contains("gmail.com"));
        if is_gmail {
            return Ok(true);
        }
        let mut stored = false;
        {
            if let Some(sent_box) = sent_remote_name.filter(|s| !s.trim().is_empty()) {
                match self.connect().and_then(|mut sess| {
                    let res = sess
                        .append_with_flags(sent_box, &raw_rfc822, &[Flag::Seen])
                        .map_err(|e| CoreError::Backend(format!("IMAP APPEND {sent_box}: {e}")));
                    let _ = sess.logout();
                    res
                }) {
                    Ok(()) => {
                        stored = true;
                        debug!(account = %self.cfg.id, folder = sent_box, "appended sent copy to IMAP")
                    }
                    Err(err) => {
                        warn!(account = %self.cfg.id, folder = sent_box, error = %err, "failed to append sent copy")
                    }
                }
            }
        }

        Ok(stored)
    }

    /// Blocking IMAP IDLE loop on `INBOX` with reconnect backoff. Intended to run on a dedicated thread.
    pub fn run_idle_loop<F>(
        cfg: AccountConfig,
        secrets: CredentialStore,
        stop: Arc<AtomicBool>,
        on_mailbox_event: F,
    ) where
        F: Fn(&str) + Send + 'static,
    {
        let mut backoff_secs = 5u64;
        // The first connect needs no catch-up sync: the app syncs on start/account add.
        let mut reconnecting = false;
        while !stop.load(Ordering::Relaxed) {
            let backend = match Self::from_config(&cfg, &secrets) {
                Ok(b) => b,
                Err(err) => {
                    warn!(account = %cfg.id, error = %err, "IDLE paused: missing credentials");
                    sleep_interruptible(&stop, Duration::from_secs(30));
                    continue;
                }
            };

            match backend.connect() {
                Ok(mut session) => {
                    if let Err(err) = session.select("INBOX") {
                        warn!(account = %cfg.id, error = %err, "IDLE SELECT INBOX failed");
                        sleep_interruptible(&stop, Duration::from_secs(15));
                        continue;
                    }
                    let idle_supported = session
                        .capabilities()
                        .map(|c| c.has_str("IDLE"))
                        .unwrap_or(true);
                    if !idle_supported {
                        // No push: fall back to a periodic poll instead of never syncing.
                        let _ = session.logout();
                        info!(account = %cfg.id, "IMAP server lacks IDLE, polling every 5 min");
                        sleep_interruptible(&stop, Duration::from_secs(300));
                        if !stop.load(Ordering::Relaxed) {
                            on_mailbox_event(&cfg.id);
                        }
                        continue;
                    }
                    if reconnecting {
                        // Mail may have arrived while the connection was down.
                        on_mailbox_event(&cfg.id);
                    }
                    reconnecting = true;
                    info!(account = %cfg.id, "IMAP IDLE active on INBOX");
                    let connected_at = std::time::Instant::now();

                    while !stop.load(Ordering::Relaxed) {
                        match session.idle() {
                            Ok(handle) => {
                                match handle.wait_with_timeout(Duration::from_secs(45)) {
                                    Ok(WaitOutcome::MailboxChanged) => {
                                        debug!(account = %cfg.id, "IMAP IDLE received server update");
                                        on_mailbox_event(&cfg.id);
                                    }
                                    Ok(WaitOutcome::TimedOut) => {
                                        // Timeout tick so we can re-check stop flag & refresh IDLE cleanly
                                    }
                                    Err(err) => {
                                        warn!(account = %cfg.id, error = %err, "IMAP IDLE interrupted");
                                        break;
                                    }
                                }
                            }
                            Err(err) => {
                                warn!(account = %cfg.id, error = %err, "IMAP IDLE unsupported or failed");
                                sleep_interruptible(&stop, Duration::from_secs(60));
                                break;
                            }
                        }
                    }
                    let _ = session.logout();
                    // A server that accepts and then drops connections must not cause a
                    // login storm: back off unless the session lived for a while.
                    if connected_at.elapsed() > Duration::from_secs(300) {
                        backoff_secs = 5;
                    } else {
                        sleep_interruptible(&stop, Duration::from_secs(backoff_secs));
                        backoff_secs = (backoff_secs * 2).min(120);
                    }
                }
                Err(err) => {
                    warn!(account = %cfg.id, error = %err, backoff_secs, "IMAP IDLE connect failed");
                    sleep_interruptible(&stop, Duration::from_secs(backoff_secs));
                    backoff_secs = (backoff_secs * 2).min(120);
                }
            }
        }
    }
}

/// Whether the mailbox `name` lies below `prefix` (`INBOX.`), ASCII case ignored. Names are
/// modified UTF-7 by the book, but servers do send raw UTF-8: no slicing at a byte offset.
fn is_below_prefix(name: &str, prefix: &str) -> bool {
    name.len() > prefix.len()
        && name
            .get(..prefix.len())
            .is_some_and(|head| head.eq_ignore_ascii_case(prefix))
}

/// A UID from an earlier sync can name an unrelated mail after a mailbox
/// reset. Check it on the very connection that will move or delete the mail.
fn select_for_uid<T: Read + Write>(
    session: &mut imap::Session<T>,
    remote_name: &str,
    known: Option<u32>,
) -> Result<()> {
    let mailbox = session
        .select(remote_name)
        .map_err(|e| CoreError::Backend(format!("IMAP SELECT {remote_name}: {e}")))?;
    check_uid_validity(remote_name, known, mailbox.uid_validity)
}

fn check_uid_validity(remote_name: &str, known: Option<u32>, actual: Option<u32>) -> Result<()> {
    if known.is_some() && known != actual {
        return Err(CoreError::Backend(tf(
            "mail.core.imap.folder_changed",
            &[("folder", remote_name)],
        )));
    }
    Ok(())
}

/// Search and older-mail downloads can precede the first sync. Remember
/// which mailbox their UIDs belong to. A full sync handles any later reset.
fn check_cache_validity(store: &MailStore, folder: &Folder, actual: Option<u32>) -> Result<()> {
    let known = store.folder_uid_validity(&folder.id)?;
    check_uid_validity(&folder.remote_name, known, actual)?;
    if let (None, Some(validity)) = (known, actual) {
        store.set_folder_uid_validity(&folder.id, validity)?;
    }
    Ok(())
}

/// See [`ImapBackend::send_flags`]. Mails that are to get the same flag go in one command.
fn send_flags_with_session<T: Read + Write>(
    session: &mut imap::Session<T>,
    store: &MailStore,
    changes: &[FlagChange],
) -> Result<()> {
    let refused = |e: &imap::Error| matches!(e, imap::Error::No(_) | imap::Error::Bad(_));
    let mut folders: Vec<(&str, &str)> = Vec::new();
    for c in changes {
        let folder = (c.folder_id.as_str(), c.folder_remote.as_str());
        if !folders.contains(&folder) {
            folders.push(folder);
        }
    }
    for (folder_id, remote_name) in folders {
        let mailbox = match session.select(remote_name) {
            Ok(mailbox) => mailbox,
            Err(e) if refused(&e) => {
                warn!(folder = %remote_name, error = %e, "flags not sent, folder not selectable");
                continue;
            }
            Err(e) => {
                return Err(CoreError::Backend(format!(
                    "IMAP SELECT {remote_name}: {e}"
                )))
            }
        };
        // The UIDs may name other mails now; the next sync of the folder drops the old ones.
        let known = store.folder_uid_validity(folder_id)?;
        if check_uid_validity(remote_name, known, mailbox.uid_validity).is_err() {
            continue;
        }
        for (op, unread, flagged) in [
            ("+FLAGS.SILENT (\\Seen)", Some(false), None),
            ("-FLAGS.SILENT (\\Seen)", Some(true), None),
            ("+FLAGS.SILENT (\\Flagged)", None, Some(true)),
            ("-FLAGS.SILENT (\\Flagged)", None, Some(false)),
        ] {
            let mut mails: Vec<(u32, &str)> = changes
                .iter()
                .filter(|c| c.folder_id == folder_id)
                .filter(|c| {
                    (unread.is_some() && c.unread == unread)
                        || (flagged.is_some() && c.flagged == flagged)
                })
                .filter_map(|c| Some((c.remote_uid.parse().ok()?, c.message_id.as_str())))
                .collect();
            mails.sort_unstable();
            let uids: Vec<u32> = mails.iter().map(|(uid, _)| *uid).collect();
            let mut taken = !uids.is_empty();
            for set in uid_sets(&uids) {
                match session.uid_store(&set, op) {
                    Ok(_) => {}
                    Err(e) if refused(&e) => {
                        warn!(folder = %remote_name, error = %e, "the server refused flags");
                        taken = false;
                    }
                    Err(e) => {
                        return Err(CoreError::Backend(format!("IMAP UID STORE failed: {e}")))
                    }
                }
            }
            for (_, id) in mails.iter().filter(|_| taken) {
                store.flags_sent(id, unread, flagged)?;
            }
        }
    }
    Ok(())
}

/// Moves one mail of the selected folder to `to_folder`: `UID MOVE`, or without that
/// extension COPY + `\\Deleted`.
fn move_selected_uid<T: Read + Write>(
    session: &mut imap::Session<T>,
    to_folder: &str,
    remote_uid: &str,
) -> Result<()> {
    let (has_move, has_uidplus) = session
        .capabilities()
        .map(|c| (c.has_str("MOVE"), c.has_str("UIDPLUS")))
        .unwrap_or((false, false));

    if has_move {
        return session
            .uid_mv(remote_uid, to_folder)
            .map_err(|e| CoreError::Backend(format!("IMAP UID MOVE failed: {e}")));
    }
    // Only expunge this one UID (UIDPLUS): a plain EXPUNGE would also purge mails other
    // clients flagged \Deleted on purpose. Without UIDPLUS the original stays flagged and is
    // hidden by our sync.
    // The crate sends the mailbox of COPY as given (unlike MOVE and SELECT), so it is quoted
    // here: "Gesendete Elemente" would otherwise be two arguments.
    session
        .uid_copy(remote_uid, imap_quote(to_folder))
        .map_err(|e| CoreError::Backend(format!("IMAP UID COPY failed: {e}")))?;
    session
        .uid_store(remote_uid, "+FLAGS.SILENT (\\Deleted)")
        .map_err(|e| CoreError::Backend(format!("IMAP UID STORE Deleted failed: {e}")))?;
    if has_uidplus {
        session
            .uid_expunge(remote_uid)
            .map_err(|e| CoreError::Backend(format!("IMAP UID EXPUNGE failed: {e}")))?;
    }
    Ok(())
}

/// How many new mails of a folder one sync downloads at most, so a mailbox someone moved
/// thousands of mails into does not keep everything else waiting. The rest follows with the
/// next syncs.
const MAX_NEW_PER_SYNC: usize = 500;
/// Without CONDSTORE: how long the flags of a folder's older cached mails may be stale before
/// they are listed again in full.
const FULL_FLAG_SYNC_SECS: i64 = 10 * 60;
/// Without CONDSTORE: how often a custom or junk folder whose `STATUS` did not change is
/// looked at anyway, for flags `STATUS` does not count.
const SECONDARY_FLAG_SYNC_SECS: i64 = 60 * 60;
/// UIDs per `UID FETCH`/`UID SEARCH` when cached mails are listed, and the length of the
/// set in the command line.
const MAX_SET_UIDS: usize = 500;
const MAX_SET_LEN: usize = 2000;

/// How the flags of a folder's older mails are synced in this session.
#[derive(Debug, Clone, Copy, Default)]
struct FlagSyncMode {
    /// The server keeps mod-sequences (CONDSTORE, RFC 7162).
    condstore: bool,
    /// List the flags now even if the last listing is recent (the folder is known to have
    /// changed). Only matters without CONDSTORE.
    flags_due: bool,
}

/// What `SELECT` told about a mailbox.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct Selected {
    exists: u32,
    uid_validity: Option<u32>,
    uid_next: Option<u32>,
    /// `HIGHESTMODSEQ`, if the server keeps mod-sequences for this mailbox.
    highest_modseq: Option<u64>,
}

/// The newest mails of a folder, as the regular sync lists them.
struct Window<'a> {
    /// Its smallest UID: everything from here up was just compared.
    min_uid: u32,
    uids: &'a [u32],
}

/// A cached mail below the window.
struct OlderMail<'a> {
    uid: u32,
    id: &'a str,
    unread: bool,
    flagged: bool,
}

enum FlagPlan {
    Nothing,
    ChangedSince(u64),
    All,
}

/// Whether the server advertises CONDSTORE (QRESYNC includes it).
fn supports_condstore<T: Read + Write>(session: &mut imap::Session<T>) -> bool {
    session
        .capabilities()
        .map(|c| c.has_str("CONDSTORE") || c.has_str("QRESYNC"))
        .unwrap_or(false)
}

/// `SELECT`s a mailbox. With `condstore` the command is sent as `SELECT … (CONDSTORE)` and
/// its answer read here: the `imap` crate's own `select` drops `HIGHESTMODSEQ`.
fn select_folder<T: Read + Write>(
    session: &mut imap::Session<T>,
    remote_name: &str,
    condstore: bool,
) -> Result<Selected> {
    let failed = |e: imap::Error| CoreError::Backend(format!("IMAP SELECT {remote_name}: {e}"));
    if condstore {
        let raw = session
            .run_command_and_read_response(format!(
                "SELECT {} (CONDSTORE)",
                imap_quote(remote_name)
            ))
            .map_err(failed)?;
        return Ok(parse_select(&raw));
    }
    let mailbox = session.select(remote_name).map_err(failed)?;
    Ok(Selected {
        exists: mailbox.exists,
        uid_validity: mailbox.uid_validity,
        uid_next: mailbox.uid_next,
        highest_modseq: None,
    })
}

/// Reads the untagged answers of a `SELECT`: `* 172 EXISTS`, `* OK [UIDVALIDITY 3857529045]`,
/// `[UIDNEXT 4392]`, `[HIGHESTMODSEQ 715194045007]` (or `[NOMODSEQ]`).
fn parse_select(raw: &[u8]) -> Selected {
    let mut out = Selected::default();
    for line in String::from_utf8_lossy(raw).lines() {
        let Some(rest) = line.trim().strip_prefix("* ") else {
            continue;
        };
        if let Some((n, word)) = rest.split_once(' ') {
            if word.trim().eq_ignore_ascii_case("EXISTS") {
                out.exists = n.parse().unwrap_or(out.exists);
                continue;
            }
        }
        let code = rest
            .split_once('[')
            .filter(|(status, _)| status.trim().eq_ignore_ascii_case("OK"))
            .and_then(|(_, after)| after.split_once(']'))
            .map(|(code, _)| code.trim());
        let Some(code) = code else { continue };
        let (name, value) = code.split_once(' ').unwrap_or((code, ""));
        let value = value.trim();
        match name.to_ascii_uppercase().as_str() {
            "UIDVALIDITY" => out.uid_validity = value.parse().ok(),
            "UIDNEXT" => out.uid_next = value.parse().ok(),
            "HIGHESTMODSEQ" => out.highest_modseq = value.parse().ok().filter(|v| *v > 0),
            "NOMODSEQ" => out.highest_modseq = None,
            _ => {}
        }
    }
    out
}

/// Whether the last full listing of a folder's flags (`at`, Unix seconds) is more than
/// `max_age_secs` ago, never happened, or lies in the future (the clock was set back).
fn flags_listed_before(at: Option<i64>, max_age_secs: i64) -> bool {
    let now = chrono::Utc::now().timestamp();
    at.is_none_or(|at| at > now || now - at >= max_age_secs)
}

/// Whether mails may have been removed from the folder since the last round: `EXISTS` then,
/// plus the mails that arrived since (those with a UID from the `UIDNEXT` of then, which the
/// window lists), should be `EXISTS` now. Says yes whenever that cannot be worked out.
fn mails_were_removed(prev: &FolderFlagSync, mailbox: &Selected, window: &Window<'_>) -> bool {
    let (Some(prev_exists), Some(prev_next), Some(next)) =
        (prev.exists, prev.uid_next, mailbox.uid_next)
    else {
        return true;
    };
    let arrived = if next == prev_next {
        0
    } else if next > prev_next && window.min_uid <= prev_next {
        window.uids.iter().filter(|uid| **uid >= prev_next).count() as u64
    } else {
        // More new mail than the window holds (or UIDNEXT went backwards).
        return true;
    };
    u64::from(prev_exists) + arrived != u64::from(mailbox.exists)
}

/// IMAP sequence sets naming exactly `uids` (ascending, no duplicates): runs become `a:b`,
/// and each set stays within [`MAX_SET_UIDS`] UIDs and about [`MAX_SET_LEN`] characters.
fn uid_sets(uids: &[u32]) -> Vec<String> {
    let mut sets = Vec::new();
    let mut current = String::new();
    let mut count = 0usize;
    let mut i = 0;
    while i < uids.len() {
        let mut j = i;
        while j + 1 < uids.len() && uids[j + 1] == uids[j] + 1 && count + (j + 1 - i) < MAX_SET_UIDS
        {
            j += 1;
        }
        let part = if j > i {
            format!("{}:{}", uids[i], uids[j])
        } else {
            uids[i].to_string()
        };
        if !current.is_empty() {
            current.push(',');
        }
        current.push_str(&part);
        count += j + 1 - i;
        i = j + 1;
        if count >= MAX_SET_UIDS || current.len() >= MAX_SET_LEN {
            sets.push(std::mem::take(&mut current));
            count = 0;
        }
    }
    if !current.is_empty() {
        sets.push(current);
    }
    sets
}

/// What `STATUS` says about a folder, as a key that changes when mail arrives, leaves or is
/// read elsewhere (with `condstore`: when anything about a mail changes); `None` if the
/// server gave no usable answer.
///
/// The `imap` crate does not return the answer of `STATUS`: it parses `* STATUS …` as an
/// unsolicited response and hands back an empty `Mailbox`, so the values are taken from the
/// session's unsolicited queue.
fn folder_status_key<T: Read + Write>(
    session: &mut imap::Session<T>,
    remote_name: &str,
    condstore: bool,
) -> Option<String> {
    // Whatever queued up before (EXISTS/RECENT of earlier commands) is not this answer.
    while session.unsolicited_responses.try_recv().is_ok() {}
    let items = if condstore {
        "(MESSAGES UIDNEXT UIDVALIDITY UNSEEN HIGHESTMODSEQ)"
    } else {
        "(MESSAGES UIDNEXT UIDVALIDITY UNSEEN)"
    };
    if let Err(err) = session.status(remote_name, items) {
        debug!(folder = %remote_name, error = %err, "IMAP STATUS failed");
        return None;
    }
    let mut key = None;
    while let Ok(resp) = session.unsolicited_responses.try_recv() {
        if let UnsolicitedResponse::Status { attributes, .. } = resp {
            key = status_key_from(&attributes).or(key);
        }
    }
    key
}

/// Include UIDVALIDITY even when counts and mod-sequences have not changed.
/// A server can recreate a folder with the same number of messages.
fn status_key_from(attributes: &[StatusAttribute]) -> Option<String> {
    let (mut messages, mut uid_next, mut unseen, mut modseq) = (None, 0, 0, None);
    let mut validity = None;
    for attr in attributes {
        match attr {
            StatusAttribute::Messages(n) => messages = Some(*n),
            StatusAttribute::UidNext(n) => uid_next = *n,
            StatusAttribute::UidValidity(n) => validity = Some(*n),
            StatusAttribute::Unseen(n) => unseen = *n,
            StatusAttribute::HighestModSeq(n) => modseq = Some(*n),
            _ => {}
        }
    }
    let mut key = format!("{}:{uid_next}:{unseen}", messages?);
    if let Some(v) = validity {
        key.push_str(&format!(":v{v}"));
    }
    Some(match modseq {
        Some(m) => format!("{key}:{m}"),
        None => key,
    })
}

/// IMAP quoted string (RFC 3501): backslash and double quote escaped, line breaks dropped.
fn imap_quote(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '"' | '\\' => {
                out.push('\\');
                out.push(c);
            }
            '\r' | '\n' => out.push(' '),
            _ => out.push(c),
        }
    }
    out.push('"');
    out
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum MimePurpose {
    Draft,
    Smtp,
    Graph,
}

/// Builds the RFC 5322 message for `draft` (From, Message-ID, threading headers, text or
/// Markdown→HTML alternative, attachments), signed/encrypted if the draft asks for it.
pub(crate) fn build_mime_message(
    cfg: &AccountConfig,
    draft: &OutgoingDraft,
    thread: Option<(&str, &str)>,
    purpose: MimePurpose,
) -> Result<LettreMessage> {
    let for_draft = purpose == MimePurpose::Draft;
    let from_addr = cfg.email.trim().parse::<lettre::Address>().map_err(|e| {
        CoreError::Backend(tf(
            "mail.core.imap.invalid_sender",
            &[("err", &e.to_string())],
        ))
    })?;
    // Mailbox::new quotes/encodes the display name, so names with `,`, `"` or umlauts work.
    let display = cfg.sender_display_name();
    let from_mb = Mailbox::new(
        (!display.is_empty()).then(|| display.to_string()),
        from_addr,
    );

    let domain = cfg
        .email
        .split('@')
        .nth(1)
        .filter(|d| d.contains('.'))
        .unwrap_or("localhost.localdomain");
    let msg_id = format!("<{}@{domain}>", Uuid::new_v4());

    let mut builder = LettreMessage::builder()
        .from(from_mb)
        .message_id(Some(msg_id))
        .user_agent("VEXEL Mail/0.1".into())
        .subject(draft.subject.trim());
    if let Some((parent_id, parent_refs)) = thread {
        let mut refs: Vec<String> = parent_refs
            .split_whitespace()
            .map(|r| format!("<{r}>"))
            .collect();
        // Keep the header bounded on very long threads (first + most recent ids).
        if refs.len() > 20 {
            refs.drain(1..refs.len() - 19);
        }
        refs.push(format!("<{parent_id}>"));
        builder = builder
            .in_reply_to(format!("<{parent_id}>"))
            .references(refs.join(" "));
    }

    if !draft.has_recipients() && !for_draft {
        return Err(CoreError::Backend(t("mail.core.no_recipient")));
    }
    for rcpt in &draft.to {
        builder = builder.to(recipient_mailbox(rcpt, "mail.core.imap.invalid_to")?);
    }
    for rcpt in &draft.cc {
        builder = builder.cc(recipient_mailbox(rcpt, "mail.core.imap.invalid_cc")?);
    }
    for rcpt in &draft.bcc {
        builder = builder.bcc(recipient_mailbox(rcpt, "mail.core.imap.invalid_bcc")?);
    }
    if let Some(rt) = draft
        .reply_to
        .as_deref()
        .map(str::trim)
        .filter(|r| !r.is_empty())
    {
        builder = builder.reply_to(recipient_mailbox(rt, "mail.core.imap.invalid_reply_to")?);
    }
    if purpose != MimePurpose::Smtp {
        // Only SMTP receives a separate envelope. Graph /sendMail takes every
        // recipient from the submitted MIME, and drafts need Bcc on reopening.
        builder = builder.keep_bcc();
    }
    if !draft.has_recipients() {
        // lettre derives the SMTP envelope from the recipients and refuses an empty one;
        // a draft without recipients gets an explicit (never used) envelope instead.
        let me: lettre::Address = cfg.email.trim().parse::<lettre::Address>().map_err(|e| {
            CoreError::Backend(tf(
                "mail.core.imap.invalid_sender",
                &[("err", &e.to_string())],
            ))
        })?;
        let env = lettre::address::Envelope::new(Some(me.clone()), vec![me])
            .map_err(|e| CoreError::Backend(format!("Envelope: {e}")))?;
        builder = builder.envelope(env);
    }

    let body = build_outgoing_body(draft, for_draft)?;
    let alternative = body_alternative(&body);
    let content = if draft.attachments.is_empty() {
        match alternative {
            Some(alt) => Content::Multi(alt),
            None => Content::Single(SinglePart::plain(body.plain.clone())),
        }
    } else {
        let mut mixed = match alternative {
            Some(alt) => MultiPart::mixed().multipart(alt),
            None => MultiPart::mixed().singlepart(SinglePart::plain(body.plain.clone())),
        };
        for path_str in &draft.attachments {
            let p = Path::new(path_str);
            let data = crate::files::read_file(p, u64::MAX).map_err(|e| {
                CoreError::Backend(tf(
                    "mail.core.attachment_unreadable",
                    &[("path", path_str), ("err", &e.to_string())],
                ))
            })?;
            let fname = p
                .file_name()
                .and_then(|n| n.to_str())
                .map(sanitize_filename)
                .unwrap_or_else(|| t("mail.core.attachment_fallback_name"));
            let ct_str = guess_mime_from_filename(&fname);
            let ct = ContentType::parse(ct_str)
                .unwrap_or_else(|_| ContentType::parse("application/octet-stream").unwrap());
            mixed = mixed.singlepart(LettreAttachment::new(fname).body(data, ct));
        }
        Content::Multi(mixed)
    };
    // Saved drafts stay plain: they are re-opened and edited, and sent protected later.
    let content = if !for_draft && (draft.sign || draft.encrypt) {
        protect_content(cfg, draft, content)?
    } else {
        content
    };
    let email = match content {
        Content::Single(part) => builder.singlepart(part),
        Content::Multi(mp) => builder.multipart(mp),
    }
    .map_err(|e| {
        CoreError::Backend(tf(
            "mail.core.imap.build_failed",
            &[("err", &e.to_string())],
        ))
    })?;

    Ok(email)
}

/// The body of an outgoing mail: one part or a multipart tree.
enum Content {
    Single(SinglePart),
    Multi(MultiPart),
}

impl Content {
    /// Exactly the bytes lettre writes for this entity (headers + body, CRLF).
    fn formatted(&self) -> Vec<u8> {
        match self {
            Content::Single(p) => p.formatted(),
            Content::Multi(m) => m.formatted(),
        }
    }
}

/// Wraps `content` in PGP/MIME (RFC 3156) or S/MIME (RFC 8551) signing/encryption.
fn protect_content(
    cfg: &AccountConfig,
    draft: &OutgoingDraft,
    content: Content,
) -> Result<Content> {
    let Some((kind, key)) = crate::crypto::account_crypto(cfg) else {
        return Err(CoreError::Backend(t("mail.core.imap.no_crypto_setup")));
    };
    let ct = |v: &str| ContentType::parse(v).map_err(|e| CoreError::Backend(e.to_string()));
    let addr = |s: &String| -> String {
        s.parse::<Mailbox>()
            .map(|m| m.email.to_string())
            .unwrap_or_else(|_| s.trim().to_string())
    };
    let visible: Vec<String> = draft.to.iter().chain(&draft.cc).map(addr).collect();
    let hidden: Vec<String> = draft.bcc.iter().map(addr).collect();
    let signed = |content: Content| -> Result<MultiPart> {
        // lettre writes the part, then the boundary line: the CRLF the part ends with belongs
        // to the delimiter (RFC 2046), so it is not part of the signed content.
        let mut entity = content.formatted();
        if entity.ends_with(b"\r\n") {
            entity.truncate(entity.len() - 2);
        }
        let sig = crate::crypto::sign_detached(kind, &key, &entity)?;
        let (protocol, micalg, sig_part) = match kind {
            CryptoKind::Pgp => (
                "application/pgp-signature",
                "pgp-sha256",
                SinglePart::builder()
                    .header(ct("application/pgp-signature; name=\"signature.asc\"")?)
                    .header(ContentDisposition::attachment("signature.asc"))
                    .header(ContentTransferEncoding::SevenBit)
                    .body(
                        String::from_utf8_lossy(&sig)
                            .replace("\r\n", "\n")
                            .replace('\n', "\r\n"),
                    ),
            ),
            CryptoKind::Smime => (
                "application/pkcs7-signature",
                "sha-256",
                SinglePart::builder()
                    .header(ct("application/pkcs7-signature; name=\"smime.p7s\"")?)
                    .header(ContentDisposition::attachment("smime.p7s"))
                    .header(ContentTransferEncoding::Base64)
                    .body(sig),
            ),
        };
        let mp = MultiPart::signed(protocol.into(), micalg.into());
        let mp = match content {
            Content::Single(p) => mp.singlepart(p),
            Content::Multi(m) => mp.multipart(m),
        };
        Ok(mp.singlepart(sig_part))
    };
    if !draft.encrypt {
        return Ok(Content::Multi(signed(content)?));
    }
    match kind {
        CryptoKind::Pgp => {
            let armored = crate::crypto::encrypt(
                kind,
                &content.formatted(),
                &visible,
                &hidden,
                &key,
                draft.sign.then_some(key.as_str()),
            )?;
            Ok(Content::Multi(
                MultiPart::encrypted("application/pgp-encrypted".into())
                    .singlepart(
                        SinglePart::builder()
                            .header(ct("application/pgp-encrypted")?)
                            .header(ContentTransferEncoding::SevenBit)
                            .body(String::from("Version: 1\r\n")),
                    )
                    .singlepart(
                        SinglePart::builder()
                            .header(ct("application/octet-stream; name=\"encrypted.asc\"")?)
                            .header(ContentDisposition::inline_with_name("encrypted.asc"))
                            .header(ContentTransferEncoding::SevenBit)
                            .body(
                                String::from_utf8_lossy(&armored)
                                    .replace("\r\n", "\n")
                                    .replace('\n', "\r\n"),
                            ),
                    ),
            ))
        }
        CryptoKind::Smime => {
            // Sign first, then encrypt the signed entity (RFC 8551 §3.7).
            let inner = if draft.sign {
                Content::Multi(signed(content)?).formatted()
            } else {
                content.formatted()
            };
            let der = crate::crypto::encrypt(kind, &inner, &visible, &hidden, &key, None)?;
            Ok(Content::Single(
                SinglePart::builder()
                    .header(ct(
                        "application/pkcs7-mime; smime-type=enveloped-data; name=\"smime.p7m\"",
                    )?)
                    .header(ContentDisposition::attachment("smime.p7m"))
                    .header(ContentTransferEncoding::Base64)
                    .body(der),
            ))
        }
    }
}

/// `multipart/alternative` (text + HTML, the HTML with its inline images as
/// `multipart/related`), or `None` for a plain-text mail.
fn body_alternative(body: &OutgoingBody) -> Option<MultiPart> {
    let html = body.html.clone()?;
    let alt = MultiPart::alternative().singlepart(SinglePart::plain(body.plain.clone()));
    if body.images.is_empty() {
        return Some(alt.singlepart(SinglePart::html(html)));
    }
    let mut related = MultiPart::related().singlepart(SinglePart::html(html));
    for img in &body.images {
        let ct = ContentType::parse(img.mime)
            .unwrap_or_else(|_| ContentType::parse("application/octet-stream").unwrap());
        related = related
            .singlepart(LettreAttachment::new_inline(img.cid.clone()).body(img.data.clone(), ct));
    }
    Some(alt.multipart(related))
}

fn guess_mime_from_filename(name: &str) -> &'static str {
    let ext = name.rsplit('.').next().unwrap_or("").to_ascii_lowercase();
    match ext.as_str() {
        "pdf" => "application/pdf",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "svg" => "image/svg+xml",
        "txt" | "log" => "text/plain",
        "md" => "text/markdown",
        "csv" => "text/csv",
        "json" => "application/json",
        "zip" => "application/zip",
        "gz" | "tgz" => "application/gzip",
        "ics" => "text/calendar",
        "docx" => "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
        "xlsx" => "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
        "pptx" => "application/vnd.openxmlformats-officedocument.presentationml.presentation",
        _ => "application/octet-stream",
    }
}

/// Reads the greeting of a plain IMAP connection and asks for `STARTTLS` (RFC 3501 §6.2.1);
/// after `Ok` the TLS handshake follows on the same socket.
fn imap_starttls(tcp: &mut (impl Read + Write)) -> std::io::Result<()> {
    read_plain_line(tcp)?;
    tcp.write_all(b"T1 STARTTLS\r\n")?;
    loop {
        let line = read_plain_line(tcp)?;
        // Untagged lines may come first.
        if let Some(status) = line.strip_prefix("T1 ") {
            return if status
                .get(..2)
                .is_some_and(|s| s.eq_ignore_ascii_case("OK"))
            {
                Ok(())
            } else {
                Err(std::io::Error::other(format!(
                    "STARTTLS: {}",
                    status.trim()
                )))
            };
        }
    }
}

/// One line, read byte by byte: nothing after it may be consumed, because the TLS handshake
/// follows, and plaintext that someone on the path appended must not count as server data.
fn read_plain_line(tcp: &mut impl Read) -> std::io::Result<String> {
    let mut line = Vec::new();
    let mut byte = [0u8; 1];
    while !line.ends_with(b"\n") {
        if tcp.read(&mut byte)? == 0 {
            return Err(std::io::ErrorKind::UnexpectedEof.into());
        }
        line.push(byte[0]);
        if line.len() > 8192 {
            return Err(std::io::ErrorKind::InvalidData.into());
        }
    }
    Ok(String::from_utf8_lossy(&line).into_owned())
}

const IMAP_CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const IMAP_IO_TIMEOUT: Duration = Duration::from_secs(90);

/// Connects with a timeout, sets read/write timeouts and enables TCP keepalive so a dead
/// connection is noticed during a long IDLE wait as well.
fn open_tcp(host: &str, port: u16) -> std::io::Result<TcpStream> {
    use std::net::ToSocketAddrs;
    let mut last_err = None;
    for addr in (host, port).to_socket_addrs()? {
        match TcpStream::connect_timeout(&addr, IMAP_CONNECT_TIMEOUT) {
            Ok(tcp) => {
                tcp.set_read_timeout(Some(IMAP_IO_TIMEOUT))?;
                tcp.set_write_timeout(Some(IMAP_IO_TIMEOUT))?;
                enable_keepalive(&tcp);
                return Ok(tcp);
            }
            Err(e) => last_err = Some(e),
        }
    }
    Err(last_err.unwrap_or_else(|| {
        std::io::Error::new(std::io::ErrorKind::NotFound, "host has no addresses")
    }))
}

fn enable_keepalive(tcp: &TcpStream) {
    use std::os::fd::AsRawFd;
    let fd = tcp.as_raw_fd();
    let set = |level: libc::c_int, name: libc::c_int, val: libc::c_int| {
        // SAFETY: `fd` is a valid socket owned by `tcp` for the duration of this call and
        // `val` outlives the call; setsockopt only reads `size_of::<c_int>()` bytes.
        unsafe {
            libc::setsockopt(
                fd,
                level,
                name,
                (&val as *const libc::c_int).cast(),
                std::mem::size_of::<libc::c_int>() as libc::socklen_t,
            );
        }
    };
    set(libc::SOL_SOCKET, libc::SO_KEEPALIVE, 1);
    set(libc::IPPROTO_TCP, libc::TCP_KEEPIDLE, 60);
    set(libc::IPPROTO_TCP, libc::TCP_KEEPINTVL, 15);
    set(libc::IPPROTO_TCP, libc::TCP_KEEPCNT, 4);
}

fn sleep_interruptible(stop: &AtomicBool, dur: Duration) {
    let steps = (dur.as_millis() / 250).max(1);
    for _ in 0..steps {
        if stop.load(Ordering::Relaxed) {
            break;
        }
        std::thread::sleep(Duration::from_millis(250));
    }
}

fn parse_imap_flags(flags: &[Flag<'_>]) -> (bool, bool) {
    let mut seen = false;
    let mut flagged = false;
    for f in flags {
        match f {
            Flag::Seen => seen = true,
            Flag::Flagged => flagged = true,
            _ => {}
        }
    }
    (!seen, flagged)
}

/// The id a server folder gets if no other folder has it. Different names can lead to the
/// same one (`Kunden/Meyer` and `Kunden-Meyer`), see [`folder_ids`].
fn folder_id_for(account_id: &str, remote_name: &str) -> String {
    let slug: String = remote_name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect();
    format!("{account_id}:{slug}")
}

/// The ids of the server's folders `names`: a folder that is cached keeps its id, a new one
/// gets [`folder_id_for`], or that with a hash of its name if another folder has it.
fn folder_ids(account_id: &str, cached: &[Folder], names: &[&str]) -> Vec<String> {
    let mut ids: Vec<Option<String>> = Vec::with_capacity(names.len());
    let mut taken: HashSet<String> = HashSet::new();
    for name in names {
        let known = cached
            .iter()
            .find(|f| f.remote_name == *name && !taken.contains(&f.id))
            .map(|f| f.id.clone());
        taken.extend(known.clone());
        ids.push(known);
    }
    names
        .iter()
        .zip(ids)
        .map(|(name, known)| {
            known.unwrap_or_else(|| {
                use sha2::{Digest, Sha256};
                let plain = folder_id_for(account_id, name);
                if taken.insert(plain.clone()) {
                    return plain;
                }
                let hash = Sha256::digest(name.as_bytes());
                let hex: String = hash[..6].iter().map(|b| format!("{b:02x}")).collect();
                let id = format!("{plain}-{hex}");
                taken.insert(id.clone());
                id
            })
        })
        .collect()
}

/// The cached folders of an account that are the server's (not the local stand-ins for Sent
/// and Drafts, see [`prune_vanished_folders`]).
fn server_folders(store: &MailStore, account_id: &str) -> Result<Vec<Folder>> {
    let prefix = format!("{account_id}:");
    Ok(store
        .list_folders()?
        .into_iter()
        .filter(|f| f.account_id == account_id && f.id.starts_with(&prefix))
        .collect())
}

/// Drops the cached server mails of a folder and what is known about its sync state, so it is
/// loaded again. Only what came from the server (numeric UIDs): a draft or sent copy that is
/// kept just locally has nothing to do with the server's UIDs.
fn forget_server_mails(store: &MailStore, account_id: &str, folder_id: &str) -> Result<()> {
    for (uid, (msg_id, ..)) in &store.existing_remote_uids(account_id, folder_id)? {
        if uid.parse::<u32>().is_ok() {
            store.delete_message(msg_id)?;
        }
    }
    store.set_folder_status_key(folder_id, "")?;
    store.set_folder_flag_sync(folder_id, &FolderFlagSync::default())
}

/// A folder as `LIST` names it.
struct ListedMailbox<'a> {
    remote_name: &'a str,
    /// The decoded name.
    name: String,
    delimiter: Option<&'a str>,
    attributes: &'a [NameAttribute<'a>],
}

/// The role of each listed folder. What the server says (special-use flags, RFC 6154) goes
/// before names: if it names a Sent folder, no other one is taken for it because of its name.
fn folder_roles(listed: &[ListedMailbox<'_>]) -> Vec<FolderRole> {
    let flagged: Vec<Option<FolderRole>> = listed
        .iter()
        .map(|mb| special_use_role(mb.attributes))
        .collect();
    let has_archive = flagged.contains(&Some(FolderRole::Archive));
    // Gmail has no archive, but "All mail" is where archived mails are.
    let is_all = |mb: &ListedMailbox<'_>| {
        mb.attributes
            .iter()
            .any(|a| matches!(a, NameAttribute::Custom(tag) if tag.eq_ignore_ascii_case("\\all")))
    };
    let flagged: Vec<Option<FolderRole>> = listed
        .iter()
        .zip(flagged)
        .map(|(mb, role)| role.or((!has_archive && is_all(mb)).then_some(FolderRole::Archive)))
        .collect();
    let prefix = common_prefix(listed);
    listed
        .iter()
        .zip(&flagged)
        .map(|(mb, role)| {
            role.unwrap_or_else(|| {
                let role = role_by_name(&mb.name, mb.delimiter, prefix.as_deref());
                if flagged.contains(&Some(role)) {
                    FolderRole::Custom
                } else {
                    role
                }
            })
        })
        .collect()
}

fn special_use_role(attrs: &[NameAttribute<'_>]) -> Option<FolderRole> {
    attrs.iter().find_map(|attr| match attr {
        NameAttribute::Custom(tag) => match tag.to_ascii_lowercase().as_str() {
            "\\sent" => Some(FolderRole::Sent),
            "\\drafts" => Some(FolderRole::Drafts),
            "\\trash" => Some(FolderRole::Trash),
            "\\junk" => Some(FolderRole::Spam),
            "\\archive" => Some(FolderRole::Archive),
            _ => None,
        },
        _ => None,
    })
}

/// The first name part that all folders but the inbox lie below without being a folder
/// itself: some servers keep every folder in `Mail/`.
fn common_prefix(listed: &[ListedMailbox<'_>]) -> Option<String> {
    let mut prefix: Option<String> = None;
    for mb in listed {
        if mb.name.eq_ignore_ascii_case("INBOX") {
            continue;
        }
        let first = mb
            .delimiter
            .filter(|d| !d.is_empty())
            .and_then(|d| mb.name.split_once(d))
            .map(|(first, _)| first)?;
        match &prefix {
            Some(p) if p != first => return None,
            Some(_) => {}
            None => prefix = Some(first.to_string()),
        }
    }
    prefix
}

/// The role a folder has because of its name. Only at the top (or directly below `INBOX`,
/// where some servers keep all folders): "Archiv" inside another folder is a folder of the
/// user's, not the mailbox's archive, and only `INBOX` itself is the inbox.
fn role_by_name(name: &str, delimiter: Option<&str>, prefix: Option<&str>) -> FolderRole {
    if name.eq_ignore_ascii_case("INBOX") {
        return FolderRole::Inbox;
    }
    let mut own = name;
    if let Some(delim) = delimiter.filter(|d| !d.is_empty()) {
        if let Some((first, rest)) = name.split_once(delim) {
            let at_the_top = ["INBOX", "[Gmail]", "[Google Mail]"]
                .iter()
                .any(|top| first.eq_ignore_ascii_case(top))
                || Some(first) == prefix;
            if !at_the_top || rest.contains(delim) {
                return FolderRole::Custom;
            }
            own = rest;
        }
    }
    match own.to_lowercase().as_str() {
        "sent" | "sent items" | "sent messages" | "gesendet" | "gesendete elemente"
        | "gesendete objekte" => FolderRole::Sent,
        "drafts" | "entwürfe" | "entwuerfe" => FolderRole::Drafts,
        "archive" | "archiv" | "all mail" | "alle nachrichten" => FolderRole::Archive,
        "trash" | "deleted" | "deleted items" | "papierkorb" | "gelöschte elemente" => {
            FolderRole::Trash
        }
        "junk" | "spam" | "junk-e-mail" => FolderRole::Spam,
        _ => FolderRole::Custom,
    }
}

/// Encodes a mailbox name as modified UTF-7 (RFC 3501 §5.1.3): printable ASCII stays, `&`
/// becomes `&-`, everything else is UTF-16 in base64 (`,` for `/`) between `&` and `-`.
pub fn encode_modified_utf7(name: &str) -> String {
    use base64::engine::general_purpose::STANDARD_NO_PAD;
    use base64::Engine;

    let mut out = String::with_capacity(name.len());
    let mut pending: Vec<u16> = Vec::new();
    let flush = |pending: &mut Vec<u16>, out: &mut String| {
        if pending.is_empty() {
            return;
        }
        let bytes: Vec<u8> = pending.iter().flat_map(|u| u.to_be_bytes()).collect();
        out.push('&');
        out.push_str(&STANDARD_NO_PAD.encode(bytes).replace('/', ","));
        out.push('-');
        pending.clear();
    };
    for c in name.chars() {
        if (' '..='~').contains(&c) {
            flush(&mut pending, &mut out);
            if c == '&' {
                out.push_str("&-");
            } else {
                out.push(c);
            }
        } else {
            let mut buf = [0u16; 2];
            pending.extend_from_slice(c.encode_utf16(&mut buf));
        }
    }
    flush(&mut pending, &mut out);
    out
}

/// Decodes an IMAP mailbox name from modified UTF-7 (RFC 3501 §5.1.3). Returns the input
/// unchanged if it is not valid modified UTF-7.
pub fn decode_modified_utf7(name: &str) -> String {
    use base64::engine::general_purpose::STANDARD_NO_PAD;
    use base64::Engine;

    if !name.contains('&') {
        return name.to_string();
    }
    let mut out = String::with_capacity(name.len());
    let mut rest = name;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        let after = &rest[amp + 1..];
        let Some(dash) = after.find('-') else {
            return name.to_string();
        };
        let encoded = &after[..dash];
        if encoded.is_empty() {
            out.push('&');
        } else {
            let b64: String = encoded
                .chars()
                .map(|c| if c == ',' { '/' } else { c })
                .collect();
            let Ok(bytes) = STANDARD_NO_PAD.decode(b64.as_bytes()) else {
                return name.to_string();
            };
            if bytes.len() % 2 != 0 {
                return name.to_string();
            }
            let units: Vec<u16> = bytes
                .as_chunks::<2>()
                .0
                .iter()
                .map(|c| u16::from_be_bytes(*c))
                .collect();
            match String::from_utf16(&units) {
                Ok(decoded) => out.push_str(&decoded),
                Err(_) => return name.to_string(),
            }
        }
        rest = &after[dash + 1..];
    }
    out.push_str(rest);
    out
}

/// Trimmed folder name, or an error for empty names and ones containing the delimiter.
pub fn validate_folder_name(name: &str, delim: &str) -> Result<String> {
    let name = name.trim();
    if name.is_empty() {
        return Err(CoreError::Backend(t("mail.core.folder_name_missing")));
    }
    if !delim.is_empty() && name.contains(delim) {
        return Err(CoreError::Backend(tf(
            "mail.core.imap.folder_name_has_delimiter",
            &[("delim", delim)],
        )));
    }
    if name.chars().any(|c| c.is_control() || c == '*' || c == '%') {
        return Err(CoreError::Backend(t(
            "mail.core.imap.folder_name_invalid_chars",
        )));
    }
    Ok(name.to_string())
}

/// The folder's own name: the last part of its path (`INBOX.Rechnungen` → `Rechnungen`),
/// split at the server's hierarchy delimiter and nothing else: on a server with `/`, the
/// folder `kunde.example.de` is not called `de`. The app shows special folders by their role
/// (`Folder::display_name`), not by this.
fn display_name_for_folder(remote_name: &str, delim: Option<&str>) -> String {
    match delim.filter(|d| !d.is_empty()) {
        Some(d) => remote_name.rsplit(d).next().unwrap_or(remote_name),
        // No hierarchy at all: the name is the name.
        None => remote_name,
    }
    .to_string()
}

#[cfg(test)]
mod folder_name_tests {
    use super::*;

    #[test]
    fn modified_utf7_round_trips() {
        assert_eq!(encode_modified_utf7("Entwürfe"), "Entw&APw-rfe");
        assert_eq!(encode_modified_utf7("A&B"), "A&-B");
        assert_eq!(encode_modified_utf7("Plain"), "Plain");
        for name in [
            "Entwürfe",
            "Kunden & Partner",
            "日本語",
            "Ärger/Öl",
            "😀 Fun",
        ] {
            assert_eq!(decode_modified_utf7(&encode_modified_utf7(name)), name);
        }
    }

    #[test]
    fn display_names_split_at_the_servers_delimiter_only() {
        assert_eq!(
            display_name_for_folder("INBOX.Rechnungen", Some(".")),
            "Rechnungen"
        );
        assert_eq!(
            display_name_for_folder("[Gmail]/Alle Nachrichten", Some("/")),
            "Alle Nachrichten"
        );
        // A dot in a name on a server that separates with "/" (and the other way round).
        assert_eq!(
            display_name_for_folder("Kunden/kunde.example.de", Some("/")),
            "kunde.example.de"
        );
        assert_eq!(
            display_name_for_folder("INBOX.Ein/Aus", Some(".")),
            "Ein/Aus"
        );
        assert_eq!(
            display_name_for_folder("v1.2 Release", None),
            "v1.2 Release"
        );
    }

    #[test]
    fn the_inbox_prefix_test_survives_raw_utf8_names() {
        assert!(is_below_prefix("INBOX.Rechnungen", "INBOX."));
        assert!(is_below_prefix("inbox.Sent", "INBOX."));
        assert!(!is_below_prefix("INBOX.", "INBOX."));
        assert!(!is_below_prefix("Archiv", "INBOX."));
        // Byte 6 is inside the "ä": slicing there used to panic the worker thread.
        assert!(!is_below_prefix("Aufträge", "INBOX."));
    }

    #[test]
    fn folder_names_are_validated() {
        assert_eq!(
            validate_folder_name("  Projekte ", ".").unwrap(),
            "Projekte"
        );
        assert!(validate_folder_name("", ".").is_err());
        assert!(validate_folder_name("a.b", ".").is_err());
        assert!(validate_folder_name("a.b", "/").is_ok());
        assert!(validate_folder_name("a*", "/").is_err());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::{cell::RefCell, collections::VecDeque, rc::Rc};

    #[test]
    fn a_draft_can_have_no_recipients_but_cannot_silently_drop_one() {
        let cfg = AccountConfig::new_exchange365("m", "Me", "me@example.org", "tenant", "client");
        let mut draft = OutgoingDraft::default();
        assert!(build_mime_message(&cfg, &draft, None, MimePurpose::Draft).is_ok());
        assert!(build_mime_message(&cfg, &draft, None, MimePurpose::Smtp).is_err());
        draft.bcc.push("anna@example.org".into());
        let smtp = build_mime_message(&cfg, &draft, None, MimePurpose::Smtp).unwrap();
        assert_eq!(smtp.envelope().to()[0].to_string(), "anna@example.org");
        assert!(!String::from_utf8(smtp.formatted())
            .unwrap()
            .contains("anna@example.org"));
        draft.cc.push("bob@".into());
        assert!(build_mime_message(&cfg, &draft, None, MimePurpose::Draft).is_err());
    }

    #[test]
    fn graph_gets_the_bcc_recipients_but_smtp_only_puts_them_in_the_envelope() {
        let cfg = AccountConfig::new_exchange365("m", "Me", "me@example.org", "tenant", "client");
        let draft = OutgoingDraft {
            to: vec!["bob@example.org".into()],
            bcc: vec!["hidden@example.org".into()],
            body_text: "Plan".into(),
            ..Default::default()
        };
        let build = |purpose| build_mime_message(&cfg, &draft, None, purpose).unwrap();
        for purpose in [MimePurpose::Graph, MimePurpose::Draft] {
            let raw = String::from_utf8(build(purpose).formatted()).unwrap();
            assert!(raw.contains("\r\nBcc: hidden@example.org\r\n"));
        }
        let smtp = build(MimePurpose::Smtp);
        assert!(smtp
            .envelope()
            .to()
            .iter()
            .any(|a| a.to_string() == "hidden@example.org"));
        assert!(!String::from_utf8(smtp.formatted())
            .unwrap()
            .contains("hidden@example.org"));
    }

    #[test]
    fn inline_images_go_into_multipart_related() {
        let dir = std::env::temp_dir().join(format!("vexel-mime-{}", Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        let img = dir.join("logo.png");
        fs::write(&img, b"\x89PNG").unwrap();
        let backend = ImapBackend {
            cfg: AccountConfig::new_imap(
                "a",
                "Me",
                "me@example.de",
                "imap.example.de",
                993,
                "smtp.example.de",
                465,
            ),
            password: String::new(),
        };
        let draft = OutgoingDraft {
            to: vec!["bob@example.de".into()],
            subject: "Logo".into(),
            body_text: format!("Hier:\n![Logo]({})", img.display()),
            ..Default::default()
        };
        let raw = String::from_utf8(
            build_mime_message(&backend.cfg, &draft, None, MimePurpose::Smtp)
                .unwrap()
                .formatted(),
        )
        .unwrap();
        let alt = raw.find("multipart/alternative").expect("alternative");
        let rel = raw.find("multipart/related").expect("related");
        assert!(alt < rel);
        assert!(raw.contains("Content-Disposition: inline"));
        assert!(raw.contains("Content-ID: <img1."));
        assert!(raw.contains("[Bild: Logo]"));
        assert!(
            !raw.contains(&dir.display().to_string()),
            "local path leaked"
        );
        let _ = fs::remove_dir_all(dir);
    }

    /// Roles of folders on a server that separates with `delimiter`.
    fn roles_of(delimiter: &str, folders: &[(&str, &'static str)]) -> Vec<FolderRole> {
        let attributes: Vec<Vec<NameAttribute<'static>>> = folders
            .iter()
            .map(|(_, tag)| match *tag {
                "" => Vec::new(),
                tag => vec![NameAttribute::Custom(tag.into())],
            })
            .collect();
        let listed: Vec<ListedMailbox<'_>> = folders
            .iter()
            .zip(&attributes)
            .map(|((name, _), attributes)| ListedMailbox {
                remote_name: name,
                name: decode_modified_utf7(name),
                delimiter: Some(delimiter),
                attributes,
            })
            .collect();
        folder_roles(&listed)
    }

    #[test]
    fn classifies_common_german_and_english_imap_folders() {
        use FolderRole::*;
        assert_eq!(
            roles_of(
                "/",
                &[
                    ("INBOX", ""),
                    ("Gesendet", ""),
                    ("Entw&APw-rfe", ""),
                    ("Papierkorb", ""),
                    ("Archiv", ""),
                    ("Rechnungen", ""),
                ]
            ),
            [Inbox, Sent, Drafts, Trash, Archive, Custom]
        );
        // Servers that keep everything below the inbox, or below a folder of their own.
        assert_eq!(
            roles_of(
                ".",
                &[
                    ("INBOX", ""),
                    ("INBOX.Sent", ""),
                    ("INBOX.Entw&APw-rfe", "")
                ]
            ),
            [Inbox, Sent, Drafts]
        );
        assert_eq!(
            roles_of(
                "/",
                &[("INBOX", ""), ("Mail/Sent", ""), ("Mail/Kunden/Sent", "")]
            ),
            [Inbox, Sent, Custom]
        );
        // Gmail: "All mail" is the archive.
        assert_eq!(
            roles_of(
                "/",
                &[
                    ("INBOX", ""),
                    ("Archiv", ""),
                    ("[Gmail]/Alle Nachrichten", "\\All"),
                    ("[Gmail]/Gesendet", "\\Sent"),
                ]
            ),
            [Inbox, Custom, Archive, Sent]
        );
    }

    #[test]
    fn nested_folders_do_not_take_the_role_of_the_main_ones() {
        use FolderRole::*;
        assert_eq!(
            roles_of(
                "/",
                &[
                    ("INBOX", ""),
                    ("Archive", ""),
                    ("Projekte", ""),
                    ("Projekte/Archiv", ""),
                    ("Altes Konto/INBOX", ""),
                    ("INBOX/Kunden/Papierkorb", ""),
                    ("Rechnungen v1.Archiv", ""),
                ]
            ),
            [Inbox, Archive, Custom, Custom, Custom, Custom, Custom]
        );
        // What the server says goes before names, at any depth.
        assert_eq!(
            roles_of(
                "/",
                &[
                    ("CustomOutbox", "\\Sent"),
                    ("Gesendet", ""),
                    ("System/Ablage", "\\Archive"),
                    ("Archiv", ""),
                    ("Alle", "\\All"),
                ]
            ),
            [Sent, Custom, Archive, Custom, Custom]
        );
    }

    #[test]
    fn folders_with_similar_names_stay_apart() {
        let (backend, store, _) = cached_inbox(&[1]);
        let sync = |names: &[&str]| -> Vec<Folder> {
            let listed: Vec<ListedMailbox<'_>> = names
                .iter()
                .map(|name| ListedMailbox {
                    remote_name: name,
                    name: name.to_string(),
                    delimiter: Some("/"),
                    attributes: &[],
                })
                .collect();
            backend.cache_folders(&store, &listed).unwrap()
        };
        // An earlier version cached only the last of the two, with the mails of both.
        let shared = Folder {
            id: "a:kunden-meyer".into(),
            account_id: "a".into(),
            name: "Kunden-Meyer".into(),
            remote_name: "Kunden-Meyer".into(),
            role: FolderRole::Custom,
            unread_count: 0,
        };
        store.upsert_folder(&shared).unwrap();
        cache_mail(&store, &shared, "3");
        cache_mail(&store, &shared, "LOCAL-1");
        store.set_folder_status_key(&shared.id, "3:4:0").unwrap();

        let names = ["INBOX", "Kunden/Meyer", "Kunden-Meyer", "C#", "C+"];
        let first = sync(&names);
        let ids: HashSet<&str> = first.iter().map(|f| f.id.as_str()).collect();
        assert_eq!(ids.len(), names.len(), "{ids:?}");
        assert_eq!(first[0].id, "a:inbox");
        assert_eq!(first[2].id, shared.id, "the cached folder keeps its id");
        assert_eq!(cached_uids(&store, &shared), ["LOCAL-1"]);
        assert_eq!(
            store.folder_status_key(&shared.id).unwrap().as_deref(),
            Some(""),
            "loaded again"
        );
        assert_eq!(
            cached_uids(&store, &first[0]),
            ["1"],
            "others are left alone"
        );

        // The next sync gives the same ids, in whatever order the server lists them, and
        // keeps what was loaded.
        cache_mail(&store, &shared, "3");
        let mut turned = names;
        turned.reverse();
        let mut second = sync(&turned);
        second.reverse();
        assert_eq!(second, first);
        assert_eq!(cached_uids(&store, &shared), ["3", "LOCAL-1"]);
    }

    /// IMAP transcript in memory. Commands keep their real wire format and
    /// tags, without a listener, another thread or timing assumptions.
    type Commands = Rc<RefCell<Vec<String>>>;

    struct Transcript {
        incoming: VecDeque<u8>,
        outgoing: Vec<u8>,
        answers: std::vec::IntoIter<String>,
        commands: Commands,
    }

    impl Transcript {
        fn new(greeting: &str, answers: Vec<impl Into<String>>) -> Self {
            Self {
                incoming: greeting.bytes().collect(),
                outgoing: Vec::new(),
                answers: answers
                    .into_iter()
                    .map(Into::into)
                    .collect::<Vec<_>>()
                    .into_iter(),
                commands: Commands::default(),
            }
        }
    }

    impl Read for Transcript {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            self.incoming.read(buf)
        }
    }

    impl Write for Transcript {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.outgoing.extend_from_slice(buf);
            if self.outgoing.ends_with(b"\r\n") {
                let line = String::from_utf8(std::mem::take(&mut self.outgoing)).unwrap();
                let (tag, cmd) = line.trim_end().split_once(' ').unwrap();
                let reply = if cmd.starts_with("LOGIN ") {
                    format!("{tag} OK done\r\n")
                } else {
                    self.commands.borrow_mut().push(cmd.into());
                    let answer = self.answers.next().unwrap_or_default();
                    if cmd == "STARTTLS" {
                        assert_eq!(tag, "T1");
                        answer
                    } else {
                        format!("{answer}{tag} OK done\r\n")
                    }
                };
                self.incoming.extend(reply.bytes());
            }
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    fn scripted_session(answers: Vec<impl Into<String>>) -> (imap::Session<Transcript>, Commands) {
        let stream = Transcript::new("* OK ready\r\n", answers);
        let commands = stream.commands.clone();
        let mut client = imap::Client::new(stream);
        client.read_greeting().unwrap();
        let session = client.login("user", "secret").map_err(|(e, _)| e).unwrap();
        (session, commands)
    }

    #[test]
    fn the_status_key_comes_from_the_servers_answer() {
        let (mut session, server) = scripted_session(vec![
            "* STATUS \"Rechnungen 2026\" (MESSAGES 10 UIDNEXT 11 UNSEEN 2)\r\n",
            "* STATUS \"Rechnungen 2026\" (MESSAGES 10 UIDNEXT 11 UNSEEN 2)\r\n",
            "* STATUS \"Rechnungen 2026\" (MESSAGES 11 UIDNEXT 12 UNSEEN 3)\r\n",
            "",
        ]);
        // The crate's own return value is empty, whatever the server said.
        let mb = session
            .status("Rechnungen 2026", "(MESSAGES UIDNEXT UNSEEN)")
            .unwrap();
        assert_eq!((mb.exists, mb.uid_next), (0, None));
        assert_eq!(
            folder_status_key(&mut session, "Rechnungen 2026", false).as_deref(),
            Some("10:11:2")
        );
        assert_eq!(
            folder_status_key(&mut session, "Rechnungen 2026", false).as_deref(),
            Some("11:12:3"),
            "new mail changes the key"
        );
        assert_eq!(
            folder_status_key(&mut session, "Rechnungen 2026", false),
            None
        );
        drop(session);
        let seen = server.take();
        assert_eq!(
            seen[1],
            "STATUS \"Rechnungen 2026\" (MESSAGES UIDNEXT UIDVALIDITY UNSEEN)"
        );
    }

    #[test]
    fn an_idle_wait_leaves_the_read_timeout_in_place() {
        use std::io::{BufRead, BufReader};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        // Answers the login and the first IDLE, then goes silent like a hung server.
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            stream.write_all(b"* OK ready\r\n").unwrap();
            let mut seen = Vec::new();
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap_or(0) == 0 {
                    break;
                }
                let line = line.trim_end().to_string();
                if let Some((tag, _)) = line.split_once(" LOGIN ") {
                    stream
                        .write_all(format!("{tag} OK done\r\n").as_bytes())
                        .unwrap();
                } else if line.ends_with(" IDLE") && !seen.iter().any(|l: &String| l == "DONE") {
                    stream.write_all(b"+ idling\r\n").unwrap();
                }
                seen.push(line);
            }
            seen
        });
        let tcp = TcpStream::connect(addr).unwrap();
        let io_timeout = Duration::from_millis(300);
        tcp.set_read_timeout(Some(io_timeout)).unwrap();
        let sock = tcp.try_clone().unwrap();
        let mut client = imap::Client::new(ImapStream {
            io: tcp,
            sock: sock.try_clone().unwrap(),
            io_timeout,
        });
        client.read_greeting().unwrap();
        let mut session = client.login("user", "secret").map_err(|(e, _)| e).unwrap();

        let started = std::time::Instant::now();
        let outcome = session
            .idle()
            .unwrap()
            .wait_with_timeout(Duration::from_millis(50))
            .unwrap();
        assert_eq!(outcome, WaitOutcome::TimedOut);
        // The crate asked for "no timeout" here; the answer to DONE never came.
        assert_eq!(sock.read_timeout().unwrap(), Some(io_timeout));
        // The next IDLE gets no answer either: an error, not a thread that hangs forever.
        assert!(session.idle().is_err());
        assert!(started.elapsed() < Duration::from_secs(5));
        drop((session, sock));
        let seen = server.join().unwrap();
        assert!(seen.iter().any(|l| l == "DONE"), "{seen:?}");
    }

    #[test]
    fn starttls_reads_up_to_the_tagged_answer_and_no_further() {
        let serve = |answer: &str| {
            let mut client = Transcript::new(
                "* OK [CAPABILITY IMAP4rev1 STARTTLS] ready\r\n",
                vec![answer],
            );
            let res = imap_starttls(&mut client);
            // What the TLS handshake would read next.
            let mut rest = Vec::new();
            client.read_to_end(&mut rest).unwrap();
            assert_eq!(client.commands.take(), ["STARTTLS"]);
            (res, rest)
        };
        let (res, rest) =
            serve("* OK still plain\r\nT1 OK Begin TLS negotiation now\r\n\x16\x03\x01");
        assert!(res.is_ok(), "{res:?}");
        assert_eq!(rest, b"\x16\x03\x01", "handshake bytes stay in the socket");
        let (res, _) = serve("T1 BAD STARTTLS not supported\r\n");
        assert!(res
            .unwrap_err()
            .to_string()
            .contains("BAD STARTTLS not supported"));
        let (res, _) = serve("* BYE going down\r\n");
        assert!(res.is_err());
    }

    #[test]
    fn a_queued_move_cannot_address_a_reused_uid() {
        let (_, store, folder) = cached_inbox(&[1]);
        let target = Folder {
            id: "a:archive".into(),
            remote_name: "Archive".into(),
            role: FolderRole::Archive,
            ..folder.clone()
        };
        store.upsert_folder(&target).unwrap();
        let id = format!("a:{}:1", folder.id);
        let mail = store.get_message(&id).unwrap().unwrap();
        store.set_unread(&id, true).unwrap();
        let (source, validity) = store.begin_remote_move(&mail, &target).unwrap();
        assert_eq!(source, "INBOX");
        assert_eq!(validity, Some(7));
        let moved = store.get_message(&id).unwrap().unwrap();
        assert_eq!(moved.folder_id, target.id);
        assert_eq!(moved.remote_uid, "PENDING-1");
        assert!(store.unsent_flags("a").unwrap().is_empty());
        assert!(store.begin_remote_move(&mail, &target).is_err());
        assert!(store.begin_remote_move(&moved, &folder).is_err());

        // A full sync may notice the change while the move is queued.
        store.set_folder_uid_validity(&folder.id, 8).unwrap();
        for reply in ["* OK [UIDVALIDITY 8] ok\r\n", ""] {
            let (mut session, server) = scripted_session(vec![reply]);
            let result = select_for_uid(&mut session, &source, validity).and_then(|_| {
                move_selected_uid(&mut session, &target.remote_name, &mail.remote_uid)
            });
            assert!(result.is_err());
            drop(session);
            assert_eq!(server.take(), ["SELECT \"INBOX\""]);
        }
    }

    #[test]
    fn moving_without_the_move_extension_quotes_the_target_folder() {
        let (mut session, server) =
            scripted_session(vec!["* CAPABILITY IMAP4rev1 UIDPLUS\r\n", "", "", ""]);
        move_selected_uid(&mut session, "Gel&APY-schte Elemente", "7").unwrap();
        drop(session);
        assert_eq!(
            server.take(),
            [
                "CAPABILITY",
                "UID COPY 7 \"Gel&APY-schte Elemente\"",
                "UID STORE 7 +FLAGS.SILENT (\\Deleted)",
                "UID EXPUNGE 7",
            ]
        );

        let (mut session, server) = scripted_session(vec!["* CAPABILITY IMAP4rev1 MOVE\r\n", ""]);
        move_selected_uid(&mut session, "Sent Items", "7").unwrap();
        drop(session);
        assert_eq!(server.take(), ["CAPABILITY", "UID MOVE 7 \"Sent Items\""]);
    }

    /// A backend and a cache with the account `a`, its `INBOX` (UIDVALIDITY 7) and one read,
    /// unflagged cached mail per entry of `uids`.
    fn cached_inbox(uids: &[u32]) -> (ImapBackend, MailStore, Folder) {
        let cfg = AccountConfig::new_imap(
            "a",
            "Me",
            "me@example.org",
            "imap.example.org",
            993,
            "smtp.example.org",
            465,
        );
        let store = MailStore::open_in_memory().unwrap();
        store.upsert_account(&cfg.to_account()).unwrap();
        let folder = Folder {
            id: folder_id_for("a", "INBOX"),
            account_id: "a".into(),
            name: "INBOX".into(),
            remote_name: "INBOX".into(),
            role: FolderRole::Inbox,
            unread_count: 0,
        };
        store.upsert_folder(&folder).unwrap();
        store.set_folder_uid_validity(&folder.id, 7).unwrap();
        for uid in uids {
            cache_mail(&store, &folder, &uid.to_string());
        }
        (
            ImapBackend {
                cfg,
                password: String::new(),
            },
            store,
            folder,
        )
    }

    fn cache_mail(store: &MailStore, folder: &Folder, remote_uid: &str) {
        store
            .upsert_message(&Message {
                id: format!("a:{}:{remote_uid}", folder.id),
                account_id: "a".into(),
                account_protocol: ProtocolKind::Imap,
                folder_id: folder.id.clone(),
                folder_role: folder.role,
                remote_uid: remote_uid.into(),
                sender_name: "Anna".into(),
                sender_email: "anna@example.com".into(),
                recipients: vec!["me@example.org".into()],
                subject: format!("Mail {remote_uid}"),
                snippet: String::new(),
                body_text: "text".into(),
                body_html: None,
                received_at: chrono::Utc::now(),
                unread: false,
                flagged: false,
                attachments: Vec::new(),
                invite: None,
                reply_to: Vec::new(),
                crypto: None,
                list_unsubscribe: None,
                raw_headers: None,
            })
            .unwrap();
    }

    /// `uid → (unread, flagged)` of what the cache holds for the folder.
    fn cached_flags(store: &MailStore, folder: &Folder) -> Vec<(String, bool, bool)> {
        let mut out: Vec<(String, bool, bool)> = store
            .existing_remote_uids("a", &folder.id)
            .unwrap()
            .into_iter()
            .map(|(uid, (_, unread, flagged, _))| (uid, unread, flagged))
            .collect();
        out.sort_by_key(|(uid, ..)| uid.parse::<u32>().unwrap_or(u32::MAX));
        out
    }

    /// One sync of `folder` (window: the newest 3 mails) against a server that gives
    /// `answers`; returns the commands it got.
    fn sync_against(
        backend: &ImapBackend,
        store: &MailStore,
        folder: &Folder,
        mode: FlagSyncMode,
        answers: Vec<impl Into<String>>,
    ) -> (SyncSummary, Vec<String>) {
        let (mut session, server) = scripted_session(answers);
        let dir = std::env::temp_dir().join(format!("vexel-imap-{}", Uuid::new_v4()));
        let (summary, _) = backend
            .sync_folder_with_session(&mut session, store, &dir, folder, 3, mode)
            .unwrap();
        drop(session);
        let _ = fs::remove_dir_all(dir);
        (summary, server.take())
    }

    const CONDSTORE: FlagSyncMode = FlagSyncMode {
        condstore: true,
        flags_due: false,
    };
    const PLAIN: FlagSyncMode = FlagSyncMode {
        condstore: false,
        flags_due: false,
    };
    const WINDOW_8_TO_10: &str = "* 7 FETCH (UID 8 FLAGS (\\Seen))\r\n* 8 FETCH (UID 9 FLAGS (\\Seen))\r\n* 9 FETCH (UID 10 FLAGS (\\Seen))\r\n";

    #[test]
    fn with_condstore_older_mails_follow_flag_changes_and_removals() {
        // Cached: UIDs 1–10. On the server 3 is gone, 2 is flagged \Deleted, 5 was marked
        // unread and 6 flagged on another device: all below the window of the newest three.
        let (backend, store, folder) = cached_inbox(&[1, 2, 3, 4, 5, 6, 7, 8, 9, 10]);
        cache_mail(&store, &folder, "LOCAL-1");
        let (summary, seen) = sync_against(
            &backend,
            &store,
            &folder,
            CONDSTORE,
            vec![
                "* 9 EXISTS\r\n* OK [UIDVALIDITY 7] ok\r\n* OK [UIDNEXT 11] ok\r\n* OK [HIGHESTMODSEQ 100] ok\r\n",
                WINDOW_8_TO_10,
                // No stored mod-sequence yet: every cached UID below the window is listed.
                "* 1 FETCH (UID 1 FLAGS (\\Seen) MODSEQ (12))\r\n* 2 FETCH (UID 2 FLAGS (\\Seen \\Deleted) MODSEQ (90))\r\n* 3 FETCH (UID 4 FLAGS (\\Seen))\r\n* 4 FETCH (UID 5 FLAGS ())\r\n* 5 FETCH (UID 6 FLAGS (\\Seen \\Flagged))\r\n* 6 FETCH (UID 7 FLAGS (\\Seen))\r\n",
            ],
        );
        assert_eq!(
            seen,
            [
                "SELECT \"INBOX\" (CONDSTORE)",
                "FETCH 7:9 (UID FLAGS)",
                "UID FETCH 1:7 (FLAGS)"
            ]
        );
        assert_eq!(summary.updated, 4);
        let flags = cached_flags(&store, &folder);
        let uids: Vec<&str> = flags.iter().map(|(u, ..)| u.as_str()).collect();
        assert_eq!(uids, ["1", "4", "5", "6", "7", "8", "9", "10", "LOCAL-1"]);
        assert_eq!(flags[2], ("5".into(), true, false));
        assert_eq!(flags[3], ("6".into(), false, true));
        assert_eq!(
            store.folder_flag_sync(&folder.id).unwrap().highest_modseq,
            Some(100)
        );

        // Nothing moved: the window, and not one command more.
        let unchanged = "* 9 EXISTS\r\n* OK [UIDVALIDITY 7] ok\r\n* OK [UIDNEXT 11] ok\r\n* OK [HIGHESTMODSEQ 100] ok\r\n";
        let (summary, seen) = sync_against(
            &backend,
            &store,
            &folder,
            CONDSTORE,
            vec![unchanged, WINDOW_8_TO_10],
        );
        assert_eq!(seen.len(), 2, "{seen:?}");
        assert_eq!(summary, SyncSummary::default());

        // A flag changed somewhere: only what changed since mod-sequence 100 is asked for.
        // The answer may name mails that are not cached (UID 3 is long gone here).
        let (_, seen) = sync_against(
            &backend,
            &store,
            &folder,
            CONDSTORE,
            vec![
                "* 9 EXISTS\r\n* OK [UIDVALIDITY 7] ok\r\n* OK [UIDNEXT 11] ok\r\n* OK [HIGHESTMODSEQ 105] ok\r\n",
                WINDOW_8_TO_10,
                "* 4 FETCH (UID 5 FLAGS (\\Seen) MODSEQ (103))\r\n* 2 FETCH (UID 3 FLAGS (\\Seen) MODSEQ (104))\r\n",
            ],
        );
        assert_eq!(seen[2], "UID FETCH 1:7 (FLAGS) (CHANGEDSINCE 100)");
        assert_eq!(seen.len(), 3);
        assert_eq!(cached_flags(&store, &folder)[2], ("5".into(), false, false));

        // One mail less and no new one: CHANGEDSINCE does not report expunges, so the cached
        // UIDs are checked. UID 4 is gone.
        let (summary, seen) = sync_against(
            &backend,
            &store,
            &folder,
            CONDSTORE,
            vec![
                "* 8 EXISTS\r\n* OK [UIDVALIDITY 7] ok\r\n* OK [UIDNEXT 11] ok\r\n* OK [HIGHESTMODSEQ 106] ok\r\n",
                "* 6 FETCH (UID 8 FLAGS (\\Seen))\r\n* 7 FETCH (UID 9 FLAGS (\\Seen))\r\n* 8 FETCH (UID 10 FLAGS (\\Seen))\r\n",
                "",
                "* SEARCH 1 5 6 7\r\n",
            ],
        );
        assert_eq!(
            seen,
            [
                "SELECT \"INBOX\" (CONDSTORE)",
                "FETCH 6:8 (UID FLAGS)",
                "UID FETCH 1:7 (FLAGS) (CHANGEDSINCE 105)",
                "UID SEARCH UID 1,4:7 NOT DELETED"
            ]
        );
        assert_eq!(summary.updated, 1);
        let uids: Vec<String> = cached_flags(&store, &folder)
            .into_iter()
            .map(|(u, ..)| u)
            .collect();
        assert_eq!(uids, ["1", "5", "6", "7", "8", "9", "10", "LOCAL-1"]);

        // A new mail (UID 11) pushes UID 8 out of the window. One more mail, one new UID:
        // nothing was removed, so nothing is searched. The new mail is downloaded.
        let (summary, seen) = sync_against(
            &backend,
            &store,
            &folder,
            CONDSTORE,
            vec![
                "* 9 EXISTS\r\n* OK [UIDVALIDITY 7] ok\r\n* OK [UIDNEXT 12] ok\r\n* OK [HIGHESTMODSEQ 107] ok\r\n",
                "* 7 FETCH (UID 9 FLAGS (\\Seen))\r\n* 8 FETCH (UID 10 FLAGS (\\Seen))\r\n* 9 FETCH (UID 11 FLAGS ())\r\n",
                "* 6 FETCH (UID 8 FLAGS (\\Seen \\Flagged) MODSEQ (107))\r\n",
                "* 9 FETCH (UID 11 FLAGS () BODY[] {63}\r\nFrom: anna@example.com\r\nSubject: Neu\r\nMessage-ID: <n@x>\r\n\r\nhi\r\n)\r\n",
            ],
        );
        assert_eq!(
            seen,
            [
                "SELECT \"INBOX\" (CONDSTORE)",
                "FETCH 7:9 (UID FLAGS)",
                "UID FETCH 1:8 (FLAGS) (CHANGEDSINCE 106)",
                "UID FETCH 11 (UID FLAGS BODY.PEEK[])"
            ]
        );
        assert_eq!((summary.fetched, summary.updated), (1, 1));
        assert_eq!(summary.new_mail, 1);
        let flags = cached_flags(&store, &folder);
        assert!(flags.contains(&("8".into(), false, true)));
        assert!(flags.contains(&("11".into(), true, false)));
        assert_eq!(
            store.folder_flag_sync(&folder.id).unwrap(),
            FolderFlagSync {
                highest_modseq: Some(107),
                exists: Some(9),
                uid_next: Some(12),
                flags_synced_at: store.folder_flag_sync(&folder.id).unwrap().flags_synced_at,
            }
        );
    }

    #[test]
    fn flags_set_offline_reach_the_server_and_no_sync_undoes_them() {
        let (backend, store, folder) = cached_inbox(&[1, 8, 9, 10]);
        let id = |uid: u32| format!("a:{}:{uid}", folder.id);
        // No connection: 1 and 10 are flagged, 9 is marked unread, a draft kept here is read.
        store.set_flagged(&id(1), true).unwrap();
        store.set_flagged(&id(10), true).unwrap();
        store.set_unread(&id(9), true).unwrap();
        cache_mail(&store, &folder, "LOCAL-1");
        store
            .set_unread(&format!("a:{}:LOCAL-1", folder.id), true)
            .unwrap();
        let select = "* 4 EXISTS\r\n* OK [UIDVALIDITY 7] ok\r\n* OK [UIDNEXT 11] ok\r\n";
        let window = WINDOW_8_TO_10
            .replace("* 7 ", "* 2 ")
            .replace("* 8 ", "* 3 ")
            .replace("* 9 ", "* 4 ");
        // A sync gets through before they were sent: the server does not know them yet.
        let listed = "* 1 FETCH (UID 1 FLAGS (\\Seen))\r\n".to_string();
        sync_against(
            &backend,
            &store,
            &folder,
            PLAIN,
            vec![select.to_string(), window, listed],
        );
        let flags = |store: &MailStore| {
            let mut flags = cached_flags(store, &folder);
            flags.retain(|(uid, ..)| !uid.starts_with("LOCAL-"));
            flags
        };
        let wanted = [
            ("1".to_string(), false, true),
            ("8".to_string(), false, false),
            ("9".to_string(), true, false),
            ("10".to_string(), false, true),
        ];
        assert_eq!(flags(&store), wanted);

        let changes = store.unsent_flags("a").unwrap();
        assert_eq!(changes.len(), 3, "{changes:?}");
        let (mut session, server) = scripted_session(vec![select, "", ""]);
        // 10 loses its flag again while they are being sent.
        store.set_flagged(&id(10), false).unwrap();
        send_flags_with_session(&mut session, &store, &changes).unwrap();
        drop(session);
        assert_eq!(
            server.take(),
            [
                "SELECT \"INBOX\"",
                "UID STORE 9 -FLAGS.SILENT (\\Seen)",
                "UID STORE 1,10 +FLAGS.SILENT (\\Flagged)",
            ]
        );
        let left = store.unsent_flags("a").unwrap();
        assert_eq!(left.len(), 1);
        assert_eq!(
            (left[0].remote_uid.as_str(), left[0].flagged),
            ("10", Some(false))
        );
        // From now on the server's word counts again.
        store.update_flags(&id(9), false, false).unwrap();
        assert_eq!(flags(&store)[2], ("9".into(), false, false));

        // Another UIDVALIDITY: the UID names some other mail there.
        let (mut session, server) = scripted_session(vec!["* OK [UIDVALIDITY 8] ok\r\n"]);
        send_flags_with_session(&mut session, &store, &left).unwrap();
        drop(session);
        assert_eq!(server.take().len(), 1);
        assert_eq!(store.unsent_flags("a").unwrap().len(), 1);
    }

    #[test]
    fn only_unread_mail_where_mail_arrives_counts_as_new() {
        let new_in = |role: FolderRole, flags: &str| {
            let (backend, store, inbox) = cached_inbox(&[1]);
            let folder = Folder { role, ..inbox };
            store.upsert_folder(&folder).unwrap();
            let (summary, _) = sync_against(
                &backend,
                &store,
                &folder,
                PLAIN,
                vec![
                    "* 2 EXISTS\r\n* OK [UIDVALIDITY 7] ok\r\n* OK [UIDNEXT 3] ok\r\n".to_string(),
                    format!(
                        "* 1 FETCH (UID 1 FLAGS (\\Seen))\r\n* 2 FETCH (UID 2 FLAGS ({flags}))\r\n"
                    ),
                    bodies(&[2]).replace("FLAGS ()", &format!("FLAGS ({flags})")),
                ],
            );
            assert_eq!(summary.fetched, 1);
            summary.new_mail
        };
        assert_eq!(new_in(FolderRole::Inbox, ""), 1);
        assert_eq!(new_in(FolderRole::Custom, ""), 1);
        // Read on the phone before it got here; sent from here; a draft saved here.
        assert_eq!(new_in(FolderRole::Inbox, "\\Seen"), 0);
        assert_eq!(new_in(FolderRole::Sent, ""), 0);
        assert_eq!(new_in(FolderRole::Drafts, ""), 0);
    }

    /// The answer to a `UID FETCH … BODY.PEEK[]` for `uids`, one small unread mail each.
    fn bodies(uids: &[u32]) -> String {
        uids.iter()
            .map(|uid| {
                let raw = format!("From: anna@example.com\r\nSubject: Mail {uid}\r\n\r\nhi\r\n");
                format!(
                    "* {uid} FETCH (UID {uid} FLAGS () BODY[] {{{}}}\r\n{raw})\r\n",
                    raw.len()
                )
            })
            .collect()
    }

    fn cached_uids(store: &MailStore, folder: &Folder) -> Vec<String> {
        cached_flags(store, folder)
            .into_iter()
            .map(|(uid, ..)| uid)
            .collect()
    }

    #[test]
    fn incomplete_sequence_fetches_do_not_evict_cached_mail_or_advance_uidnext() {
        let (backend, store, folder) = cached_inbox(&[1, 2, 3]);
        let select = "* 3 EXISTS\r\n* OK [UIDVALIDITY 7] ok\r\n* OK [UIDNEXT 4] ok\r\n";
        // An OK response alone doesn't prove sequence number two is gone.
        let flags = "* 1 FETCH (UID 1 FLAGS ())\r\n* 3 FETCH (UID 3 FLAGS ())\r\n";
        let (summary, _) = sync_against(&backend, &store, &folder, PLAIN, vec![select, flags]);
        assert_eq!(cached_uids(&store, &folder), ["1", "2", "3"]);
        assert_eq!(summary, SyncSummary::default());
        assert_eq!(store.folder_flag_sync(&folder.id).unwrap().uid_next, None);
    }

    #[test]
    fn unrelated_flag_updates_cannot_expand_the_window_and_evict_other_mail() {
        let (backend, store, folder) = cached_inbox(&[1, 2, 3, 4, 5]);
        let select = "* 5 EXISTS\r\n* OK [UIDVALIDITY 7] ok\r\n* OK [UIDNEXT 6] ok\r\n";
        let flags = |uids: &[u32]| -> String {
            uids.iter()
                .map(|u| format!("* {u} FETCH (UID {u} FLAGS ())\r\n"))
                .collect()
        };
        let (_, seen) = sync_against(
            &backend,
            &store,
            &folder,
            PLAIN,
            vec![select.to_string(), flags(&[4, 1, 5, 3]), flags(&[1, 2])],
        );
        assert_eq!(seen[1], "FETCH 3:5 (UID FLAGS)");
        assert_eq!(cached_uids(&store, &folder), ["1", "2", "3", "4", "5"]);
    }

    #[test]
    fn duplicate_or_unrequested_bodies_cannot_close_a_gap() {
        for extra in [3, 5] {
            let (backend, store, folder) = cached_inbox(&[]);
            let select = "* 3 EXISTS\r\n* OK [UIDVALIDITY 7] ok\r\n* OK [UIDNEXT 4] ok\r\n";
            let flags = "* 1 FETCH (UID 1 FLAGS ())\r\n* 2 FETCH (UID 2 FLAGS ())\r\n* 3 FETCH (UID 3 FLAGS ())\r\n";
            let (summary, _) = sync_against(
                &backend,
                &store,
                &folder,
                PLAIN,
                vec![select.to_string(), flags.into(), bodies(&[1, 3, extra])],
            );
            assert_eq!(summary.fetched, 2);
            assert_eq!(cached_uids(&store, &folder), ["1", "3"]);
            assert_eq!(
                store.folder_flag_sync(&folder.id).unwrap().uid_next,
                Some(1)
            );
        }
    }

    #[test]
    fn new_mail_beyond_the_window_is_fetched_too() {
        // Synced up to UID 10; then twenty mails arrived while the machine was off.
        let (backend, store, folder) = cached_inbox(&[8, 9, 10]);
        store
            .set_folder_flag_sync(
                &folder.id,
                &FolderFlagSync {
                    highest_modseq: None,
                    exists: Some(3),
                    uid_next: Some(11),
                    flags_synced_at: Some(chrono::Utc::now().timestamp()),
                },
            )
            .unwrap();
        // The server search had already cached one of them.
        cache_mail(&store, &folder, "20");
        let window = "* 21 FETCH (UID 28 FLAGS (\\Seen))\r\n* 22 FETCH (UID 29 FLAGS ())\r\n* 23 FETCH (UID 30 FLAGS ())\r\n";
        let newest: Vec<u32> = (17..=30).rev().filter(|u| *u != 20).take(12).collect();
        let rest: Vec<u32> = (11..=30).rev().filter(|u| *u != 20).skip(12).collect();
        let (summary, seen) = sync_against(
            &backend,
            &store,
            &folder,
            PLAIN,
            vec![
                "* 23 EXISTS\r\n* OK [UIDVALIDITY 7] ok\r\n* OK [UIDNEXT 31] ok\r\n".into(),
                window.into(),
                "* SEARCH 8 9 10 20\r\n".into(),
                "* SEARCH 11 12 13 14 15 16 17 18 19 20 21 22 23 24 25 26 27\r\n".into(),
                bodies(&newest),
                bodies(&rest),
            ],
        );
        assert_eq!(seen[3], "UID SEARCH UID 11:27 NOT DELETED", "{seen:?}");
        assert_eq!(summary.fetched, 19);
        let expected: Vec<String> = (8..=30).map(|u| u.to_string()).collect();
        assert_eq!(cached_uids(&store, &folder), expected);
        assert_eq!(
            store.folder_flag_sync(&folder.id).unwrap().uid_next,
            Some(31)
        );
    }

    #[test]
    fn a_partial_download_keeps_the_gap_even_without_a_previous_uidnext() {
        let (backend, store, folder) = cached_inbox(&[1]);
        let select = "* 6 EXISTS\r\n* OK [UIDVALIDITY 7] ok\r\n* OK [UIDNEXT 7] ok\r\n";
        let flags = |uids: &[u32]| -> String {
            uids.iter()
                .map(|u| format!("* {u} FETCH (UID {u} FLAGS ())\r\n"))
                .collect()
        };
        let sync = |old: &[u32], received: &[u32]| {
            sync_against(
                &backend,
                &store,
                &folder,
                PLAIN,
                vec![
                    select.to_string(),
                    flags(&[4, 5, 6]),
                    flags(old),
                    "* SEARCH 2 3\r\n".into(),
                    bodies(received),
                ],
            )
        };
        // The server listed UID 2 but did not return its body. A UIDNEXT
        // derived from the newest cached body now would skip it forever.
        assert_eq!(sync(&[1], &[6, 5, 4, 3]).0.fetched, 4);
        assert_eq!(
            store.folder_flag_sync(&folder.id).unwrap().uid_next,
            Some(2)
        );
        let (summary, seen) = sync(&[1, 3], &[2]);
        assert_eq!(seen[3], "UID SEARCH UID 2:3 NOT DELETED");
        assert_eq!(summary.fetched, 1);
        assert_eq!(cached_uids(&store, &folder), ["1", "2", "3", "4", "5", "6"]);
        assert_eq!(
            store.folder_flag_sync(&folder.id).unwrap().uid_next,
            Some(7)
        );
    }

    #[test]
    fn a_recreated_folder_cannot_reuse_local_message_ids() {
        let (backend, store, folder) = cached_inbox(&[]);
        let sync = |validity| {
            sync_against(
                &backend,
                &store,
                &folder,
                PLAIN,
                vec![
                    format!(
                        "* 1 EXISTS\r\n* OK [UIDVALIDITY {validity}] ok\r\n* OK [UIDNEXT 2] ok\r\n"
                    ),
                    "* 1 FETCH (UID 1 FLAGS ())\r\n".into(),
                    bodies(&[1]),
                ],
            );
            store.existing_remote_uids("a", &folder.id).unwrap()["1"]
                .0
                .clone()
        };
        let original = sync(7);
        assert_ne!(original, sync(8));
        assert!(store.get_message(&original).unwrap().is_none());
    }

    #[test]
    fn loading_older_mail_stops_before_querying_a_recreated_folder() {
        let (backend, store, folder) = cached_inbox(&[1]);
        let (mut session, server) = scripted_session(vec!["* OK [UIDVALIDITY 8] ok\r\n"]);
        assert!(backend
            .load_older_with_session(&mut session, &store, &std::env::temp_dir(), &folder, 10)
            .is_err());
        drop(session);
        assert_eq!(server.take(), ["SELECT \"INBOX\""]);
        assert_eq!(store.folder_uid_validity(&folder.id).unwrap(), Some(7));
        assert_eq!(cached_uids(&store, &folder), ["1"]);
    }

    #[test]
    fn loading_older_mail_fills_the_gap_above_a_search_hit() {
        // UID 1 came from a server search; 2 to 7 were never loaded.
        let (backend, store, folder) = cached_inbox(&[1, 8, 9, 10]);
        let dir = std::env::temp_dir().join(format!("vexel-imap-{}", Uuid::new_v4()));
        let load = |answers: Vec<String>, count| {
            let (mut session, server) = scripted_session(answers);
            let summary = backend
                .load_older_with_session(&mut session, &store, &dir, &folder, count)
                .unwrap();
            drop(session);
            (summary.fetched, server.take())
        };
        let select = "* 10 EXISTS\r\n* OK [UIDVALIDITY 7] ok\r\n* OK [UIDNEXT 11] ok\r\n";
        let all = "* SEARCH 1 2 3 4 5 6 7 8 9 10\r\n";
        let (fetched, seen) = load(vec![select.into(), all.into(), bodies(&[7, 6, 5, 4])], 4);
        assert_eq!(seen[1], "UID SEARCH NOT DELETED");
        assert_eq!(seen[2], "UID FETCH 7,6,5,4 (UID FLAGS BODY.PEEK[])");
        assert_eq!(fetched, 4);
        let (fetched, _) = load(vec![select.into(), all.into(), bodies(&[3, 2])], 4);
        assert_eq!(fetched, 2);
        assert_eq!(cached_uids(&store, &folder).len(), 10);
        // Everything is here: nothing left to load.
        let (fetched, seen) = load(vec![select.into(), all.into()], 4);
        assert_eq!((fetched, seen.len()), (0, 2));
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn without_condstore_the_cached_uids_are_listed_now_and_then() {
        let (backend, store, folder) = cached_inbox(&[1, 2, 4, 5, 8, 9, 10]);
        let select = "* 9 EXISTS\r\n* OK [UIDVALIDITY 7] ok\r\n* OK [UIDNEXT 11] ok\r\n";
        // First round: exactly the cached UIDs below the window are listed. 2 is gone, 4 is
        // unread now.
        let (summary, seen) = sync_against(
            &backend,
            &store,
            &folder,
            PLAIN,
            vec![
                select,
                WINDOW_8_TO_10,
                "* 1 FETCH (UID 1 FLAGS (\\Seen))\r\n* 3 FETCH (UID 4 FLAGS ())\r\n* 4 FETCH (UID 5 FLAGS (\\Seen))\r\n",
            ],
        );
        assert_eq!(
            seen,
            [
                "SELECT \"INBOX\"",
                "FETCH 7:9 (UID FLAGS)",
                "UID FETCH 1:2,4:5 (FLAGS)"
            ]
        );
        assert_eq!(summary.updated, 2);
        let flags = cached_flags(&store, &folder);
        assert_eq!(flags.len(), 6);
        assert_eq!(flags[1], ("4".into(), true, false));
        let listed_at = store.folder_flag_sync(&folder.id).unwrap().flags_synced_at;
        assert!(listed_at.is_some());

        // The next IDLE wake-up a moment later: no listing again.
        let (_, seen) = sync_against(
            &backend,
            &store,
            &folder,
            PLAIN,
            vec![select, WINDOW_8_TO_10],
        );
        assert_eq!(seen.len(), 2, "{seen:?}");

        // Between listings a removal still shows in EXISTS: the cached UIDs are checked.
        let (_, seen) = sync_against(
            &backend,
            &store,
            &folder,
            PLAIN,
            vec![
                "* 8 EXISTS\r\n* OK [UIDVALIDITY 7] ok\r\n* OK [UIDNEXT 11] ok\r\n",
                "* 6 FETCH (UID 8 FLAGS (\\Seen))\r\n* 7 FETCH (UID 9 FLAGS (\\Seen))\r\n* 8 FETCH (UID 10 FLAGS (\\Seen))\r\n",
                "* SEARCH 1 4\r\n",
            ],
        );
        assert_eq!(seen[2], "UID SEARCH UID 1,4:5 NOT DELETED");
        assert_eq!(cached_flags(&store, &folder).len(), 5, "UID 5 is gone");
        assert_eq!(
            store.folder_flag_sync(&folder.id).unwrap().flags_synced_at,
            listed_at,
            "a search is not a flag listing"
        );

        // Ten minutes later, or when the folder is known to have changed, flags are listed
        // again.
        let select = "* 8 EXISTS\r\n* OK [UIDVALIDITY 7] ok\r\n* OK [UIDNEXT 11] ok\r\n";
        let window = "* 6 FETCH (UID 8 FLAGS (\\Seen))\r\n* 7 FETCH (UID 9 FLAGS (\\Seen))\r\n* 8 FETCH (UID 10 FLAGS (\\Seen))\r\n";
        let listing =
            "* 1 FETCH (UID 1 FLAGS (\\Seen \\Flagged))\r\n* 2 FETCH (UID 4 FLAGS ())\r\n";
        let due = FlagSyncMode {
            condstore: false,
            flags_due: true,
        };
        let (_, seen) = sync_against(
            &backend,
            &store,
            &folder,
            due,
            vec![select, window, listing],
        );
        assert_eq!(seen[2], "UID FETCH 1,4 (FLAGS)");
        assert_eq!(cached_flags(&store, &folder)[0], ("1".into(), false, true));

        let mut state = store.folder_flag_sync(&folder.id).unwrap();
        state.flags_synced_at = Some(chrono::Utc::now().timestamp() - FULL_FLAG_SYNC_SECS - 1);
        store.set_folder_flag_sync(&folder.id, &state).unwrap();
        let (_, seen) = sync_against(
            &backend,
            &store,
            &folder,
            PLAIN,
            vec![
                select,
                window,
                "* 1 FETCH (UID 1 FLAGS (\\Seen))\r\n* 2 FETCH (UID 4 FLAGS ())\r\n",
            ],
        );
        assert_eq!(seen[2], "UID FETCH 1,4 (FLAGS)");
        assert_eq!(cached_flags(&store, &folder)[0], ("1".into(), false, false));
    }

    #[test]
    fn a_new_uidvalidity_forgets_the_old_mod_sequence() {
        let (backend, store, folder) = cached_inbox(&[1, 2, 3, 4, 5]);
        cache_mail(&store, &folder, "LOCAL-1");
        store
            .set_folder_flag_sync(
                &folder.id,
                &FolderFlagSync {
                    highest_modseq: Some(900),
                    exists: Some(5),
                    uid_next: Some(6),
                    flags_synced_at: Some(1),
                },
            )
            .unwrap();
        // The folder was recreated: UIDs start over, and so do mod-sequences. Its one mail
        // is flagged \Deleted, so there is nothing to download here.
        let (_, seen) = sync_against(
            &backend,
            &store,
            &folder,
            CONDSTORE,
            vec![
                "* 1 EXISTS\r\n* OK [UIDVALIDITY 8] ok\r\n* OK [UIDNEXT 2] ok\r\n* OK [HIGHESTMODSEQ 5] ok\r\n",
                "* 1 FETCH (UID 1 FLAGS (\\Deleted))\r\n",
            ],
        );
        assert_eq!(
            seen,
            ["SELECT \"INBOX\" (CONDSTORE)", "FETCH 1:1 (UID FLAGS)"]
        );
        let left: Vec<String> = cached_flags(&store, &folder)
            .into_iter()
            .map(|(u, ..)| u)
            .collect();
        assert_eq!(
            left,
            ["LOCAL-1"],
            "only the mail that is kept locally stays"
        );
        assert_eq!(store.folder_uid_validity(&folder.id).unwrap(), Some(8));
        let state = store.folder_flag_sync(&folder.id).unwrap();
        assert_eq!(
            (state.highest_modseq, state.exists, state.uid_next),
            (Some(5), Some(1), Some(2))
        );
    }

    #[test]
    fn select_answers_uid_sets_and_removal_arithmetic() {
        assert_eq!(
            parse_select(
                b"* 172 EXISTS\r\n* 1 RECENT\r\n* OK [UNSEEN 12] first unseen\r\n* OK [UIDVALIDITY 3857529045] UIDs valid\r\n* OK [UIDNEXT 4392] Predicted next UID\r\n* FLAGS (\\Answered \\Seen)\r\n* OK [PERMANENTFLAGS (\\Deleted \\Seen \\*)] Limited\r\n* OK [HIGHESTMODSEQ 715194045007] Highest\r\n"
            ),
            Selected {
                exists: 172,
                uid_validity: Some(3857529045),
                uid_next: Some(4392),
                highest_modseq: Some(715194045007),
            }
        );
        let no_modseq =
            parse_select(b"* 3 EXISTS\r\n* OK [UIDVALIDITY 1] ok\r\n* OK [NOMODSEQ] Sorry\r\n");
        assert_eq!((no_modseq.exists, no_modseq.highest_modseq), (3, None));

        assert_eq!(uid_sets(&[]), Vec::<String>::new());
        assert_eq!(uid_sets(&[1, 2, 3, 7, 9, 10]), ["1:3,7,9:10"]);
        let many: Vec<u32> = (1..=1200).collect();
        assert_eq!(uid_sets(&many), ["1:500", "501:1000", "1001:1200"]);
        let sparse: Vec<u32> = (1..=1200).map(|n| n * 2).collect();
        let sets = uid_sets(&sparse);
        assert!(sets.iter().all(|s| s.len() <= MAX_SET_LEN + 12), "{sets:?}");
        let listed: Vec<u32> = sets
            .iter()
            .flat_map(|s| s.split(','))
            .map(|u| u.parse().unwrap())
            .collect();
        assert_eq!(listed, sparse);

        let prev = FolderFlagSync {
            highest_modseq: None,
            exists: Some(100),
            uid_next: Some(500),
            flags_synced_at: None,
        };
        let now = |exists, uid_next| Selected {
            exists,
            uid_validity: Some(1),
            uid_next: Some(uid_next),
            highest_modseq: None,
        };
        let window = |uids: &'static [u32]| Window {
            min_uid: uids[0],
            uids,
        };
        assert!(!mails_were_removed(
            &prev,
            &now(100, 500),
            &window(&[490, 495, 499])
        ));
        assert!(mails_were_removed(
            &prev,
            &now(99, 500),
            &window(&[490, 495, 499])
        ));
        // Two arrived: 102 mails means none left, 101 means one did.
        assert!(!mails_were_removed(
            &prev,
            &now(102, 502),
            &window(&[499, 500, 501])
        ));
        assert!(mails_were_removed(
            &prev,
            &now(101, 502),
            &window(&[499, 500, 501])
        ));
        // More new mail than the window shows, or no earlier round: not known, so check.
        assert!(mails_were_removed(
            &prev,
            &now(110, 510),
            &window(&[507, 508, 509])
        ));
        assert!(mails_were_removed(
            &FolderFlagSync::default(),
            &now(100, 500),
            &window(&[499])
        ));
    }

    #[test]
    fn status_answers_become_a_change_key() {
        let attrs = [
            StatusAttribute::Messages(10),
            StatusAttribute::UidNext(11),
            StatusAttribute::UidValidity(1408806928),
            StatusAttribute::Unseen(2),
        ];
        assert_eq!(
            status_key_from(&attrs).as_deref(),
            Some("10:11:2:v1408806928")
        );
        // Read elsewhere: same mails, other key.
        let read = [
            StatusAttribute::Messages(10),
            StatusAttribute::UidNext(11),
            StatusAttribute::Unseen(1),
        ];
        assert_eq!(status_key_from(&read).as_deref(), Some("10:11:1"));
        // With CONDSTORE the mod-sequence is part of it: a flag set elsewhere changes the key.
        let flagged = [
            StatusAttribute::Messages(10),
            StatusAttribute::UidNext(11),
            StatusAttribute::Unseen(1),
            StatusAttribute::HighestModSeq(77),
        ];
        assert_eq!(status_key_from(&flagged).as_deref(), Some("10:11:1:77"));
        // An answer without a message count says nothing: the folder is synced.
        assert_eq!(status_key_from(&[StatusAttribute::UidNext(11)]), None);
        assert_eq!(status_key_from(&[]), None);
    }

    #[test]
    fn quotes_imap_search_strings() {
        assert_eq!(imap_quote("Rechnung"), "\"Rechnung\"");
        assert_eq!(imap_quote("a\"b\\c"), "\"a\\\"b\\\\c\"");
        assert_eq!(imap_quote("x\ny"), "\"x y\"");
    }

    #[test]
    fn decodes_modified_utf7_folder_names() {
        assert_eq!(decode_modified_utf7("INBOX"), "INBOX");
        assert_eq!(decode_modified_utf7("Entw&APw-rfe"), "Entwürfe");
        assert_eq!(
            decode_modified_utf7("Gel&APY-schte Elemente"),
            "Gelöschte Elemente"
        );
        assert_eq!(decode_modified_utf7("Tom &- Jerry"), "Tom & Jerry");
        assert_eq!(decode_modified_utf7("&ZeVnLIqe-"), "日本語");
        assert_eq!(decode_modified_utf7("broken&xyz"), "broken&xyz");
    }

    #[test]
    fn xoauth2_sasl_payload_matches_rfc7628() {
        let auth = XOAuth2Auth {
            user: "alice@gmail.com".into(),
            access_token: "ya29.test-token".into(),
        };
        assert_eq!(
            auth.response_string(),
            "user=alice@gmail.com\x01auth=Bearer ya29.test-token\x01\x01"
        );
    }
}
