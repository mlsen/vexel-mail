//! "Anhang speichern unter": native save dialog (zenity/kdialog) and copying, off the UI thread.
//! Without a dialog program the files go straight to the Downloads folder.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// One attachment to save: the cached file and the name it should get.
#[derive(Debug, Clone)]
pub struct SaveItem {
    pub source: PathBuf,
    pub filename: String,
}

/// Asks where to save and copies the files. Blocks (dialog): call it off the UI thread.
/// Returns the status line to show.
pub fn run_save_job(items: Vec<SaveItem>) -> String {
    let downloads = downloads_dir();
    match items.as_slice() {
        [] => "Kein Anhang lokal verfügbar".into(),
        [one] => {
            let suggested = downloads.join(safe_name(&one.filename));
            match ask_save_path(&suggested) {
                Dialog::Chosen(target) => match copy_to(&one.source, &target) {
                    Ok(()) => format!("Gespeichert: {}", target.display()),
                    Err(err) => format!("Speichern fehlgeschlagen: {err}"),
                },
                Dialog::Cancelled => "Speichern abgebrochen".into(),
                Dialog::Unavailable => save_into_dir(&items, &downloads),
            }
        }
        _ => match ask_directory(&downloads) {
            Dialog::Chosen(dir) => save_into_dir(&items, &dir),
            Dialog::Cancelled => "Speichern abgebrochen".into(),
            Dialog::Unavailable => save_into_dir(&items, &downloads),
        },
    }
}

fn save_into_dir(items: &[SaveItem], dir: &Path) -> String {
    if let Err(err) = std::fs::create_dir_all(dir) {
        return format!("Ordner {} nicht anlegbar: {err}", dir.display());
    }
    let mut saved = Vec::new();
    for item in items {
        let target = unique_path(&dir.join(safe_name(&item.filename)));
        match copy_to(&item.source, &target) {
            Ok(()) => saved.push(target),
            Err(err) => return format!("Speichern von {} fehlgeschlagen: {err}", item.filename),
        }
    }
    match saved.as_slice() {
        [one] => format!("Gespeichert: {}", one.display()),
        _ => format!("{} Anhänge gespeichert in {}", saved.len(), dir.display()),
    }
}

fn copy_to(source: &Path, target: &Path) -> std::io::Result<()> {
    if let Some(parent) = target.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::copy(source, target).map(|_| ())
}

/// A file name without path separators or a leading dot (no hidden files, no `..`).
pub fn safe_name(name: &str) -> String {
    let cleaned: String = name
        .chars()
        .map(|c| match c {
            '/' | '\\' | '\0' => '_',
            c if c.is_control() => '_',
            c => c,
        })
        .collect();
    let cleaned = cleaned.trim().trim_start_matches('.').to_string();
    if cleaned.is_empty() {
        "anhang".into()
    } else {
        cleaned
    }
}

/// `name.ext`, else `name (1).ext`, `name (2).ext`, … – never overwrites without asking.
pub fn unique_path(path: &Path) -> PathBuf {
    if !path.exists() {
        return path.to_path_buf();
    }
    let stem = path
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    let ext = path
        .extension()
        .map(|e| format!(".{}", e.to_string_lossy()))
        .unwrap_or_default();
    let dir = path.parent().unwrap_or_else(|| Path::new("."));
    (1..)
        .map(|i| dir.join(format!("{stem} ({i}){ext}")))
        .find(|p| !p.exists())
        .expect("unbounded range")
}

/// `xdg-user-dir DOWNLOAD`, else `~/Downloads`, else `~`.
pub fn downloads_dir() -> PathBuf {
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/tmp"));
    if let Ok(out) = Command::new("xdg-user-dir")
        .arg("DOWNLOAD")
        .stdin(Stdio::null())
        .output()
    {
        let dir = PathBuf::from(String::from_utf8_lossy(&out.stdout).trim());
        // xdg-user-dir prints $HOME when the folder isn't configured.
        if out.status.success() && dir.is_absolute() && dir != home && dir.is_dir() {
            return dir;
        }
    }
    let dl = home.join("Downloads");
    if dl.is_dir() {
        dl
    } else {
        home
    }
}

enum Dialog {
    Chosen(PathBuf),
    Cancelled,
    Unavailable,
}

fn ask_save_path(suggested: &Path) -> Dialog {
    let s = suggested.to_string_lossy().into_owned();
    run_dialog(&[
        (
            "zenity",
            vec![
                "--file-selection".into(),
                "--save".into(),
                "--confirm-overwrite".into(),
                format!("--filename={s}"),
                "--title=Anhang speichern unter".into(),
            ],
        ),
        (
            "kdialog",
            vec![
                "--getsavefilename".into(),
                s.clone(),
                "--title".into(),
                "Anhang speichern unter".into(),
            ],
        ),
    ])
}

fn ask_directory(start: &Path) -> Dialog {
    let s = format!("{}/", start.to_string_lossy());
    run_dialog(&[
        (
            "zenity",
            vec![
                "--file-selection".into(),
                "--directory".into(),
                format!("--filename={s}"),
                "--title=Anhänge speichern in".into(),
            ],
        ),
        (
            "kdialog",
            vec![
                "--getexistingdirectory".into(),
                s.clone(),
                "--title".into(),
                "Anhänge speichern in".into(),
            ],
        ),
    ])
}

fn run_dialog(attempts: &[(&str, Vec<String>)]) -> Dialog {
    for (program, args) in attempts {
        let Ok(out) = Command::new(program)
            .args(args)
            .stdin(Stdio::null())
            .output()
        else {
            // Not installed: try the next one.
            continue;
        };
        if !out.status.success() {
            return Dialog::Cancelled;
        }
        let path = String::from_utf8_lossy(&out.stdout).trim().to_string();
        return if path.is_empty() {
            Dialog::Cancelled
        } else {
            Dialog::Chosen(PathBuf::from(path))
        };
    }
    Dialog::Unavailable
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_are_made_safe() {
        assert_eq!(safe_name("../../etc/passwd"), "_.._etc_passwd");
        assert_eq!(safe_name(".bashrc"), "bashrc");
        assert_eq!(safe_name("  "), "anhang");
        assert_eq!(safe_name("Rechnung 12/2026.pdf"), "Rechnung 12_2026.pdf");
    }

    #[test]
    fn existing_files_are_not_overwritten() {
        let dir = std::env::temp_dir().join(format!("vexel-save-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("a.pdf");
        assert_eq!(unique_path(&p), p);
        std::fs::write(&p, b"x").unwrap();
        assert_eq!(unique_path(&p), dir.join("a (1).pdf"));
        std::fs::write(dir.join("a (1).pdf"), b"x").unwrap();
        assert_eq!(unique_path(&p), dir.join("a (2).pdf"));

        let src = dir.join("src.bin");
        std::fs::write(&src, b"data").unwrap();
        let out = dir.join("out");
        let msg = save_into_dir(
            &[
                SaveItem {
                    source: src.clone(),
                    filename: "x.txt".into(),
                },
                SaveItem {
                    source: src,
                    filename: "x.txt".into(),
                },
            ],
            &out,
        );
        assert!(msg.starts_with("2 Anhänge gespeichert"), "{msg}");
        assert!(out.join("x.txt").is_file() && out.join("x (1).txt").is_file());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
