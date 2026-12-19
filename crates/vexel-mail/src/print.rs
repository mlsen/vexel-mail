//! "Drucken / PDF": renders the print view of a mail to a PDF in the Downloads folder with
//! the first converter installed (Chromium/Chrome headless, wkhtmltopdf, WeasyPrint) and
//! opens it in the PDF viewer, where it can be printed. Without a converter the print view
//! opens in the browser (Ctrl+P there, "Als PDF speichern" included).

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use vexel_mail_core::i18n::{t, tf};

use crate::save::{downloads_dir, safe_name, unique_path};
use crate::worker::spawn_detached;

const CONVERT_TIMEOUT: Duration = Duration::from_secs(60);

/// Converts `html_path` (the private print view) and opens the result. Blocks: call it off
/// the UI thread. Returns the status line to show.
pub fn run_print_job(html_path: PathBuf, subject: String) -> String {
    let stem = safe_name(subject.trim());
    let stem: String = stem.chars().take(80).collect();
    let stem = if stem.trim().is_empty() {
        t("mail.app.print.fallback_name")
    } else {
        stem
    };
    let pdf = unique_path(&downloads_dir().join(format!("{stem}.pdf")));
    match convert_to_pdf(&html_path, &pdf) {
        Some(tool) => {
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

/// The name of the converter that produced `pdf`, or `None` if none is installed or all failed.
fn convert_to_pdf(html: &Path, pdf: &Path) -> Option<&'static str> {
    let url = format!("file://{}", html.display());
    let profile = std::env::temp_dir().join(format!(
        "vexel-mail-print-{}",
        uuid::Uuid::new_v4().simple()
    ));
    let chromium_args = |out: &Path| -> Vec<String> {
        vec![
            "--headless".into(),
            "--disable-gpu".into(),
            "--no-first-run".into(),
            "--no-default-browser-check".into(),
            "--disable-extensions".into(),
            // A separate profile: a running browser would otherwise take the job over.
            format!("--user-data-dir={}", profile.display()),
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
    let mut produced = None;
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
        if ok && std::fs::metadata(pdf).is_ok_and(|m| m.len() > 0) {
            produced = Some(bin);
            break;
        }
        let _ = std::fs::remove_file(pdf);
    }
    let _ = std::fs::remove_dir_all(&profile);
    produced
}
