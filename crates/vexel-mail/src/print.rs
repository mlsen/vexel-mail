//! "Drucken / PDF": renders the print view of a mail to a PDF in the Downloads folder with
//! the first converter installed (Chromium/Chrome headless, wkhtmltopdf, WeasyPrint) and
//! opens it in the PDF viewer, where it can be printed. Without a converter the print view
//! opens in the browser (Ctrl+P there, "Als PDF speichern" included).

use std::io::Read;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use vexel_mail_core::i18n::{t, tf};

use crate::save::{downloads_dir, publish_unique, safe_name};
use crate::worker::spawn_detached;

const CONVERT_TIMEOUT: Duration = Duration::from_secs(60);

/// Converts `html_path` (the private print view) and opens the result. Blocks: call it off
/// the UI thread. Returns the status line to show.
pub fn run_print_job(html_path: PathBuf, subject: String) -> String {
    let stem = if subject.trim().is_empty() {
        t("mail.app.print.fallback_name")
    } else {
        safe_name(&subject).chars().take(80).collect()
    };
    let dest = downloads_dir().join(format!("{stem}.pdf"));
    match create_pdf(&dest, |pdf| convert_to_pdf(&html_path, pdf)) {
        Some((tool, pdf)) => {
            spawn_detached(Command::new("xdg-open").arg(&pdf));
            tracing::info!(%tool, pdf = %pdf.display(), "mail printed to PDF");
            tf(
                "mail.app.print.pdf_saved",
                &[("path", &pdf.display().to_string())],
            )
        }
        None => {
            spawn_detached(Command::new("xdg-open").arg(&html_path));
            t("mail.app.print.browser_opened")
        }
    }
}

/// Keep the converter away from existing downloads. Only a complete, successful
/// conversion gets a name there, even when two print jobs share a subject.
fn create_pdf(
    dest: &Path,
    convert: impl FnOnce(&Path) -> Option<&'static str>,
) -> Option<(&'static str, PathBuf)> {
    let dir = tempfile::Builder::new()
        .permissions(std::fs::Permissions::from_mode(0o700))
        .tempdir_in(dest.parent()?)
        .ok()?;
    let pdf = dir.path().join("message.pdf");
    let tool = convert(&pdf)?;
    if !pdf.symlink_metadata().ok()?.is_file() {
        return None;
    }
    let file = std::fs::File::open(&pdf).ok()?;
    file.set_permissions(std::fs::Permissions::from_mode(0o600))
        .ok()?;
    let temp = tempfile::TempPath::try_from_path(pdf).ok()?;
    Some((tool, publish_unique(temp, dest).ok()?))
}

fn is_pdf(path: &Path) -> bool {
    let mut magic = [0; 5];
    vexel_mail_core::files::open_regular(path)
        .and_then(|mut file| file.read_exact(&mut magic))
        .is_ok()
        && &magic == b"%PDF-"
}

/// The name of the converter that produced `pdf`, or `None` if none is installed or all failed.
fn convert_to_pdf(html: &Path, pdf: &Path) -> Option<&'static str> {
    let url = format!("file://{}", html.display());
    let profile = tempfile::Builder::new()
        .prefix("vexel-mail-print-")
        .permissions(std::fs::Permissions::from_mode(0o700))
        .tempdir()
        .ok()?;
    let chromium_args = |out: &Path| -> Vec<String> {
        vec![
            "--headless".into(),
            "--disable-gpu".into(),
            "--no-first-run".into(),
            "--no-default-browser-check".into(),
            "--disable-extensions".into(),
            // A separate profile: a running browser would otherwise take the job over.
            format!("--user-data-dir={}", profile.path().display()),
            "--no-pdf-header-footer".into(),
            format!("--print-to-pdf={}", out.display()),
            url.clone(),
        ]
    };
    let mut attempts: Vec<(&'static str, Vec<String>)> = [
        "chromium",
        "chromium-browser",
        "google-chrome-stable",
        "google-chrome",
    ]
    .into_iter()
    .map(|bin| (bin, chromium_args(pdf)))
    .collect();
    attempts.push((
        "wkhtmltopdf",
        vec![
            "--quiet".into(),
            "--disable-javascript".into(),
            "--encoding".into(),
            "utf-8".into(),
            html.display().to_string(),
            pdf.display().to_string(),
        ],
    ));
    attempts.push((
        "weasyprint",
        vec![html.display().to_string(), pdf.display().to_string()],
    ));
    for (bin, args) in attempts {
        let child = Command::new(bin)
            .args(&args)
            .env_remove("LD_LIBRARY_PATH")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn();
        let Ok(mut child) = child else {
            continue; // not installed
        };
        let started = Instant::now();
        let ok = loop {
            match child.try_wait() {
                Ok(Some(status)) => break status.success(),
                Ok(None) if started.elapsed() > CONVERT_TIMEOUT => {
                    let _ = child.kill();
                    let _ = child.wait();
                    break false;
                }
                Ok(None) => std::thread::sleep(Duration::from_millis(100)),
                Err(_) => break false,
            }
        };
        if ok && is_pdf(pdf) {
            return Some(bin);
        }
        let _ = std::fs::remove_file(pdf);
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn print_publishes_private_pdfs_without_clobbering_downloads() {
        let downloads = tempfile::tempdir().unwrap();
        let dest = downloads.path().join("plan.pdf");
        let print = |pdf: &Path| {
            assert_eq!(
                pdf.parent()
                    .unwrap()
                    .metadata()
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o077,
                0
            );
            fs::write(pdf, "%PDF-1.7").unwrap();
            assert!(is_pdf(pdf));
            fs::write(&dest, "other job").unwrap();
            Some("test")
        };
        let (_, new) = create_pdf(&dest, print).unwrap();
        assert_eq!(fs::read_to_string(&dest).unwrap(), "other job");
        assert_eq!(new, downloads.path().join("plan (1).pdf"));
        assert_eq!(new.metadata().unwrap().permissions().mode() & 0o077, 0);
        let failed = create_pdf(&dest, |path| {
            fs::write(path, "truncated").unwrap();
            assert!(!is_pdf(path));
            None
        });
        assert!(failed.is_none());
        assert_eq!(fs::read_to_string(&dest).unwrap(), "other job");
        assert_eq!(fs::read_dir(downloads.path()).unwrap().count(), 2);
    }
}
