use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::Arc;
use std::thread;

use tracing::{info, warn};
use vexel_mail_core::{
    AccountConfig, AppConfig, CredentialStore, FolderRole, ImapBackend, MailStore, OutgoingDraft,
    ProtocolKind, SecretStorageKind,
};

use crate::waker::Waker;

#[derive(Debug)]
pub enum WorkerCmd {
    SyncAll,
    SyncAccount(String),
    SyncFolder {
        account_id: String,
        folder_id: String,
    },
    SendDraft(OutgoingDraft),
    SetRead {
        account_id: String,
        folder_remote: String,
        remote_uid: String,
        read: bool,
    },
    SetFlagged {
        account_id: String,
        folder_remote: String,
        remote_uid: String,
        flagged: bool,
    },
    MoveMessage {
        account_id: String,
        from_remote: String,
        to_remote: String,
        remote_uid: String,
    },
    AddImapAccount {
        cfg: AccountConfig,
        password: String,
    },
    Shutdown,
}

#[derive(Debug)]
pub enum WorkerEvent {
    SyncStarted(String),
    SyncFinished {
        summary: String,
        fetched: usize,
    },
    MailSent(String),
    AccountAdded {
        cfg: Box<AccountConfig>,
        summary: String,
    },
    Error(String),
    StoreChanged,
}

pub struct SyncWorker {
    cmd_tx: Sender<WorkerCmd>,
    evt_rx: Receiver<WorkerEvent>,
    idle_stop: Arc<AtomicBool>,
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
        let idle_stop = Arc::new(AtomicBool::new(false));

        let idle_tx = cmd_tx.clone();
        let idle_stop_clone = Arc::clone(&idle_stop);
        let waker_clone = waker.clone();

        // Spawn IDLE watchers for initially configured IMAP accounts
        for acc in &initial_accounts {
            if acc.protocol == ProtocolKind::Imap {
                spawn_idle_thread(acc.clone(), idle_tx.clone(), Arc::clone(&idle_stop_clone));
            }
        }

        thread::Builder::new()
            .name("vexel-mail-sync".into())
            .spawn(move || {
                run_worker_loop(
                    db_path,
                    attachments_dir,
                    initial_accounts,
                    sync_limit.max(10),
                    cmd_rx,
                    idle_tx,
                    evt_tx,
                    idle_stop_clone,
                    waker_clone,
                );
            })
            .expect("failed to spawn sync worker thread");

        Self {
            cmd_tx,
            evt_rx,
            idle_stop,
        }
    }

    pub fn send(&self, cmd: WorkerCmd) {
        let _ = self.cmd_tx.send(cmd);
    }

    pub fn poll_events(&self) -> Vec<WorkerEvent> {
        let mut out = Vec::new();
        while let Ok(ev) = self.evt_rx.try_recv() {
            out.push(ev);
        }
        out
    }

    pub fn shutdown(&self) {
        self.idle_stop.store(true, Ordering::Relaxed);
        let _ = self.cmd_tx.send(WorkerCmd::Shutdown);
    }
}

fn spawn_idle_thread(cfg: AccountConfig, cmd_tx: Sender<WorkerCmd>, stop: Arc<AtomicBool>) {
    let acc_id = cfg.id.clone();
    let _ = thread::Builder::new()
        .name(format!("imap-idle-{acc_id}"))
        .spawn(move || {
            let secrets = CredentialStore::new();
            ImapBackend::run_idle_loop(cfg, secrets, stop, move |id| {
                let _ = cmd_tx.send(WorkerCmd::SyncAccount(id.to_string()));
            });
        });
}

#[allow(clippy::too_many_arguments)]
fn run_worker_loop(
    db_path: PathBuf,
    attachments_dir: PathBuf,
    mut accounts: Vec<AccountConfig>,
    sync_limit: usize,
    cmd_rx: Receiver<WorkerCmd>,
    self_cmd_tx: Sender<WorkerCmd>,
    evt_tx: Sender<WorkerEvent>,
    idle_stop: Arc<AtomicBool>,
    waker: Option<Waker>,
) {
    let emit = |ev: WorkerEvent| {
        let _ = evt_tx.send(ev);
        if let Some(ref w) = waker {
            w.wake();
        }
    };

    let Ok(store) = MailStore::open(&db_path) else {
        emit(WorkerEvent::Error(
            "Worker konnte SQLite-Cache nicht öffnen".into(),
        ));
        return;
    };
    let secrets = CredentialStore::new();

    while let Ok(cmd) = cmd_rx.recv() {
        match cmd {
            WorkerCmd::Shutdown => break,

            WorkerCmd::SyncAll => {
                let imap_accs: Vec<AccountConfig> = accounts
                    .iter()
                    .filter(|a| a.protocol == ProtocolKind::Imap)
                    .cloned()
                    .collect();
                if imap_accs.is_empty() {
                    emit(WorkerEvent::SyncFinished {
                        summary: "Demo-Modus · Füge ein IMAP-Konto über '+ Konto' hinzu".into(),
                        fetched: 0,
                    });
                    continue;
                }
                emit(WorkerEvent::SyncStarted(format!(
                    "Synchronisiere {} Konto(en)...",
                    imap_accs.len()
                )));
                let mut total_fetched = 0usize;
                let mut total_updated = 0usize;
                let mut had_err = false;
                for acc in &imap_accs {
                    match ImapBackend::from_config(acc, &secrets)
                        .and_then(|b| b.sync_account(&store, &attachments_dir, sync_limit))
                    {
                        Ok(s) => {
                            total_fetched += s.fetched;
                            total_updated += s.updated;
                        }
                        Err(err) => {
                            had_err = true;
                            warn!(account = %acc.id, error = %err, "IMAP sync failed");
                            emit(WorkerEvent::Error(format!("{}: {err}", acc.email)));
                        }
                    }
                }
                if !had_err || total_fetched > 0 || total_updated > 0 {
                    emit(WorkerEvent::SyncFinished {
                        summary: format!(
                            "IMAP Sync OK · {total_fetched} neu, {total_updated} aktualisiert"
                        ),
                        fetched: total_fetched,
                    });
                }
            }

            WorkerCmd::SyncAccount(acc_id) => {
                let Some(acc) = accounts.iter().find(|a| a.id == acc_id).cloned() else {
                    continue;
                };
                if acc.protocol != ProtocolKind::Imap {
                    continue;
                }
                emit(WorkerEvent::SyncStarted(format!(
                    "Synchronisiere {}...",
                    acc.email
                )));
                match ImapBackend::from_config(&acc, &secrets)
                    .and_then(|b| b.sync_account(&store, &attachments_dir, sync_limit))
                {
                    Ok(s) => {
                        emit(WorkerEvent::SyncFinished {
                            summary: format!(
                                "{} aktuell · {} neu, {} aktualisiert",
                                acc.email, s.fetched, s.updated
                            ),
                            fetched: s.fetched,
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
                if acc.protocol != ProtocolKind::Imap {
                    continue;
                }
                let Ok(Some(folder)) = store.folder_by_id(&folder_id) else {
                    continue;
                };
                emit(WorkerEvent::SyncStarted(format!(
                    "Lade Ordner {}...",
                    folder.name
                )));
                match ImapBackend::from_config(&acc, &secrets).and_then(|b| {
                    b.sync_single_folder(&store, &attachments_dir, &folder, sync_limit)
                }) {
                    Ok(s) => {
                        emit(WorkerEvent::SyncFinished {
                            summary: format!("{}: {} neu", folder.name, s.fetched),
                            fetched: s.fetched,
                        });
                    }
                    Err(err) => {
                        emit(WorkerEvent::Error(format!("{}: {err}", folder.name)));
                    }
                }
            }

            WorkerCmd::SendDraft(draft) => {
                if let Some(acc) = accounts.iter().find(|a| a.id == draft.account_id).cloned() {
                    if acc.protocol == ProtocolKind::Imap {
                        emit(WorkerEvent::SyncStarted(format!(
                            "Sende via SMTP ({})...",
                            acc.email
                        )));
                        let sent_remote = store
                            .folder_by_role(&acc.id, FolderRole::Sent)
                            .ok()
                            .flatten()
                            .map(|f| f.remote_name);
                        match ImapBackend::from_config(&acc, &secrets)
                            .and_then(|b| b.send_smtp(&draft, sent_remote.as_deref()))
                        {
                            Ok(()) => {
                                let _ = store.record_sent_draft(&draft);
                                emit(WorkerEvent::MailSent(format!(
                                    "Gesendet an {}",
                                    draft.to.join(", ")
                                )));
                            }
                            Err(err) => {
                                emit(WorkerEvent::Error(format!("SMTP-Fehler: {err}")));
                            }
                        }
                        continue;
                    }
                }
                // Demo / offline account fallback
                match store.record_sent_draft(&draft) {
                    Ok(_) => emit(WorkerEvent::MailSent(
                        "Lokal gespeichert (Demo-Konto / Gesendet)".into(),
                    )),
                    Err(err) => emit(WorkerEvent::Error(format!("Fehler: {err}"))),
                }
            }

            WorkerCmd::SetRead {
                account_id,
                folder_remote,
                remote_uid,
                read,
            } => {
                if let Some(acc) = accounts.iter().find(|a| a.id == account_id).cloned() {
                    if acc.protocol == ProtocolKind::Imap && !remote_uid.starts_with("LOCAL-") {
                        if let Err(err) = ImapBackend::from_config(&acc, &secrets)
                            .and_then(|b| b.set_read_remote(&folder_remote, &remote_uid, read))
                        {
                            warn!(error = %err, "IMAP set_read failed");
                        }
                    }
                }
            }

            WorkerCmd::SetFlagged {
                account_id,
                folder_remote,
                remote_uid,
                flagged,
            } => {
                if let Some(acc) = accounts.iter().find(|a| a.id == account_id).cloned() {
                    if acc.protocol == ProtocolKind::Imap && !remote_uid.starts_with("LOCAL-") {
                        if let Err(err) = ImapBackend::from_config(&acc, &secrets).and_then(|b| {
                            b.set_flagged_remote(&folder_remote, &remote_uid, flagged)
                        }) {
                            warn!(error = %err, "IMAP set_flagged failed");
                        }
                    }
                }
            }

            WorkerCmd::MoveMessage {
                account_id,
                from_remote,
                to_remote,
                remote_uid,
            } => {
                if let Some(acc) = accounts.iter().find(|a| a.id == account_id).cloned() {
                    if acc.protocol == ProtocolKind::Imap && !remote_uid.starts_with("LOCAL-") {
                        if let Err(err) = ImapBackend::from_config(&acc, &secrets)
                            .and_then(|b| b.move_remote(&from_remote, &to_remote, &remote_uid))
                        {
                            emit(WorkerEvent::Error(format!("IMAP Verschieben: {err}")));
                        } else {
                            emit(WorkerEvent::StoreChanged);
                        }
                    }
                }
            }

            WorkerCmd::AddImapAccount { cfg, password } => {
                emit(WorkerEvent::SyncStarted(format!(
                    "Prüfe Verbindung zu {}...",
                    cfg.imap_host.as_deref().unwrap_or("")
                )));
                let backend = ImapBackend::with_password(cfg.clone(), password.clone());
                match backend.test_connection() {
                    Ok(info_msg) => {
                        let storage = match secrets.store_password(&cfg.id, &password) {
                            Ok(SecretStorageKind::SecretService) => "Secret Service",
                            Ok(SecretStorageKind::LocalProtectedFile) => "secrets.toml (0600)",
                            Err(err) => {
                                emit(WorkerEvent::Error(format!(
                                    "Passwort konnte nicht gespeichert werden: {err}"
                                )));
                                continue;
                            }
                        };
                        let mut app_cfg = AppConfig::load_or_default();
                        app_cfg.upsert_account_config(cfg.clone());
                        if let Err(err) = app_cfg.save_default() {
                            emit(WorkerEvent::Error(format!(
                                "Config konnte nicht gespeichert werden: {err}"
                            )));
                            continue;
                        }
                        let _ = store.remove_demo_accounts();
                        let _ = store.upsert_account(&cfg.to_account());

                        if let Some(existing) = accounts.iter_mut().find(|a| a.id == cfg.id) {
                            *existing = cfg.clone();
                        } else {
                            accounts.push(cfg.clone());
                        }

                        info!(account = %cfg.id, storage, "IMAP account added");
                        emit(WorkerEvent::AccountAdded {
                            cfg: Box::new(cfg.clone()),
                            summary: format!("{info_msg} · Passwort in {storage}"),
                        });

                        // Immediately sync the newly added account and start IDLE watcher
                        spawn_idle_thread(cfg.clone(), self_cmd_tx.clone(), Arc::clone(&idle_stop));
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
                        emit(WorkerEvent::Error(format!(
                            "Verbindung fehlgeschlagen: {err}"
                        )));
                    }
                }
            }
        }
    }
}
