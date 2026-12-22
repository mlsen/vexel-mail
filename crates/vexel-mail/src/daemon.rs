//! `vexel-mail daemon`: syncs, sends and notifies while the window is closed.

use std::io::{BufRead, BufReader};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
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
    // While a window is open it does everything itself, syncing included (see the loop).
    let mut was_window_open = instance::gui_running(&db_path);
    let mut worker = if was_window_open {
        None
    } else {
        spawn_daemon_worker(&cfg)
    };
    let mut notifier = ClickableNotifier::default();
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
                            info!("accounts changed in config.toml");
                            if let Some(w) = worker.take() {
                                w.shutdown_after_queued(Duration::from_secs(20));
                            }
                            if !was_window_open {
                                worker = spawn_daemon_worker(&new);
                            }
                        }
                        cfg = new;
                    }
                    Err(err) => {
                        warn!(error = %err, "config.toml unreadable; keeping the old settings")
                    }
                }
            }
        }

        // The window syncs, sends and notifies itself. Two processes syncing the same
        // accounts into one cache raced for every new mail: whoever stored it first counted
        // it as new, so when that was the daemon (which stays quiet while a window is open)
        // nobody announced it. So the daemon's worker rests while a window is open.
        let window_open = instance::gui_running(&db_path);
        if window_open != was_window_open {
            was_window_open = window_open;
            if window_open {
                if let Some(w) = worker.take() {
                    info!("window opened; leaving sync to it");
                    w.shutdown_after_queued(Duration::from_secs(20));
                }
            } else {
                info!("window closed; daemon syncs again");
                worker = spawn_daemon_worker(&cfg);
                next_periodic_sync = Instant::now() + Duration::from_secs(300);
            }
        }
        if let Some(w) = worker.as_ref() {
            for ev in w.poll_events() {
                use crate::worker::WorkerEvent;
                match ev {
                    WorkerEvent::SyncFinished { fetched, .. } => {
                        if fetched > 0 && cfg.notify_new_mail && !window_open {
                            notifier.show(&tn("mail.app.notify.new_mail", fetched));
                        }
                    }
                    WorkerEvent::OutboxHeld { subject, error } => {
                        warn!(%subject, %error, "outbox mail rejected, kept in the outbox");
                        notifier.show(&tf(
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

/// The daemon's notification with an "Open" button that starts the window (or brings the
/// running one to the front).
///
/// `notify-send --action` only returns once the notification is clicked or closed. A
/// notification service that reports neither (VEXEL Shell shows the toast, but has no action
/// buttons and no "closed" signal) keeps it waiting forever, so one process and one thread
/// per new-mail notification piled up for as long as the daemon ran. At most one is kept
/// waiting now: the next notification takes the place of the previous one on screen and ends
/// its process, and so does the end of the daemon.
#[derive(Default)]
struct ClickableNotifier {
    current: Option<Waiting>,
}

/// A `notify-send` still waiting for its notification to be clicked or closed.
struct Waiting {
    child: Arc<Mutex<Child>>,
    /// The notification's id, once `notify-send --print-id` has printed it.
    id: Arc<Mutex<Option<u32>>>,
}

impl ClickableNotifier {
    fn show(&mut self, body: &str) {
        let app_name = t("mail.common.app_name");
        let summary = t("mail.app.notify.new_mail_title");
        let replaces = self.dismiss();
        let args = notify_send_args(
            &app_name,
            &summary,
            body,
            &t("mail.app.notify.open"),
            replaces,
        );
        let spawned = Command::new("notify-send")
            .args(&args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn();
        let Ok(mut child) = spawned else {
            // No notify-send: the plain notification has its own fallback.
            vexel_ui::send_desktop_notification(&app_name, &summary, body);
            return;
        };
        let stdout = child.stdout.take();
        let child = Arc::new(Mutex::new(child));
        let id = Arc::new(Mutex::new(None));
        self.current = Some(Waiting {
            child: Arc::clone(&child),
            id: Arc::clone(&id),
        });
        let body = body.to_string();
        std::thread::spawn(move || {
            let mut clicked = false;
            if let Some(out) = stdout {
                // First the id, then (if it is clicked) the name of the action.
                for line in BufReader::new(out).lines().map_while(Result::ok) {
                    match line.trim().parse::<u32>() {
                        Ok(n) => *id.lock().unwrap_or_else(|e| e.into_inner()) = Some(n),
                        Err(_) => clicked |= line.trim() == "open",
                    }
                }
            }
            let _ = child.lock().unwrap_or_else(|e| e.into_inner()).wait();
            let shown = id.lock().unwrap_or_else(|e| e.into_inner()).is_some();
            if clicked {
                if let Ok(exe) = std::env::current_exe() {
                    crate::worker::spawn_detached(&mut Command::new(exe));
                }
            } else if !shown {
                // A notify-send too old for --action/--print-id showed nothing.
                vexel_ui::send_desktop_notification(&app_name, &summary, &body);
            }
        });
    }

    /// Ends the `notify-send` still waiting, if any; returns the id of its notification so
    /// the next one can replace it.
    fn dismiss(&mut self) -> Option<u32> {
        let waiting = self.current.take()?;
        let _ = waiting
            .child
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .kill();
        let id = *waiting.id.lock().unwrap_or_else(|e| e.into_inner());
        id
    }
}

impl Drop for ClickableNotifier {
    fn drop(&mut self) {
        self.dismiss();
    }
}

fn notify_send_args(
    app_name: &str,
    summary: &str,
    body: &str,
    open_label: &str,
    replaces: Option<u32>,
) -> Vec<String> {
    let mut args = vec![
        "-a".to_string(),
        app_name.to_string(),
        "-i".to_string(),
        "vexel-mail".to_string(),
        "--print-id".to_string(),
        format!("--action=open={open_label}"),
    ];
    if let Some(id) = replaces {
        args.push(format!("--replace-id={id}"));
    }
    // After `--`, a subject starting with `-` is text, not an option.
    args.extend(["--".to_string(), summary.to_string(), body.to_string()]);
    args
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn notifications_replace_the_one_before() {
        let first = notify_send_args("VEXEL Mail", "Neue Nachrichten", "-3 %", "Öffnen", None);
        assert_eq!(
            first,
            [
                "-a",
                "VEXEL Mail",
                "-i",
                "vexel-mail",
                "--print-id",
                "--action=open=Öffnen",
                "--",
                "Neue Nachrichten",
                "-3 %"
            ]
        );
        let next = notify_send_args("a", "s", "b", "Open", Some(17));
        assert!(next.contains(&"--replace-id=17".to_string()), "{next:?}");
    }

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
