//! File dialogs: the desktop's own picker first, then the common stand-alone ones.
//!
//! This is the one place that knows the order and the argument/answer formats of
//! - `vexel-files --choose …` (VEXEL DE; prints `file://` URIs, exit status 1 = cancelled),
//! - `zenity --file-selection …` (GNOME and most other desktops),
//! - `kdialog --get…` (KDE).
//!
//! All of them block until the dialog is closed: call [`pick`] off the UI thread.

use std::ffi::{OsStr, OsString};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

/// What to ask the user for.
#[derive(Debug, Clone, Copy)]
pub enum Request<'a> {
    /// Existing files to read (attachments, a signature, a vCard).
    Open { title: &'a str, multiple: bool },
    /// Where to save one file; `suggested` is the proposed folder and name.
    Save { title: &'a str, suggested: &'a Path },
    /// A folder to save several files into, starting at `start`.
    Directory { title: &'a str, start: &'a Path },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Picked {
    /// At least one path (exactly one for `Save` and `Directory`).
    Chosen(Vec<PathBuf>),
    Cancelled,
    /// No picker is installed, or none could show its dialog.
    Unavailable,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Backend {
    VexelFiles,
    Zenity,
    Kdialog,
}

/// The order they are tried in.
const BACKENDS: [Backend; 3] = [Backend::VexelFiles, Backend::Zenity, Backend::Kdialog];

/// `--flag=value` as one argument: a value starting with `-` (a file called `-notes.txt`, a
/// title like `--- Export ---`) is then never taken for an option.
fn flag(name: &str, value: impl AsRef<OsStr>) -> OsString {
    let mut arg = OsString::from(format!("{name}="));
    arg.push(value);
    arg
}

/// `dir/`: zenity and kdialog open *in* a folder only when its path ends with a slash.
fn with_slash(dir: &Path) -> OsString {
    let mut s = dir.as_os_str().to_os_string();
    if !s.as_bytes().ends_with(b"/") {
        s.push("/");
    }
    s
}

impl Backend {
    fn program(self) -> OsString {
        match self {
            // Same override as xdg-desktop-portal-vexel uses.
            Backend::VexelFiles => std::env::var_os("VEXEL_FILES_BIN")
                .filter(|b| !b.is_empty())
                .unwrap_or_else(|| "vexel-files".into()),
            Backend::Zenity => "zenity".into(),
            Backend::Kdialog => "kdialog".into(),
        }
    }

    /// The command line (without the program) that asks for `req`.
    fn argv(self, req: &Request) -> Vec<OsString> {
        let mut argv: Vec<OsString> = Vec::new();
        match (self, *req) {
            (Backend::VexelFiles, Request::Open { title, multiple }) => {
                argv.extend(["--choose".into(), "open".into()]);
                if multiple {
                    argv.push("--multiple".into());
                }
                argv.push(flag("--title", title));
            }
            (Backend::VexelFiles, Request::Save { title, suggested }) => {
                argv.extend(["--choose".into(), "save".into()]);
                argv.push(flag("--title", title));
                if let Some(name) = suggested.file_name() {
                    argv.push(flag("--current-name", name));
                }
                if let Some(dir) = suggested.parent().filter(|d| !d.as_os_str().is_empty()) {
                    argv.push(flag("--current-folder", dir));
                }
            }
            (Backend::VexelFiles, Request::Directory { title, start }) => {
                // Folders are picked in `open` mode; `save --directory` is not a thing.
                argv.extend(["--choose".into(), "open".into(), "--directory".into()]);
                argv.push(flag("--title", title));
                argv.push(flag("--current-folder", start));
            }
            (Backend::Zenity, Request::Open { title, multiple }) => {
                argv.extend(["--file-selection".into(), "--separator=\n".into()]);
                if multiple {
                    argv.push("--multiple".into());
                }
                argv.push(flag("--title", title));
            }
            (Backend::Zenity, Request::Save { title, suggested }) => {
                argv.extend([
                    "--file-selection".into(),
                    "--save".into(),
                    "--confirm-overwrite".into(),
                ]);
                argv.push(flag("--filename", suggested));
                argv.push(flag("--title", title));
            }
            (Backend::Zenity, Request::Directory { title, start }) => {
                argv.extend(["--file-selection".into(), "--directory".into()]);
                argv.push(flag("--filename", with_slash(start)));
                argv.push(flag("--title", title));
            }
            (Backend::Kdialog, Request::Open { title, multiple }) => {
                argv.extend(["--getopenfilename".into(), ".".into()]);
                if multiple {
                    argv.extend(["--multiple".into(), "--separate-output".into()]);
                }
                argv.push(flag("--title", title));
            }
            (Backend::Kdialog, Request::Save { title, suggested }) => {
                argv.extend(["--getsavefilename".into(), suggested.into()]);
                argv.push(flag("--title", title));
            }
            (Backend::Kdialog, Request::Directory { title, start }) => {
                argv.extend(["--getexistingdirectory".into(), with_slash(start)]);
                argv.push(flag("--title", title));
            }
        }
        argv
    }

    /// Reads the finished picker's answer. `None`: it could not do its job (crashed, too old
    /// for these arguments), so the next one should be tried.
    fn outcome(self, out: &Output) -> Option<Picked> {
        let paths = match self {
            Backend::VexelFiles => match out.status.code() {
                Some(0) => paths_from_uri_lines(&out.stdout),
                Some(1) => return Some(Picked::Cancelled),
                _ => return None,
            },
            // Both exit non-zero when the dialog is closed without a choice.
            Backend::Zenity | Backend::Kdialog if !out.status.success() => {
                return Some(Picked::Cancelled)
            }
            Backend::Zenity | Backend::Kdialog => paths_from_lines(&out.stdout),
        };
        Some(if paths.is_empty() {
            Picked::Cancelled
        } else {
            Picked::Chosen(paths)
        })
    }
}

/// Shows the first file dialog that is installed and returns the answer. Blocks.
pub fn pick(req: &Request) -> Picked {
    let home = std::env::var_os("HOME").unwrap_or_else(|| "/".into());
    pick_with(req, |backend, argv| {
        Command::new(backend.program())
            .args(argv)
            .current_dir(&home)
            .stdin(Stdio::null())
            .output()
    })
}

/// [`pick`] with the process start injected (`Err` = this picker is not installed).
fn pick_with(
    req: &Request,
    run: impl Fn(Backend, &[OsString]) -> std::io::Result<Output>,
) -> Picked {
    for backend in BACKENDS {
        let Ok(out) = run(backend, &backend.argv(req)) else {
            continue;
        };
        if let Some(picked) = backend.outcome(&out) {
            return picked;
        }
        tracing::warn!(?backend, status = %out.status, "file dialog failed, trying the next one");
    }
    Picked::Unavailable
}

fn lines(stdout: &[u8]) -> impl Iterator<Item = &[u8]> {
    stdout
        .split(|b| *b == b'\n')
        .map(|l| l.strip_suffix(b"\r").unwrap_or(l))
        .filter(|l| !l.is_empty())
}

/// One path per line, as zenity and kdialog print them (bytes kept: a file name need not be
/// UTF-8).
fn paths_from_lines(stdout: &[u8]) -> Vec<PathBuf> {
    lines(stdout)
        .map(|l| PathBuf::from(OsStr::from_bytes(l)))
        .collect()
}

/// The `file://` lines of `vexel-files --choose`; its `filter N` and `choice ID VALUE` lines
/// are skipped.
fn paths_from_uri_lines(stdout: &[u8]) -> Vec<PathBuf> {
    lines(stdout).filter_map(file_uri_to_path).collect()
}

/// The local path of a `file://` URI, percent-decoded byte by byte (so non-UTF-8 names
/// survive). `None` for other schemes, other hosts and relative paths.
fn file_uri_to_path(uri: &[u8]) -> Option<PathBuf> {
    let rest = uri.strip_prefix(b"file://")?;
    let rest = rest.strip_prefix(b"localhost").unwrap_or(rest);
    if !rest.starts_with(b"/") {
        return None;
    }
    let hex = |b: u8| (b as char).to_digit(16).map(|d| d as u8);
    let mut bytes = Vec::with_capacity(rest.len());
    let mut i = 0;
    while i < rest.len() {
        if rest[i] == b'%' {
            if let (Some(h), Some(l)) = (
                rest.get(i + 1).copied().and_then(hex),
                rest.get(i + 2).copied().and_then(hex),
            ) {
                bytes.push(h << 4 | l);
                i += 3;
                continue;
            }
        }
        bytes.push(rest[i]);
        i += 1;
    }
    // A NUL can never be part of a path.
    (!bytes.contains(&0)).then(|| PathBuf::from(OsString::from_vec(bytes)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::process::ExitStatusExt;
    use std::process::ExitStatus;

    fn output(code: i32, stdout: &[u8]) -> Output {
        Output {
            status: ExitStatus::from_raw(code << 8),
            stdout: stdout.to_vec(),
            stderr: Vec::new(),
        }
    }

    fn args(backend: Backend, req: &Request) -> Vec<String> {
        backend
            .argv(req)
            .into_iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect()
    }

    #[test]
    fn file_uris_decode_to_paths() {
        let path = |uri: &str| file_uri_to_path(uri.as_bytes());
        assert_eq!(
            path("file:///home/a/Rechnung%20M%C3%A4rz.pdf"),
            Some(PathBuf::from("/home/a/Rechnung März.pdf"))
        );
        assert_eq!(
            path("file://localhost/tmp/x"),
            Some(PathBuf::from("/tmp/x"))
        );
        // Latin-1 bytes are not UTF-8 but a valid file name.
        assert_eq!(
            path("file:///tmp/caf%E9.txt"),
            Some(PathBuf::from(OsString::from_vec(
                b"/tmp/caf\xE9.txt".to_vec()
            )))
        );
        // Not an escape: kept as written, also at the very end.
        assert_eq!(path("file:///tmp/100%"), Some(PathBuf::from("/tmp/100%")));
        assert_eq!(path("file:///tmp/a%zzb"), Some(PathBuf::from("/tmp/a%zzb")));
        assert_eq!(path("file:///tmp/a%2"), Some(PathBuf::from("/tmp/a%2")));
        assert_eq!(path("file:///tmp/%2Fetc"), Some(PathBuf::from("/tmp//etc")));
        for bad in [
            "https://example.org/a",
            "file://server/share/a",
            "file:relative",
            "file:///tmp/a%00b",
            "/tmp/plain",
        ] {
            assert_eq!(path(bad), None, "{bad}");
        }
    }

    #[test]
    fn vexel_files_answers_are_read() {
        let b = Backend::VexelFiles;
        assert_eq!(
            b.outcome(&output(
                0,
                b"file:///tmp/a%20b.txt\nfile:///tmp/c.pdf\r\nfilter 0\nchoice x a\n"
            )),
            Some(Picked::Chosen(vec![
                PathBuf::from("/tmp/a b.txt"),
                PathBuf::from("/tmp/c.pdf")
            ]))
        );
        assert_eq!(b.outcome(&output(1, b"")), Some(Picked::Cancelled));
        assert_eq!(
            b.outcome(&output(0, b"filter 0\n")),
            Some(Picked::Cancelled)
        );
        // A usage error (an older vexel-files without --choose) or a crash: next picker.
        assert_eq!(b.outcome(&output(2, b"")), None);
        assert_eq!(b.outcome(&output(101, b"")), None);
    }

    #[test]
    fn zenity_and_kdialog_answers_are_read() {
        for b in [Backend::Zenity, Backend::Kdialog] {
            assert_eq!(
                b.outcome(&output(0, b"/tmp/ a.txt\n/tmp/b\n")),
                Some(Picked::Chosen(vec![
                    PathBuf::from("/tmp/ a.txt"),
                    PathBuf::from("/tmp/b")
                ]))
            );
            assert_eq!(b.outcome(&output(1, b"")), Some(Picked::Cancelled));
            assert_eq!(b.outcome(&output(0, b"\n")), Some(Picked::Cancelled));
        }
    }

    #[test]
    fn arguments_for_each_picker() {
        let open = Request::Open {
            title: "- Anhang -",
            multiple: true,
        };
        assert_eq!(
            args(Backend::VexelFiles, &open),
            ["--choose", "open", "--multiple", "--title=- Anhang -"]
        );
        assert_eq!(
            args(Backend::Zenity, &open),
            [
                "--file-selection",
                "--separator=\n",
                "--multiple",
                "--title=- Anhang -"
            ]
        );
        assert_eq!(
            args(Backend::Kdialog, &open),
            [
                "--getopenfilename",
                ".",
                "--multiple",
                "--separate-output",
                "--title=- Anhang -"
            ]
        );

        let save = Request::Save {
            title: "Speichern",
            suggested: Path::new("/home/a/Downloads/-x.pdf"),
        };
        assert_eq!(
            args(Backend::VexelFiles, &save),
            [
                "--choose",
                "save",
                "--title=Speichern",
                "--current-name=-x.pdf",
                "--current-folder=/home/a/Downloads"
            ]
        );
        assert_eq!(
            args(Backend::Zenity, &save),
            [
                "--file-selection",
                "--save",
                "--confirm-overwrite",
                "--filename=/home/a/Downloads/-x.pdf",
                "--title=Speichern"
            ]
        );
        assert_eq!(
            args(Backend::Kdialog, &save),
            [
                "--getsavefilename",
                "/home/a/Downloads/-x.pdf",
                "--title=Speichern"
            ]
        );

        let dir = Request::Directory {
            title: "Ordner",
            start: Path::new("/home/a/Downloads"),
        };
        assert_eq!(
            args(Backend::VexelFiles, &dir),
            [
                "--choose",
                "open",
                "--directory",
                "--title=Ordner",
                "--current-folder=/home/a/Downloads"
            ]
        );
        assert_eq!(
            args(Backend::Zenity, &dir),
            [
                "--file-selection",
                "--directory",
                "--filename=/home/a/Downloads/",
                "--title=Ordner"
            ]
        );
        assert_eq!(
            args(Backend::Kdialog, &dir),
            [
                "--getexistingdirectory",
                "/home/a/Downloads/",
                "--title=Ordner"
            ]
        );
    }

    #[test]
    fn the_first_working_picker_answers() {
        use std::cell::RefCell;
        let req = Request::Open {
            title: "t",
            multiple: false,
        };
        let not_installed = || Err(std::io::ErrorKind::NotFound.into());

        // VEXEL DE: its own picker answers, nothing else is started.
        let asked = RefCell::new(Vec::new());
        let picked = pick_with(&req, |b, _| {
            asked.borrow_mut().push(b);
            Ok(output(0, b"file:///tmp/a\n"))
        });
        assert_eq!(picked, Picked::Chosen(vec![PathBuf::from("/tmp/a")]));
        assert_eq!(*asked.borrow(), [Backend::VexelFiles]);

        // Cancelling there must not open a second dialog.
        let asked = RefCell::new(Vec::new());
        let picked = pick_with(&req, |b, _| {
            asked.borrow_mut().push(b);
            Ok(output(1, b""))
        });
        assert_eq!(picked, Picked::Cancelled);
        assert_eq!(*asked.borrow(), [Backend::VexelFiles]);

        // Elsewhere: not installed (or unusable) → zenity, then kdialog.
        let picked = pick_with(&req, |b, _| match b {
            Backend::VexelFiles => Ok(output(2, b"")),
            Backend::Zenity => not_installed(),
            Backend::Kdialog => Ok(output(0, b"/tmp/k\n")),
        });
        assert_eq!(picked, Picked::Chosen(vec![PathBuf::from("/tmp/k")]));

        assert_eq!(pick_with(&req, |_, _| not_installed()), Picked::Unavailable);
    }
}
