//! `vexel-mail daemon`: syncs, sends and notifies while the window is closed.

use std::time::{Duration, Instant};

use tracing::{error, info, warn};
use vexel_mail_core::i18n::{t, tf, tn};
use vexel_mail_core::{AppConfig, MailStore};

use crate::app::OUTBOX_RETRY_INTERVAL;
use crate::instance;
use crate::worker::{SyncWorker, WorkerCmd};

/// Set by SIGTERM/SIGINT: the daemon finishes what is queued (sends, moves) and exits.
static DAEMON_STOP: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

extern "C" fn on_daemon_signal(_: libc::c_int) {
    DAEMON_STOP.store(true, std::sync::atomic::Ordering::SeqCst);
}

/// Modification time and size of config.toml, to notice edits made by the window.
fn config_stamp() -> Option<(std::time::SystemTime, u64)> {
    let meta = std::fs::metadata(AppConfig::default_config_path()).ok()?;
    Some((meta.modified().ok()?, meta.len()))
}

/// Whether the worker must restart for `new`: an account added, removed or edited, or a
/// different sync limit. (Compared as JSON: TOML cannot serialize a bare list.)
fn worker_settings_changed(old: &AppConfig, new: &AppConfig) -> bool {
    let accounts = |c: &AppConfig| serde_json::to_string(&c.accounts).unwrap_or_default();
    accounts(old) != accounts(new) || old.sync_limit != new.sync_limit
}

fn spawn_daemon_worker(cfg: &AppConfig) -> Option<SyncWorker> {
    if cfg.accounts.is_empty() {
        info!("no accounts configured; daemon waiting for config changes");
        return None;
    }
    let worker = SyncWorker::spawn(
        cfg.resolved_db_path(),
        cfg.attachments_dir(),
        cfg.accounts.clone(),
        cfg.sync_limit,
        None,
    );
    worker.send(WorkerCmd::SyncAll);
    info!(accounts = cfg.accounts.len(), "daemon worker started");
    Some(worker)
}

/// Lightweight headless background sync daemon (`vexel-mail daemon`): keeps IMAP IDLE,
/// scheduled outbox sends, calendar reminders, and clickable new-mail desktop notifications
/// running with minimal RAM even while the Wayland window is closed. While the window is open
/// it leaves notifications, reminders and the outbox to it. It picks up account changes from
/// config.toml and exits cleanly on SIGTERM/SIGINT once queued work is done.
pub(crate) fn run_background_daemon() -> i32 {
    use std::sync::atomic::Ordering;
    // SAFETY: the handler only stores to an atomic.
    unsafe {
        libc::signal(
            libc::SIGTERM,
            on_daemon_signal as extern "C" fn(libc::c_int) as libc::sighandler_t,
        );
        libc::signal(
            libc::SIGINT,
            on_daemon_signal as extern "C" fn(libc::c_int) as libc::sighandler_t,
        );
    }
    let mut cfg = AppConfig::load_or_default();
    let mut stamp = config_stamp();
    let db_path = cfg.resolved_db_path();
    let store = match MailStore::open(&db_path) {
        Ok(s) => s,
        Err(err) => {
            error!(error = %err, "daemon failed to open SQLite cache");
            return 1;
        }
    };
    let mut worker = spawn_daemon_worker(&cfg);
    info!("vexel-mail background daemon started");

    let now = Instant::now();
    let mut next_outbox = now + OUTBOX_RETRY_INTERVAL;
    let mut next_periodic_sync = now + Duration::from_secs(300);
    let mut next_reminders = now;
    let mut next_config_check = now + Duration::from_secs(10);

    while !DAEMON_STOP.load(Ordering::SeqCst) {
        if Instant::now() >= next_config_check {
            next_config_check = Instant::now() + Duration::from_secs(10);
            let current = config_stamp();
            if current != stamp {
                stamp = current;
                match AppConfig::load_for_update() {
                    Ok(new) => {
                        if worker_settings_changed(&cfg, &new) {
                            info!("accounts changed in config.toml; restarting the daemon worker");
                            if let Some(w) = worker.take() {
                                w.shutdown_after_queued(Duration::from_secs(20));
                            }
                            worker = spawn_daemon_worker(&new);
                        }
                        cfg = new;
                    }
                    Err(err) => {
                        warn!(error = %err, "config.toml unreadable; keeping the old settings")
                    }
                }
            }
        }

        let window_open = instance::gui_running(&db_path);
        if let Some(w) = worker.as_ref() {
            for ev in w.poll_events() {
                use crate::worker::WorkerEvent;
                match ev {
                    WorkerEvent::SyncFinished { fetched, .. } => {
                        if fetched > 0 && cfg.notify_new_mail && !window_open {
                            send_clickable_mail_notification(&tn(
                                "mail.app.notify.new_mail",
                                fetched,
                            ));
                        }
                    }
                    WorkerEvent::OutboxHeld { subject, error } => {
                        warn!(%subject, %error, "outbox mail rejected, kept in the outbox");
                        send_clickable_mail_notification(&tf(
                            "mail.worker.outbox.rejected",
                            &[("subject", &subject), ("error", &error)],
                        ));
                    }
                    // No compose window to hand a failed draft back to: keep it in the outbox.
                    WorkerEvent::SendFailed { draft, error, .. } => {
                        warn!(%error, "send failed in the daemon, keeping the mail in the outbox");
                        let id = format!("outbox-{}", uuid::Uuid::new_v4());
                        let kept = crate::worker::stash_outbox_attachments(&id, &draft)
                            .and_then(|queued| store.outbox_add(&id, &queued, &error))
                            .and_then(|()| store.outbox_hold(&id, &error));
                        if let Err(err) = kept {
                            error!(error = %err, subject = %draft.subject, "could not keep failed mail");
                        }
                    }
                    WorkerEvent::Error(msg) => warn!(%msg, "daemon worker error"),
                    _ => {}
                }
            }
        }

        // With the window open, it shows reminders and runs the outbox itself.
        if !window_open && Instant::now() >= next_reminders {
            next_reminders = Instant::now() + Duration::from_secs(20);
            let now_utc = chrono::Utc::now();
            for ev in store.list_events("").unwrap_or_default() {
                let Some(fire_at) = ev.reminder_at(cfg.reminder_minutes) else {
                    continue;
                };
                if now_utc >= fire_at
                    && now_utc <= ev.start_at + chrono::Duration::minutes(5)
                    && store.claim_reminder(&ev.id, ev.start_at).unwrap_or(false)
                {
                    let (summary, body) = crate::app::reminder_text(&ev, now_utc);
                    vexel_ui::send_desktop_notification(
                        &t("mail.common.app_name"),
                        &summary,
                        &body,
                    );
                }
            }
        }
        if let Some(w) = worker.as_ref() {
            if !window_open && Instant::now() >= next_outbox {
                next_outbox = Instant::now() + OUTBOX_RETRY_INTERVAL;
                w.send(WorkerCmd::FlushOutbox {
                    force: false,
                    report: false,
                });
            }
            if !window_open && Instant::now() >= next_periodic_sync {
                next_periodic_sync = Instant::now() + Duration::from_secs(300);
                w.send(WorkerCmd::SyncAll);
            }
        }
        std::thread::sleep(Duration::from_secs(1));
    }
    info!("daemon stopping; finishing queued work");
    if let Some(w) = worker {
        w.shutdown_after_queued(Duration::from_secs(30));
    }
    0
}

/// Sends a desktop notification with a clickable "Open" action that launches `vexel-mail`
/// when `notify-send` supports `--action`, falling back to a standard notification otherwise.
fn send_clickable_mail_notification(body: &str) {
    let app_name = t("mail.common.app_name");
    let summary = t("mail.app.notify.new_mail_title");
    let open_lbl = t("mail.app.notify.open");
    let body = body.to_string();
    std::thread::spawn(move || {
        let out = std::process::Command::new("notify-send")
            .args([
                "-a",
                &app_name,
                "-i",
                "vexel-mail",
                "--action",
                &format!("open={open_lbl}"),
                &summary,
                &body,
            ])
            .output();
        match out {
            Ok(o) if o.status.success() => {
                if String::from_utf8_lossy(&o.stdout).trim() == "open" {
                    if let Ok(exe) = std::env::current_exe() {
                        crate::worker::spawn_detached(&mut std::process::Command::new(exe));
                    }
                }
            }
            _ => vexel_ui::send_desktop_notification(&app_name, &summary, &body),
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn added_or_changed_accounts_restart_the_worker() {
        let empty: AppConfig = toml::from_str("").unwrap();
        let one: AppConfig = toml::from_str(
            "[[accounts]]\nid = \"a\"\nname = \"A\"\nemail = \"a@example.org\"\nprotocol = \"imap\"\n",
        )
        .unwrap();
        assert!(worker_settings_changed(&empty, &one));
        assert!(worker_settings_changed(&one, &empty));
        assert!(!worker_settings_changed(&one, &one.clone()));
        let mut renamed = one.clone();
        renamed.accounts[0].name = "B".into();
        assert!(worker_settings_changed(&one, &renamed));
    }
}
