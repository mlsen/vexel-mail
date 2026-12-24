//! Spell checking for the compose window via the ispell pipe protocol (`-a`), spoken by
//! hunspell, enchant-2 and aspell alike: no library to link, any installed dictionary works.
//!
//! The checker runs one long-lived process on its own thread; the UI sends batches of words
//! and gets back which are unknown (with suggestions). Words the user accepts go to
//! `~/.config/vexel-mail/dictionary.txt` and are fed to the process as `@word` on start.

use std::collections::{HashMap, HashSet};
use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};

use vexel_mail_core::i18n::{t, tf};

use crate::waker::Waker;

/// `Some(suggestions)` = unknown word, `None` = fine.
pub type SpellCache = HashMap<String, Option<Vec<String>>>;

enum SpellCmd {
    Check(Vec<String>),
    Accept(String),
}

enum SpellReply {
    Checked(Vec<(String, Option<Vec<String>>)>),
    Failed(String),
}

pub struct SpellChecker {
    pub cache: SpellCache,
    pending: HashSet<String>,
    tx: Sender<SpellCmd>,
    rx: Receiver<SpellReply>,
    /// Set once the backend could not be started (or died): checking stays off.
    pub failed: Option<String>,
}

impl SpellChecker {
    pub fn start(lang: &str, waker: Option<Waker>) -> Self {
        let (cmd_tx, cmd_rx) = mpsc::channel::<SpellCmd>();
        let (reply_tx, reply_rx) = mpsc::channel::<SpellReply>();
        let lang_owned = lang.to_string();
        std::thread::Builder::new()
            .name("spell".into())
            .spawn(move || spell_thread(&lang_owned, cmd_rx, reply_tx, waker))
            .ok();
        Self {
            cache: HashMap::new(),
            pending: HashSet::new(),
            tx: cmd_tx,
            rx: reply_rx,
            failed: None,
        }
    }

    /// Queues the words of `lines` that were not checked yet.
    pub fn request(&mut self, lines: &[String]) {
        if self.failed.is_some() {
            return;
        }
        let mut batch = Vec::new();
        for (line, ok) in lines.iter().zip(checkable_lines(lines)) {
            if !ok {
                continue;
            }
            for (a, b) in spell_tokens(line) {
                let w = &line[a..b];
                if !self.cache.contains_key(w) && !self.pending.contains(w) {
                    self.pending.insert(w.to_string());
                    batch.push(w.to_string());
                }
            }
        }
        if !batch.is_empty() && self.tx.send(SpellCmd::Check(batch)).is_err() {
            self.failed = Some(t("mail.app.spell.stopped"));
        }
    }

    /// Applies finished checks; true if anything changed (redraw).
    pub fn poll(&mut self) -> bool {
        let mut changed = false;
        loop {
            match self.rx.try_recv() {
                Ok(SpellReply::Checked(results)) => {
                    for (w, r) in results {
                        self.pending.remove(&w);
                        self.cache.insert(w, r);
                    }
                    changed = true;
                }
                Ok(SpellReply::Failed(err)) => {
                    self.failed = Some(err);
                    self.pending.clear();
                    changed = true;
                }
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    if self.failed.is_none() {
                        self.failed = Some(t("mail.app.spell.stopped"));
                        changed = true;
                    }
                    break;
                }
            }
        }
        changed
    }

    /// Accepts `word` from now on (and in later sessions).
    pub fn add_to_dictionary(&mut self, word: &str) -> std::io::Result<()> {
        self.cache.insert(word.to_string(), None);
        let _ = self.tx.send(SpellCmd::Accept(word.to_string()));
        let path = dictionary_path();
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let mut f = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)?;
        writeln!(f, "{word}")
    }
}

/// The language set in the config, else the one the program is shown in.
pub fn default_lang(configured: Option<&str>) -> String {
    let configured = configured.map(str::trim);
    // `off` says whether to check, not in which language once it is switched on.
    if let Some(l) = configured.filter(|l| !l.is_empty() && *l != "off") {
        return l.to_string();
    }
    let env = ["LC_MESSAGES", "LC_ALL", "LANG"]
        .iter()
        .find_map(|var| std::env::var(var).ok().filter(|v| !v.is_empty()));
    dictionary_for(&vexel_mail_core::i18n::current_locale(), env.as_deref())
}

/// Dictionary for the interface language `ui` (`de`): in the regional form of the system
/// locale `env` (`de_AT.UTF-8` → `de_AT`) if that is the same language, else the usual one.
/// For a system language without translations the interface is English only for want of a
/// better one: then the system language counts.
fn dictionary_for(ui: &str, env: Option<&str>) -> String {
    let ui = ui.replace('-', "_");
    if ui.contains('_') {
        return ui;
    }
    let env = env.and_then(|v| v.split(['.', '@']).next()).unwrap_or("");
    match (env.split_once('_'), ui.as_str()) {
        (Some((lang, _)), _) if lang == ui => env.to_string(),
        (Some((lang, _)), "en") if !vexel_mail_core::i18n::is_translated(lang) => env.to_string(),
        (_, "" | "en") => "en_US".into(),
        _ => format!("{ui}_{}", ui.to_uppercase()),
    }
}

fn dictionary_path() -> PathBuf {
    std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))
        .unwrap_or_else(|| PathBuf::from("/tmp"))
        .join("vexel-mail")
        .join("dictionary.txt")
}

struct Backend {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
}

impl Backend {
    fn spawn(lang: &str) -> Result<(Self, &'static str), String> {
        let attempts: [(&'static str, Vec<String>); 3] = [
            (
                "hunspell",
                vec![
                    "-a".into(),
                    "-i".into(),
                    "utf-8".into(),
                    "-d".into(),
                    lang.into(),
                ],
            ),
            ("enchant-2", vec!["-a".into(), "-d".into(), lang.into()]),
            (
                "aspell",
                vec![
                    "-a".into(),
                    format!("--lang={lang}"),
                    "--encoding=utf-8".into(),
                ],
            ),
        ];
        let mut any_installed = false;
        for (bin, args) in attempts {
            let Ok(mut child) = Command::new(bin)
                .args(&args)
                .env_remove("LD_LIBRARY_PATH")
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .spawn()
            else {
                continue;
            };
            any_installed = true;
            let (Some(stdin), Some(stdout)) = (child.stdin.take(), child.stdout.take()) else {
                let _ = child.kill();
                continue;
            };
            let mut b = Backend {
                child,
                stdin,
                stdout: BufReader::new(stdout),
            };
            let mut banner = String::new();
            let started = b.stdout.read_line(&mut banner).is_ok_and(|n| n > 0)
                && banner.starts_with("@(#)")
                && writeln!(b.stdin, "!").is_ok()
                && b.check("Haus").is_ok();
            if started {
                return Ok((b, bin));
            }
            let _ = b.child.kill();
            let _ = b.child.wait();
        }
        Err(if any_installed {
            tf(
                "mail.app.spell.no_dictionary",
                &[
                    ("lang", lang),
                    ("package", &lang.to_ascii_lowercase().replace('_', "-")),
                ],
            )
        } else {
            t("mail.app.spell.not_installed")
        })
    }

    fn check(&mut self, word: &str) -> Result<Option<Vec<String>>, String> {
        writeln!(self.stdin, "^{word}")
            .and_then(|_| self.stdin.flush())
            .map_err(|e| e.to_string())?;
        let mut result = None;
        loop {
            let mut line = String::new();
            match self.stdout.read_line(&mut line) {
                Ok(0) => return Err(t("mail.app.spell.stopped")),
                Ok(_) => {}
                Err(e) => return Err(e.to_string()),
            }
            let line = line.trim_end_matches(['\n', '\r']);
            if line.is_empty() {
                return Ok(result);
            }
            result = parse_ispell_line(line).or(result);
        }
    }

    fn accept(&mut self, word: &str) {
        let _ = writeln!(self.stdin, "@{word}").and_then(|_| self.stdin.flush());
    }
}

impl Drop for Backend {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// `& word n off: a, b` → suggestions, `# word off` → none; `*`, `+`, `-` → correct.
fn parse_ispell_line(line: &str) -> Option<Vec<String>> {
    if let Some(rest) = line.strip_prefix("& ") {
        let list = rest.split_once(": ").map(|(_, l)| l).unwrap_or("");
        return Some(
            list.split(", ")
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .take(6)
                .map(str::to_string)
                .collect(),
        );
    }
    line.starts_with("# ").then(Vec::new)
}

fn spell_thread(lang: &str, rx: Receiver<SpellCmd>, tx: Sender<SpellReply>, waker: Option<Waker>) {
    let wake = || {
        if let Some(w) = &waker {
            w.wake();
        }
    };
    let mut backend = match Backend::spawn(lang) {
        Ok((b, bin)) => {
            tracing::info!(%bin, %lang, "spell checker started");
            b
        }
        Err(err) => {
            let _ = tx.send(SpellReply::Failed(err));
            wake();
            return;
        }
    };
    if let Ok(words) = std::fs::read_to_string(dictionary_path()) {
        for w in words.lines().map(str::trim).filter(|w| !w.is_empty()) {
            backend.accept(w);
        }
    }
    while let Ok(cmd) = rx.recv() {
        match cmd {
            SpellCmd::Accept(w) => backend.accept(&w),
            SpellCmd::Check(words) => {
                let mut out = Vec::with_capacity(words.len());
                for w in words {
                    match backend.check(&w) {
                        Ok(r) => out.push((w, r)),
                        Err(err) => {
                            let _ = tx.send(SpellReply::Failed(err));
                            wake();
                            return;
                        }
                    }
                }
                let _ = tx.send(SpellReply::Checked(out));
                wake();
            }
        }
    }
}

/// Which lines are the user's own text: not quoted (`>`), not the signature (`-- `) or a
/// forwarded mail and anything after those.
pub fn checkable_lines(lines: &[String]) -> Vec<bool> {
    let mut out = Vec::with_capacity(lines.len());
    let mut done = false;
    for l in lines {
        // The forward header of compose, in German or English.
        if l == "-- "
            || l.starts_with("-------- Weitergeleitete Nachricht")
            || l.starts_with("-------- Forwarded")
        {
            done = true;
        }
        out.push(!done && !l.trim_start().starts_with('>'));
    }
    out
}

/// Byte ranges of the words in `line` worth checking: no URLs, addresses, numbers,
/// Markdown image/link targets, acronyms or single letters.
pub fn spell_tokens(line: &str) -> Vec<(usize, usize)> {
    let mut out = Vec::new();
    let mut offset = 0;
    for chunk in line.split(' ') {
        let start = offset;
        offset += chunk.len() + 1;
        if chunk.is_empty()
            || chunk.contains("://")
            || chunk.contains('@')
            || chunk.contains("www.")
            || chunk.contains("](")
            || chunk.contains('\\')
            || chunk.chars().any(|c| c.is_ascii_digit() || c == '_')
        {
            continue;
        }
        // Parts split at - and /, trimmed of punctuation and Markdown markers.
        let mut parts = Vec::new();
        let mut s0 = 0;
        for (i, c) in chunk.char_indices() {
            if matches!(c, '-' | '/' | '–') {
                parts.push((s0, i));
                s0 = i + c.len_utf8();
            }
        }
        parts.push((s0, chunk.len()));
        for (pa, pb) in parts {
            let part = &chunk[pa..pb];
            let lead = part.len() - part.trim_start_matches(|c: char| !c.is_alphabetic()).len();
            let core = part.trim_matches(|c: char| !c.is_alphabetic());
            if core.chars().count() < 2
                || !core
                    .chars()
                    .all(|c| c.is_alphabetic() || c == '\'' || c == '’')
                || core.chars().all(|c| !c.is_lowercase())
            {
                continue;
            }
            let a = start + pa + lead;
            out.push((a, a + core.len()));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_dictionary_follows_the_language_of_the_interface() {
        // VEXEL set to German on an English system.
        assert_eq!(dictionary_for("de", Some("en_US.UTF-8")), "de_DE");
        assert_eq!(dictionary_for("de", Some("de_AT.UTF-8")), "de_AT");
        assert_eq!(dictionary_for("en", Some("de_DE.UTF-8")), "en_US");
        assert_eq!(dictionary_for("en", Some("en_GB")), "en_GB");
        assert_eq!(dictionary_for("en", Some("C")), "en_US");
        assert_eq!(dictionary_for("en", Some("fr_CA.UTF-8")), "fr_CA");
        assert_eq!(dictionary_for("fr", None), "fr_FR");
        assert_eq!(dictionary_for("pt-BR", None), "pt_BR");
        assert_eq!(default_lang(Some("en_GB")), "en_GB");
        assert_ne!(default_lang(Some("off")), "off");
    }

    #[test]
    fn tokens_skip_urls_numbers_and_acronyms() {
        let line = "Hallo Welt, siehe https://x.de und anna@x.de: 3er NATO E-Mail **fett** ![Bild](a.png) Grüße!";
        let words: Vec<&str> = spell_tokens(line)
            .into_iter()
            .map(|(a, b)| &line[a..b])
            .collect();
        assert_eq!(
            words,
            vec!["Hallo", "Welt", "siehe", "und", "Mail", "fett", "Grüße"]
        );
    }

    #[test]
    fn quotes_and_signature_are_not_checked() {
        let lines: Vec<String> = ["Hallo", "> zitat", "Text", "-- ", "Anna"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        assert_eq!(
            checkable_lines(&lines),
            vec![true, false, true, false, false]
        );
    }

    #[test]
    fn installed_backend_checks_words() {
        // Only where a checker with an en_US dictionary is installed.
        let Ok((mut b, _)) = Backend::spawn("en_US") else {
            return;
        };
        assert!(b
            .check("Helo")
            .unwrap()
            .is_some_and(|s| s.contains(&"Hello".to_string())));
        assert_eq!(b.check("world").unwrap(), None);
        b.accept("Vexelmail");
        assert_eq!(b.check("Vexelmail").unwrap(), None);
    }

    #[test]
    fn ispell_lines_parse() {
        assert_eq!(
            parse_ispell_line("& Helo 3 0: Hello, Help, Halo"),
            Some(vec!["Hello".into(), "Help".into(), "Halo".into()])
        );
        assert_eq!(parse_ispell_line("# Xyzzy 0"), Some(vec![]));
        assert_eq!(parse_ispell_line("*"), None);
    }
}
