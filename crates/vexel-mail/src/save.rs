//! "Anhang speichern unter": the desktop's save dialog (see [`crate::picker`]) and copying, off
//! the UI thread. Without a dialog program the files go straight to the Downloads folder.

use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use vexel_mail_core::i18n::{t, tf, tnf};

use crate::picker::{self, Picked, Request};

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
        [] => t("mail.app.save.none_local"),
        [one] => {
            let suggested = downloads.join(safe_name(&one.filename));
            let asked = picker::pick(&Request::Save {
                title: &t("mail.app.save.title_one"),
                suggested: &suggested,
            });
            match asked {
                Picked::Chosen(paths) => match paths.first() {
                    Some(target) => match copy_to(&one.source, target) {
                        Ok(()) => tf(
                            "mail.app.save.saved",
                            &[("path", &target.display().to_string())],
                        ),
                        Err(err) => tf("mail.app.save.failed_err", &[("err", &err.to_string())]),
                    },
                    None => t("mail.app.save.cancelled"),
                },
                Picked::Cancelled => t("mail.app.save.cancelled"),
                Picked::Unavailable => save_into_dir(&items, &downloads),
            }
        }
        _ => {
            let asked = picker::pick(&Request::Directory {
                title: &t("mail.app.save.title_many"),
                start: &downloads,
            });
            match asked {
                Picked::Chosen(dirs) => match dirs.first() {
                    Some(dir) => save_into_dir(&items, dir),
                    None => t("mail.app.save.cancelled"),
                },
                Picked::Cancelled => t("mail.app.save.cancelled"),
                Picked::Unavailable => save_into_dir(&items, &downloads),
            }
        }
    }
}

fn save_into_dir(items: &[SaveItem], dir: &Path) -> String {
    if let Err(err) = std::fs::create_dir_all(dir) {
        return tf(
            "mail.app.save.dir_failed",
            &[
                ("dir", &dir.display().to_string()),
                ("err", &err.to_string()),
            ],
        );
    }
    let mut saved = Vec::new();
    for item in items {
        let target = dir.join(safe_name(&item.filename));
        match stage_file(&item.source, dir).and_then(|temp| publish_unique(temp, &target)) {
            Ok(path) => saved.push(path),
            Err(err) => {
                return tf(
                    "mail.app.save.file_failed",
                    &[("file", &item.filename), ("err", &err.to_string())],
                )
            }
        }
    }
    match saved.as_slice() {
        [one] => tf(
            "mail.app.save.saved",
            &[("path", &one.display().to_string())],
        ),
        _ => tnf(
            "mail.app.save.saved_in",
            saved.len(),
            &[("dir", &dir.display().to_string())],
        ),
    }
}

fn stage_file(source: &Path, dir: &Path) -> io::Result<tempfile::TempPath> {
    let mut input = vexel_mail_core::files::open_regular(source)?;
    let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
    io::copy(&mut input, &mut tmp)?;
    Ok(tmp.into_temp_path())
}

/// The save dialog confirms replacement of an existing document. Never
/// truncate the original while copying or follow a link at the destination.
fn copy_to(source: &Path, target: &Path) -> io::Result<()> {
    let dir = target.parent().unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(dir)?;
    let replace = match target.symlink_metadata() {
        Ok(meta) if meta.is_file() => true,
        Ok(_) => return Err(io::ErrorKind::AlreadyExists.into()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => false,
        Err(e) => return Err(e),
    };
    let temp = stage_file(source, dir)?;
    if replace {
        temp.persist(target)?;
    } else {
        temp.persist_noclobber(target)?;
    }
    Ok(())
}

/// Automatic exports never replace another file. Retry only the final
/// rename, so collisions cannot cause another copy of a large attachment.
pub(super) fn publish_unique(mut temp: tempfile::TempPath, path: &Path) -> io::Result<PathBuf> {
    let stem = path.file_stem().unwrap_or_default().to_string_lossy();
    let ext = path
        .extension()
        .map(|e| format!(".{}", e.to_string_lossy()))
        .unwrap_or_default();
    let mut candidate = path.to_path_buf();
    for n in 1..=u64::MAX {
        match temp.persist_noclobber(&candidate) {
            Ok(()) => return Ok(candidate),
            Err(err) if err.error.kind() == io::ErrorKind::AlreadyExists => {
                temp = err.path;
                candidate.set_file_name(format!("{stem} ({n}){ext}"));
            }
            Err(err) => return Err(err.error),
        }
    }
    Err(io::ErrorKind::AlreadyExists.into())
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
        t("mail.app.save.fallback_name")
    } else {
        // The same byte limit and display rules as the attachment cache.
        vexel_mail_core::mime::sanitize_filename(&cleaned)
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_are_made_safe() {
        vexel_mail_core::i18n::set_locale("de");
        assert_eq!(safe_name("../../etc/passwd"), "_.._etc_passwd");
        assert_eq!(safe_name(".bashrc"), "bashrc");
        assert_eq!(safe_name("  "), "anhang");
        assert_eq!(safe_name("Rechnung 12/2026.pdf"), "Rechnung 12_2026.pdf");
    }

    #[test]
    fn automatic_exports_do_not_collide_or_follow_broken_links() {
        let dir = tempfile::tempdir().unwrap();
        let dir = dir.path();
        let target = dir.join("plan.pdf");
        std::os::unix::fs::symlink(dir.join("missing"), &target).unwrap();
        let concurrent = std::sync::Barrier::new(8);
        std::thread::scope(|scope| {
            for i in 0..8 {
                let (target, concurrent) = (&target, &concurrent);
                scope.spawn(move || {
                    let source = dir.join(format!("src-{i}"));
                    std::fs::write(&source, [i; 128]).unwrap();
                    let temp = stage_file(&source, dir).unwrap();
                    concurrent.wait();
                    let out = publish_unique(temp, target).unwrap();
                    assert_eq!(std::fs::read(out).unwrap(), [i; 128]);
                });
            }
        });
        assert!(target.is_symlink());
        assert!(!dir.join("missing").exists());
        assert!(dir.join("plan (8).pdf").exists());
        let long = safe_name(&format!("{}.pdf", "🎵".repeat(90)));
        assert!(long.len() <= 200 && long.ends_with(".pdf"));
    }

    #[test]
    fn confirmed_overwrites_publish_only_complete_copies() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("photo");
        std::fs::write(&path, "original").unwrap();
        copy_to(&path, &path).unwrap();
        assert!(copy_to(dir.path(), &path).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), b"original");
        let alias = dir.path().join("link");
        std::os::unix::fs::symlink(&path, &alias).unwrap();
        assert!(copy_to(&path, &alias).is_err());
        assert!(alias.is_symlink());
    }

    #[test]
    fn existing_files_are_not_overwritten() {
        vexel_mail_core::i18n::set_locale("de");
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
