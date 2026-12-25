use std::collections::{HashMap, HashSet, VecDeque};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use tracing::{info, warn};
use vexel_mail_core::backend::mail_arrives_in;
use vexel_mail_core::i18n::{t, tf, tn, tnf};
use vexel_mail_core::{
    delete_token_bundle, fetch_profile, is_transient_send_error, login_pkce_loopback,
    poll_device_code, save_token_bundle, start_device_code, AccountConfig, AppConfig,
    AutoReplySettings, AutoReplyStatus, CalendarEvent, Contact, ContactSource, CredentialStore,
    DavClient, EventResponseStatus, FlagChange, Folder, FolderRole, GraphBackend, ImapBackend,
    MailStore, Message, NewEventDraft, OAuthTokenBundle, OutboxItem, OutboxKind, OutgoingDraft,
    ProtocolKind, RecurrenceRule, SecretStorageKind, SyncSummary,
};

use crate::waker::Waker;

/// Mails per folder that one "Ältere laden" click fetches from the server.
const LOAD_OLDER_BATCH: usize = 50;

#[derive(Debug)]
pub enum WorkerCmd {
    SyncAll,
    SyncAccount(String),
    SyncFolder {
        account_id: String,
        folder_id: String,
    },
    /// Fetch mails older than the oldest cached one in these folders ("Ältere laden").
    LoadOlder {
        folder_ids: Vec<String>,
    },
    /// Full-text search on the servers of all accounts; hits are cached for the local search.
    SearchServer {
        query: String,
    },
    SendDraft(OutgoingDraft),
    /// Send the mail the window parked in the outbox for its undo window (outbox id `id`).
    /// It stays there until it is really sent, so closing the window or a crash mid-send
    /// cannot lose it.
    SendParked {
        id: String,
        claimed_until: chrono::DateTime<chrono::Utc>,
        draft: OutgoingDraft,
    },
    /// Put an unfinished mail into the account's Drafts folder on the server. The window has
    /// already stored it in the local one (`local_id`); that copy goes once the server has it.
    SaveDraft {
        draft: OutgoingDraft,
        local_id: String,
    },
    /// Send what is due in the outbox. `force` ("Jetzt senden", back online) also retries
    /// offline failures early; scheduled mails still wait for their time.
    FlushOutbox {
        force: bool,
        /// Report a still-failing connection (only when the user asked to send now).
        report: bool,
    },
    /// Send one outbox mail now, scheduled or held ones included.
    OutboxSendItem {
        id: String,
    },
    /// Hand a mail from the outbox back for editing (as `SendFailed`); it is held there until
    /// compose has it.
    OutboxTake {
        id: String,
    },
    OutboxDelete {
        id: String,
    },
    /// Send the read and flagged states the store has noted for an account's server.
    SendFlags {
        account_id: String,
    },
    /// Server side of moves already applied to the local cache (delete, archive, move).
    MoveMessages(Vec<PendingMove>),
    CreateFolder {
        account_id: String,
        name: String,
    },
    /// Read the out-of-office settings (Microsoft 365) → `AutoReplyLoaded`.
    LoadAutoReply {
        account_id: String,
    },
    SaveAutoReply {
        account_id: String,
        settings: AutoReplySettings,
    },
    RenameFolder {
        folder_id: String,
        new_name: String,
    },
    DeleteFolder {
        folder_id: String,
    },
    AddImapAccount {
        cfg: AccountConfig,
        password: String,
    },
    StartM365PkceLogin {
        tenant_id: String,
        client_id: String,
    },
    StartM365DeviceCodeLogin {
        tenant_id: String,
        client_id: String,
    },
    SyncCalendarAndContacts,
    CreateEvent(NewEventDraft),
    /// An edit of `original` (as cached) to write back.
    UpdateEvent {
        original: Box<CalendarEvent>,
        draft: NewEventDraft,
    },
    DeleteEvent(Box<CalendarEvent>),
    RespondEvent {
        account_id: String,
        event_id: String,
        remote_id: String,
        status: EventResponseStatus,
    },
    SaveContact(Contact),
    DeleteContact(String),
    RemoveAccount(String),
    SaveAccountSettings {
        account_id: String,
        name: String,
        sender_name: Option<String>,
        color: Option<String>,
        signature: Option<String>,
        reply_to: Option<String>,
        signature_html_file: Option<String>,
        crypto: Option<String>,
        caldav_url: Option<String>,
        carddav_url: Option<String>,
    },
    CancelOAuthLogin,
    /// Posted by the OAuth helper thread when a browser/device-code login ended.
    FinishM365Login {
        tenant_id: String,
        client_id: String,
        result: std::result::Result<OAuthTokenBundle, String>,
    },
    Shutdown,
}

#[derive(Debug)]
pub enum WorkerEvent {
    SyncStarted(String),
    SyncFinished {
        summary: String,
        /// Unread mails that have just arrived, for the notification.
        new_mail: usize,
    },
    MailSent(String),
    ParkedUnavailable(String),
    AutoReplyLoaded {
        account_id: String,
        settings: AutoReplySettings,
    },
    /// Sending failed: the draft comes back so the UI can reopen it instead of losing it.
    SendFailed {
        /// Where the mail waits (held) in the outbox until it is reopened, so it survives when
        /// that never happens. `None` only if it could not be stored.
        outbox_id: Option<String>,
        draft: Box<OutgoingDraft>,
        error: String,
        /// For a scheduled mail taken back for editing: when it was due.
        send_at: Option<chrono::DateTime<chrono::Utc>>,
    },
    /// The server rejected an outbox mail; it stays there until edited or deleted.
    OutboxHeld {
        subject: String,
        error: String,
    },
    Info(String),
    M365AuthPrompt {
        url: String,
        code: Option<String>,
    },
    AccountAdded {
        cfg: Box<AccountConfig>,
        summary: String,
    },
    AccountRemoved(String),
    /// Something failed; the text goes to the status line. What an open dialog is waiting for
    /// has its own events below, so that a sync failing meanwhile does not end it.
    Error(String),
    /// The account being added could not be reached, signed in to or saved.
    AddAccountFailed(String),
    AutoReplyLoadFailed {
        account_id: String,
        error: String,
    },
    /// The server did not take a changed event: the input comes back so that the dialog can
    /// be opened with it again.
    EventNotSaved {
        original: Box<CalendarEvent>,
        draft: Box<NewEventDraft>,
        error: String,
    },
    /// The same for a changed contact.
    ContactNotSaved {
        contact: Box<Contact>,
        error: String,
    },
    /// The worker itself broke: whatever was being done will not be answered.
    WorkerFailed(String),
    StoreChanged,
    /// A saved event got a new cache id (its server key changed with the edit).
    EventIdChanged {
        old: String,
        new: String,
    },
    /// "Ältere Nachrichten laden" found nothing more in these folders on the server.
    OlderExhausted(Vec<String>),
}

/// One mail to move on the server; the local cache already shows it in the target folder.
#[derive(Debug, Clone)]
pub struct PendingMove {
    pub account_id: String,
    pub message_id: String,
    pub from_folder_id: String,
    pub from_remote: String,
    pub from_uid_validity: Option<u32>,
    pub to_folder_id: String,
    pub to_remote: String,
    /// The remote id as it was in the source folder (before the local move marked it
    /// `PENDING-`).
    pub remote_uid: String,
}

impl PendingMove {
    pub(crate) fn start(store: &MailStore, msg: Message, target: &Folder) -> Option<Self> {
        if msg.folder_id == target.id
            || msg.account_id != target.account_id
            || msg.remote_uid.starts_with("PENDING-")
        {
            return None;
        }
        if msg.remote_uid.starts_with("LOCAL-")
            || msg.account_protocol == ProtocolKind::ExchangeOnPrem
        {
            let _ = store.move_message_to_folder(&msg.id, &target.id);
            return None;
        }
        let (from_remote, from_uid_validity) = store.begin_remote_move(&msg, target).ok()?;
        Some(Self {
            account_id: msg.account_id,
            message_id: msg.id,
            from_folder_id: msg.folder_id,
            from_remote,
            from_uid_validity,
            to_folder_id: target.id.clone(),
            to_remote: target.remote_name.clone(),
            remote_uid: msg.remote_uid,
        })
    }
}

pub struct SyncWorker {
    cmd_tx: Sender<WorkerCmd>,
    evt_rx: Receiver<WorkerEvent>,
    /// The program is ending: carry out what is queued, but fetch nothing new.
    finishing: Arc<AtomicBool>,
    oauth_cancel: Arc<AtomicBool>,
    /// Mails fetched per folder; the settings change it while running.
    sync_limit: Arc<AtomicUsize>,
    /// Signalled when the worker thread has finished.
    done_rx: Receiver<()>,
}

impl SyncWorker {
    pub fn spawn(
        db_path: PathBuf,
        attachments_dir: PathBuf,
        initial_accounts: Vec<AccountConfig>,
        sync_limit: usize,
        waker: Option<Waker>,
    ) -> Self {
        let (cmd_tx, cmd_rx) = mpsc::channel::<WorkerCmd>();
        let (evt_tx, evt_rx) = mpsc::channel::<WorkerEvent>();
        let (done_tx, done_rx) = mpsc::channel::<()>();
        let finishing = Arc::new(AtomicBool::new(false));
        let oauth_cancel = Arc::new(AtomicBool::new(false));

        let idle_tx = cmd_tx.clone();
        let sync_limit = Arc::new(AtomicUsize::new(sync_limit));
        let sync_limit_clone = Arc::clone(&sync_limit);
        let finishing_clone = Arc::clone(&finishing);
        let oauth_cancel_clone = Arc::clone(&oauth_cancel);
        let waker_clone = waker.clone();
        // Read here: the caller may go on to change it while the thread starts.
        let open_draft = open_compose_draft();

        thread::Builder::new()
            .name("vexel-mail-sync".into())
            .spawn(move || {
                clean_up_attachments(&db_path, &attachments_dir, &open_draft);
                let mut watchers = Watchers::default();
                for acc in &initial_accounts {
                    watchers.start(acc, &idle_tx);
                }
                let mut accounts = initial_accounts;
                loop {
                    // A panic in backend code must not silently end all syncing/sending for
                    // the rest of the session: report it and restart the loop.
                    let res = catch_unwind(AssertUnwindSafe(|| {
                        run_worker_loop(
                            &db_path,
                            &attachments_dir,
                            accounts.clone(),
                            &sync_limit_clone,
                            &cmd_rx,
                            &idle_tx,
                            &evt_tx,
                            &oauth_cancel_clone,
                            &finishing_clone,
                            &mut watchers,
                            waker_clone.as_ref(),
                        )
                    }));
                    if res.is_ok() {
                        break;
                    }
                    warn!("sync worker panicked, restarting");
                    let _ = evt_tx.send(WorkerEvent::WorkerFailed(t("mail.worker.restarted")));
                    if let Some(w) = &waker_clone {
                        w.wake();
                    }
                    accounts = AppConfig::load_or_default().accounts;
                    thread::sleep(Duration::from_secs(1));
                }
                watchers.stop_all();
                let _ = done_tx.send(());
            })
            .expect("failed to spawn sync worker thread");

        Self {
            cmd_tx,
            evt_rx,
            finishing,
            oauth_cancel,
            sync_limit,
            done_rx,
        }
    }

    /// Applies from the next sync on.
    pub fn set_sync_limit(&self, limit: usize) {
        self.sync_limit.store(limit, Ordering::Relaxed);
    }

    pub fn send(&self, cmd: WorkerCmd) {
        match cmd {
            WorkerCmd::CancelOAuthLogin => self.oauth_cancel.store(true, Ordering::Relaxed),
            // Reset here (not in the worker): a cancel issued before the worker picked the
            // login up must not be overwritten.
            WorkerCmd::StartM365PkceLogin { .. } | WorkerCmd::StartM365DeviceCodeLogin { .. } => {
                self.oauth_cancel.store(false, Ordering::Relaxed)
            }
            _ => {}
        }
        let _ = self.cmd_tx.send(cmd);
    }

    pub fn poll_events(&self) -> Vec<WorkerEvent> {
        let mut out = Vec::new();
        while let Ok(ev) = self.evt_rx.try_recv() {
            out.push(ev);
        }
        out
    }

    /// Ends the worker once everything queued so far is carried out (mails to send, drafts,
    /// moves, changed events, contacts and settings), waiting at most `timeout` for that.
    /// Syncs still queued are left out: the next start does them again.
    pub fn shutdown_after_queued(&self, timeout: Duration) {
        self.oauth_cancel.store(true, Ordering::Relaxed);
        self.finishing.store(true, Ordering::Relaxed);
        // Wakes the worker if it is waiting for something to do.
        let _ = self.cmd_tx.send(WorkerCmd::Shutdown);
        let _ = self.done_rx.recv_timeout(timeout);
    }
}

/// The mail in the open compose window as text (its autosave), so its files are not taken for
/// unused.
fn open_compose_draft() -> Vec<String> {
    std::fs::read_to_string(crate::app::compose_autosave_path())
        .into_iter()
        .collect()
}

/// Deletes attachments whose mail is gone, once per start. Not for a cache in another place
/// (`--db`): it does not know the mails the attachment directory belongs to.
fn clean_up_attachments(db_path: &Path, attachments_dir: &Path, in_use: &[String]) {
    if db_path.file_name() != Some("cache.db".as_ref())
        || db_path.parent() != attachments_dir.parent()
    {
        return;
    }
    let min_age = Duration::from_secs(3600);
    let removed = MailStore::open(db_path).and_then(|store| {
        let outbox = attachments_dir.with_file_name("outbox");
        let copies = store.remove_unused_outbox_files(&outbox, in_use, min_age)?;
        let own = store.remove_unused_attachments(attachments_dir, None, in_use, min_age)?;
        Ok(copies + own)
    });
    match removed {
        Ok(0) => {}
        Ok(removed) => info!(removed, "removed attachments of mails that are gone"),
        Err(err) => warn!(error = %err, "could not clean up old attachments"),
    }
}

/// Drops everything cached of an account, its downloaded attachments included.
pub(crate) fn remove_cached_account(store: &MailStore, attachments_dir: &Path, account_id: &str) {
    let removed = store.remove_account(account_id).and_then(|()| {
        store.remove_unused_attachments(
            attachments_dir,
            Some(account_id),
            &open_compose_draft(),
            Duration::ZERO,
        )
    });
    if let Err(err) = removed {
        warn!(account = %account_id, error = %err, "could not remove everything of the account");
    }
}

/// Per-account push watcher threads (IMAP IDLE / Graph poll), each with its own stop flag so
/// removing or re-adding an account never leaves a stray or duplicate watcher behind.
#[derive(Default)]
struct Watchers {
    stops: HashMap<String, Arc<AtomicBool>>,
}

impl Watchers {
    /// (Re)starts the watcher for an account; an existing one is stopped first, as it may run
    /// with outdated settings.
    fn start(&mut self, cfg: &AccountConfig, cmd_tx: &Sender<WorkerCmd>) {
        self.stop(&cfg.id);
        let stop = Arc::new(AtomicBool::new(false));
        self.stops.insert(cfg.id.clone(), Arc::clone(&stop));
        spawn_push_watcher(cfg.clone(), cmd_tx.clone(), stop);
    }

    fn stop(&mut self, account_id: &str) {
        if let Some(flag) = self.stops.remove(account_id) {
            flag.store(true, Ordering::Relaxed);
        }
    }

    fn stop_all(&mut self) {
        for (_, flag) in self.stops.drain() {
            flag.store(true, Ordering::Relaxed);
        }
    }
}

fn spawn_push_watcher(cfg: AccountConfig, cmd_tx: Sender<WorkerCmd>, stop: Arc<AtomicBool>) {
    let acc_id = cfg.id.clone();
    match cfg.protocol {
        ProtocolKind::Imap => {
            let _ = thread::Builder::new()
                .name(format!("imap-idle-{acc_id}"))
                .spawn(move || {
                    let secrets = CredentialStore::new();
                    ImapBackend::run_idle_loop(cfg, secrets, stop, move |id| {
                        let _ = cmd_tx.send(WorkerCmd::SyncAccount(id.to_string()));
                    });
                });
        }
        ProtocolKind::Exchange365 => {
            // Lightweight Graph Delta-Sync poll loop (every 45s)
            let _ = thread::Builder::new()
                .name(format!("m365-delta-{acc_id}"))
                .spawn(move || {
                    while !stop.load(Ordering::Relaxed) {
                        for _ in 0..180 {
                            if stop.load(Ordering::Relaxed) {
                                return;
                            }
                            thread::sleep(Duration::from_millis(250));
                        }
                        if cmd_tx.send(WorkerCmd::SyncAccount(acc_id.clone())).is_err() {
                            break;
                        }
                    }
                });
        }
        ProtocolKind::ExchangeOnPrem => {}
    }
}

/// Messages that only exist locally (`LOCAL-`) or whose server-side move is still in flight
/// (`PENDING-`, old id no longer valid) must not be addressed on the server.
fn is_local_only_uid(remote_uid: &str) -> bool {
    remote_uid.starts_with("LOCAL-") || remote_uid.starts_with("PENDING-")
}

fn slugify_m365_id(email: &str) -> String {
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

/// Removes queued commands that the command about to run makes redundant: IDLE events, the
/// 45 s M365 poll and the app's own actions can queue many identical syncs while one runs.
fn coalesce_pending(cmd: &WorkerCmd, pending: &mut VecDeque<WorkerCmd>) {
    match cmd {
        WorkerCmd::SyncAll => {
            pending.retain(|c| !matches!(c, WorkerCmd::SyncAll | WorkerCmd::SyncAccount(_)))
        }
        WorkerCmd::SyncAccount(id) => {
            pending.retain(|c| !matches!(c, WorkerCmd::SyncAccount(other) if other == id))
        }
        WorkerCmd::SyncFolder {
            account_id,
            folder_id,
        } => pending.retain(|c| {
            !matches!(c, WorkerCmd::SyncFolder { account_id: a, folder_id: f }
                if a == account_id && f == folder_id)
        }),
        WorkerCmd::SendFlags { account_id } => pending
            .retain(|c| !matches!(c, WorkerCmd::SendFlags { account_id: a } if a == account_id)),
        _ => {}
    }
}

/// Sends what the user has marked read, unread or flagged to the account's server, as far as
/// it does not have it yet. Comes before every sync, so that this brings back what is on the
/// screen. What could not be sent stays noted for the next time, and no sync overwrites it: so
/// a server that chokes on a flag must not keep new mail away.
fn send_unsent_flags(store: &MailStore, secrets: &CredentialStore, acc: &AccountConfig) {
    let sent = store
        .unsent_flags(&acc.id)
        .and_then(|changes| send_flags(store, secrets, acc, &changes));
    if let Err(err) = sent {
        warn!(account = %acc.id, error = %err, "flags not sent");
    }
}

fn send_flags(
    store: &MailStore,
    secrets: &CredentialStore,
    acc: &AccountConfig,
    changes: &[FlagChange],
) -> vexel_mail_core::Result<()> {
    if changes.is_empty() {
        return Ok(());
    }
    match acc.protocol {
        ProtocolKind::Imap => ImapBackend::from_config(acc, secrets)?.send_flags(store, changes),
        ProtocolKind::Exchange365 => {
            GraphBackend::from_config(acc, secrets)?.send_flags(store, changes)
        }
        ProtocolKind::ExchangeOnPrem => Ok(()),
    }
}

/// Commands that only fetch something to show: pointless when the program is ending.
fn only_fetches(cmd: &WorkerCmd) -> bool {
    matches!(
        cmd,
        WorkerCmd::SyncAll
            | WorkerCmd::SyncAccount(_)
            | WorkerCmd::SyncFolder { .. }
            | WorkerCmd::LoadOlder { .. }
            | WorkerCmd::SearchServer { .. }
            | WorkerCmd::SyncCalendarAndContacts
            | WorkerCmd::LoadAutoReply { .. }
    )
}

/// Looks up an account, re-reading the config if it is unknown (e.g. added via the CLI while
/// the app runs); newly found accounts also get their push watcher.
fn find_account(
    accounts: &mut Vec<AccountConfig>,
    account_id: &str,
    watchers: &mut Watchers,
    self_cmd_tx: &Sender<WorkerCmd>,
) -> Option<AccountConfig> {
    if let Some(acc) = accounts.iter().find(|a| a.id == account_id) {
        return Some(acc.clone());
    }
    let acc = AppConfig::load_or_default()
        .accounts
        .into_iter()
        .find(|a| a.id == account_id)?;
    accounts.push(acc.clone());
    watchers.start(&acc, self_cmd_tx);
    Some(acc)
}

#[allow(clippy::too_many_arguments)]
fn run_worker_loop(
    db_path: &Path,
    attachments_dir: &Path,
    mut accounts: Vec<AccountConfig>,
    sync_limit_cell: &AtomicUsize,
    cmd_rx: &Receiver<WorkerCmd>,
    self_cmd_tx: &Sender<WorkerCmd>,
    evt_tx: &Sender<WorkerEvent>,
    oauth_cancel: &Arc<AtomicBool>,
    finishing: &AtomicBool,
    watchers: &mut Watchers,
    waker: Option<&Waker>,
) {
    let emit = |ev: WorkerEvent| {
        let _ = evt_tx.send(ev);
        if let Some(w) = waker {
            w.wake();
        }
    };

    let Ok(store) = MailStore::open(db_path) else {
        emit(WorkerEvent::WorkerFailed(t(
            "mail.worker.cache_open_failed",
        )));
        return;
    };
    let secrets = CredentialStore::new();
    let attachments_dir = attachments_dir.to_path_buf();
    let mut pending: VecDeque<WorkerCmd> = VecDeque::new();
    let mut uploaded = UploadedDrafts::new(&attachments_dir);
    let mut moved_in = MovedIn::default();

    loop {
        if pending.is_empty() {
            // Commands can queue others (a rule moves a mail), so the end is an empty queue,
            // not the `Shutdown` in it.
            let next = if finishing.load(Ordering::Relaxed) {
                cmd_rx.try_recv().ok()
            } else {
                cmd_rx.recv().ok()
            };
            match next {
                Some(cmd) => pending.push_back(cmd),
                None => break,
            }
        }
        while let Ok(cmd) = cmd_rx.try_recv() {
            pending.push_back(cmd);
        }
        let Some(cmd) = pending.pop_front() else {
            continue;
        };
        if finishing.load(Ordering::Relaxed) && only_fetches(&cmd) {
            continue;
        }
        coalesce_pending(&cmd, &mut pending);
        // Changed in the settings while running.
        let sync_limit = sync_limit_cell.load(Ordering::Relaxed).max(10);

        match cmd {
            // `finishing` is set: the loop ends when the queue is empty.
            WorkerCmd::Shutdown => {}
            WorkerCmd::CancelOAuthLogin => {
                oauth_cancel.store(true, Ordering::Relaxed);
            }

            WorkerCmd::SyncAll => {
                let syncable: Vec<AccountConfig> = accounts
                    .iter()
                    .filter(|a| {
                        matches!(a.protocol, ProtocolKind::Imap | ProtocolKind::Exchange365)
                    })
                    .cloned()
                    .collect();
                if syncable.is_empty() {
                    emit(WorkerEvent::SyncFinished {
                        summary: t("mail.worker.sync.nothing_to_sync"),
                        new_mail: 0,
                    });
                    continue;
                }
                emit(WorkerEvent::SyncStarted(tn(
                    "mail.worker.sync.accounts",
                    syncable.len(),
                )));
                let mut total_fetched = 0usize;
                let mut total_updated = 0usize;
                let mut new_mail = 0usize;
                let mut run = SyncRun::default();
                let mut unreachable: HashSet<&str> = HashSet::new();
                for acc in &syncable {
                    send_unsent_flags(&store, &secrets, acc);
                    let res = match acc.protocol {
                        ProtocolKind::Imap => ImapBackend::from_config(acc, &secrets)
                            .and_then(|b| b.sync_account(&store, &attachments_dir, sync_limit)),
                        ProtocolKind::Exchange365 => GraphBackend::from_config(acc, &secrets)
                            .and_then(|b| b.sync_account(&store, &attachments_dir, sync_limit)),
                        ProtocolKind::ExchangeOnPrem => Ok(SyncSummary::default()),
                    };
                    match res {
                        Ok(s) => {
                            run.reached = true;
                            total_fetched += s.fetched;
                            total_updated += s.updated;
                            new_mail += moved_in.settle_account(&acc.id, s.new_mail);
                        }
                        Err(err) => {
                            warn!(account = %acc.id, error = %err, "account sync failed");
                            unreachable.insert(&acc.id);
                            run.errors.push(format!("{}: {err}", acc.email));
                        }
                    }
                }
                let _ = store.harvest_contacts_from_messages();
                apply_local_mail_rules(&store, self_cmd_tx);
                for acc in &syncable {
                    // Missing permissions for calendar and contacts are only pointed out when
                    // the user syncs those.
                    let dav = sync_calendar_and_contacts(&store, &secrets, acc);
                    // An unreachable account needs no second error.
                    if !unreachable.contains(acc.id.as_str()) {
                        let named = |err| format!("{}: {err}", acc.email);
                        run.errors.extend(dav.errors.into_iter().map(named));
                    }
                }
                let updated = total_updated.to_string();
                let text = if run.errors.is_empty() {
                    "mail.worker.sync.done"
                } else {
                    "mail.worker.sync.done_partly"
                };
                run.finish(
                    &emit,
                    tnf(text, total_fetched, &[("updated", &updated)]),
                    total_fetched + total_updated > 0,
                    new_mail,
                );
            }

            WorkerCmd::SyncAccount(acc_id) => {
                let Some(acc) = accounts.iter().find(|a| a.id == acc_id).cloned() else {
                    continue;
                };
                let res = match acc.protocol {
                    ProtocolKind::Imap => {
                        emit(WorkerEvent::SyncStarted(tf(
                            "mail.worker.sync.account",
                            &[("email", &acc.email)],
                        )));
                        send_unsent_flags(&store, &secrets, &acc);
                        ImapBackend::from_config(&acc, &secrets)
                            .and_then(|b| b.sync_account(&store, &attachments_dir, sync_limit))
                    }
                    ProtocolKind::Exchange365 => {
                        emit(WorkerEvent::SyncStarted(tf(
                            "mail.worker.sync.account_delta",
                            &[("email", &acc.email)],
                        )));
                        send_unsent_flags(&store, &secrets, &acc);
                        GraphBackend::from_config(&acc, &secrets)
                            .and_then(|b| b.sync_account(&store, &attachments_dir, sync_limit))
                    }
                    ProtocolKind::ExchangeOnPrem => continue,
                };
                match res {
                    Ok(s) => {
                        let _ = store.harvest_contacts_from_messages();
                        apply_local_mail_rules(&store, self_cmd_tx);
                        emit(WorkerEvent::SyncFinished {
                            summary: tnf(
                                "mail.worker.sync.account_done",
                                s.fetched,
                                &[("email", &acc.email), ("updated", &s.updated.to_string())],
                            ),
                            new_mail: moved_in.settle_account(&acc.id, s.new_mail),
                        });
                    }
                    Err(err) => {
                        emit(WorkerEvent::Error(format!("{}: {err}", acc.email)));
                    }
                }
            }

            WorkerCmd::SyncFolder {
                account_id,
                folder_id,
            } => {
                let Some(acc) = accounts.iter().find(|a| a.id == account_id).cloned() else {
                    continue;
                };
                let Ok(Some(folder)) = store.folder_by_id(&folder_id) else {
                    continue;
                };
                emit(WorkerEvent::SyncStarted(tf(
                    "mail.worker.sync.folder",
                    &[("folder", &folder.display_name())],
                )));
                send_unsent_flags(&store, &secrets, &acc);
                let res = match acc.protocol {
                    ProtocolKind::Imap => ImapBackend::from_config(&acc, &secrets).and_then(|b| {
                        b.sync_single_folder(&store, &attachments_dir, &folder, sync_limit)
                    }),
                    ProtocolKind::Exchange365 => GraphBackend::from_config(&acc, &secrets)
                        .and_then(|b| b.sync_folder(&store, &attachments_dir, &folder, sync_limit)),
                    ProtocolKind::ExchangeOnPrem => Ok(SyncSummary::default()),
                };
                match res {
                    Ok(s) => {
                        emit(WorkerEvent::SyncFinished {
                            summary: tnf(
                                "mail.worker.sync.folder_done",
                                s.fetched,
                                &[("folder", &folder.display_name())],
                            ),
                            new_mail: moved_in.settle_folder(&folder.id, s.new_mail),
                        });
                    }
                    Err(err) => {
                        emit(WorkerEvent::Error(format!(
                            "{}: {err}",
                            folder.display_name()
                        )));
                    }
                }
            }

            WorkerCmd::LoadOlder { folder_ids } => {
                emit(WorkerEvent::SyncStarted(t("mail.worker.sync.older")));
                let mut total = 0usize;
                let mut run = SyncRun::default();
                for folder_id in &folder_ids {
                    let Ok(Some(folder)) = store.folder_by_id(folder_id) else {
                        continue;
                    };
                    let Some(acc) = accounts.iter().find(|a| a.id == folder.account_id).cloned()
                    else {
                        continue;
                    };
                    let res = match acc.protocol {
                        ProtocolKind::Imap => {
                            ImapBackend::from_config(&acc, &secrets).and_then(|b| {
                                b.load_older(&store, &attachments_dir, &folder, LOAD_OLDER_BATCH)
                            })
                        }
                        ProtocolKind::Exchange365 => GraphBackend::from_config(&acc, &secrets)
                            .and_then(|b| {
                                b.load_older(&store, &attachments_dir, &folder, LOAD_OLDER_BATCH)
                            }),
                        ProtocolKind::ExchangeOnPrem => continue,
                    };
                    match res {
                        Ok(s) => {
                            run.reached = true;
                            total += s.fetched;
                        }
                        Err(err) => {
                            warn!(folder = %folder.id, error = %err, "loading older mail failed");
                            run.errors.push(format!("{}: {err}", folder.display_name()));
                        }
                    }
                }
                if total == 0 && run.errors.is_empty() {
                    emit(WorkerEvent::OlderExhausted(folder_ids));
                }
                // `new_mail: 0`: old mail must not trigger a notification.
                let summary = tn("mail.worker.sync.older_done", total);
                run.finish(&emit, summary, total > 0, 0);
            }

            WorkerCmd::SearchServer { query } => {
                emit(WorkerEvent::SyncStarted(tf(
                    "mail.worker.search.started",
                    &[("query", &query)],
                )));
                let mut total = 0usize;
                let mut run = SyncRun::default();
                for acc in accounts.clone() {
                    let res = match acc.protocol {
                        ProtocolKind::Imap => ImapBackend::from_config(&acc, &secrets)
                            .and_then(|b| b.search_server(&store, &attachments_dir, &query, 30)),
                        ProtocolKind::Exchange365 => GraphBackend::from_config(&acc, &secrets)
                            .and_then(|b| b.search_server(&store, &attachments_dir, &query, 100)),
                        ProtocolKind::ExchangeOnPrem => continue,
                    };
                    match res {
                        Ok(s) => {
                            run.reached = true;
                            total += s.fetched;
                        }
                        Err(err) => {
                            warn!(account = %acc.id, error = %err, "search on the server failed");
                            run.errors.push(tf(
                                "mail.worker.search.failed",
                                &[("email", &acc.email), ("err", &err.to_string())],
                            ));
                        }
                    }
                }
                let summary = tnf("mail.worker.search.done", total, &[("query", &query)]);
                run.finish(&emit, summary, total > 0, 0);
            }

            WorkerCmd::SaveDraft { draft, local_id } => {
                // Deleted or already continued since: the newer version counts.
                let superseded = pending.iter().any(|c| continues_draft(c, &local_id));
                if superseded || matches!(store.saved_draft(&local_id), Ok(None)) {
                    if let Some(prev) = draft.draft_id.as_deref().filter(|_| superseded) {
                        uploaded.delete(&store, &accounts, &secrets, prev);
                    }
                    emit(WorkerEvent::StoreChanged);
                    continue;
                }
                let acc = find_account(&mut accounts, &draft.account_id, watchers, self_cmd_tx);
                let drafts_folder = store
                    .folder_by_role(&draft.account_id, FolderRole::Drafts)
                    .ok()
                    .flatten();
                let remote = match (&acc, &drafts_folder) {
                    // A mail meant to go out encrypted (e.g. the answer to an encrypted mail,
                    // quoting it) must not be put on the server in plain text.
                    _ if draft.encrypt => None,
                    (Some(acc), Some(folder)) => match acc.protocol {
                        ProtocolKind::Imap => {
                            Some(ImapBackend::from_config(acc, &secrets).and_then(|b| {
                                let thread = replied_thread(&store, &acc.id, Some(&b), &draft);
                                b.save_draft(
                                    &draft,
                                    &folder.remote_name,
                                    thread.as_ref().map(|(m, r)| (m.as_str(), r.as_str())),
                                )
                            }))
                        }
                        ProtocolKind::Exchange365 => {
                            Some(GraphBackend::from_config(acc, &secrets).and_then(|b| {
                                let reply_to = replied_remote_id(&store, &acc.id, &draft);
                                b.save_draft(&draft, reply_to.as_deref())
                            }))
                        }
                        ProtocolKind::ExchangeOnPrem => None,
                    },
                    _ => None,
                };
                let msg = match remote {
                    Some(Ok(key)) => {
                        if let Err(err) = store.note_server_draft(&draft.account_id, &key, &draft) {
                            warn!(error = %err, "could not note the saved draft");
                        }
                        let _ = store.delete_message(&local_id);
                        if let Some(folder) = drafts_folder {
                            let _ = self_cmd_tx.send(WorkerCmd::SyncFolder {
                                account_id: draft.account_id.clone(),
                                folder_id: folder.id,
                            });
                        }
                        uploaded.add(local_id, draft.account_id.clone(), key);
                        t("mail.worker.draft.saved")
                    }
                    // Server unreachable or no server: the local copy stays.
                    Some(Err(err)) => tf(
                        "mail.worker.draft.saved_local_only",
                        &[("err", &err.to_string())],
                    ),
                    None if draft.encrypt => t("mail.worker.draft.saved_local_encrypted"),
                    None => t("mail.worker.draft.saved_local"),
                };
                // The new copy replaces the version the compose window was opened from.
                if let Some(prev) = draft.draft_id.as_deref() {
                    uploaded.delete(&store, &accounts, &secrets, prev);
                }
                emit(WorkerEvent::StoreChanged);
                emit(WorkerEvent::Info(msg));
            }

            WorkerCmd::SendDraft(draft) => {
                match send_draft_now(
                    &store,
                    &mut accounts,
                    &secrets,
                    watchers,
                    self_cmd_tx,
                    &mut uploaded,
                    &emit,
                    &draft,
                    None,
                ) {
                    Ok(msg) => emit(WorkerEvent::MailSent(msg)),
                    Err(error) if is_transient_send_error(&error) => {
                        match queue_in_outbox(&store, &draft, &error) {
                            Ok(()) => emit(WorkerEvent::MailSent(t("mail.worker.outbox.queued"))),
                            Err(err) => {
                                let error = tf(
                                    "mail.worker.outbox.queue_failed",
                                    &[("error", &error), ("err", &err.to_string())],
                                );
                                emit(send_failed(&store, draft, error));
                            }
                        }
                    }
                    Err(error) => emit(send_failed(&store, draft, error)),
                }
            }

            WorkerCmd::SendParked {
                id,
                claimed_until,
                draft,
            } => {
                // The window claimed the mail when it parked it; take a fresh lease for the
                // send itself. Not ours anymore (deleted, or another process got it): skip.
                if !store
                    .outbox_renew_parked(&id, claimed_until, OUTBOX_CLAIM_LEASE)
                    .unwrap_or(false)
                {
                    emit(WorkerEvent::ParkedUnavailable(id));
                    continue;
                }
                let outcome = send_draft_now(
                    &store,
                    &mut accounts,
                    &secrets,
                    watchers,
                    self_cmd_tx,
                    &mut uploaded,
                    &emit,
                    &draft,
                    Some(&id),
                );
                settle_parked_send(&store, &emit, id, draft, outcome);
            }

            WorkerCmd::FlushOutbox { force, report } => {
                flush_outbox(
                    &store,
                    &mut accounts,
                    &secrets,
                    watchers,
                    self_cmd_tx,
                    &mut uploaded,
                    &emit,
                    |item, now| item.should_send(now, force),
                    report,
                );
            }

            WorkerCmd::OutboxSendItem { id } => {
                // This explicit action bypasses the schedule only after a
                // successful claim. A busy mail must keep its old schedule.
                flush_outbox(
                    &store,
                    &mut accounts,
                    &secrets,
                    watchers,
                    self_cmd_tx,
                    &mut uploaded,
                    &emit,
                    |item, _| item.id == id,
                    true,
                );
            }

            WorkerCmd::OutboxTake { id } => {
                // Back into compose for editing. Not while another process is sending it. It
                // stays here, held, until compose has it.
                let item = store
                    .outbox_list()
                    .unwrap_or_default()
                    .into_iter()
                    .find(|i| i.id == id);
                match item {
                    Some(item)
                        if store
                            .outbox_claim_current(&item, OUTBOX_CLAIM_LEASE)
                            .unwrap_or(false) =>
                    {
                        let error = t("mail.worker.outbox.taken");
                        let _ = store.outbox_hold(&id, &error);
                        let send_at =
                            (item.kind == OutboxKind::Scheduled).then_some(item.next_attempt_at);
                        emit(WorkerEvent::SendFailed {
                            outbox_id: Some(id),
                            draft: Box::new(item.draft),
                            error,
                            send_at,
                        });
                    }
                    Some(_) => emit(WorkerEvent::Info(t("mail.worker.outbox.busy"))),
                    None => {}
                }
                emit(WorkerEvent::StoreChanged);
            }

            WorkerCmd::OutboxDelete { id } => {
                if store.outbox_claim(&id, OUTBOX_CLAIM_LEASE).unwrap_or(false) {
                    let _ = store.outbox_remove(&id);
                    remove_outbox_files(&id);
                    emit(WorkerEvent::Info(t("mail.worker.outbox.deleted")));
                } else {
                    emit(WorkerEvent::Info(t("mail.worker.outbox.busy")));
                }
                emit(WorkerEvent::StoreChanged);
            }

            WorkerCmd::SendFlags { account_id } => {
                if let Some(acc) = accounts.iter().find(|a| a.id == account_id) {
                    send_unsent_flags(&store, &secrets, acc);
                }
            }

            WorkerCmd::LoadAutoReply { account_id } => {
                let res = accounts
                    .iter()
                    .find(|a| a.id == account_id && a.protocol == ProtocolKind::Exchange365)
                    .ok_or_else(|| {
                        vexel_mail_core::CoreError::Backend(t("mail.worker.auto_reply.m365_only"))
                    })
                    .and_then(|acc| GraphBackend::from_config(acc, &secrets))
                    .and_then(|b| b.get_auto_reply());
                match res {
                    Ok(settings) => emit(WorkerEvent::AutoReplyLoaded {
                        account_id,
                        settings,
                    }),
                    Err(err) => emit(WorkerEvent::AutoReplyLoadFailed {
                        account_id,
                        error: tf(
                            "mail.worker.auto_reply.load_failed",
                            &[("err", &err.to_string())],
                        ),
                    }),
                }
            }

            WorkerCmd::SaveAutoReply {
                account_id,
                settings,
            } => {
                let res = accounts
                    .iter()
                    .find(|a| a.id == account_id && a.protocol == ProtocolKind::Exchange365)
                    .ok_or_else(|| {
                        vexel_mail_core::CoreError::Backend(t(
                            "mail.worker.auto_reply.account_not_found",
                        ))
                    })
                    .and_then(|acc| GraphBackend::from_config(acc, &secrets))
                    .and_then(|b| b.set_auto_reply(&settings));
                match res {
                    Ok(()) => emit(WorkerEvent::Info(match settings.status {
                        AutoReplyStatus::Disabled => t("mail.worker.auto_reply.disabled"),
                        AutoReplyStatus::AlwaysEnabled => t("mail.worker.auto_reply.enabled"),
                        AutoReplyStatus::Scheduled => t("mail.worker.auto_reply.scheduled"),
                    })),
                    Err(err) => emit(WorkerEvent::Error(tf(
                        "mail.worker.auto_reply.save_failed",
                        &[("err", &err.to_string())],
                    ))),
                }
            }

            WorkerCmd::CreateFolder { account_id, name } => {
                let Some(acc) = accounts.iter().find(|a| a.id == account_id).cloned() else {
                    continue;
                };
                let res = match acc.protocol {
                    ProtocolKind::Imap => ImapBackend::from_config(&acc, &secrets)
                        .and_then(|b| b.create_folder(&store, &name)),
                    ProtocolKind::Exchange365 => GraphBackend::from_config(&acc, &secrets)
                        .and_then(|b| b.create_folder(&name)),
                    ProtocolKind::ExchangeOnPrem => Err(vexel_mail_core::CoreError::Backend(t(
                        "mail.worker.folder.unsupported",
                    ))),
                };
                match res.and_then(|f| store.upsert_folder(&f).map(|()| f)) {
                    Ok(f) => emit(WorkerEvent::Info(tf(
                        "mail.worker.folder.created",
                        &[("folder", &f.display_name())],
                    ))),
                    Err(err) => emit(WorkerEvent::Error(tf(
                        "mail.worker.folder.create_failed",
                        &[("err", &err.to_string())],
                    ))),
                }
                emit(WorkerEvent::StoreChanged);
            }

            WorkerCmd::RenameFolder {
                folder_id,
                new_name,
            } => {
                let Some(folder) = store.folder_by_id(&folder_id).ok().flatten() else {
                    continue;
                };
                let Some(acc) = accounts.iter().find(|a| a.id == folder.account_id).cloned() else {
                    continue;
                };
                let res = match acc.protocol {
                    ProtocolKind::Imap => ImapBackend::from_config(&acc, &secrets)
                        .and_then(|b| b.rename_folder(&folder, &new_name)),
                    ProtocolKind::Exchange365 => GraphBackend::from_config(&acc, &secrets)
                        .and_then(|b| b.rename_folder(&folder.remote_name, &new_name))
                        .map(|()| Folder {
                            name: new_name.trim().to_string(),
                            ..folder.clone()
                        }),
                    ProtocolKind::ExchangeOnPrem => Err(vexel_mail_core::CoreError::Backend(t(
                        "mail.worker.folder.unsupported",
                    ))),
                };
                match res.and_then(|f| store.rename_folder(&folder.id, &f).map(|()| f)) {
                    Ok(f) => emit(WorkerEvent::Info(tf(
                        "mail.worker.folder.renamed",
                        &[("old", &folder.display_name()), ("new", &f.display_name())],
                    ))),
                    Err(err) => emit(WorkerEvent::Error(tf(
                        "mail.worker.folder.rename_failed",
                        &[("err", &err.to_string())],
                    ))),
                }
                emit(WorkerEvent::StoreChanged);
            }

            WorkerCmd::DeleteFolder { folder_id } => {
                let Some(folder) = store.folder_by_id(&folder_id).ok().flatten() else {
                    continue;
                };
                if folder.role != FolderRole::Custom {
                    emit(WorkerEvent::Error(t("mail.worker.folder.system_folder")));
                    continue;
                }
                let Some(acc) = accounts.iter().find(|a| a.id == folder.account_id).cloned() else {
                    continue;
                };
                let res = match acc.protocol {
                    ProtocolKind::Imap => ImapBackend::from_config(&acc, &secrets)
                        .and_then(|b| b.delete_folder(&folder.remote_name)),
                    ProtocolKind::Exchange365 => GraphBackend::from_config(&acc, &secrets)
                        .and_then(|b| b.delete_folder(&folder.remote_name)),
                    ProtocolKind::ExchangeOnPrem => Ok(()),
                };
                match res.and_then(|()| store.delete_folder(&folder.id)) {
                    Ok(()) => emit(WorkerEvent::Info(tf(
                        "mail.worker.folder.deleted",
                        &[("folder", &folder.display_name())],
                    ))),
                    Err(err) => emit(WorkerEvent::Error(tf(
                        "mail.worker.folder.delete_failed",
                        &[("err", &err.to_string())],
                    ))),
                }
                emit(WorkerEvent::StoreChanged);
            }

            WorkerCmd::MoveMessages(moves) => {
                // IMAP: one connection and one UID MOVE per (account, source, target) instead
                // of a login per mail, so moving 200 mails at once stays quick.
                type MoveGroup = (String, String, Option<u32>, String);
                let mut imap_groups: Vec<(MoveGroup, Vec<PendingMove>)> = Vec::new();
                let mut failed: Vec<(PendingMove, String)> = Vec::new();
                // The mails get new ids on the server and come back from there with the
                // flags they have there.
                for acc in &accounts {
                    let changes = unsent_flags_of_moved(&store, &acc.id, &moves);
                    if let Err(err) = send_flags(&store, &secrets, acc, &changes) {
                        warn!(account = %acc.id, error = %err, "flags of moved mails not sent");
                    }
                }
                for mv in moves {
                    if is_local_only_uid(&mv.remote_uid) {
                        continue;
                    }
                    let Some(acc) = accounts.iter().find(|a| a.id == mv.account_id).cloned() else {
                        continue;
                    };
                    match acc.protocol {
                        ProtocolKind::Imap => {
                            let key = (
                                mv.account_id.clone(),
                                mv.from_remote.clone(),
                                mv.from_uid_validity,
                                mv.to_remote.clone(),
                            );
                            match imap_groups.iter_mut().find(|(k, _)| *k == key) {
                                Some((_, list)) => list.push(mv),
                                None => imap_groups.push((key, vec![mv])),
                            }
                        }
                        ProtocolKind::Exchange365 => {
                            let res = match store.folder_by_id(&mv.to_folder_id).ok().flatten() {
                                Some(dest) => {
                                    GraphBackend::from_config(&acc, &secrets).and_then(|b| {
                                        b.move_message(
                                            &store,
                                            &attachments_dir,
                                            &mv.message_id,
                                            &mv.remote_uid,
                                            &dest,
                                        )
                                    })
                                }
                                None => Err(vexel_mail_core::CoreError::NotFound(
                                    mv.to_folder_id.clone(),
                                )),
                            };
                            if let Err(err) = res {
                                failed.push((mv, err.to_string()));
                            }
                        }
                        ProtocolKind::ExchangeOnPrem => {}
                    }
                }
                for ((account_id, from_remote, uid_validity, to_remote), list) in imap_groups {
                    let Some(acc) = accounts.iter().find(|a| a.id == account_id).cloned() else {
                        continue;
                    };
                    let uid_set = list
                        .iter()
                        .map(|m| m.remote_uid.as_str())
                        .collect::<Vec<_>>()
                        .join(",");
                    let res = ImapBackend::from_config(&acc, &secrets).and_then(|b| {
                        b.move_remote(&from_remote, uid_validity, &to_remote, &uid_set)
                    });
                    match res {
                        Ok(()) => {
                            // The server assigned new UIDs in the target folder: drop the
                            // stale rows and fetch the moved mails from there.
                            let target = list
                                .first()
                                .and_then(|m| store.folder_by_id(&m.to_folder_id).ok().flatten());
                            for mv in &list {
                                if let Ok(Some(mail)) = store.get_message(&mv.message_id) {
                                    if let Some(folder) = target.as_ref().filter(|_| mail.unread) {
                                        moved_in.add(folder);
                                    }
                                }
                                let _ = store.delete_message(&mv.message_id);
                            }
                            if let Some(first) = list.first() {
                                let _ = self_cmd_tx.send(WorkerCmd::SyncFolder {
                                    account_id: acc.id.clone(),
                                    folder_id: first.to_folder_id.clone(),
                                });
                            }
                        }
                        Err(err) => {
                            let msg = err.to_string();
                            failed.extend(list.into_iter().map(|mv| (mv, msg.clone())));
                        }
                    }
                }
                if let Some((_, err)) = failed.first() {
                    emit(WorkerEvent::Error(tnf(
                        "mail.worker.move.failed",
                        failed.len(),
                        &[("err", err)],
                    )));
                }
                for (mv, _) in failed {
                    if store
                        .folder_uid_validity(&mv.from_folder_id)
                        .is_ok_and(|v| v != mv.from_uid_validity)
                    {
                        // A sync already discarded this mailbox's old UIDs.
                        // The pending row was in the target during that sync.
                        let _ = store.delete_message(&mv.message_id);
                        continue;
                    }
                    // Undo the optimistic local move so the UI matches the server again.
                    let _ = store.restore_message_location(
                        &mv.message_id,
                        &mv.from_folder_id,
                        &mv.remote_uid,
                    );
                }
                emit(WorkerEvent::StoreChanged);
            }

            WorkerCmd::AddImapAccount { cfg, password } => {
                emit(WorkerEvent::SyncStarted(tf(
                    "mail.worker.account.checking",
                    &[("host", cfg.imap_host.as_deref().unwrap_or(""))],
                )));
                let backend = ImapBackend::with_password(cfg.clone(), password.clone());
                match backend.test_connection() {
                    Ok(info_msg) => {
                        let storage = match secrets.store_password(&cfg.id, &password) {
                            Ok(SecretStorageKind::SecretService) => "Secret Service",
                            Ok(SecretStorageKind::LocalProtectedFile) => "secrets.toml (0600)",
                            Err(err) => {
                                emit(WorkerEvent::AddAccountFailed(tf(
                                    "mail.worker.account.password_save_failed",
                                    &[("err", &err.to_string())],
                                )));
                                continue;
                            }
                        };
                        let saved = AppConfig::load_for_update().and_then(|mut app_cfg| {
                            app_cfg.upsert_account_config(cfg.clone());
                            app_cfg.save_default()
                        });
                        if let Err(err) = saved {
                            emit(WorkerEvent::AddAccountFailed(tf(
                                "mail.worker.account.config_save_failed",
                                &[("err", &err.to_string())],
                            )));
                            continue;
                        }
                        let _ = store.upsert_account(&cfg.to_account());

                        if let Some(existing) = accounts.iter_mut().find(|a| a.id == cfg.id) {
                            *existing = cfg.clone();
                        } else {
                            accounts.push(cfg.clone());
                        }

                        info!(account = %cfg.id, storage, "IMAP account added");
                        emit(WorkerEvent::AccountAdded {
                            cfg: Box::new(cfg.clone()),
                            summary: tf(
                                "mail.worker.account.added",
                                &[("info", &info_msg), ("storage", storage)],
                            ),
                        });

                        watchers.start(&cfg, self_cmd_tx);
                        let _ = self_cmd_tx.send(WorkerCmd::SyncAccount(cfg.id));
                    }
                    Err(err) => {
                        warn!(
                            account = %cfg.id,
                            email = %cfg.email,
                            host = ?cfg.imap_host,
                            port = cfg.effective_imap_port(),
                            error = %err,
                            "IMAP account test failed"
                        );
                        emit(WorkerEvent::AddAccountFailed(tf(
                            "mail.worker.account.connection_failed",
                            &[("err", &err.to_string())],
                        )));
                    }
                }
            }

            WorkerCmd::StartM365PkceLogin {
                tenant_id,
                client_id,
            } => {
                emit(WorkerEvent::SyncStarted(t("mail.worker.m365.pkce_started")));
                // The login waits for the user for minutes: run it on its own thread so
                // syncing and sending keep working meanwhile.
                let evt_tx = evt_tx.clone();
                let waker = waker.cloned();
                let cancel = Arc::clone(oauth_cancel);
                let reply = self_cmd_tx.clone();
                let _ = thread::Builder::new()
                    .name("m365-login".into())
                    .spawn(move || {
                        let result = login_pkce_loopback(&tenant_id, &client_id, &cancel, |url| {
                            spawn_detached(Command::new("xdg-open").arg(url));
                            let _ = evt_tx.send(WorkerEvent::M365AuthPrompt {
                                url: url.to_string(),
                                code: None,
                            });
                            if let Some(ref w) = waker {
                                w.wake();
                            }
                        });
                        let _ = reply.send(WorkerCmd::FinishM365Login {
                            tenant_id,
                            client_id,
                            result: result.map_err(|e| e.to_string()),
                        });
                    });
            }

            WorkerCmd::StartM365DeviceCodeLogin {
                tenant_id,
                client_id,
            } => {
                emit(WorkerEvent::SyncStarted(t("mail.worker.m365.device_code")));
                let prompt = match start_device_code(&tenant_id, &client_id) {
                    Ok(p) => p,
                    Err(err) => {
                        warn!(error = %err, "M365 device code request failed");
                        emit(WorkerEvent::AddAccountFailed(format!("{err}")));
                        continue;
                    }
                };

                info!(
                    uri = %prompt.verification_uri,
                    code = %prompt.user_code,
                    "M365 device code issued"
                );
                emit(WorkerEvent::M365AuthPrompt {
                    url: prompt.verification_uri.clone(),
                    code: Some(prompt.user_code.clone()),
                });

                let cancel = Arc::clone(oauth_cancel);
                let reply = self_cmd_tx.clone();
                let _ = thread::Builder::new()
                    .name("m365-device-code".into())
                    .spawn(move || {
                        let result = poll_device_code(&tenant_id, &client_id, &prompt, &cancel);
                        let _ = reply.send(WorkerCmd::FinishM365Login {
                            tenant_id,
                            client_id,
                            result: result.map_err(|e| e.to_string()),
                        });
                    });
            }

            WorkerCmd::FinishM365Login {
                tenant_id,
                client_id,
                result,
            } => match result {
                Ok(bundle) => {
                    finish_m365_login(
                        &tenant_id,
                        &client_id,
                        bundle,
                        &store,
                        &secrets,
                        &mut accounts,
                        self_cmd_tx,
                        watchers,
                        &emit,
                    );
                }
                Err(err) => {
                    warn!(error = %err, "M365 login failed");
                    emit(WorkerEvent::AddAccountFailed(tf(
                        "mail.worker.m365.login_failed",
                        &[("err", &err)],
                    )));
                }
            },

            WorkerCmd::SyncCalendarAndContacts => {
                emit(WorkerEvent::SyncStarted(t("mail.worker.calendar.syncing")));
                let _ = store.harvest_contacts_from_messages();
                let mut total_events = 0usize;
                let mut total_contacts = 0usize;
                let mut scope_hint = false;
                let mut run = SyncRun::default();
                for acc in &accounts {
                    let dav = sync_calendar_and_contacts(&store, &secrets, acc);
                    total_events += dav.events;
                    total_contacts += dav.contacts;
                    scope_hint |= dav.no_permission;
                    run.reached |= dav.errors.is_empty();
                    let named = |err| format!("{}: {err}", acc.email);
                    run.errors.extend(dav.errors.into_iter().map(named));
                }
                let summary = if scope_hint {
                    tf(
                        "mail.worker.calendar.scope_hint",
                        &[
                            ("events", &total_events.to_string()),
                            ("contacts", &total_contacts.to_string()),
                        ],
                    )
                } else {
                    tf(
                        "mail.worker.calendar.done",
                        &[
                            ("events", &tn("mail.worker.calendar.events", total_events)),
                            (
                                "contacts",
                                &tn("mail.worker.calendar.contacts", total_contacts),
                            ),
                        ],
                    )
                };
                let found = scope_hint || total_events + total_contacts > 0;
                run.finish(&emit, summary, found, 0);
            }

            WorkerCmd::CreateEvent(draft) => {
                let acc = accounts.iter().find(|a| a.id == draft.account_id).cloned();
                let caldav = acc.as_ref().and_then(caldav_url_of);
                let mut remote_err: Option<String> = None;
                if let Some(acc) = acc.as_ref() {
                    if acc.protocol == ProtocolKind::Exchange365 {
                        emit(WorkerEvent::SyncStarted(t(
                            "mail.worker.calendar.creating_m365",
                        )));
                        match GraphBackend::from_config(acc, &secrets)
                            .and_then(|gb| gb.create_event(&store, &draft))
                        {
                            Ok(ev) => {
                                emit(WorkerEvent::StoreChanged);
                                emit(WorkerEvent::Info(tf(
                                    "mail.worker.calendar.created_m365",
                                    &[("title", &ev.title)],
                                )));
                                continue;
                            }
                            Err(err) => {
                                warn!(account = %acc.id, error = %err, "Graph create_event failed, falling back to local");
                                remote_err = Some(err.to_string());
                            }
                        }
                    } else if let Some(url) = caldav.as_deref() {
                        emit(WorkerEvent::SyncStarted(t(
                            "mail.worker.calendar.creating_caldav",
                        )));
                        match DavClient::from_config(acc, &secrets).and_then(|dav| {
                            let ev = dav.create_event(url, &draft, (&acc.name, &acc.email))?;
                            store.upsert_event(&ev)?;
                            Ok(ev)
                        }) {
                            Ok(ev) => {
                                emit(WorkerEvent::StoreChanged);
                                emit(WorkerEvent::Info(tf(
                                    "mail.worker.calendar.created_caldav",
                                    &[("title", &ev.title)],
                                )));
                                continue;
                            }
                            Err(err) => {
                                warn!(account = %acc.id, error = %err, "CalDAV create_event failed, falling back to local");
                                remote_err = Some(err.to_string());
                            }
                        }
                    }
                }
                let local_ev = CalendarEvent {
                    id: format!("local-evt-{}", uuid::Uuid::new_v4()),
                    account_id: draft.account_id.clone(),
                    remote_id: String::new(),
                    title: draft.title.trim().to_string(),
                    start_at: draft.start_at,
                    end_at: draft.end_at,
                    location: draft.location.trim().to_string(),
                    organizer_name: t("mail.worker.calendar.organizer_me"),
                    organizer_email: String::new(),
                    is_all_day: draft.all_day,
                    response_status: EventResponseStatus::Organizer,
                    body_preview: draft.body.clone(),
                    meeting_url: None,
                    reminder_minutes: None,
                };
                if let Err(err) = store.upsert_event(&local_ev) {
                    emit(WorkerEvent::Error(tf(
                        "mail.worker.calendar.event_error",
                        &[("err", &err.to_string())],
                    )));
                    continue;
                }
                emit(WorkerEvent::StoreChanged);
                let title = local_ev.title.as_str();
                // The local calendar keeps single events only: say so instead of silently
                // dropping the repetition or the server error.
                let msg = match (remote_err, draft.recurrence != RecurrenceRule::None) {
                    (Some(err), _) => WorkerEvent::Error(tf(
                        "mail.worker.calendar.saved_local_after_error",
                        &[("title", title), ("err", &err)],
                    )),
                    (None, true) => WorkerEvent::Info(tf(
                        "mail.worker.calendar.saved_local_single",
                        &[("title", title)],
                    )),
                    (None, false) => WorkerEvent::Info(tf(
                        "mail.worker.calendar.saved_local",
                        &[("title", title)],
                    )),
                };
                emit(msg);
            }

            WorkerCmd::UpdateEvent { original, draft } => {
                let original = *original;
                let acc = accounts
                    .iter()
                    .find(|a| a.id == original.account_id)
                    .cloned();
                let caldav = acc.as_ref().and_then(caldav_url_of);
                let local = || CalendarEvent {
                    title: draft.title.trim().to_string(),
                    start_at: draft.start_at,
                    end_at: draft.end_at,
                    location: draft.location.trim().to_string(),
                    is_all_day: draft.all_day,
                    body_preview: match draft.body.trim() {
                        "" if draft.body_appends => original.body_preview.clone(),
                        added if draft.body_appends => {
                            format!("{}\n\n{added}", original.body_preview.trim_end())
                        }
                        _ => draft.body.clone(),
                    },
                    ..original.clone()
                };
                let result = match acc.as_ref() {
                    _ if original.remote_id.is_empty() => Ok(local()),
                    Some(acc) if acc.protocol == ProtocolKind::Exchange365 => {
                        GraphBackend::from_config(acc, &secrets)
                            .and_then(|gb| gb.update_event(&store, &original, &draft))
                    }
                    Some(acc) if caldav.is_some() => DavClient::from_config(acc, &secrets)
                        .and_then(|dav| {
                            dav.update_event(
                                caldav.as_deref().unwrap_or_default(),
                                &original,
                                &draft,
                                (&acc.name, &acc.email),
                            )
                        }),
                    // Its server calendar is no longer configured: nothing syncs it anymore.
                    _ => Ok(local()),
                };
                let saved = result.and_then(|ev| {
                    if ev.id != original.id {
                        store.delete_event(&original.id)?;
                    }
                    store.upsert_event(&ev)?;
                    Ok(ev)
                });
                match saved {
                    Ok(ev) => {
                        if ev.id != original.id {
                            emit(WorkerEvent::EventIdChanged {
                                old: original.id.clone(),
                                new: ev.id.clone(),
                            });
                        }
                        emit(WorkerEvent::StoreChanged);
                        emit(WorkerEvent::Info(tf(
                            "mail.worker.calendar.updated",
                            &[("title", &ev.title)],
                        )));
                    }
                    Err(err) => {
                        warn!(event = %original.id, error = %err, "event update failed");
                        emit(WorkerEvent::EventNotSaved {
                            error: tf(
                                "mail.worker.calendar.update_failed",
                                &[("title", &original.title), ("err", &err.to_string())],
                            ),
                            original: Box::new(original),
                            draft: Box::new(draft),
                        });
                    }
                }
            }

            WorkerCmd::DeleteEvent(event) => {
                let acc = accounts.iter().find(|a| a.id == event.account_id).cloned();
                let caldav = acc.as_ref().and_then(caldav_url_of);
                let remote = match acc.as_ref() {
                    _ if event.remote_id.is_empty() => Ok(()),
                    Some(acc) if acc.protocol == ProtocolKind::Exchange365 => {
                        GraphBackend::from_config(acc, &secrets)
                            .and_then(|gb| gb.delete_event(&store, &event.id, &event.remote_id))
                    }
                    Some(acc) if caldav.is_some() => DavClient::from_config(acc, &secrets)
                        .and_then(|dav| {
                            dav.delete_event(caldav.as_deref().unwrap_or_default(), &event)
                        }),
                    _ => Ok(()),
                };
                // Deleted locally only once the server agreed; otherwise it would come back
                // with the next sync anyway.
                match remote.and_then(|()| store.delete_event(&event.id)) {
                    Ok(()) => {
                        emit(WorkerEvent::StoreChanged);
                        emit(WorkerEvent::Info(t("mail.worker.calendar.deleted")));
                    }
                    Err(err) => {
                        warn!(event = %event.id, error = %err, "event delete failed");
                        emit(WorkerEvent::Error(tf(
                            "mail.worker.calendar.delete_failed",
                            &[("title", &event.title), ("err", &err.to_string())],
                        )));
                    }
                }
            }

            WorkerCmd::RespondEvent {
                account_id,
                event_id,
                remote_id,
                status,
            } => {
                let _ = store.update_event_response(&event_id, status);
                emit(WorkerEvent::StoreChanged);
                if !remote_id.is_empty() {
                    if let Some(acc) = accounts.iter().find(|a| a.id == account_id).cloned() {
                        if acc.protocol == ProtocolKind::Exchange365 {
                            match GraphBackend::from_config(&acc, &secrets)
                                .and_then(|gb| gb.respond_to_event(&remote_id, status))
                            {
                                Ok(()) => emit(WorkerEvent::Info(tf(
                                    "mail.worker.calendar.response_sent",
                                    &[("status", &response_label(status))],
                                ))),
                                Err(err) => emit(WorkerEvent::Error(tf(
                                    "mail.worker.calendar.rsvp_failed",
                                    &[("err", &err.to_string())],
                                ))),
                            }
                            continue;
                        }
                    }
                }
                emit(WorkerEvent::Info(tf(
                    "mail.worker.calendar.status",
                    &[("status", &response_label(status))],
                )));
            }

            WorkerCmd::SaveContact(ct) => {
                let original = store.contact_by_id(&ct.id).unwrap_or_default();
                let on_server = matches!(ct.source, ContactSource::Graph | ContactSource::CardDav)
                    && !ct.remote_id.is_empty();
                let acc = accounts.iter().find(|a| a.id == ct.account_id).cloned();
                let carddav = acc.as_ref().and_then(|a| {
                    a.carddav_url
                        .as_deref()
                        .map(str::trim)
                        .filter(|u| !u.is_empty())
                        .map(String::from)
                });
                let remote = match acc.as_ref() {
                    Some(acc) if acc.protocol == ProtocolKind::Exchange365 => Some(
                        GraphBackend::from_config(acc, &secrets)
                            .and_then(|gb| gb.upsert_contact(&store, &ct, original.as_ref())),
                    ),
                    Some(acc) if carddav.is_some() => {
                        Some(DavClient::from_config(acc, &secrets).and_then(|dav| {
                            dav.upsert_contact(
                                carddav.as_deref().unwrap_or_default(),
                                &ct,
                                original.as_ref(),
                            )
                        }))
                    }
                    _ => None,
                };
                let name = ct.display_name.clone();
                // On the server the change is safe; without it the dialog has the only copy.
                let only_here = !matches!(remote, Some(Ok(_)));
                let outcome = match remote {
                    Some(Ok(saved)) => {
                        // A local or harvested contact now lives on the server: one entry.
                        let res = if saved.id != ct.id {
                            store.delete_contact(&ct.id)
                        } else {
                            Ok(())
                        };
                        res.and_then(|()| store.upsert_contact(&saved))
                            .map(|()| tf("mail.worker.contact.saved", &[("name", &name)]))
                    }
                    // A server contact is left as the server has it.
                    Some(Err(err)) if on_server => {
                        warn!(contact = %ct.id, error = %err, "contact update failed");
                        emit(WorkerEvent::ContactNotSaved {
                            contact: Box::new(ct),
                            error: tf(
                                "mail.worker.contact.server_failed",
                                &[("name", &name), ("err", &err.to_string())],
                            ),
                        });
                        continue;
                    }
                    Some(Err(err)) => {
                        warn!(contact = %ct.id, error = %err, "contact upload failed, kept locally");
                        store.upsert_contact(&ct).map(|()| {
                            tf(
                                "mail.worker.contact.saved_local_after_error",
                                &[("name", &name), ("err", &err.to_string())],
                            )
                        })
                    }
                    None => store
                        .upsert_contact(&ct)
                        .map(|()| tf("mail.worker.contact.saved", &[("name", &name)])),
                };
                match outcome {
                    Ok(msg) => {
                        emit(WorkerEvent::StoreChanged);
                        emit(WorkerEvent::Info(msg));
                    }
                    Err(err) => {
                        let error = tf("mail.worker.contact.error", &[("err", &err.to_string())]);
                        emit(if only_here {
                            WorkerEvent::ContactNotSaved {
                                contact: Box::new(ct),
                                error,
                            }
                        } else {
                            WorkerEvent::Error(error)
                        });
                    }
                }
            }

            WorkerCmd::DeleteContact(id) => {
                let existing = store.contact_by_id(&id).unwrap_or_default();
                let mut remote: vexel_mail_core::Result<()> = Ok(());
                if let Some(ct) = existing.as_ref().filter(|c| !c.remote_id.is_empty()) {
                    if let Some(acc) = accounts.iter().find(|a| a.id == ct.account_id) {
                        if acc.protocol == ProtocolKind::Exchange365
                            && ct.source == ContactSource::Graph
                        {
                            remote = GraphBackend::from_config(acc, &secrets)
                                .and_then(|gb| gb.delete_contact(&store, &ct.id, &ct.remote_id));
                        } else if let Some(url) = acc
                            .carddav_url
                            .as_deref()
                            .map(str::trim)
                            .filter(|u| !u.is_empty())
                            .filter(|_| ct.source == ContactSource::CardDav)
                        {
                            remote = DavClient::from_config(acc, &secrets)
                                .and_then(|dav| dav.delete_contact(url, &ct.remote_id));
                        }
                    }
                }
                match remote.and_then(|()| store.delete_contact(&id)) {
                    Ok(()) => {
                        emit(WorkerEvent::StoreChanged);
                        emit(WorkerEvent::Info(t("mail.worker.contact.removed")));
                    }
                    Err(err) => emit(WorkerEvent::Error(tf(
                        "mail.worker.contact.delete_failed",
                        &[("err", &err.to_string())],
                    ))),
                }
            }

            WorkerCmd::RemoveAccount(account_id) => {
                let saved = AppConfig::load_for_update().and_then(|mut app_cfg| {
                    app_cfg.remove_account_config(&account_id);
                    app_cfg.save_default()
                });
                if let Err(err) = saved {
                    emit(WorkerEvent::Error(tf(
                        "mail.worker.account.remove_failed",
                        &[("err", &err.to_string())],
                    )));
                    continue;
                }
                watchers.stop(&account_id);
                secrets.delete_password(&account_id);
                delete_token_bundle(&secrets, &account_id);
                remove_cached_account(&store, &attachments_dir, &account_id);
                accounts.retain(|a| a.id != account_id);
                emit(WorkerEvent::AccountRemoved(account_id));
            }

            WorkerCmd::SaveAccountSettings {
                account_id,
                name,
                sender_name,
                color,
                signature,
                reply_to,
                signature_html_file,
                crypto,
                caldav_url,
                carddav_url,
            } => {
                let mut app_cfg = match AppConfig::load_for_update() {
                    Ok(c) => c,
                    Err(err) => {
                        emit(WorkerEvent::Error(tf(
                            "mail.worker.account.config_error",
                            &[("err", &err.to_string())],
                        )));
                        continue;
                    }
                };
                if let Some(acc) = app_cfg.accounts.iter_mut().find(|a| a.id == account_id) {
                    if !name.trim().is_empty() {
                        acc.name = name.trim().to_string();
                    }
                    acc.sender_name = sender_name.filter(|s| !s.trim().is_empty());
                    acc.color = color;
                    acc.signature = signature.filter(|s| !s.trim().is_empty());
                    acc.reply_to = reply_to.filter(|s| !s.trim().is_empty());
                    acc.signature_html_file = signature_html_file;
                    acc.crypto = crypto;
                    if acc.protocol == ProtocolKind::Imap {
                        acc.caldav_url = caldav_url.filter(|s| !s.trim().is_empty());
                        acc.carddav_url = carddav_url.filter(|s| !s.trim().is_empty());
                    }
                    let updated = acc.clone();
                    if let Err(err) = app_cfg.save_default() {
                        emit(WorkerEvent::Error(tf(
                            "mail.worker.account.config_error",
                            &[("err", &err.to_string())],
                        )));
                    } else {
                        let _ = store.upsert_account(&updated.to_account());
                        if let Some(local) = accounts.iter_mut().find(|a| a.id == account_id) {
                            *local = updated;
                        }
                        emit(WorkerEvent::StoreChanged);
                        emit(WorkerEvent::Info(t("mail.worker.account.settings_saved")));
                    }
                }
            }
        }
    }
}

/// What a sync over several accounts or folders came to.
#[derive(Default)]
struct SyncRun {
    /// One line for each that failed, naming it.
    errors: Vec<String>,
    /// At least one of them was synced.
    reached: bool,
}

impl SyncRun {
    /// Reports the end of the sync in one event: what failed comes first in the status line,
    /// `summary` after it only if there is something to tell (`found`). "0 hits" next to an
    /// error would say that the mail does not exist.
    fn finish(self, emit: &impl Fn(WorkerEvent), summary: String, found: bool, new_mail: usize) {
        let failed = !self.errors.is_empty();
        let mut parts = self.errors;
        if !failed || found {
            parts.push(summary);
        }
        let text = parts.join(" · ");
        if failed && !self.reached && !found {
            emit(WorkerEvent::Error(text));
            // Half a sync may still have changed the cache.
            emit(WorkerEvent::StoreChanged);
        } else {
            emit(WorkerEvent::SyncFinished {
                summary: text,
                new_mail,
            });
        }
    }
}

#[derive(Default)]
struct CalendarSync {
    events: usize,
    contacts: usize,
    errors: Vec<String>,
    /// The Microsoft login does not allow reading calendar or contacts.
    no_permission: bool,
}

/// Syncs an account's calendar and contacts: Microsoft 365, or the CalDAV/CardDAV addresses
/// set for an IMAP account.
fn sync_calendar_and_contacts(
    store: &MailStore,
    secrets: &CredentialStore,
    acc: &AccountConfig,
) -> CalendarSync {
    let mut out = CalendarSync::default();
    let (events, contacts) = match acc.protocol {
        ProtocolKind::Exchange365 => match GraphBackend::from_config(acc, secrets) {
            Ok(gb) => (Some(gb.sync_calendar(store)), Some(gb.sync_contacts(store))),
            Err(err) => {
                out.errors.push(err.to_string());
                return out;
            }
        },
        ProtocolKind::Imap => {
            let url = |url: &Option<String>| {
                let url = url.as_deref().map(str::trim).filter(|u| !u.is_empty());
                url.map(str::to_string)
            };
            let (cal, card) = (url(&acc.caldav_url), url(&acc.carddav_url));
            if cal.is_none() && card.is_none() {
                return out;
            }
            match DavClient::from_config(acc, secrets) {
                Ok(dav) => (
                    cal.map(|url| dav.sync_calendar(store, &url)),
                    card.map(|url| dav.sync_contacts(store, &url)),
                ),
                Err(err) => {
                    out.errors.push(err.to_string());
                    return out;
                }
            }
        }
        ProtocolKind::ExchangeOnPrem => return out,
    };
    for (res, count, text) in [
        (events, &mut out.events, "mail.worker.calendar.dav_calendar"),
        (
            contacts,
            &mut out.contacts,
            "mail.worker.calendar.dav_contacts",
        ),
    ] {
        match res {
            Some(Ok(n)) => *count = n,
            Some(Err(err)) => {
                warn!(account = %acc.id, error = %err, "calendar or contacts sync failed");
                let msg = err.to_string();
                if acc.protocol == ProtocolKind::Exchange365
                    && (msg.contains("403") || msg.contains("AccessDenied"))
                {
                    out.no_permission = true;
                } else {
                    out.errors.push(tf(text, &[("err", &msg)]));
                }
            }
            None => {}
        }
    }
    out
}

#[allow(clippy::too_many_arguments)]
fn finish_m365_login(
    tenant_id: &str,
    client_id: &str,
    bundle: vexel_mail_core::OAuthTokenBundle,
    store: &MailStore,
    secrets: &CredentialStore,
    accounts: &mut Vec<AccountConfig>,
    self_cmd_tx: &Sender<WorkerCmd>,
    watchers: &mut Watchers,
    emit: &impl Fn(WorkerEvent),
) {
    let profile = match fetch_profile(&bundle.access_token) {
        Ok(p) => p,
        Err(err) => {
            emit(WorkerEvent::AddAccountFailed(tf(
                "mail.worker.m365.profile_failed",
                &[("err", &err.to_string())],
            )));
            return;
        }
    };
    let acc_id = slugify_m365_id(&profile.email);
    let storage = match save_token_bundle(secrets, &acc_id, &bundle) {
        Ok(SecretStorageKind::SecretService) => "Secret Service",
        Ok(SecretStorageKind::LocalProtectedFile) => "secrets.toml (0600)",
        Err(err) => {
            emit(WorkerEvent::AddAccountFailed(tf(
                "mail.worker.m365.token_save_failed",
                &[("err", &err.to_string())],
            )));
            return;
        }
    };

    let cfg = AccountConfig::new_exchange365(
        acc_id.clone(),
        profile.display_name,
        profile.email.clone(),
        tenant_id,
        client_id,
    );
    let saved = AppConfig::load_for_update().and_then(|mut app_cfg| {
        app_cfg.upsert_account_config(cfg.clone());
        app_cfg.save_default()
    });
    if let Err(err) = saved {
        emit(WorkerEvent::AddAccountFailed(tf(
            "mail.worker.account.config_save_failed",
            &[("err", &err.to_string())],
        )));
        return;
    }

    let _ = store.upsert_account(&cfg.to_account());
    if let Some(existing) = accounts.iter_mut().find(|a| a.id == cfg.id) {
        *existing = cfg.clone();
    } else {
        accounts.push(cfg.clone());
    }

    info!(account = %cfg.id, email = %cfg.email, storage, "Exchange 365 account connected");
    emit(WorkerEvent::AccountAdded {
        cfg: Box::new(cfg.clone()),
        summary: tf(
            "mail.worker.m365.connected",
            &[("email", &cfg.email), ("storage", storage)],
        ),
    });

    watchers.start(&cfg, self_cmd_tx);
    let _ = self_cmd_tx.send(WorkerCmd::SyncAccount(cfg.id));
}

/// What becomes of a mail sent with [`WorkerCmd::SendParked`] once the send has an outcome:
/// sent, it leaves the outbox; offline, it is queued there for another try; rejected, it is
/// held and handed back for editing.
fn settle_parked_send(
    store: &MailStore,
    emit: &dyn Fn(WorkerEvent),
    id: String,
    draft: OutgoingDraft,
    outcome: std::result::Result<String, String>,
) {
    match outcome {
        Ok(msg) => {
            let _ = store.outbox_remove(&id);
            remove_outbox_files(&id);
            emit(WorkerEvent::MailSent(msg));
        }
        Err(error) if is_transient_send_error(&error) => {
            if let Err(err) = stash_outbox_attachments(&id, &draft)
                .and_then(|queued| store.outbox_retry_parked(&id, &queued, &error))
            {
                warn!(error = %err, "could not queue attachment copies for the outbox");
                let _ = store.outbox_failed_again(&id, &error);
            }
            emit(WorkerEvent::MailSent(t("mail.worker.outbox.queued")));
        }
        Err(error) => {
            let _ = store.outbox_hold(&id, &error);
            emit(WorkerEvent::SendFailed {
                outbox_id: Some(id),
                draft: Box::new(draft),
                error,
                send_at: None,
            });
        }
    }
}

/// Sends one mail (SMTP or Graph), files the copy in "Gesendet" and deletes the draft it came
/// from. `Ok` carries the status line, `Err` the error ([`is_transient_send_error`] tells
/// whether the outbox should retry it). A mail from the outbox (`outbox_id`) leaves it the
/// moment the server has accepted it, not only when all the rest is done.
#[allow(clippy::too_many_arguments)]
fn send_draft_now(
    store: &MailStore,
    accounts: &mut Vec<AccountConfig>,
    secrets: &CredentialStore,
    watchers: &mut Watchers,
    self_cmd_tx: &Sender<WorkerCmd>,
    uploaded: &mut UploadedDrafts,
    emit: &dyn Fn(WorkerEvent),
    draft: &OutgoingDraft,
    outbox_id: Option<&str>,
) -> std::result::Result<String, String> {
    let sent_folder = store
        .folder_by_role(&draft.account_id, FolderRole::Sent)
        .ok()
        .flatten();
    let Some(acc) = find_account(accounts, &draft.account_id, watchers, self_cmd_tx) else {
        return Err(tf(
            "mail.worker.send.account_missing",
            &[("account", &draft.account_id)],
        ));
    };
    let mut local_copy = None;
    // Wraps the backend's error in a text naming the way it was sent.
    let (res, describe_error): (_, fn(&str) -> String) = match acc.protocol {
        ProtocolKind::Imap => {
            emit(WorkerEvent::SyncStarted(tf(
                "mail.worker.send.smtp",
                &[("email", &acc.email)],
            )));
            let sent_remote = sent_folder.as_ref().map(|f| f.remote_name.clone());
            let backend = ImapBackend::from_config(&acc, secrets);
            let thread = replied_thread(store, &acc.id, backend.as_ref().ok(), draft);
            (
                backend.and_then(|b| {
                    b.send_smtp(
                        draft,
                        sent_remote.as_deref(),
                        thread.as_ref().map(|(m, r)| (m.as_str(), r.as_str())),
                        || {
                            let keep_copy = sent_folder.is_some();
                            local_copy = mail_is_out(store, draft, outbox_id, keep_copy);
                        },
                    )
                }),
                |err| tf("mail.worker.send.smtp_error", &[("err", err)]),
            )
        }
        ProtocolKind::Exchange365 => {
            emit(WorkerEvent::SyncStarted(tf(
                "mail.worker.send.m365",
                &[("email", &acc.email)],
            )));
            let reply_to = replied_remote_id(store, &acc.id, draft);
            (
                // Graph stores the copy itself (saveToSentItems / reply send).
                GraphBackend::from_config(&acc, secrets)
                    .and_then(|b| b.send_mail(draft, reply_to.as_deref()))
                    .map(|()| {
                        mail_is_out(store, draft, outbox_id, false);
                        true
                    }),
                |err| tf("mail.worker.send.m365_error", &[("err", err)]),
            )
        }
        ProtocolKind::ExchangeOnPrem => {
            return Err(t("mail.worker.send.on_prem"));
        }
    };
    match res {
        Ok(server_has_copy) => {
            // Only keep a local copy when the server has none: otherwise the next
            // Sent sync would show the mail twice.
            match (server_has_copy, sent_folder) {
                (true, Some(folder)) => {
                    if let Some(id) = local_copy {
                        let _ = store.delete_message(&id);
                    }
                    let _ = self_cmd_tx.send(WorkerCmd::SyncFolder {
                        account_id: acc.id.clone(),
                        folder_id: folder.id,
                    });
                }
                (true, None) => {}
                (false, _) if local_copy.is_some() => {}
                (false, _) => {
                    let _ = store.record_sent_draft(draft);
                }
            }
            if let Some(prev) = draft.draft_id.as_deref() {
                uploaded.delete(store, accounts, secrets, prev);
            }
            Ok(tf(
                "mail.worker.send.sent_to",
                &[("to", &draft.to.join(", "))],
            ))
        }
        Err(err) => Err(describe_error(&err.to_string())),
    }
}

/// The server has accepted a mail: it leaves the outbox at once, so nothing sends it a second
/// time when the program ends before the copy in "Gesendet" is filed. Until then a local copy
/// there stands in for it (`keep_copy`); its id is returned.
fn mail_is_out(
    store: &MailStore,
    draft: &OutgoingDraft,
    outbox_id: Option<&str>,
    keep_copy: bool,
) -> Option<String> {
    if let Some(id) = outbox_id {
        if let Err(err) = store.outbox_remove(id) {
            warn!(error = %err, "could not take a sent mail out of the outbox");
        }
    }
    if !keep_copy {
        return None;
    }
    store.record_sent_draft(draft).ok().map(|m| m.id)
}

/// `(Message-ID, References)` of the mail an IMAP draft answers.
fn replied_thread(
    store: &MailStore,
    account_id: &str,
    backend: Option<&ImapBackend>,
    draft: &OutgoingDraft,
) -> Option<(String, String)> {
    let id = draft.in_reply_to.as_deref()?;
    store.thread_headers(id).ok().flatten().or_else(|| {
        // Cached before thread headers were stored: fetch them once.
        let orig = store.get_message(id).ok().flatten()?;
        if orig.account_id != account_id || is_local_only_uid(&orig.remote_uid) {
            return None;
        }
        let folder = store.folder_by_id(&orig.folder_id).ok().flatten()?;
        let ids = backend?
            .fetch_thread_headers(
                &folder.remote_name,
                store.folder_uid_validity(&folder.id).ok()?,
                &orig.remote_uid,
            )
            .map_err(|err| warn!(%err, "thread header backfill failed"))
            .ok()
            .flatten()?;
        let _ = store.set_thread_headers(id, &ids.0, &ids.1);
        Some(ids)
    })
}

/// The server's id of the mail a draft answers (Microsoft 365).
fn replied_remote_id(store: &MailStore, account_id: &str, draft: &OutgoingDraft) -> Option<String> {
    let orig = store.get_message(draft.in_reply_to.as_deref()?).ok()??;
    (orig.account_id == account_id && !is_local_only_uid(&orig.remote_uid))
        .then_some(orig.remote_uid)
}

/// An invitation response as the status messages name it.
fn response_label(status: EventResponseStatus) -> String {
    match status {
        EventResponseStatus::None => t("mail.worker.calendar.response.none"),
        EventResponseStatus::Accepted => t("mail.worker.calendar.response.accepted"),
        EventResponseStatus::Tentative => t("mail.worker.calendar.response.tentative"),
        EventResponseStatus::Declined => t("mail.worker.calendar.response.declined"),
        EventResponseStatus::Organizer => t("mail.worker.calendar.response.organizer"),
    }
}

fn outbox_dir(id: &str) -> PathBuf {
    AppConfig::default_data_dir().join("outbox").join(id)
}

/// How long a process may take to send a claimed outbox mail before another one may retry
/// it (covers a process that died mid-send).
pub(crate) const OUTBOX_CLAIM_LEASE: chrono::Duration = chrono::Duration::minutes(10);

/// Sends the outbox mails `pick` selects, each under a claim, so a second process (GUI and
/// daemon) never sends the same mail. A rejection keeps the mail on hold.
#[allow(clippy::too_many_arguments)]
fn flush_outbox(
    store: &MailStore,
    accounts: &mut Vec<AccountConfig>,
    secrets: &CredentialStore,
    watchers: &mut Watchers,
    self_cmd_tx: &Sender<WorkerCmd>,
    uploaded: &mut UploadedDrafts,
    emit: &dyn Fn(WorkerEvent),
    pick: impl Fn(&OutboxItem, chrono::DateTime<chrono::Utc>) -> bool,
    report: bool,
) {
    // An attempt nobody asked for shows nothing until a mail is out: offline there is no
    // event to end a "Sending…".
    let progress = |ev: WorkerEvent| {
        if report || !matches!(ev, WorkerEvent::SyncStarted(_)) {
            emit(ev);
        }
    };
    send_outbox_items(store, emit, pick, report, |item| {
        send_draft_now(
            store,
            accounts,
            secrets,
            watchers,
            self_cmd_tx,
            uploaded,
            &progress,
            &item.draft,
            Some(&item.id),
        )
    });
}

fn send_outbox_items(
    store: &MailStore,
    emit: &dyn Fn(WorkerEvent),
    pick: impl Fn(&OutboxItem, chrono::DateTime<chrono::Utc>) -> bool,
    report: bool,
    mut send: impl FnMut(&OutboxItem) -> std::result::Result<String, String>,
) {
    let now = chrono::Utc::now();
    let items = store.outbox_list().unwrap_or_default();
    let mut sent = 0usize;
    let mut offline = HashSet::new();
    for item in items.into_iter().filter(|i| pick(i, now)) {
        if offline.contains(&item.draft.account_id)
            || !store
                .outbox_claim_current(&item, OUTBOX_CLAIM_LEASE)
                .unwrap_or(false)
        {
            continue;
        }
        match send(&item) {
            Ok(_) => {
                let _ = store.outbox_remove(&item.id);
                remove_outbox_files(&item.id);
                sent += 1;
            }
            Err(error) if is_transient_send_error(&error) => {
                let _ = store.outbox_failed_again(&item.id, &error);
                if report {
                    emit(WorkerEvent::Error(tf(
                        "mail.worker.outbox.still_offline",
                        &[("error", &error)],
                    )));
                }
                // A timeout or rate limit on one server does not keep a
                // scheduled mail on another account from going out on time.
                offline.insert(item.draft.account_id);
            }
            Err(error) => {
                // Rejected for good (address, size, auth). Kept, not handed back: this may be
                // the daemon, or hours after the user wrote it.
                let _ = store.outbox_hold(&item.id, &error);
                emit(WorkerEvent::OutboxHeld {
                    subject: item.draft.subject.clone(),
                    error,
                });
            }
        }
    }
    if sent > 0 {
        emit(WorkerEvent::MailSent(tn("mail.worker.outbox.sent", sent)));
    }
    emit(WorkerEvent::StoreChanged);
}

/// Puts a mail into the outbox. Attachments are copied next to it: the originals may be moved
/// or deleted before the connection comes back.
fn queue_in_outbox(
    store: &MailStore,
    draft: &OutgoingDraft,
    error: &str,
) -> vexel_mail_core::Result<()> {
    let id = format!("outbox-{}", uuid::Uuid::new_v4());
    let queued = stash_outbox_attachments(&id, draft)?;
    store.outbox_add(&id, &queued, error)
}

/// Keeps a mail that was rejected in the outbox until the user edits or deletes it. Returns its
/// id there.
pub(crate) fn hold_in_outbox(
    store: &MailStore,
    draft: &OutgoingDraft,
    error: &str,
) -> vexel_mail_core::Result<String> {
    let id = format!("outbox-{}", uuid::Uuid::new_v4());
    let kept = stash_outbox_attachments(&id, draft).unwrap_or_else(|err| {
        // An attachment that is gone must not cost the text.
        warn!(error = %err, "could not copy attachments for the outbox");
        draft.clone()
    });
    store.outbox_add_held(&id, &kept, error)?;
    Ok(id)
}

/// The event for a mail that could not be sent and is not in the outbox yet.
fn send_failed(store: &MailStore, draft: OutgoingDraft, error: String) -> WorkerEvent {
    let outbox_id = hold_in_outbox(store, &draft, &error)
        .map_err(|err| warn!(error = %err, "could not keep the failed mail in the outbox"))
        .ok();
    WorkerEvent::SendFailed {
        outbox_id,
        draft: Box::new(draft),
        error,
        send_at: None,
    }
}

/// Copies a draft's attachments into the outbox item's own directory, so the mail can still
/// be sent later when the originals have been moved or deleted. Returns the draft pointing at
/// the copies.
pub(crate) fn stash_outbox_attachments(
    id: &str,
    draft: &OutgoingDraft,
) -> vexel_mail_core::Result<OutgoingDraft> {
    let mut queued = draft.clone();
    if draft.attachments.is_empty() {
        return Ok(queued);
    }
    let dir = outbox_dir(id);
    std::fs::create_dir_all(&dir)?;
    queued.attachments = Vec::with_capacity(draft.attachments.len());
    for (i, src) in draft.attachments.iter().enumerate() {
        let name = Path::new(src)
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| {
                tf(
                    "mail.worker.outbox.attachment_fallback",
                    &[("n", &i.to_string())],
                )
            });
        // Own sub-directory per attachment: two files of the same name both survive.
        let target = dir.join(i.to_string()).join(name);
        std::fs::create_dir_all(target.parent().unwrap_or(&dir))?;
        std::fs::copy(src, &target)?;
        queued
            .attachments
            .push(target.to_string_lossy().into_owned());
    }
    Ok(queued)
}

pub(crate) fn remove_outbox_files(id: &str) {
    let _ = std::fs::remove_dir_all(outbox_dir(id));
}

/// Deletes a mail on its server (if it has a server copy) and from the cache. Best effort:
/// used for drafts that were sent or replaced, where a leftover copy is only clutter.
fn delete_message_everywhere(
    store: &MailStore,
    accounts: &[AccountConfig],
    secrets: &CredentialStore,
    message_id: &str,
) {
    let Ok(Some(msg)) = store.get_message(message_id) else {
        return;
    };
    if !is_local_only_uid(&msg.remote_uid) {
        if let Some(acc) = accounts.iter().find(|a| a.id == msg.account_id) {
            let res = match acc.protocol {
                ProtocolKind::Imap => {
                    let folder = store.folder_by_id(&msg.folder_id).ok().flatten();
                    match folder {
                        Some(f) => ImapBackend::from_config(acc, secrets).and_then(|b| {
                            b.delete_remote(
                                &f.remote_name,
                                store.folder_uid_validity(&f.id)?,
                                &msg.remote_uid,
                            )
                        }),
                        None => Ok(()),
                    }
                }
                ProtocolKind::Exchange365 => GraphBackend::from_config(acc, secrets)
                    .and_then(|b| b.delete_remote(&msg.remote_uid)),
                ProtocolKind::ExchangeOnPrem => Ok(()),
            };
            if let Err(err) = res {
                warn!(message = %message_id, error = %err, "could not delete old draft on server");
            }
        }
    }
    let _ = store.delete_message(message_id);
}

/// Whether `cmd` saves or sends a mail that was continued from the draft `id`.
fn continues_draft(cmd: &WorkerCmd, id: &str) -> bool {
    match cmd {
        WorkerCmd::SaveDraft { draft, .. }
        | WorkerCmd::SendDraft(draft)
        | WorkerCmd::SendParked { draft, .. } => draft.draft_id.as_deref() == Some(id),
        _ => false,
    }
}

/// Local drafts of this session that the server has taken over. One of them can still be open
/// in the compose window under its local id; sending or saving it again must then replace the
/// copy on the server.
struct UploadedDrafts {
    attachments_dir: PathBuf,
    /// Local message id → account and the server's key of the draft.
    by_local_id: HashMap<String, (String, String)>,
}

impl UploadedDrafts {
    fn new(attachments_dir: &Path) -> Self {
        Self {
            attachments_dir: attachments_dir.to_path_buf(),
            by_local_id: HashMap::new(),
        }
    }

    fn add(&mut self, local_id: String, account_id: String, key: String) {
        if !key.is_empty() {
            self.by_local_id.insert(local_id, (account_id, key));
        }
    }

    /// Deletes a draft that was sent or replaced, wherever it is now.
    fn delete(
        &mut self,
        store: &MailStore,
        accounts: &[AccountConfig],
        secrets: &CredentialStore,
        id: &str,
    ) {
        let Some((account_id, key)) = self.by_local_id.remove(id) else {
            return delete_message_everywhere(store, accounts, secrets, id);
        };
        let find = || store.draft_by_key(&account_id, &key).ok().flatten();
        let found = find().or_else(|| {
            // Not fetched since it was uploaded.
            let acc = accounts.iter().find(|a| a.id == account_id)?;
            let folder = store
                .folder_by_role(&account_id, FolderRole::Drafts)
                .ok()??;
            let synced = match acc.protocol {
                ProtocolKind::Imap => ImapBackend::from_config(acc, secrets)
                    .and_then(|b| b.sync_single_folder(store, &self.attachments_dir, &folder, 10)),
                ProtocolKind::Exchange365 => GraphBackend::from_config(acc, secrets)
                    .and_then(|b| b.sync_folder(store, &self.attachments_dir, &folder, 10)),
                ProtocolKind::ExchangeOnPrem => return None,
            };
            if let Err(err) = synced {
                warn!(error = %err, "could not look up the replaced draft on the server");
            }
            find()
        });
        if let Some(id) = found {
            delete_message_everywhere(store, accounts, secrets, &id);
        }
    }
}

/// Unread mails moved on an IMAP server from here, per target folder. The next sync finds them
/// there under new ids, but they are not new to the user. Folders whose mails are not counted as
/// new anyway (trash, archive) stay out: they would be taken off the new mails elsewhere.
#[derive(Default)]
struct MovedIn {
    /// Folder id → account id and number of mails.
    by_folder: HashMap<String, (String, usize)>,
}

impl MovedIn {
    fn add(&mut self, folder: &Folder) {
        if !mail_arrives_in(folder.role) {
            return;
        }
        self.by_folder
            .entry(folder.id.clone())
            .or_insert_with(|| (folder.account_id.clone(), 0))
            .1 += 1;
    }

    /// How many of the `found` mails a sync of the folder brought are really new.
    fn settle_folder(&mut self, folder_id: &str, found: usize) -> usize {
        let moved = self.by_folder.remove(folder_id).map_or(0, |(_, n)| n);
        found.saturating_sub(moved)
    }

    /// The same for a sync of all folders of an account.
    fn settle_account(&mut self, account_id: &str, found: usize) -> usize {
        let mut moved = 0;
        self.by_folder.retain(|_, (account, n)| {
            let other = account != account_id;
            moved += if other { 0 } else { *n };
            other
        });
        found.saturating_sub(moved)
    }
}

/// The flags still to be sent of the mails of an account that are about to be moved, under the
/// ids they have on the server until then.
fn unsent_flags_of_moved(
    store: &MailStore,
    account_id: &str,
    moves: &[PendingMove],
) -> Vec<FlagChange> {
    moves
        .iter()
        .filter(|mv| mv.account_id == account_id && !is_local_only_uid(&mv.remote_uid))
        .filter_map(|mv| {
            let (unread, flagged) = store.unsent_flags_of(&mv.message_id).ok()?;
            if (unread.is_some() || flagged.is_some())
                && store.folder_uid_validity(&mv.from_folder_id).ok()? != mv.from_uid_validity
            {
                return None;
            }
            (unread.is_some() || flagged.is_some()).then(|| FlagChange {
                message_id: mv.message_id.clone(),
                folder_id: mv.from_folder_id.clone(),
                folder_remote: mv.from_remote.clone(),
                remote_uid: mv.remote_uid.clone(),
                unread,
                flagged,
            })
        })
        .collect()
}

/// Applies the configured local `MailRule`s to mails that arrived unread in an inbox since
/// the last pass: each mail is looked at once, so a mail the user marks unread again or moves
/// back is left alone. The first enabled rule that matches a mail applies (later ones are not
/// checked). Moves go through [`WorkerCmd::MoveMessages`] like the user's own, so IMAP UIDs
/// are refreshed afterwards.
fn apply_local_mail_rules(store: &MailStore, self_cmd_tx: &Sender<WorkerCmd>) {
    let Ok(unchecked) = store.rules_unchecked_ids() else {
        return;
    };
    if unchecked.is_empty() {
        return;
    }
    let rules = AppConfig::load_or_default().rules;
    if rules.iter().any(|r| r.enabled) {
        if let Ok(inbox_unread) = store.query_message_headers(
            &vexel_mail_core::FolderSelection::UnifiedInbox,
            vexel_mail_core::ListFilter::Unread,
            "",
        ) {
            let fresh: Vec<Message> = inbox_unread
                .into_iter()
                .map(|(m, _)| m)
                .filter(|m| unchecked.contains(&m.id))
                .collect();
            run_rules(store, self_cmd_tx, &rules, fresh);
        }
    }
    if let Err(err) = store.mark_rules_checked(&unchecked) {
        warn!(error = %err, "could not remember which mails the rules have seen");
    }
}

fn run_rules(
    store: &MailStore,
    self_cmd_tx: &Sender<WorkerCmd>,
    rules: &[vexel_mail_core::MailRule],
    mails: Vec<Message>,
) {
    let folders = store.list_folders().unwrap_or_default();
    let mut moves = Vec::new();
    let mut flagged_in: HashSet<String> = HashSet::new();
    for msg in mails {
        let Some(rule) = rules.iter().find(|r| r.matches(&msg)) else {
            continue;
        };
        if (rule.mark_read && msg.unread && store.set_unread(&msg.id, false).is_ok())
            | (rule.flag && !msg.flagged && store.set_flagged(&msg.id, true).is_ok())
        {
            flagged_in.insert(msg.account_id.clone());
        }
        let Some(target) = rule.move_to_folder.as_deref() else {
            continue;
        };
        let target_low = target.trim().to_lowercase();
        let Some(dest) = folders.iter().find(|f| {
            f.account_id == msg.account_id
                && (f.role.as_db_str() == target_low
                    || f.name.to_lowercase() == target_low
                    || f.display_name().to_lowercase() == target_low)
        }) else {
            warn!(rule = %rule.name, folder = %target, "rule target folder not found");
            continue;
        };
        if let Some(mv) = PendingMove::start(store, msg, dest) {
            moves.push(mv);
        }
    }
    if !moves.is_empty() {
        let _ = self_cmd_tx.send(WorkerCmd::MoveMessages(moves));
    }
    for account_id in flagged_in {
        let _ = self_cmd_tx.send(WorkerCmd::SendFlags { account_id });
    }
}

/// Spawns a helper (xdg-open, …) without leaving a zombie: a thread reaps it.
pub fn spawn_detached(cmd: &mut Command) {
    if let Ok(mut child) = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    {
        let _ = thread::Builder::new()
            .name("reap-child".into())
            .spawn(move || {
                let _ = child.wait();
            });
    }
}

/// The account's CalDAV URL, if one is configured.
fn caldav_url_of(acc: &AccountConfig) -> Option<String> {
    acc.caldav_url
        .as_deref()
        .map(str::trim)
        .filter(|u| !u.is_empty())
        .map(String::from)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    fn wait_for<T>(worker: &SyncWorker, mut pick: impl FnMut(WorkerEvent) -> Option<T>) -> T {
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            for ev in worker.poll_events() {
                if let Some(found) = pick(ev) {
                    return found;
                }
            }
            assert!(Instant::now() < deadline, "the worker did not answer");
            thread::sleep(Duration::from_millis(10));
        }
    }

    fn test_account() -> vexel_mail_core::Account {
        vexel_mail_core::Account {
            id: "worker-test".into(),
            name: "Test".into(),
            email: "test@example.org".into(),
            protocol: ProtocolKind::Imap,
            host: String::new(),
            enabled: true,
        }
    }

    #[test]
    fn an_error_is_not_replaced_by_a_success_message() {
        let finish = |errors: &[&str], reached: bool, found: bool| {
            let run = SyncRun {
                errors: errors.iter().map(|e| e.to_string()).collect(),
                reached,
            };
            let events = std::cell::RefCell::new(Vec::new());
            run.finish(
                &|ev| events.borrow_mut().push(ev),
                "sum".into(),
                found,
                usize::from(found),
            );
            events.into_inner()
        };
        let finished = |ev: &[WorkerEvent]| match ev {
            [WorkerEvent::SyncFinished { summary, new_mail }] => (summary.clone(), *new_mail),
            other => panic!("{other:?}"),
        };
        assert_eq!(finished(&finish(&[], true, false)), ("sum".into(), 0));
        assert_eq!(finished(&finish(&["x: weg"], true, false)).0, "x: weg");
        assert_eq!(
            finished(&finish(&["x: weg", "y: weg"], true, true)),
            ("x: weg · y: weg · sum".into(), 1)
        );
        // Nobody answered: an error, not a finished sync (which would retry the outbox).
        let ev = finish(&["x: weg"], false, false);
        assert!(
            matches!(&ev[..], [WorkerEvent::Error(e), WorkerEvent::StoreChanged] if e == "x: weg"),
            "{ev:?}"
        );
    }

    /// Everything for an account whose server cannot be reached: errors stay errors, nothing
    /// typed or marked is lost, and nothing is shown as still running.
    #[test]
    fn without_a_connection_nothing_is_lost_and_no_success_is_claimed() {
        let dir = std::env::temp_dir().join(format!("vexel-offline-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let db = dir.join("cache.db");
        // Nothing listens on this port of this machine.
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .and_then(|l| l.local_addr())
            .unwrap()
            .port();
        let host = "127.0.0.1";
        let mut cfg =
            AccountConfig::new_imap("off", "Test", "test@example.org", host, port, host, port);
        cfg.password_cmd = Some("echo secret".into());
        cfg.caldav_url = Some(format!("http://{host}:{port}/cal/"));
        cfg.carddav_url = Some(format!("http://{host}:{port}/card/"));
        let store = MailStore::open(&db).unwrap();
        store.upsert_account(&cfg.to_account()).unwrap();
        let folder = Folder {
            id: "off:INBOX".into(),
            account_id: "off".into(),
            name: "INBOX".into(),
            remote_name: "INBOX".into(),
            role: FolderRole::Inbox,
            unread_count: 0,
        };
        store.upsert_folder(&folder).unwrap();
        let mail = vexel_mail_core::Message {
            id: "off:INBOX:7".into(),
            remote_uid: "7".into(),
            folder_id: folder.id.clone(),
            ..store
                .record_local_draft(&OutgoingDraft {
                    account_id: "off".into(),
                    ..Default::default()
                })
                .unwrap()
        };
        store.upsert_message(&mail).unwrap();
        store.set_flagged(&mail.id, true).unwrap();
        let worker = SyncWorker::spawn(db, dir.join("att"), vec![cfg], 50, None);

        for cmd in [
            WorkerCmd::SyncAll,
            WorkerCmd::SearchServer {
                query: "Rechnung".into(),
            },
            WorkerCmd::LoadOlder {
                folder_ids: vec![folder.id.clone()],
            },
            WorkerCmd::SyncCalendarAndContacts,
        ] {
            worker.send(cmd);
            wait_for(&worker, |ev| match ev {
                WorkerEvent::Error(_) => Some(()),
                WorkerEvent::SyncFinished { summary, .. } => panic!("{summary}"),
                _ => None,
            });
        }
        let waiting = store.unsent_flags("off").unwrap();
        assert_eq!(waiting.len(), 1);
        assert_eq!(waiting[0].flagged, Some(true));

        let now = chrono::Utc::now();
        let event = CalendarEvent {
            id: "ev".into(),
            account_id: "off".into(),
            remote_id: "ev.ics".into(),
            title: "Alt".into(),
            start_at: now,
            end_at: now + chrono::Duration::hours(1),
            location: String::new(),
            organizer_name: String::new(),
            organizer_email: String::new(),
            is_all_day: false,
            response_status: EventResponseStatus::Organizer,
            body_preview: String::new(),
            meeting_url: None,
            reminder_minutes: None,
        };
        worker.send(WorkerCmd::UpdateEvent {
            original: Box::new(event.clone()),
            draft: NewEventDraft {
                account_id: "off".into(),
                title: "Neu".into(),
                start_at: now,
                end_at: now + chrono::Duration::hours(2),
                location: "Raum".into(),
                attendees: Vec::new(),
                body: "Notiz".into(),
                body_appends: false,
                recurrence: RecurrenceRule::None,
                all_day: false,
            },
        });
        let (original, draft) = wait_for(&worker, |ev| match ev {
            WorkerEvent::EventNotSaved {
                original, draft, ..
            } => Some((original, draft)),
            _ => None,
        });
        assert_eq!(*original, event);
        assert_eq!(
            (draft.title.as_str(), draft.body.as_str()),
            ("Neu", "Notiz")
        );

        let contact = Contact {
            id: "ct".into(),
            account_id: "off".into(),
            remote_id: "ct.vcf".into(),
            display_name: "Anna".into(),
            email: "anna@example.org".into(),
            phone: "123".into(),
            company: String::new(),
            job_title: String::new(),
            notes: String::new(),
            source: ContactSource::CardDav,
        };
        worker.send(WorkerCmd::SaveContact(contact.clone()));
        let back = wait_for(&worker, |ev| match ev {
            WorkerEvent::ContactNotSaved { contact, .. } => Some(contact),
            _ => None,
        });
        assert_eq!(*back, contact);
        // Also one that could not even be stored here (its account is gone).
        let homeless = Contact {
            account_id: "gone".into(),
            remote_id: String::new(),
            source: ContactSource::Local,
            ..contact
        };
        worker.send(WorkerCmd::SaveContact(homeless.clone()));
        let back = wait_for(&worker, |ev| match ev {
            WorkerEvent::ContactNotSaved { contact, .. } => Some(contact),
            _ => None,
        });
        assert_eq!(*back, homeless);

        // A mail waiting in the outbox is tried again quietly.
        let draft = OutgoingDraft {
            account_id: "off".into(),
            to: vec!["anna@example.org".into()],
            subject: "Wartet".into(),
            body_text: "Hallo".into(),
            ..Default::default()
        };
        store.outbox_add("wait", &draft, "offline").unwrap();
        worker.send(WorkerCmd::FlushOutbox {
            force: true,
            report: false,
        });
        wait_for(&worker, |ev| match ev {
            WorkerEvent::StoreChanged => Some(()),
            other => panic!("{other:?}"),
        });
        let item = &store.outbox_list().unwrap()[0];
        assert_eq!(item.kind, vexel_mail_core::OutboxKind::Retry);
        worker.shutdown_after_queued(Duration::from_secs(10));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// What a dialog waits for comes back under its own name, not as "some error": a sync that
    /// fails meanwhile must not end a login.
    #[test]
    fn a_dialogs_failure_is_told_apart_from_other_errors() {
        let dir = std::env::temp_dir().join(format!("vexel-dialog-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let db = dir.join("cache.db");
        MailStore::open(&db).unwrap();
        let worker = SyncWorker::spawn(db, dir.join("att"), Vec::new(), 50, None);
        worker.send(WorkerCmd::LoadAutoReply {
            account_id: "gone".into(),
        });
        let failed = wait_for(&worker, |ev| match ev {
            WorkerEvent::AutoReplyLoadFailed { account_id, .. } => Some(account_id),
            WorkerEvent::Error(err) => panic!("{err}"),
            _ => None,
        });
        assert_eq!(failed, "gone");

        // Nothing listens on this port of this machine.
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .and_then(|l| l.local_addr())
            .unwrap()
            .port();
        let host = "127.0.0.1";
        let mail = "test@example.org";
        let cfg = AccountConfig::new_imap("new", "Test", mail, host, port, host, port);
        worker.send(WorkerCmd::AddImapAccount {
            cfg,
            password: "secret".into(),
        });
        let err = wait_for(&worker, |ev| match ev {
            WorkerEvent::AddAccountFailed(err) => Some(err),
            WorkerEvent::Error(err) => panic!("{err}"),
            _ => None,
        });

        let mut modal = crate::ui::AccountModalState::new();
        modal.adding_failed(&err);
        assert!(modal.error_msg.is_none(), "closed meanwhile");
        modal.open_fresh();
        modal.busy = true;
        modal.adding_failed(&err);
        assert!(!modal.busy && modal.error_msg.is_some());
        modal.auto_reply.open = true;
        modal.auto_reply.loading = true;
        modal.auto_reply.account_id = "other".into();
        modal.auto_reply.loading_failed("gone", "x");
        assert!(modal.auto_reply.loading, "another account's settings");
        modal.auto_reply.loading_failed("other", "x");
        assert!(!modal.auto_reply.loading);
        worker.shutdown_after_queued(Duration::from_secs(10));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The mail of the undo-send window leaves the outbox only once it is sent; a mail the
    /// server would reject stays there (held) and comes back for editing.
    #[test]
    fn a_parked_mail_stays_in_the_outbox_until_it_is_sent() {
        let dir = std::env::temp_dir().join(format!("vexel-parked-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let db = dir.join("cache.db");
        let store = MailStore::open(&db).unwrap();
        let park = |id: &str| {
            let draft = OutgoingDraft {
                account_id: "no-such-account".into(),
                to: vec!["anna@example.org".into()],
                subject: "Parked".into(),
                body_text: "Hallo".into(),
                ..Default::default()
            };
            let claimed_until = store
                .outbox_park(id, &draft, chrono::Utc::now(), OUTBOX_CLAIM_LEASE)
                .unwrap();
            (draft, claimed_until)
        };

        // Sent (no server here: the outcome is given): gone from the outbox.
        let (draft, _) = park("undo-ok");
        assert_eq!(store.outbox_list().unwrap().len(), 1);
        let events = std::cell::RefCell::new(Vec::new());
        settle_parked_send(
            &store,
            &|ev| events.borrow_mut().push(ev),
            "undo-ok".into(),
            draft,
            Ok("sent".into()),
        );
        assert!(matches!(
            events.borrow().as_slice(),
            [WorkerEvent::MailSent(msg)] if msg == "sent"
        ));
        assert!(store.outbox_list().unwrap().is_empty());

        // A crash cannot leave a second copy queued alongside a parked one.
        let (draft, _) = park("undo-offline");
        settle_parked_send(
            &store,
            &|_| {},
            "undo-offline".into(),
            draft,
            Err("connection timed out".into()),
        );
        let retries = store.outbox_list().unwrap();
        assert_eq!(retries.len(), 1);
        assert_eq!(retries[0].id, "undo-offline");
        assert_eq!(
            (retries[0].kind, retries[0].attempts),
            (OutboxKind::Retry, 1)
        );
        store.outbox_remove("undo-offline").unwrap();

        // An account that does not exist: rejected for good.
        let worker = SyncWorker::spawn(db.clone(), dir.join("att"), Vec::new(), 50, None);
        let (draft, claimed_until) = park("undo-bad");
        worker.send(WorkerCmd::SendParked {
            id: "undo-bad".into(),
            claimed_until,
            draft,
        });
        let (id, draft) = wait_for(&worker, |ev| match ev {
            WorkerEvent::SendFailed {
                outbox_id, draft, ..
            } => Some((outbox_id.unwrap(), draft)),
            _ => None,
        });
        assert_eq!(
            (id.as_str(), draft.subject.as_str()),
            ("undo-bad", "Parked")
        );
        let left = store.outbox_list().unwrap();
        assert_eq!(left.len(), 1);
        assert_eq!(
            (left[0].id.as_str(), left[0].kind),
            ("undo-bad", OutboxKind::Held)
        );

        // Sent without being parked first: kept there as well.
        worker.send(WorkerCmd::SendDraft((*draft).clone()));
        let id = wait_for(&worker, |ev| match ev {
            WorkerEvent::SendFailed { outbox_id, .. } => outbox_id,
            _ => None,
        });
        assert_eq!(store.outbox_list().unwrap().len(), 2);
        store.outbox_remove(&id).unwrap();

        // Taken back for editing: it stays, held, until the window has opened it.
        let due = chrono::Utc::now() + chrono::Duration::hours(3);
        store.outbox_schedule("sched-1", &draft, due).unwrap();
        worker.send(WorkerCmd::OutboxTake {
            id: "sched-1".into(),
        });
        let (id, send_at) = wait_for(&worker, |ev| match ev {
            WorkerEvent::SendFailed {
                outbox_id, send_at, ..
            } => Some((outbox_id, send_at)),
            _ => None,
        });
        assert_eq!((id.as_deref(), send_at), (Some("sched-1"), Some(due)));
        let kept = store.outbox_list().unwrap();
        let kept = kept.iter().find(|i| i.id == "sched-1").unwrap();
        assert_eq!(kept.kind, OutboxKind::Held);
        store.outbox_remove("sched-1").unwrap();

        // Undone (removed) before the worker got to it: nothing is sent.
        store.outbox_remove("undo-bad").unwrap();
        worker.send(WorkerCmd::SendParked {
            id: "undo-gone".into(),
            claimed_until,
            draft: *draft,
        });
        wait_for(&worker, |ev| {
            matches!(ev, WorkerEvent::ParkedUnavailable(id) if id == "undo-gone").then_some(())
        });
        assert!(store.outbox_list().unwrap().is_empty());

        worker.shutdown_after_queued(Duration::from_secs(20));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_unreachable_server_only_delays_its_own_outbox() {
        let store = MailStore::open_in_memory().unwrap();
        let mut ids = Vec::new();
        for account in ["offline", "offline", "online"] {
            let id = uuid::Uuid::new_v4().to_string();
            let draft = OutgoingDraft {
                account_id: account.into(),
                ..Default::default()
            };
            store
                .outbox_schedule(&id, &draft, chrono::Utc::now())
                .unwrap();
            ids.push(id);
        }
        let mut tried = Vec::new();
        send_outbox_items(
            &store,
            &|_| {},
            |item, now| item.should_send(now, false),
            false,
            |item| {
                tried.push(item.id.clone());
                match item.draft.account_id.as_str() {
                    "offline" => Err("connection timed out".into()),
                    _ => Ok("sent".into()),
                }
            },
        );
        assert_eq!(tried, [ids[0].clone(), ids[2].clone()]);
        let left = store.outbox_list().unwrap();
        assert_eq!(left.len(), 2);
        assert_eq!(left[0].kind, OutboxKind::Retry);
        assert_eq!(left[1].kind, OutboxKind::Scheduled);
        assert_eq!(left[1].attempts, 0);
    }

    #[test]
    fn mails_moved_here_are_not_announced_as_new() {
        let mut moved = MovedIn::default();
        let folder = |account: &str, name: &str, role| Folder {
            id: format!("{account}:{name}"),
            account_id: account.into(),
            name: name.into(),
            remote_name: name.into(),
            role,
            unread_count: 0,
        };
        moved.add(&folder("a", "projects", FolderRole::Custom));
        moved.add(&folder("a", "projects", FolderRole::Custom));
        moved.add(&folder("b", "projects", FolderRole::Custom));
        // Two were moved there, a third one has arrived.
        assert_eq!(moved.settle_folder("a:projects", 3), 1);
        assert_eq!(moved.settle_folder("a:projects", 1), 1);
        moved.add(&folder("a", "inbox", FolderRole::Inbox));
        assert_eq!(moved.settle_account("a", 1), 0);
        assert_eq!(moved.settle_account("a", 1), 1);
        assert_eq!(moved.settle_account("b", 0), 0);
        assert_eq!(moved.settle_account("b", 2), 2);
        // An unread mail put in the trash hides no new one in the inbox.
        moved.add(&folder("a", "trash", FolderRole::Trash));
        assert_eq!(moved.settle_account("a", 1), 1);
    }

    /// The program ends right after the server took the mail: it is not in the outbox to be
    /// sent again, and there is a copy of it.
    #[test]
    fn an_accepted_mail_is_out_of_the_outbox_before_its_copy_is_filed() {
        let store = MailStore::open_in_memory().unwrap();
        store.upsert_account(&test_account()).unwrap();
        let draft = OutgoingDraft {
            account_id: test_account().id,
            to: vec!["anna@example.org".into()],
            subject: "Angebot".into(),
            body_text: "Hallo".into(),
            ..Default::default()
        };
        store
            .outbox_schedule("undo-1", &draft, chrono::Utc::now())
            .unwrap();
        let copy = mail_is_out(&store, &draft, Some("undo-1"), true).unwrap();
        assert!(store.outbox_list().unwrap().is_empty());
        let copy = store.get_message(&copy).unwrap().unwrap();
        assert_eq!(
            (copy.folder_role, copy.subject.as_str()),
            (FolderRole::Sent, "Angebot")
        );
        // Microsoft 365 files its own copy.
        assert!(mail_is_out(&store, &draft, None, false).is_none());
    }

    /// Closing the program right after writing: nothing that was queued is dropped, and a
    /// draft that cannot reach a server is in the local folder.
    #[test]
    fn everything_queued_is_done_before_the_worker_ends() {
        let dir = std::env::temp_dir().join(format!("vexel-finish-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let db = dir.join("cache.db");
        let store = MailStore::open(&db).unwrap();
        store.upsert_account(&test_account()).unwrap();
        let draft = |subject: &str, prev: Option<String>| OutgoingDraft {
            account_id: test_account().id,
            to: vec!["anna@example.org".into()],
            bcc: vec!["ben@example.org".into()],
            subject: subject.into(),
            body_text: "Hallo".into(),
            draft_id: prev,
            ..Default::default()
        };
        let first = store.record_local_draft(&draft("Erste", None)).unwrap().id;
        let second = draft("Zweite", Some(first.clone()));
        let second_id = store.record_local_draft(&second).unwrap().id;
        let binned = draft("Gelöscht", None);
        let binned_id = store.record_local_draft(&binned).unwrap().id;
        store.delete_message(&binned_id).unwrap();

        let worker = SyncWorker::spawn(db.clone(), dir.join("att"), Vec::new(), 50, None);
        worker.send(WorkerCmd::SyncAll);
        worker.send(WorkerCmd::SaveDraft {
            draft: draft("Erste", None),
            local_id: first.clone(),
        });
        worker.send(WorkerCmd::SaveDraft {
            draft: second,
            local_id: second_id.clone(),
        });
        worker.send(WorkerCmd::SaveDraft {
            draft: binned,
            local_id: binned_id.clone(),
        });
        let contact = Contact {
            id: "ct-finish".into(),
            account_id: test_account().id,
            remote_id: String::new(),
            display_name: "Anna".into(),
            email: "anna@example.org".into(),
            phone: String::new(),
            company: String::new(),
            job_title: String::new(),
            notes: String::new(),
            source: ContactSource::Local,
        };
        worker.send(WorkerCmd::SaveContact(contact));
        let started = Instant::now();
        worker.shutdown_after_queued(Duration::from_secs(20));
        assert!(started.elapsed() < Duration::from_secs(15), "did not end");

        // The continued draft replaced the first one; the deleted one did not come back.
        assert!(store.get_message(&first).unwrap().is_none());
        assert!(store.get_message(&binned_id).unwrap().is_none());
        let kept = store.saved_draft(&second_id).unwrap().unwrap();
        assert_eq!(kept.subject, "Zweite");
        assert_eq!(kept.bcc, ["ben@example.org"]);
        assert_eq!(store.list_contacts("Anna").unwrap().len(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
