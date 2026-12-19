//! The body of an outgoing mail: plain text plus, when needed, an HTML part with the
//! account's HTML signature and local images embedded as `cid:` parts (multipart/related).
//!
//! The HTML signature is matched by its plain-text rendering: compose inserts
//! `-- \n<plain signature>`, and if that block is still in the body when the mail is built,
//! the HTML part shows the HTML signature in its place. Edited or removed, it stays text.

use std::fs;
use std::path::{Path, PathBuf};

use uuid::Uuid;

use crate::error::{CoreError, Result};
use crate::i18n::tf;
use crate::mime::html_to_reader_text;
use crate::model::OutgoingDraft;
use crate::rich_html::{
    has_markdown_formatting, markdown_to_html_fragment, strip_markdown_images, wrap_email_html,
};

const MAX_SIGNATURE_BYTES: u64 = 512 * 1024;
const MAX_INLINE_IMAGE_BYTES: u64 = 10 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InlineImage {
    /// Content-ID without angle brackets.
    pub cid: String,
    pub filename: String,
    pub mime: &'static str,
    pub data: Vec<u8>,
}

#[derive(Debug, Clone, Default)]
pub struct OutgoingBody {
    pub plain: String,
    pub html: Option<String>,
    pub images: Vec<InlineImage>,
}

/// An HTML signature file: its HTML fragment (images resolved to absolute paths) and the
/// plain text compose shows for it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HtmlSignature {
    pub fragment: String,
    pub plain: String,
}

pub fn load_html_signature(path: &str) -> Result<HtmlSignature> {
    let path = expand_home(path.trim());
    let meta = fs::metadata(&path).map_err(|e| {
        CoreError::Backend(tf(
            "mail.core.signature.unreadable_path",
            &[
                ("path", &path.display().to_string()),
                ("err", &e.to_string()),
            ],
        ))
    })?;
    if meta.len() > MAX_SIGNATURE_BYTES {
        return Err(CoreError::Backend(tf(
            "mail.core.signature.too_large",
            &[("path", &path.display().to_string())],
        )));
    }
    let raw = fs::read(&path).map_err(|e| {
        CoreError::Backend(tf(
            "mail.core.signature.unreadable",
            &[("err", &e.to_string())],
        ))
    })?;
    let html = String::from_utf8_lossy(&raw);
    let base = path.parent().map(Path::to_path_buf).unwrap_or_default();
    let fragment = resolve_image_paths(&strip_scripts(body_inner(&html)), &base);
    // Compose drops control characters (tabs), so the text must not contain any to match.
    let plain = html_to_reader_text(&fragment)
        .chars()
        .map(|c| if c == '\t' { ' ' } else { c })
        .filter(|c| *c == '\n' || !c.is_control())
        .collect::<String>()
        .lines()
        .map(str::trim_end)
        .collect::<Vec<_>>()
        .join("\n")
        .trim()
        .to_string();
    Ok(HtmlSignature { fragment, plain })
}

/// Plain text + HTML (if formatting, images or the HTML signature need it) of `draft`.
/// `for_draft`: a saved draft keeps the Markdown image references in its text part, so
/// reopening it keeps the images; missing image files are skipped instead of failing.
pub fn build_outgoing_body(draft: &OutgoingDraft, for_draft: bool) -> Result<OutgoingBody> {
    let body = draft.body_text.as_str();
    let signature = match draft
        .html_signature
        .as_deref()
        .filter(|p| !p.trim().is_empty())
    {
        Some(path) => match load_html_signature(path) {
            Ok(sig) => Some(sig),
            // A broken signature file must not block sending: the text version is in the body.
            Err(err) if !for_draft => {
                tracing::warn!(error = %err, "HTML signature skipped");
                None
            }
            Err(_) => None,
        },
        None => None,
    };
    let split = signature.as_ref().and_then(|sig| {
        if sig.plain.is_empty() {
            return None;
        }
        let marker = format!("-- \n{}", sig.plain);
        let pos = body.find(&marker)?;
        Some((
            &body[..pos],
            sig.fragment.as_str(),
            &body[pos + marker.len()..],
        ))
    });
    let plain = if for_draft {
        body.to_string()
    } else {
        strip_markdown_images(body)
    };
    let fragment = match split {
        Some((before, sig_html, after)) => {
            let mut f = markdown_to_html_fragment(before);
            f.push_str("<div class=\"vexel-signature\" style=\"margin:14px 0 10px 0;\">");
            f.push_str(sig_html);
            f.push_str("</div>");
            f.push_str(&markdown_to_html_fragment(after));
            f
        }
        None if has_markdown_formatting(body) => markdown_to_html_fragment(body),
        None => {
            return Ok(OutgoingBody {
                plain,
                html: None,
                images: Vec::new(),
            })
        }
    };
    let (html, images) = embed_local_images(&wrap_email_html(&fragment), for_draft)?;
    Ok(OutgoingBody {
        plain,
        html: Some(html),
        images,
    })
}

fn expand_home(p: &str) -> PathBuf {
    let p = p.strip_prefix("file://").unwrap_or(p);
    match p.strip_prefix("~/") {
        Some(rest) => std::env::var_os("HOME")
            .map(PathBuf::from)
            .unwrap_or_default()
            .join(rest),
        None => PathBuf::from(p),
    }
}

fn is_remote_src(src: &str) -> bool {
    let low = src.trim().to_ascii_lowercase();
    ["http://", "https://", "data:", "cid:", "mailto:"]
        .iter()
        .any(|p| low.starts_with(p))
}

/// The contents of `<body>` (or everything, for a fragment).
fn body_inner(html: &str) -> &str {
    let lower = html.to_ascii_lowercase();
    let Some(open) = lower.find("<body") else {
        return html;
    };
    let Some(gt) = lower[open..].find('>') else {
        return html;
    };
    let start = open + gt + 1;
    let end = lower[start..]
        .rfind("</body>")
        .map(|e| start + e)
        .unwrap_or(html.len());
    &html[start..end]
}

fn strip_scripts(html: &str) -> String {
    let mut out = String::with_capacity(html.len());
    let lower = html.to_ascii_lowercase();
    let mut i = 0;
    while let Some(off) = lower[i..].find("<script") {
        out.push_str(&html[i..i + off]);
        match lower[i + off..].find("</script>") {
            Some(end) => i = i + off + end + "</script>".len(),
            None => return out,
        }
    }
    out.push_str(&html[i..]);
    out
}

/// Calls `f` for every `<img … src="…">` value and replaces it with the result.
pub(crate) fn rewrite_img_srcs(
    html: &str,
    mut f: impl FnMut(&str) -> Result<Option<String>>,
) -> Result<String> {
    let lower = html.to_ascii_lowercase();
    let mut out = String::with_capacity(html.len());
    let mut i = 0;
    while let Some(off) = lower[i..].find("<img") {
        let tag_start = i + off;
        let Some(tag_len) = lower[tag_start..].find('>') else {
            break;
        };
        let tag_end = tag_start + tag_len;
        let tag_lower = &lower[tag_start..tag_end];
        let src_at = tag_lower.match_indices("src").map(|(p, _)| p).find(|p| {
            let before = tag_lower[..*p].chars().last();
            before.is_some_and(char::is_whitespace)
                && tag_lower[p + 3..].trim_start().starts_with('=')
        });
        let value = src_at.and_then(|p| {
            let after_eq = p + 3 + tag_lower[p + 3..].find('=')? + 1;
            let rest = &tag_lower[after_eq..];
            let ws = rest.len() - rest.trim_start().len();
            let q = rest[ws..].chars().next()?;
            let v_start = after_eq + ws + if q == '"' || q == '\'' { 1 } else { 0 };
            let v_len = if q == '"' || q == '\'' {
                tag_lower[v_start..].find(q)?
            } else {
                tag_lower[v_start..]
                    .find(|c: char| c.is_whitespace() || c == '/')
                    .unwrap_or(tag_lower.len() - v_start)
            };
            Some((tag_start + v_start, tag_start + v_start + v_len))
        });
        match value {
            Some((vs, ve)) => {
                let raw = html[vs..ve].replace("&amp;", "&");
                out.push_str(&html[i..vs]);
                match f(&raw)? {
                    Some(new) => out.push_str(&new.replace('&', "&amp;").replace('"', "&quot;")),
                    None => out.push_str(&html[vs..ve]),
                }
                i = ve;
            }
            None => {
                out.push_str(&html[i..=tag_end]);
                i = tag_end + 1;
            }
        }
    }
    out.push_str(&html[i..]);
    Ok(out)
}

fn resolve_image_paths(fragment: &str, base: &Path) -> String {
    rewrite_img_srcs(fragment, |src| {
        if is_remote_src(src) {
            return Ok(None);
        }
        let p = expand_home(src);
        Ok(Some(if p.is_absolute() {
            p.display().to_string()
        } else {
            base.join(p).display().to_string()
        }))
    })
    .unwrap_or_else(|_| fragment.to_string())
}

fn image_mime(path: &Path) -> Option<&'static str> {
    let ext = path.extension()?.to_str()?.to_ascii_lowercase();
    Some(match ext.as_str() {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "svg" => "image/svg+xml",
        "bmp" => "image/bmp",
        _ => return None,
    })
}

/// Replaces local image paths by `cid:` references and returns the image parts.
fn embed_local_images(html: &str, lenient: bool) -> Result<(String, Vec<InlineImage>)> {
    let mut images: Vec<(PathBuf, InlineImage)> = Vec::new();
    let html = rewrite_img_srcs(html, |src| {
        if is_remote_src(src) {
            return Ok(None);
        }
        let path = expand_home(src);
        if let Some((_, img)) = images.iter().find(|(p, _)| *p == path) {
            return Ok(Some(format!("cid:{}", img.cid)));
        }
        let fail = |msg: String| {
            if lenient {
                Ok(None)
            } else {
                Err(CoreError::Backend(msg))
            }
        };
        let Some(mime) = image_mime(&path) else {
            return fail(tf(
                "mail.core.image.unsupported",
                &[("path", &path.display().to_string())],
            ));
        };
        match fs::metadata(&path) {
            Ok(m) if m.len() > MAX_INLINE_IMAGE_BYTES => {
                return fail(tf(
                    "mail.core.image.too_large",
                    &[("path", &path.display().to_string())],
                ))
            }
            Ok(_) => {}
            Err(e) => {
                return fail(tf(
                    "mail.core.image.unreadable",
                    &[
                        ("path", &path.display().to_string()),
                        ("err", &e.to_string()),
                    ],
                ))
            }
        }
        let data = match fs::read(&path) {
            Ok(d) => d,
            Err(e) => {
                return fail(tf(
                    "mail.core.image.unreadable",
                    &[
                        ("path", &path.display().to_string()),
                        ("err", &e.to_string()),
                    ],
                ))
            }
        };
        let filename = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("bild")
            .to_string();
        let cid = format!(
            "img{}.{}@vexel-mail",
            images.len() + 1,
            Uuid::new_v4().simple()
        );
        images.push((
            path,
            InlineImage {
                cid: cid.clone(),
                filename,
                mime,
                data,
            },
        ));
        Ok(Some(format!("cid:{cid}")))
    })?;
    Ok((html, images.into_iter().map(|(_, i)| i).collect()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmpdir(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("vexel-ohtml-{name}-{}", Uuid::new_v4()));
        fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn html_signature_replaces_its_text_and_embeds_images() {
        let dir = tmpdir("sig");
        fs::write(dir.join("logo.png"), b"\x89PNG fake").unwrap();
        fs::write(
            dir.join("sig.html"),
            "<html><body><p><b>Anna Weber</b><br>ACME GmbH</p><img src=\"logo.png\" width=80><script>x()</script></body></html>",
        )
        .unwrap();
        let sig = load_html_signature(dir.join("sig.html").to_str().unwrap()).unwrap();
        assert!(!sig.fragment.contains("script"));
        assert!(sig.plain.contains("Anna Weber"), "{}", sig.plain);
        let draft = OutgoingDraft {
            body_text: format!("Hallo Bob,\n\nbis morgen.\n\n-- \n{}\n\n> zitat", sig.plain),
            html_signature: Some(dir.join("sig.html").display().to_string()),
            ..Default::default()
        };
        let out = build_outgoing_body(&draft, false).unwrap();
        let html = out.html.expect("html part");
        assert!(html.contains("<b>Anna Weber</b>"));
        assert!(html.contains("bis morgen."));
        assert!(
            html.contains("<blockquote"),
            "text after the signature stays"
        );
        assert_eq!(out.images.len(), 1);
        assert_eq!(out.images[0].mime, "image/png");
        assert!(html.contains(&format!("src=\"cid:{}\"", out.images[0].cid)));
        assert!(
            !html.contains(&dir.display().to_string()),
            "no local paths leak"
        );
        assert!(out.plain.contains("-- \nAnna Weber"));

        // Signature removed by the user: plain mail, no HTML.
        let plain_only = OutgoingDraft {
            body_text: "Kurz und knapp".into(),
            ..draft.clone()
        };
        assert!(build_outgoing_body(&plain_only, false)
            .unwrap()
            .html
            .is_none());
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn markdown_images_are_embedded_once_and_stripped_from_text() {
        let dir = tmpdir("md");
        let img = dir.join("a b.jpg");
        fs::write(&img, b"jpeg").unwrap();
        let p = img.display().to_string();
        let draft = OutgoingDraft {
            body_text: format!("Schau:\n![Skizze]({p})\nund nochmal ![]({p})"),
            ..Default::default()
        };
        let out = build_outgoing_body(&draft, false).unwrap();
        assert_eq!(out.images.len(), 1);
        assert_eq!(
            out.plain,
            "Schau:\n[Bild: Skizze]\nund nochmal [Bild: a b.jpg]"
        );
        let html = out.html.unwrap();
        assert_eq!(html.matches("cid:").count(), 2);

        let saved = build_outgoing_body(&draft, true).unwrap();
        assert_eq!(saved.plain, draft.body_text, "drafts keep the references");

        let missing = OutgoingDraft {
            body_text: "![x](/nicht/da.png)".into(),
            ..Default::default()
        };
        assert!(build_outgoing_body(&missing, false).is_err());
        assert!(build_outgoing_body(&missing, true).is_ok());
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn remote_images_stay() {
        let (html, imgs) = embed_local_images(
            "<p><img alt=x src='https://e.de/a.png'><IMG SRC=cid:abc></p>",
            false,
        )
        .unwrap();
        assert!(imgs.is_empty());
        assert!(html.contains("https://e.de/a.png"));
    }
}
