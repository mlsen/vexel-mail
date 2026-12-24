//! Opens the window and runs the event loop until it is closed.

use std::collections::{HashMap, HashSet};
use std::os::fd::AsRawFd;
use std::time::{Duration, Instant};

use chrono::{Datelike, Local};
use smithay_client_toolkit::{
    activation::ActivationState,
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
use vexel_mail_core::i18n::t;
use vexel_mail_core::store::DEFAULT_LIST_LIMIT;
use vexel_mail_core::{AppConfig, FolderSelection, ListFilter, MailStore, MailboxCounts};
use vexel_ui::{AppearanceWatcher, FractionalScaling, KeyRepeater, TextEngine, TextInput};
use wayland_client::{globals::registry_queue_init, Connection};

use super::{
    read_compose_autosave, MailApp, FULL_SYNC_INTERVAL, MIN_HEIGHT, MIN_WIDTH,
    OUTBOX_RETRY_INTERVAL,
};
use crate::cli::Cli;
use crate::frame::WindowFrame;
use crate::images::RemoteImageCache;
use crate::instance;
use crate::settings::SettingsState;
use crate::spell;
use crate::theme::resolve_initial_theme;
use crate::ui::{
    AccountModalState, ComposeState, FocusTarget, MailRenderer, ReaderFindState, UiHit,
};
use crate::views::{
    AppMode, CalendarViewMode, ContactFilter, ContextMenuState, FolderModalState,
    MoveFolderModalState, NewContactModalState, NewEventModalState, SourceModalState,
};
use crate::waker::{Waker, WallTimer};
use crate::worker::{SyncWorker, WorkerCmd};

/// How long the program goes on in the background after its window has closed, to finish what
/// is queued (a sync in progress, a mail with large attachments on its way). Shorter than
/// [`OUTBOX_CLAIM_LEASE`](crate::worker::OUTBOX_CLAIM_LEASE), after which another process may
/// send a mail this one is still sending.
const EXIT_PATIENCE: Duration = Duration::from_secs(5 * 60);

pub(crate) fn run_window(cli: &Cli, mailto_intent: Option<vexel_mail_core::MailtoIntent>) {
    let cfg = AppConfig::load_or_default();
    // A broken config.toml runs on defaults; say so instead of looking like a fresh install.
    let config_problem = AppConfig::load_for_update()
        .err()
        .map(|e| e.to_string())
        .unwrap_or_default();
    // With an unreadable config.toml an added account could not be saved.
    let config_readable = config_problem.is_empty();
    let db_path = cli.db.clone().unwrap_or_else(|| cfg.resolved_db_path());
    let attachments_dir = cfg.attachments_dir();

    let store = MailStore::open(&db_path).unwrap_or_else(|e| {
        error!(error = %e, path = %db_path.display(), "failed to open SQLite cache");
        std::process::exit(1);
    });
    // One window per cache: a later start (launcher, a mailto link, a notification's "Open")
    // hands its request to the running window instead of working on the same database. The
    // lock also tells a running `vexel-mail daemon` that the window handles notifications,
    // reminders and the outbox now.
    let waker = Waker::new();
    let request = instance::Handoff::from_start(
        cli.mailto_uri
            .as_deref()
            .filter(|_| mailto_intent.is_some()),
    );
    let mut gui_lock = match instance::start(&db_path, &request) {
        instance::Start::Window(lock) => Some(lock),
        instance::Start::HandedOff => {
            info!("a window is already open for this cache; handed the request to it");
            return;
        }
        instance::Start::Unreachable => {
            warn!("another window holds this cache but does not answer; opening a second one");
            None
        }
    };
    let instance_rx = gui_lock
        .as_mut()
        .and_then(|lock| lock.listen(&db_path, waker.clone()));

    let active_accounts = cfg.accounts.clone();
    for acc in &active_accounts {
        let _ = store.upsert_account(&acc.to_account());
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
    window.set_min_size(Some((MIN_WIDTH, MIN_HEIGHT)));
    window.commit();

    let pool = SlotPool::new((init_w * init_h * 4 * 2) as usize, &shm)
        .expect("failed to allocate initial wl_shm pool");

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
        own_size: true,
        size_bounds: None,
        frame: WindowFrame::new(),
        frame_last_click: None,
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
        db_path,
        notifier: Default::default(),
        instance_rx,
        activation: ActivationState::bind(&globals, &qh).ok(),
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
        sending_parked: HashSet::new(),
        undo_send_secs: cfg.undo_send_secs,
        group_threads: cfg.group_threads,
        thread_counts: HashMap::new(),
        thread_members: HashMap::new(),
        failed_drafts: Default::default(),
        unsaved_edits: Default::default(),
        waiting_mailto: None,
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
        next_reminder: None,
        reminders_stale: true,
        reminder_timer: WallTimer::new(),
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
        next_full_sync: Instant::now() + FULL_SYNC_INTERVAL,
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
        compose_dragging: false,
        text_last_click: None,
        reader_find: ReaderFindState::new(),
        quotes_expanded_for: None,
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
        seat: None,
        pointer: None,
        keyboard: None,
        modifiers: Modifiers::default(),
        key_repeater: KeyRepeater::desktop_default(),
        nav_repeater: super::nav_repeater(),
        repeatable_key: None,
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
        app.set_status(if mailto_intent.is_some() {
            t("mail.app.status.autosave_restored_mailto")
        } else {
            t("mail.app.status.autosave_restored")
        });
        app.waiting_mailto = mailto_intent;
    } else if let Some(intent) = mailto_intent {
        app.open_mailto_intent(&intent);
    } else if app.accounts.is_empty() && config_readable {
        // Nothing set up yet: start with "Add account" instead of an empty window.
        app.handle_hit(UiHit::AddAccountBtn);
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
        app.poll_instance_requests();
        app.restore_failed_draft();
        app.reopen_unsaved_edit();
        app.tick_undo();
        app.tick_pending_send();
        app.open_waiting_mailto();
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
        app.tick_full_sync();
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
            app.sync_language_from_wm();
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
                libc::pollfd {
                    fd: app.reminder_timer.as_ref().map(|t| t.fd()).unwrap_or(-1),
                    events: libc::POLLIN,
                    revents: 0,
                },
            ];
            let poll_ms = app.poll_timeout_ms();
            let ret = unsafe { libc::poll(pfds.as_mut_ptr(), pfds.len() as libc::nfds_t, poll_ms) };
            let wl = pfds[0].revents;
            if pfds[3].revents != 0 {
                if let Some(timer) = &app.reminder_timer {
                    // Fired (or the system clock was set): `check_reminders` looks again.
                    timer.drain();
                    app.reminders_stale = true;
                }
            }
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

    app.autosave_compose_now();

    // The window is gone: a start from now on opens a new one instead of handing its request
    // to this process, which only finishes its queued work.
    drop(gui_lock);

    // A delete/archive or a mail still inside its undo window is carried out now.
    app.commit_undo();
    app.commit_pending_send();
    // The window goes first, the worker then finishes in the background whatever is queued.
    let worker = app.into_worker();
    let _ = conn.flush();
    worker.shutdown_after_queued(EXIT_PATIENCE);
}
