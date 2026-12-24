//! Desktop notifications that can be clicked.
//!
//! `notify-send --action` only returns once the notification is clicked or closed, so each
//! one costs a waiting process and a thread, and a notification service that reports neither
//! keeps them waiting forever. Their number is therefore limited: a new-mail notification
//! takes the place of the one before, and of the others only the latest few stay clickable.

use std::collections::VecDeque;
use std::io::{BufRead, BufReader};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};

use tracing::debug;
use vexel_mail_core::i18n::t;

/// Clicks on a notification that answers one of these (its body and its button).
const OPEN_ACTIONS: [&str; 2] = ["default", "open"];
/// How many notifications besides the one for new mail stay clickable.
const MAX_OTHERS: usize = 4;

/// Shows notifications; what a click does is passed along with each. A click hands over the
/// xdg-activation token that lets a window come to the front, if the desktop gives one.
#[derive(Default)]
pub struct Notifier {
    new_mail: Option<Waiting>,
    others: VecDeque<Waiting>,
}

/// A `notify-send` still waiting for its notification to be clicked or closed.
struct Waiting {
    child: Arc<Mutex<Child>>,
    /// The notification's id, once `notify-send --print-id` has printed it.
    id: Arc<Mutex<Option<u32>>>,
    done: Arc<AtomicBool>,
}

fn locked<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

impl Waiting {
    /// Stops waiting; the notification stays on screen. Returns its id.
    fn forget(self) -> Option<u32> {
        if !self.done.load(Ordering::SeqCst) {
            let _ = locked(&self.child).kill();
        }
        *locked(&self.id)
    }

    /// Takes the notification off the screen (`notify-send` does so on SIGINT).
    fn close(self) {
        // While this is held, the child is not reaped: its pid stays its own.
        let child = locked(&self.child);
        if !self.done.load(Ordering::SeqCst) {
            // SAFETY: plain signal to a child of this process, see above.
            unsafe { libc::kill(child.id() as libc::pid_t, libc::SIGINT) };
        }
    }
}

impl Notifier {
    /// "New messages", in place of the previous one.
    pub fn new_mail(&mut self, body: &str, on_click: impl FnOnce(Option<String>) + Send + 'static) {
        let replaces = self.new_mail.take().and_then(Waiting::forget);
        let summary = t("mail.app.notify.new_mail_title");
        self.new_mail = show(&summary, body, replaces, on_click);
    }

    /// A notification of its own, which no later one replaces.
    pub fn show(
        &mut self,
        summary: &str,
        body: &str,
        on_click: impl FnOnce(Option<String>) + Send + 'static,
    ) {
        self.others.retain(|w| !w.done.load(Ordering::SeqCst));
        while self.others.len() >= MAX_OTHERS {
            if let Some(oldest) = self.others.pop_front() {
                oldest.forget();
            }
        }
        self.others.extend(show(summary, body, None, on_click));
    }

    /// The window closes: what it said about new mail is seen, and a click on it would have
    /// nobody to answer it.
    pub fn close_new_mail(&mut self) {
        if let Some(waiting) = self.new_mail.take() {
            waiting.close();
        }
    }
}

impl Drop for Notifier {
    fn drop(&mut self) {
        for waiting in self
            .new_mail
            .take()
            .into_iter()
            .chain(self.others.drain(..))
        {
            waiting.forget();
        }
    }
}

/// `None` if there is no `notify-send` (the plain notification has its own fallback).
fn show(
    summary: &str,
    body: &str,
    replaces: Option<u32>,
    on_click: impl FnOnce(Option<String>) + Send + 'static,
) -> Option<Waiting> {
    let app_name = t("mail.common.app_name");
    let open = t("mail.app.notify.open");
    let args = notify_send_args(&app_name, summary, body, &open, replaces, gives_tokens());
    let spawned = Command::new("notify-send")
        .args(&args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn();
    let Ok(mut child) = spawned else {
        vexel_ui::send_desktop_notification(&app_name, summary, body);
        return None;
    };
    let stdout = child.stdout.take();
    let waiting = Waiting {
        child: Arc::new(Mutex::new(child)),
        id: Arc::new(Mutex::new(None)),
        done: Arc::new(AtomicBool::new(false)),
    };
    let child = Arc::clone(&waiting.child);
    let id = Arc::clone(&waiting.id);
    let done = Arc::clone(&waiting.done);
    let (summary, body) = (summary.to_string(), body.to_string());
    std::thread::spawn(move || {
        let mut answer = Answer::default();
        if let Some(out) = stdout {
            for line in BufReader::new(out).lines().map_while(Result::ok) {
                answer.read_line(&line);
                *locked(&id) = answer.id;
            }
        }
        done.store(true, Ordering::SeqCst);
        let _ = locked(&child).wait();
        if answer.clicked {
            on_click(answer.token);
        } else if answer.id.is_none() {
            // A notify-send too old for --action/--print-id showed nothing.
            vexel_ui::send_desktop_notification(&app_name, &summary, &body);
        }
    });
    Some(waiting)
}

/// What `notify-send` prints: first the id, then, if the notification is clicked, the
/// activation token (when there is one) and the name of the action, each on its own line.
#[derive(Debug, Default, PartialEq, Eq)]
struct Answer {
    id: Option<u32>,
    token: Option<String>,
    clicked: bool,
}

impl Answer {
    fn read_line(&mut self, line: &str) {
        let line = line.trim();
        if self.id.is_none() {
            self.id = line.parse().ok();
        } else if OPEN_ACTIONS.contains(&line) {
            self.clicked = true;
        } else if !line.is_empty() {
            self.token = Some(line.to_string());
        }
    }
}

/// Whether this `notify-send` passes on activation tokens (libnotify 0.8.4 or so); an older
/// one refuses the option and shows nothing.
fn gives_tokens() -> bool {
    static GIVES: OnceLock<bool> = OnceLock::new();
    *GIVES.get_or_init(|| {
        Command::new("notify-send")
            .arg("--help")
            .stdin(Stdio::null())
            .output()
            .is_ok_and(|out| String::from_utf8_lossy(&out.stdout).contains("--activation-token-fd"))
    })
}

fn notify_send_args(
    app_name: &str,
    summary: &str,
    body: &str,
    open_label: &str,
    replaces: Option<u32>,
    with_token: bool,
) -> Vec<String> {
    let mut args = vec![
        "-a".to_string(),
        app_name.to_string(),
        "-i".to_string(),
        "vexel-mail".to_string(),
        "--print-id".to_string(),
    ];
    // `default` is a click on the notification itself, `open` its button.
    args.extend(OPEN_ACTIONS.map(|name| format!("--action={name}={open_label}")));
    if with_token {
        args.push("--activation-token-fd=1".to_string());
    }
    if let Some(id) = replaces {
        args.push(format!("--replace-id={id}"));
    }
    // After `--`, a subject starting with `-` is text, not an option.
    args.extend(["--".to_string(), summary.to_string(), body.to_string()]);
    args
}

/// Starts the mail window (or brings the running one to the front) from the background
/// service.
pub fn open_window(token: Option<String>) {
    let Ok(exe) = std::env::current_exe() else {
        return;
    };
    let mut cmd = Command::new(exe);
    if let Some(token) = token {
        cmd.env("XDG_ACTIVATION_TOKEN", token);
    }
    let spawned = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
    let Ok(mut child) = spawned else {
        return;
    };
    let _ = std::thread::Builder::new()
        .name("mail-window".into())
        .spawn(move || {
            move_into_own_scope(child.id());
            let _ = child.wait();
        });
}

/// Moves the window out of the service's control group. systemd ends everything in there when
/// it stops or restarts the service, which an update of VEXEL Mail does: the window closed in
/// the middle of writing. Without systemd the window stays where it is.
fn move_into_own_scope(pid: u32) {
    let moved = Command::new("busctl")
        .args(own_scope_args(pid))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .output();
    match moved {
        Ok(out) if out.status.success() => {}
        Ok(out) => {
            let error = String::from_utf8_lossy(&out.stderr);
            debug!(error = %error.trim(), "the window stays in the service's control group");
        }
        Err(err) => debug!(error = %err, "no busctl, the window stays with the service"),
    }
}

/// `busctl` arguments that make systemd start a scope around the running process `pid`.
fn own_scope_args(pid: u32) -> Vec<String> {
    let unit = format!("app-vexel\\x2dmail-{pid}.scope");
    let pid = pid.to_string();
    [
        "--user",
        "--quiet",
        "call",
        "org.freedesktop.systemd1",
        "/org/freedesktop/systemd1",
        "org.freedesktop.systemd1.Manager",
        "StartTransientUnit",
        "ssa(sv)a(sa(sv))",
        &unit,
        "fail",
        // Two properties: the process, and that the scope goes away with it.
        "2",
        "PIDs",
        "au",
        "1",
        &pid,
        "CollectMode",
        "s",
        "inactive-or-failed",
        "0",
    ]
    .map(String::from)
    .to_vec()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_click_on_the_notification_opens_like_its_button() {
        let first = notify_send_args(
            "VEXEL Mail",
            "Neue Nachrichten",
            "-3 %",
            "Öffnen",
            None,
            false,
        );
        assert_eq!(
            first,
            [
                "-a",
                "VEXEL Mail",
                "-i",
                "vexel-mail",
                "--print-id",
                "--action=default=Öffnen",
                "--action=open=Öffnen",
                "--",
                "Neue Nachrichten",
                "-3 %"
            ]
        );
        let next = notify_send_args("a", "s", "b", "Open", Some(17), true);
        assert!(next.contains(&"--replace-id=17".to_string()), "{next:?}");
        assert!(next.contains(&"--activation-token-fd=1".to_string()));
    }

    #[test]
    fn the_answer_of_notify_send_is_understood() {
        let read = |text: &str| {
            let mut answer = Answer::default();
            text.lines().for_each(|line| answer.read_line(line));
            answer
        };
        let answer = |id, token: Option<&str>, clicked| Answer {
            id,
            token: token.map(String::from),
            clicked,
        };
        assert_eq!(
            read("7\ntok-123\ndefault\n"),
            answer(Some(7), Some("tok-123"), true)
        );
        assert_eq!(read("7\nopen\n"), answer(Some(7), None, true));
        assert_eq!(read("7\n"), answer(Some(7), None, false));
        // A token may be a number too.
        assert_eq!(read("7\n42\nopen"), answer(Some(7), Some("42"), true));
        assert_eq!(read(""), answer(None, None, false));
    }

    #[test]
    fn the_scope_names_the_process_once() {
        let args = own_scope_args(4711);
        assert!(args.contains(&"app-vexel\\x2dmail-4711.scope".to_string()));
        let pids = args.iter().position(|a| a == "PIDs").unwrap();
        assert_eq!(args[pids + 1..pids + 4], ["au", "1", "4711"]);
    }
}
