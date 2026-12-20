mod app;
mod cli;
mod images;
mod instance;
mod print;
mod save;
mod settings;
mod spell;
mod textarea;
mod theme;
mod ui;
mod views;
mod waker;
mod wizard;
mod worker;

use std::collections::{HashMap, HashSet};
use std::os::fd::AsRawFd;
use std::time::{Duration, Instant};

use chrono::{Datelike, Local};
use clap::Parser;
use smithay_client_toolkit::{
    compositor::CompositorState,
    output::OutputState,
    registry::RegistryState,
    seat::{keyboard::Modifiers, SeatState},
    shell::{
        xdg::{window::WindowDecorations, XdgShell},
        WaylandSurface,
    },
    shm::{slot::SlotPool, Shm},
};
use tracing::{error, info, warn};
use tracing_subscriber::EnvFilter;
use vexel_mail_core::i18n::{t, tf, tn};
use vexel_mail_core::store::DEFAULT_LIST_LIMIT;
use vexel_mail_core::{
    parse_mailto_uri, seed_demo_data_if_empty, AppConfig, FolderSelection, ListFilter, MailStore,
    MailboxCounts,
};
use vexel_ui::{AppearanceWatcher, FractionalScaling, KeyRepeater, TextEngine, TextInput};
use wayland_client::{globals::registry_queue_init, Connection};

use crate::app::{read_compose_autosave, MailApp, OUTBOX_RETRY_INTERVAL};
use crate::cli::{run_account_cli, run_desktop_cli, Cli, CliCommand};
use crate::images::RemoteImageCache;
use crate::settings::SettingsState;
use crate::theme::resolve_initial_theme;
use crate::ui::{AccountModalState, ComposeState, FocusTarget, MailRenderer, ReaderFindState};
use crate::views::{
    AppMode, CalendarViewMode, ContactFilter, ContextMenuState, FolderModalState,
    MoveFolderModalState, NewContactModalState, NewEventModalState, SourceModalState,
};
use crate::waker::Waker;
use crate::worker::{SyncWorker, WorkerCmd};

fn main() {
    vexel_ui::mem::tune_allocator();
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .init();

    let cli = Cli::parse();

    match cli.command {
        Some(CliCommand::Account { action }) => {
            std::process::exit(run_account_cli(action));
        }
        Some(CliCommand::Desktop { action }) => {
            std::process::exit(run_desktop_cli(action));
        }
        Some(CliCommand::Daemon) => {
            std::process::exit(run_background_daemon());
        }
        None => {}
    }

    let mailto_intent = cli.mailto_uri.as_deref().and_then(parse_mailto_uri);

    let cfg = AppConfig::load_or_default();
    // A broken config.toml runs on defaults; say so instead of looking like a fresh install.
    let config_problem = AppConfig::load_for_update()
        .err()
        .map(|e| e.to_string())
        .unwrap_or_default();
    let db_path = if cli.demo {
        std::env::temp_dir().join("vexel-mail-demo.db")
    } else {
        cli.db.unwrap_or_else(|| cfg.resolved_db_path())
    };
    let attachments_dir = cfg.attachments_dir();

    let store = MailStore::open(&db_path).unwrap_or_else(|e| {
        error!(error = %e, path = %db_path.display(), "failed to open SQLite cache");
        std::process::exit(1);
    });
    // Tells a running `vexel-mail daemon` that the window handles notifications, reminders and
    // the outbox now; released when this process ends.
    let _gui_lock = instance::acquire_gui_lock(&db_path);

    let active_accounts = if cli.demo {
        Vec::new()
    } else {
        cfg.accounts.clone()
    };

    if active_accounts.is_empty() {
        if let Ok(true) = seed_demo_data_if_empty(&store) {
            info!(path = %db_path.display(), "seeded demo accounts & messages into SQLite cache");
        }
    } else {
        let _ = store.remove_demo_accounts();
        for acc in &active_accounts {
            let _ = store.upsert_account(&acc.to_account());
        }
    }

    let (theme, follow_wm_theme) =
        resolve_initial_theme(cli.theme.as_deref(), cfg.theme.as_deref());
    let compact = cli.compact || cfg.density.eq_ignore_ascii_case("compact");

    let conn = Connection::connect_to_env().unwrap_or_else(|e| {
        error!(error = %e, "failed to connect to WAYLAND_DISPLAY");
        std::process::exit(1);
    });
    let (globals, mut event_queue) = registry_queue_init(&conn).unwrap_or_else(|e| {
        error!(error = %e, "failed to initialize Wayland registry");
        std::process::exit(1);
    });
    let qh = event_queue.handle();

    let compositor_state = CompositorState::bind(&globals, &qh).expect("wl_compositor unavailable");
    let xdg_shell = XdgShell::bind(&globals, &qh).expect("xdg_wm_base unavailable");
    let shm = Shm::bind(&globals, &qh).expect("wl_shm unavailable");

    let init_w: u32 = 1220;
    let init_h: u32 = 740;
    let surface = compositor_state.create_surface(&qh);
    let scale = FractionalScaling::bind(&globals, &qh).surface(&surface, &qh);
    let window = xdg_shell.create_window(surface, WindowDecorations::RequestServer, &qh);
    window.set_title("VEXEL Mail");
    window.set_app_id("vexel-mail");
    window.set_min_size(Some((680, 420)));
    window.commit();

    let pool = SlotPool::new((init_w * init_h * 4 * 2) as usize, &shm)
        .expect("failed to allocate initial wl_shm pool");

    let waker = Waker::new();
    let worker = SyncWorker::spawn(
        db_path.clone(),
        attachments_dir,
        active_accounts.clone(),
        cfg.sync_limit,
        waker.clone(),
    );

    if !active_accounts.is_empty() {
        worker.send(WorkerCmd::SyncAll);
    }

    let mut search_input = TextInput::new();
    search_input.focused = false;
    let mut quick_reply_input = TextInput::new();
    quick_reply_input.focused = false;

    let today_now = Local::now().date_naive();
    let mut app = MailApp {
        registry_state: RegistryState::new(&globals),
        compositor_state,
        output_state: OutputState::new(&globals, &qh),
        seat_state: SeatState::new(&globals, &qh),
        shm,
        xdg_shell,
        window,
        pool,
        width: init_w,
        height: init_h,
        scale,
        configured: false,
        dirty: true,
        exit: false,
        frame_pending_since: None,
        theme,
        follow_wm_theme,
        appearance: AppearanceWatcher::new(),
        store,
        worker,
        waker,
        syncing: !active_accounts.is_empty(),
        last_sync: None,
        accounts: Vec::new(),
        account_configs: Vec::new(),
        account_colors: HashMap::new(),
        sig_picker: None,
        vcard_picker: None,
        discover_rx: None,
        account_unread: HashMap::new(),
        folders: Vec::new(),
        counts: MailboxCounts::default(),
        mode: AppMode::Mail,
        selection: FolderSelection::UnifiedInbox,
        filter: ListFilter::All,
        messages: Vec::new(),
        list_limit: DEFAULT_LIST_LIMIT,
        older_exhausted: HashSet::new(),
        older_available: true,
        selected_id: None,
        selected_message: None,
        selected_idx: 0,
        multi_selected: HashSet::new(),
        multi_anchor: None,
        multi_cursor: None,
        undo: None,
        pending_send: None,
        undo_send_secs: cfg.undo_send_secs,
        group_threads: cfg.group_threads,
        thread_counts: HashMap::new(),
        thread_members: HashMap::new(),
        failed_drafts: Default::default(),
        compose_autosave: None,
        compose_goal_x: None,
        armed_delete: None,
        attach_picker: None,
        attach_picker_inline: false,
        save_job: None,
        print_job: None,
        spell: None,
        spell_enabled: !matches!(cfg.spell_lang.as_deref(), Some("off")),
        spell_lang: spell::default_lang(cfg.spell_lang.as_deref()),
        spell_error_shown: false,
        decrypted: HashMap::new(),
        decrypt_job: None,
        reminder_default: cfg.reminder_minutes,
        next_reminder_check: Instant::now(),
        settings: SettingsState::default(),
        notify_new_mail: cfg.notify_new_mail,
        sync_limit: cfg.sync_limit,
        events: Vec::new(),
        selected_event_id: None,
        cal_view_mode: CalendarViewMode::Agenda,
        hidden_calendar_accounts: cfg.hidden_calendar_accounts.iter().cloned().collect(),
        cal_year: today_now.year(),
        cal_month: today_now.month(),
        cal_scroll: 0.0,
        cal_scroll_target: Some(today_now),
        cal_picked_day: None,
        contacts: Vec::new(),
        contact_filter: ContactFilter::All,
        selected_contact_id: None,
        contacts_scroll: 0.0,
        compact,
        search_input,
        parked_searches: Default::default(),
        quick_reply_input,
        compose: ComposeState::new(),
        account_modal: AccountModalState::new(),
        move_modal: MoveFolderModalState::new(),
        folder_modal: FolderModalState::new(),
        outbox: Vec::new(),
        outbox_open: false,
        next_outbox_flush: Instant::now() + OUTBOX_RETRY_INTERVAL,
        conversation: Vec::new(),
        conversation_for: None,
        store_revision: 0,
        event_modal: NewEventModalState::new(),
        contact_modal: NewContactModalState::new(),
        source_modal: SourceModalState::new(),
        context_menu: ContextMenuState::new(),
        focus: FocusTarget::None,
        list_scroll: 0.0,
        reader_scroll: 0.0,
        reader_selection: None,
        reader_dragging: false,
        reader_last_click: None,
        reader_find: ReaderFindState::new(),
        remote_images: RemoteImageCache::new(),
        remote_images_rev: 0,
        allowed_image_messages: HashSet::new(),
        allowed_image_senders: cfg.allowed_image_senders.clone(),
        sidebar_width: cfg.sidebar_width,
        list_width: cfg.list_width,
        splitter_drag: None,
        status_msg: config_problem,
        status_until: None,
        last_title: "VEXEL Mail".into(),
        text_engine: TextEngine::new(),
        renderer: MailRenderer::new(),
        canvas: None,
        shm_argb: Vec::new(),
        pointer: None,
        keyboard: None,
        modifiers: Modifiers::default(),
        key_repeater: KeyRepeater::desktop_default(),
        nav_repeater: KeyRepeater::new(300, 95),
        pointer_pos: (-1.0, -1.0),
        hovered_hit: None,
    };

    app.reload_from_store();
    if let Some(draft) = read_compose_autosave() {
        // The previous session ended with an open compose window (crash, logout, kill).
        let account = app
            .accounts
            .iter()
            .find(|a| a.id == draft.account_id)
            .cloned();
        app.compose.restore_draft(&draft, account.as_ref());
        app.focus = FocusTarget::ComposeBody;
        app.set_status(t("mail.app.status.autosave_restored"));
    } else if let Some(intent) = mailto_intent {
        app.open_mailto_intent(&intent);
    }

    if let Err(err) = event_queue.roundtrip(&mut app) {
        error!(error = %err, "initial Wayland roundtrip failed");
        std::process::exit(1);
    }

    info!(
        accounts = app.accounts.len(),
        messages = app.messages.len(),
        theme = %app.theme.meta.id,
        follow_wm_theme = app.follow_wm_theme,
        "vexel-mail ready"
    );

    while !app.exit {
        if let Err(err) = event_queue.dispatch_pending(&mut app) {
            error!(error = %err, "Wayland dispatch error");
            break;
        }
        if app.exit {
            break;
        }

        if let Some(ref w) = app.waker {
            w.drain();
        }
        app.drain_worker_events();
        app.restore_failed_draft();
        app.tick_undo();
        app.tick_pending_send();
        app.autosave_compose();
        app.poll_attachment_picker();
        app.poll_sig_picker();
        app.poll_vcard_picker();
        app.poll_discovery();
        app.poll_save_job();
        app.poll_print_job();
        app.tick_spell();
        app.poll_decrypt_job();
        app.poll_remote_images();
        app.check_reminders();
        app.tick_outbox();
        while let Some(rk) = app.key_repeater.poll() {
            app.handle_key_input(rk.keysym, rk.utf8.as_deref());
        }
        while let Some(sym) = app.nav_repeater.poll() {
            app.handle_key_input(sym, None);
        }

        if let Some(until) = app.status_until {
            if Instant::now() >= until {
                app.status_msg.clear();
                app.status_until = None;
                app.dirty = true;
            }
        }

        if app.appearance.changed() {
            app.sync_theme_from_wm();
        }

        app.update_title();
        app.ensure_conversation();
        if app.dirty && app.can_draw_now() {
            app.draw(&qh);
        }

        if conn.flush().is_err() || app.exit {
            break;
        }

        if let Some(guard) = event_queue.prepare_read() {
            let wl_fd = guard.connection_fd().as_raw_fd();
            let mut pfds = [
                libc::pollfd {
                    fd: wl_fd,
                    events: libc::POLLIN,
                    revents: 0,
                },
                libc::pollfd {
                    fd: app.waker.as_ref().map(|w| w.fd()).unwrap_or(-1),
                    events: libc::POLLIN,
                    revents: 0,
                },
                libc::pollfd {
                    fd: app.appearance.fd().unwrap_or(-1),
                    events: libc::POLLIN,
                    revents: 0,
                },
            ];
            let poll_ms = app.poll_timeout_ms();
            let ret = unsafe { libc::poll(pfds.as_mut_ptr(), pfds.len() as libc::nfds_t, poll_ms) };
            let wl = pfds[0].revents;
            if ret > 0 {
                if (wl & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL)) != 0 {
                    drop(guard);
                    break;
                }
                if (wl & libc::POLLIN) != 0 {
                    if guard.read().is_err() {
                        break;
                    }
                } else {
                    drop(guard);
                }
            } else {
                drop(guard);
            }
        }
    }

    // A delete/archive still inside its undo window is carried out now; give the worker a
    // moment to reach the server.
    let pending_moves = app.commit_undo();
    let pending_sends = app.commit_pending_send();
    if pending_moves || pending_sends {
        app.worker.shutdown_after_queued(Duration::from_secs(10));
    } else {
        app.worker.shutdown();
    }
}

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
fn run_background_daemon() -> i32 {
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
                        let accounts_changed = toml::to_string(&new.accounts).ok()
                            != toml::to_string(&cfg.accounts).ok()
                            || new.sync_limit != cfg.sync_limit;
                        if accounts_changed {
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
    use crate::app::{
        keysym_to_input_key, parse_local_date, parse_local_datetime, points_at_server_addresses,
        reminder_text,
    };
    use crate::cli::{
        desktop_entry, desktop_exec_quote, DESKTOP_ENTRY_EXEC, DESKTOP_ENTRY_TEMPLATE,
    };
    use chrono::NaiveDate;
    use smithay_client_toolkit::seat::keyboard::Keysym;
    use vexel_ui::InputKey;

    #[test]
    fn local_datetimes_parse() {
        let d = NaiveDate::from_ymd_opt(2026, 12, 24).unwrap();
        assert_eq!(
            parse_local_datetime(" 24.12.2026 08:30 "),
            d.and_hms_opt(8, 30, 0)
        );
        assert_eq!(
            parse_local_datetime("2026-12-24 08:30"),
            d.and_hms_opt(8, 30, 0)
        );
        assert_eq!(parse_local_datetime("24.12.2026"), d.and_hms_opt(0, 0, 0));
        assert_eq!(parse_local_datetime("morgen"), None);
    }

    #[test]
    fn reminder_texts() {
        use vexel_mail_core::{CalendarEvent, EventResponseStatus};
        let now = chrono::Utc::now();
        let ev = CalendarEvent {
            id: "e".into(),
            account_id: "a".into(),
            remote_id: String::new(),
            title: "Review".into(),
            start_at: now + chrono::Duration::seconds(14 * 60 + 30),
            end_at: now + chrono::Duration::minutes(45),
            location: "Raum B2".into(),
            organizer_name: String::new(),
            organizer_email: String::new(),
            is_all_day: false,
            response_status: EventResponseStatus::Accepted,
            body_preview: String::new(),
            meeting_url: None,
            reminder_minutes: None,
        };
        vexel_mail_core::i18n::set_locale("de");
        let (summary, body) = reminder_text(&ev, now);
        assert_eq!(summary, "In 15 Minuten: Review");
        assert!(body.ends_with(" · Raum B2"), "{body}");
        assert_eq!(
            ev.reminder_at(15),
            Some(ev.start_at - chrono::Duration::minutes(15))
        );
        let off = CalendarEvent {
            reminder_minutes: Some(-1),
            ..ev.clone()
        };
        assert_eq!(off.reminder_at(15), None);
        let (summary, _) = reminder_text(&ev, ev.start_at);
        assert_eq!(summary, "Jetzt: Review");
    }

    #[test]
    fn event_dates_in_german_or_iso_form() {
        let d = NaiveDate::from_ymd_opt(2026, 12, 24).unwrap();
        assert_eq!(parse_local_date("24.12.2026"), Some(d));
        assert_eq!(parse_local_date(" 24.12.26 "), Some(d));
        assert_eq!(parse_local_date("2026-12-24"), Some(d));
        assert_eq!(parse_local_date("24.12."), None);
        assert_eq!(parse_local_date("morgen"), None);
    }

    #[test]
    fn desktop_entry_gets_the_exec_path() {
        assert!(DESKTOP_ENTRY_TEMPLATE.contains(DESKTOP_ENTRY_EXEC));
        let entry = desktop_entry("/opt/vm");
        assert!(entry.contains("\nExec=/opt/vm %u\n"), "{entry}");
        assert!(entry.contains("\nComment[de]="), "{entry}");
    }

    #[test]
    fn server_address_errors_are_recognised() {
        assert!(points_at_server_addresses(
            "backend error: connection timed out"
        ));
        assert!(points_at_server_addresses(
            "failed to lookup address information"
        ));
        assert!(!points_at_server_addresses(
            "NO [AUTHENTICATIONFAILED] Invalid credentials"
        ));
        assert!(!points_at_server_addresses("connection refused"));
    }

    #[test]
    fn desktop_exec_paths_are_quoted() {
        assert_eq!(
            desktop_exec_quote("/usr/bin/vexel-mail"),
            "/usr/bin/vexel-mail"
        );
        assert_eq!(
            desktop_exec_quote("/home/a b/vexel-mail"),
            "\"/home/a b/vexel-mail\""
        );
        assert_eq!(desktop_exec_quote("/opt/100%/vm"), "/opt/100%%/vm");
        assert_eq!(desktop_exec_quote("/x/$y"), "\"/x/\\\\$y\"");
    }

    #[test]
    fn keysym_maps_ctrl_chords_despite_control_utf8() {
        assert_eq!(
            keysym_to_input_key(Keysym::v, Some("\x16")),
            InputKey::Char('v')
        );
        assert_eq!(
            keysym_to_input_key(Keysym::a, Some("\x01")),
            InputKey::Char('a')
        );
        assert_eq!(
            keysym_to_input_key(Keysym::c, Some("\x03")),
            InputKey::Char('c')
        );
        assert_eq!(
            keysym_to_input_key(Keysym::ISO_Left_Tab, None),
            InputKey::Tab
        );
    }
}
