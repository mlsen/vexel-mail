use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use tracing::{info, warn};
use vexel_mail_core::{
    fetch_profile, login_pkce_loopback, poll_device_code, save_token_bundle, start_device_code,
    AccountConfig, AppConfig, CredentialStore, FolderRole, GraphBackend, ImapBackend, MailStore,
    OutgoingDraft, ProtocolKind, SecretStorageKind,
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
    StartM365PkceLogin {
        tenant_id: String,
        client_id: String,
    },
    StartM365DeviceCodeLogin {
        tenant_id: String,
        client_id: String,
    },
    CancelOAuthLogin,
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
    M365AuthPrompt {
        title: String,
        url: String,
        code: Option<String>,
    },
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
    stop_all: Arc<AtomicBool>,
    oauth_cancel: Arc<AtomicBool>,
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
        let stop_all = Arc::new(AtomicBool::new(false));
        let oauth_cancel = Arc::new(AtomicBool::new(false));

        let idle_tx = cmd_tx.clone();
        let stop_clone = Arc::clone(&stop_all);
        let oauth_cancel_clone = Arc::clone(&oauth_cancel);
        let waker_clone = waker.clone();

        for acc in &initial_accounts {
            spawn_push_watcher(acc.clone(), idle_tx.clone(), Arc::clone(&stop_clone));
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
                    stop_clone,
                    oauth_cancel_clone,
                    waker_clone,
                );
            })
            .expect("failed to spawn sync worker thread");

        Self {
            cmd_tx,
            evt_rx,
            stop_all,
            oauth_cancel,
        }
    }

    pub fn send(&self, cmd: WorkerCmd) {
        if matches!(cmd, WorkerCmd::CancelOAuthLogin) {
            self.oauth_cancel.store(true, Ordering::Relaxed);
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

    pub fn shutdown(&self) {
        self.stop_all.store(true, Ordering::Relaxed);
        self.oauth_cancel.store(true, Ordering::Relaxed);
        let _ = self.cmd_tx.send(WorkerCmd::Shutdown);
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

#[allow(clippy::too_many_arguments)]
fn run_worker_loop(
    db_path: PathBuf,
    attachments_dir: PathBuf,
    mut accounts: Vec<AccountConfig>,
    sync_limit: usize,
    cmd_rx: Receiver<WorkerCmd>,
    self_cmd_tx: Sender<WorkerCmd>,
    evt_tx: Sender<WorkerEvent>,
    stop_all: Arc<AtomicBool>,
    oauth_cancel: Arc<AtomicBool>,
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
                        summary: "Demo-Modus · Füge ein IMAP- oder M365-Konto über '+ Konto' hinzu"
                            .into(),
                        fetched: 0,
                    });
                    continue;
                }
                emit(WorkerEvent::SyncStarted(format!(
                    "Synchronisiere {} Konto(en)...",
                    syncable.len()
                )));
                let mut total_fetched = 0usize;
                let mut total_updated = 0usize;
                let mut had_err = false;
                for acc in &syncable {
                    let res = match acc.protocol {
                        ProtocolKind::Imap => ImapBackend::from_config(acc, &secrets)
                            .and_then(|b| b.sync_account(&store, &attachments_dir, sync_limit)),
                        ProtocolKind::Exchange365 => GraphBackend::from_config(acc, &secrets)
                            .and_then(|b| b.sync_account(&store, &attachments_dir, sync_limit)),
                        ProtocolKind::ExchangeOnPrem => continue,
                    };
                    match res {
                        Ok(s) => {
                            total_fetched += s.fetched;
                            total_updated += s.updated;
                        }
                        Err(err) => {
                            had_err = true;
                            warn!(account = %acc.id, error = %err, "account sync failed");
                            emit(WorkerEvent::Error(format!("{}: {err}", acc.email)));
                        }
                    }
                }
                if !had_err || total_fetched > 0 || total_updated > 0 {
                    emit(WorkerEvent::SyncFinished {
                        summary: format!(
                            "Sync OK · {total_fetched} neu, {total_updated} aktualisiert"
                        ),
                        fetched: total_fetched,
                    });
                }
            }

            WorkerCmd::SyncAccount(acc_id) => {
                let Some(acc) = accounts.iter().find(|a| a.id == acc_id).cloned() else {
                    continue;
                };
                let res = match acc.protocol {
                    ProtocolKind::Imap => {
                        emit(WorkerEvent::SyncStarted(format!(
                            "Synchronisiere {}...",
                            acc.email
                        )));
                        ImapBackend::from_config(&acc, &secrets)
                            .and_then(|b| b.sync_account(&store, &attachments_dir, sync_limit))
                    }
                    ProtocolKind::Exchange365 => {
                        emit(WorkerEvent::SyncStarted(format!(
                            "M365 Delta-Sync {}...",
                            acc.email
                        )));
                        GraphBackend::from_config(&acc, &secrets)
                            .and_then(|b| b.sync_account(&store, &attachments_dir, sync_limit))
                    }
                    ProtocolKind::ExchangeOnPrem => continue,
                };
                match res {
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
                let Ok(Some(folder)) = store.folder_by_id(&folder_id) else {
                    continue;
                };
                emit(WorkerEvent::SyncStarted(format!(
                    "Lade Ordner {}...",
                    folder.name
                )));
                let res = match acc.protocol {
                    ProtocolKind::Imap => ImapBackend::from_config(&acc, &secrets).and_then(|b| {
                        b.sync_single_folder(&store, &attachments_dir, &folder, sync_limit)
                    }),
                    ProtocolKind::Exchange365 => GraphBackend::from_config(&acc, &secrets)
                        .and_then(|b| b.sync_folder(&store, &attachments_dir, &folder, sync_limit)),
                    ProtocolKind::ExchangeOnPrem => continue,
                };
                match res {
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
                    match acc.protocol {
                        ProtocolKind::Imap => {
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
                        ProtocolKind::Exchange365 => {
                            emit(WorkerEvent::SyncStarted(format!(
                                "Sende via Exchange 365 ({})...",
                                acc.email
                            )));
                            match GraphBackend::from_config(&acc, &secrets)
                                .and_then(|b| b.send_mail(&draft))
                            {
                                Ok(()) => {
                                    let _ = store.record_sent_draft(&draft);
                                    emit(WorkerEvent::MailSent(format!(
                                        "Gesendet via M365 an {}",
                                        draft.to.join(", ")
                                    )));
                                }
                                Err(err) => {
                                    emit(WorkerEvent::Error(format!("M365-Versandfehler: {err}")));
                                }
                            }
                            continue;
                        }
                        ProtocolKind::ExchangeOnPrem => {}
                    }
                }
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
                if remote_uid.starts_with("LOCAL-") {
                    continue;
                }
                if let Some(acc) = accounts.iter().find(|a| a.id == account_id).cloned() {
                    let res = match acc.protocol {
                        ProtocolKind::Imap => ImapBackend::from_config(&acc, &secrets)
                            .and_then(|b| b.set_read_remote(&folder_remote, &remote_uid, read)),
                        ProtocolKind::Exchange365 => GraphBackend::from_config(&acc, &secrets)
                            .and_then(|b| b.set_read_remote(&remote_uid, read)),
                        ProtocolKind::ExchangeOnPrem => Ok(()),
                    };
                    if let Err(err) = res {
                        warn!(account = %acc.id, error = %err, "remote set_read failed");
                    }
                }
            }

            WorkerCmd::SetFlagged {
                account_id,
                folder_remote,
                remote_uid,
                flagged,
            } => {
                if remote_uid.starts_with("LOCAL-") {
                    continue;
                }
                if let Some(acc) = accounts.iter().find(|a| a.id == account_id).cloned() {
                    let res = match acc.protocol {
                        ProtocolKind::Imap => {
                            ImapBackend::from_config(&acc, &secrets).and_then(|b| {
                                b.set_flagged_remote(&folder_remote, &remote_uid, flagged)
                            })
                        }
                        ProtocolKind::Exchange365 => GraphBackend::from_config(&acc, &secrets)
                            .and_then(|b| b.set_flagged_remote(&remote_uid, flagged)),
                        ProtocolKind::ExchangeOnPrem => Ok(()),
                    };
                    if let Err(err) = res {
                        warn!(account = %acc.id, error = %err, "remote set_flagged failed");
                    }
                }
            }

            WorkerCmd::MoveMessage {
                account_id,
                from_remote,
                to_remote,
                remote_uid,
            } => {
                if remote_uid.starts_with("LOCAL-") {
                    continue;
                }
                if let Some(acc) = accounts.iter().find(|a| a.id == account_id).cloned() {
                    let res = match acc.protocol {
                        ProtocolKind::Imap => ImapBackend::from_config(&acc, &secrets)
                            .and_then(|b| b.move_remote(&from_remote, &to_remote, &remote_uid)),
                        ProtocolKind::Exchange365 => GraphBackend::from_config(&acc, &secrets)
                            .and_then(|b| b.move_remote(&remote_uid, &to_remote)),
                        ProtocolKind::ExchangeOnPrem => Ok(()),
                    };
                    if let Err(err) = res {
                        emit(WorkerEvent::Error(format!(
                            "Verschieben fehlgeschlagen: {err}"
                        )));
                    } else {
                        emit(WorkerEvent::StoreChanged);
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

                        spawn_push_watcher(cfg.clone(), self_cmd_tx.clone(), Arc::clone(&stop_all));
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

            WorkerCmd::StartM365PkceLogin {
                tenant_id,
                client_id,
            } => {
                oauth_cancel.store(false, Ordering::Relaxed);
                emit(WorkerEvent::SyncStarted(
                    "Starte Exchange 365 Browser-Login (PKCE)...".into(),
                ));
                let evt_tx_clone = evt_tx.clone();
                let waker_c = waker.clone();
                let result = login_pkce_loopback(&tenant_id, &client_id, &oauth_cancel, |url| {
                    let _ = Command::new("xdg-open")
                        .arg(url)
                        .stdin(Stdio::null())
                        .stdout(Stdio::null())
                        .stderr(Stdio::null())
                        .spawn();
                    let _ = evt_tx_clone.send(WorkerEvent::M365AuthPrompt {
                        title: "Im Browser anmelden (OAuth2 PKCE aktiv)...".into(),
                        url: url.to_string(),
                        code: None,
                    });
                    if let Some(ref w) = waker_c {
                        w.wake();
                    }
                });
                match result {
                    Ok(bundle) => {
                        finish_m365_login(
                            &tenant_id,
                            &client_id,
                            bundle,
                            &store,
                            &secrets,
                            &mut accounts,
                            &self_cmd_tx,
                            &stop_all,
                            &emit,
                        );
                    }
                    Err(err) => {
                        warn!(error = %err, "M365 PKCE login failed");
                        emit(WorkerEvent::Error(format!(
                            "M365 Login fehlgeschlagen: {err}"
                        )));
                    }
                }
            }

            WorkerCmd::StartM365DeviceCodeLogin {
                tenant_id,
                client_id,
            } => {
                oauth_cancel.store(false, Ordering::Relaxed);
                emit(WorkerEvent::SyncStarted(
                    "Fordere Microsoft Device-Code an...".into(),
                ));
                let prompt = match start_device_code(&tenant_id, &client_id) {
                    Ok(p) => p,
                    Err(err) => {
                        warn!(error = %err, "M365 device code request failed");
                        emit(WorkerEvent::Error(format!("{err}")));
                        continue;
                    }
                };

                info!(
                    uri = %prompt.verification_uri,
                    code = %prompt.user_code,
                    "M365 device code issued"
                );
                emit(WorkerEvent::M365AuthPrompt {
                    title: "Code im Browser eingeben (Host oder VM):".into(),
                    url: prompt.verification_uri.clone(),
                    code: Some(prompt.user_code.clone()),
                });

                match poll_device_code(&tenant_id, &client_id, &prompt, &oauth_cancel) {
                    Ok(bundle) => {
                        finish_m365_login(
                            &tenant_id,
                            &client_id,
                            bundle,
                            &store,
                            &secrets,
                            &mut accounts,
                            &self_cmd_tx,
                            &stop_all,
                            &emit,
                        );
                    }
                    Err(err) => {
                        warn!(error = %err, "M365 device code login failed");
                        emit(WorkerEvent::Error(format!(
                            "M365 Login fehlgeschlagen: {err}"
                        )));
                    }
                }
            }
        }
    }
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
    stop_all: &Arc<AtomicBool>,
    emit: &impl Fn(WorkerEvent),
) {
    let profile = match fetch_profile(&bundle.access_token) {
        Ok(p) => p,
        Err(err) => {
            emit(WorkerEvent::Error(format!(
                "Profilabruf (/me) fehlgeschlagen: {err}"
            )));
            return;
        }
    };
    let acc_id = slugify_m365_id(&profile.email);
    let storage = match save_token_bundle(secrets, &acc_id, &bundle) {
        Ok(SecretStorageKind::SecretService) => "Secret Service",
        Ok(SecretStorageKind::LocalProtectedFile) => "secrets.toml (0600)",
        Err(err) => {
            emit(WorkerEvent::Error(format!(
                "OAuth2-Token konnte nicht gespeichert werden: {err}"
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
    let mut app_cfg = AppConfig::load_or_default();
    app_cfg.upsert_account_config(cfg.clone());
    if let Err(err) = app_cfg.save_default() {
        emit(WorkerEvent::Error(format!(
            "Config konnte nicht gespeichert werden: {err}"
        )));
        return;
    }

    let _ = store.remove_demo_accounts();
    let _ = store.upsert_account(&cfg.to_account());
    if let Some(existing) = accounts.iter_mut().find(|a| a.id == cfg.id) {
        *existing = cfg.clone();
    } else {
        accounts.push(cfg.clone());
    }

    info!(account = %cfg.id, email = %cfg.email, storage, "Exchange 365 account connected");
    emit(WorkerEvent::AccountAdded {
        cfg: Box::new(cfg.clone()),
        summary: format!(
            "Exchange 365 verbunden ({}) · Token in {storage}",
            cfg.email
        ),
    });

    spawn_push_watcher(cfg.clone(), self_cmd_tx.clone(), Arc::clone(stop_all));
    let _ = self_cmd_tx.send(WorkerCmd::SyncAccount(cfg.id));
}
