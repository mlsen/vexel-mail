use chrono::{DateTime, TimeZone, Utc};
use mail_parser::{MessageParser, PartKind};

use crate::i18n::{t, tf};
use crate::model::MeetingInvite;
use crate::rich_html::parse_ics_invite;

#[derive(Debug, Clone)]
pub struct ParsedAttachment {
    pub filename: String,
    pub mime_type: String,
    pub data: Vec<u8>,
}

#[derive(Debug, Clone)]
pub struct ParsedMail {
    pub sender_name: String,
    pub sender_email: String,
    pub recipients: Vec<String>,
    pub subject: String,
    pub snippet: String,
    pub body_text: String,
    pub body_html: Option<String>,
    pub received_at: DateTime<Utc>,
    pub attachments: Vec<ParsedAttachment>,
    pub invite: Option<MeetingInvite>,
    /// `Message-ID` without angle brackets, for threading replies.
    pub message_id: Option<String>,
    /// `References` ids (without brackets), oldest first.
    pub references: Vec<String>,
    /// `Reply-To` addresses.
    pub reply_to: Vec<String>,
    /// `List-Unsubscribe` target (`https://...` preferred over `mailto:...`).
    pub list_unsubscribe: Option<String>,
    /// Raw RFC 822 header block (capped at 32 KiB) for "Original / Headers" inspection.
    pub raw_headers: Option<String>,
}

pub fn parse_rfc822(raw: &[u8]) -> ParsedMail {
    let Some(parsed) = MessageParser::default().parse(raw) else {
        let fallback = String::from_utf8_lossy(raw).into_owned();
        return ParsedMail {
            sender_name: t("mail.core.unknown_sender"),
            sender_email: "unknown@invalid".into(),
            recipients: vec![],
            subject: t("mail.core.unreadable_message"),
            snippet: make_snippet(&fallback),
            body_text: fallback,
            body_html: None,
            received_at: Utc::now(),
            attachments: vec![],
            message_id: None,
            references: vec![],
            reply_to: vec![],
            invite: None,
            list_unsubscribe: None,
            raw_headers: extract_raw_headers(raw),
        };
    };

    let (sender_name, sender_email) = parsed
        .from()
        .and_then(|addrs| addrs.first())
        .map(|addr| {
            let email = addr.address().unwrap_or("unknown@invalid").to_string();
            let name = addr
                .name()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(String::from)
                .unwrap_or_else(|| email.clone());
            (name, email)
        })
        .unwrap_or_else(|| (t("mail.core.unknown_sender"), "unknown@invalid".into()));

    // To + Cc: "Allen antworten" needs both.
    let recipients: Vec<String> = parsed
        .to()
        .into_iter()
        .chain(parsed.cc())
        .flat_map(|addrs| addrs.mailboxes())
        .filter_map(|a| a.address().map(String::from))
        .collect();

    let reply_to: Vec<String> = parsed
        .reply_to()
        .into_iter()
        .flat_map(|addrs| addrs.mailboxes())
        .filter_map(|a| a.address().map(String::from))
        .collect();

    let subject = parsed
        .subject()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from)
        .unwrap_or_else(crate::model::no_subject_label);

    let received_at = parsed
        .date()
        .and_then(|dt| Utc.timestamp_opt(dt.to_timestamp(), 0).single())
        .unwrap_or_else(Utc::now);

    // A body can have several parts: Apple Mail puts attachments between paragraphs, mailing
    // lists append their footer as a part of its own. All of them belong to the mail.
    let texts: Vec<String> = parsed
        .text_bodies()
        .map(|text| normalize_newlines(&text))
        .filter(|text| !text.trim().is_empty())
        .collect();
    // Some senders (PayPal's mailing system, for one) put HTML source into the text/plain
    // part: then the HTML is the real body and the text is derived from it, otherwise list
    // snippets, search, reply quotes and forwards were full of tags.
    let plain_is_html = texts.iter().any(|text| looks_like_html(text));
    // Only with a real HTML part: converting a text/plain mail to HTML would hide the
    // plain-text quote/signature detection and double the stored size.
    let html_parts: Vec<(bool, String)> = parsed
        .html_body()
        .filter_map(|part| {
            let is_html = matches!(part.kind(), PartKind::Html);
            (is_html || matches!(part.kind(), PartKind::Text))
                .then(|| part.text().map(|text| (is_html, text.into_owned())))
                .flatten()
        })
        .filter(|(_, text)| !text.trim().is_empty())
        .map(|(is_html, text)| {
            if is_html {
                return (true, text);
            }
            let text = normalize_newlines(&text);
            (looks_like_html(&text), text)
        })
        .collect();
    let body_html = html_parts.iter().any(|(is_html, _)| *is_html).then(|| {
        let parts: Vec<String> = html_parts
            .into_iter()
            .map(|(is_html, text)| if is_html { text } else { text_as_html(&text) })
            .collect();
        parts.join("\n")
    });
    let body_text = if plain_is_html || texts.is_empty() {
        body_html
            .as_deref()
            .map(html_to_reader_text)
            .unwrap_or_default()
    } else {
        texts.join("\n\n")
    };

    let snippet = make_snippet(&body_text);

    let mut attachments = Vec::new();
    let mut invite: Option<MeetingInvite> = None;
    // Pictures between two text parts count as part of the body, not as attachments. The
    // reader shows the text only, so they are offered like the others, in the mail's order.
    let mut parts: Vec<_> = parsed.attachments().collect();
    for part in parsed.html_body().chain(parsed.text_body()) {
        if !part.is_text() && !parts.iter().any(|p| p.id() == part.id()) {
            parts.push(part);
        }
    }
    parts.sort_by_key(|part| part.offset_header());
    for (idx, part) in parts.into_iter().enumerate() {
        let filename = part
            .attachment_name()
            .map(sanitize_filename)
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| {
                tf(
                    "mail.core.attachment_numbered_name",
                    &[("n", &(idx + 1).to_string())],
                )
            });
        let mime_type = part
            .content_type()
            .map(|ct| match ct.subtype() {
                Some(sub) => format!("{}/{}", ct.ctype(), sub),
                None => ct.ctype().to_string(),
            })
            .unwrap_or_else(|| "application/octet-stream".into());
        let data = part.decoded().into_owned();
        if invite.is_none()
            && (mime_type.eq_ignore_ascii_case("text/calendar")
                || filename.to_ascii_lowercase().ends_with(".ics"))
        {
            if let Ok(ics_str) = std::str::from_utf8(&data) {
                invite = parse_ics_invite(ics_str);
            }
        }
        attachments.push(ParsedAttachment {
            filename,
            mime_type,
            data,
        });
    }

    let (message_id, references) = thread_ids_of(&parsed);
    let raw_headers = extract_raw_headers(raw);
    let list_unsubscribe = raw_headers
        .as_deref()
        .and_then(parse_list_unsubscribe_from_headers);

    ParsedMail {
        sender_name,
        sender_email,
        recipients,
        subject,
        snippet,
        body_text,
        body_html,
        received_at,
        attachments,
        invite,
        message_id,
        references,
        reply_to,
        list_unsubscribe,
        raw_headers,
    }
}

/// Extracts the raw RFC 822 header block (up to 32 KiB) for source/header inspection.
fn extract_raw_headers(raw: &[u8]) -> Option<String> {
    if raw.is_empty() {
        return None;
    }
    let end = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .or_else(|| raw.windows(2).position(|w| w == b"\n\n"))
        .unwrap_or(raw.len());
    let slice = &raw[..end.min(32 * 1024)];
    let text = String::from_utf8_lossy(slice)
        .replace("\r\n", "\n")
        .trim_end()
        .to_string();
    (!text.is_empty()).then_some(text)
}

/// Extracts a safe RFC 2369 `List-Unsubscribe` target (`https://` preferred over `mailto:`).
pub fn parse_list_unsubscribe_from_headers(headers: &str) -> Option<String> {
    let mut val = String::new();
    let mut collecting = false;
    for line in headers.lines() {
        if collecting {
            if line.starts_with(' ') || line.starts_with('\t') {
                val.push(' ');
                val.push_str(line.trim());
                continue;
            } else {
                break;
            }
        }
        if let Some((k, v)) = line.split_once(':') {
            if k.trim().eq_ignore_ascii_case("list-unsubscribe") {
                val.push_str(v.trim());
                collecting = true;
            }
        }
    }
    if val.is_empty() {
        return None;
    }
    let mut https_target = None;
    let mut mailto_target = None;
    let mut rest = val.as_str();
    while let Some(open) = rest.find('<') {
        let after = &rest[open + 1..];
        let Some(close) = after.find('>') else {
            break;
        };
        let uri = after[..close].trim();
        let low = uri.to_ascii_lowercase();
        if low.starts_with("https://") && https_target.is_none() {
            https_target = Some(uri.to_string());
        } else if low.starts_with("mailto:") && mailto_target.is_none() {
            mailto_target = Some(uri.to_string());
        }
        rest = &after[close + 1..];
    }
    https_target.or(mailto_target)
}

fn thread_ids_of(parsed: &mail_parser::Message<'_>) -> (Option<String>, Vec<String>) {
    let message_id = parsed
        .message_id()
        .map(|id| id.trim().to_string())
        .filter(|id| !id.is_empty() && !id.contains(['\r', '\n', '<', '>']));
    // `References`, then what `In-Reply-To` adds to it: some clients send only the latter, and
    // a reply to such a mail lists both (RFC 5322 §3.6.4).
    let mut references: Vec<String> = Vec::new();
    for id in parsed
        .references()
        .into_iter()
        .chain(parsed.in_reply_to())
        .flat_map(|ids| ids.iter())
    {
        let id = id.trim();
        if !id.is_empty()
            && !id.contains(['\r', '\n', '<', '>', ' '])
            && !references.iter().any(|r| r == id)
        {
            references.push(id.to_string());
        }
    }
    (message_id, references)
}

/// Message-ID and References (space-joined) from a raw header block, for replying to mails
/// cached before thread headers were stored.
pub fn parse_thread_headers(raw_headers: &[u8]) -> Option<(String, String)> {
    let parsed = mail_parser::MessageParser::default().parse_headers(raw_headers)?;
    let (mid, refs) = thread_ids_of(&parsed);
    mid.map(|mid| (mid, refs.join(" ")))
}

/// Who a draft is for and what it answers, from its raw header block.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct DraftHeaders {
    pub to: Vec<String>,
    pub cc: Vec<String>,
    pub bcc: Vec<String>,
    pub reply_to: Option<String>,
    /// Message-ID of the mail being answered, without angle brackets.
    pub in_reply_to: Option<String>,
}

impl DraftHeaders {
    pub(crate) fn parse(raw_headers: &str) -> DraftHeaders {
        let raw = format!("{}\r\n\r\n", raw_headers.trim_end().replace('\n', "\r\n"));
        let Some(parsed) = mail_parser::MessageParser::default().parse_headers(raw.as_bytes())
        else {
            return DraftHeaders::default();
        };
        let list = |addrs: Option<mail_parser::AddressList<'_>>| -> Vec<String> {
            addrs
                .into_iter()
                .flat_map(|a| a.mailboxes())
                .filter_map(|m| m.address().map(String::from))
                .collect()
        };
        DraftHeaders {
            to: list(parsed.to()),
            cc: list(parsed.cc()),
            bcc: list(parsed.bcc()),
            reply_to: list(parsed.reply_to()).into_iter().next(),
            in_reply_to: parsed
                .in_reply_to()
                .and_then(|ids| ids.iter().next().map(|id| id.trim().to_string()))
                .filter(|id| !id.is_empty() && !id.contains(['\r', '\n', '<', '>', ' '])),
        }
    }
}

pub fn sanitize_filename(name: &str) -> String {
    let base = name.rsplit(['/', '\\']).next().unwrap_or(name).trim();
    let cleaned: String = base
        .chars()
        // Bidi controls disguise extensions (`rechnung\u{202E}fdp.exe` shows as `…exe.pdf`).
        .filter(|c| !matches!(c, '\u{200E}' | '\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}'))
        .map(|c| {
            if c.is_control() || matches!(c, '/' | '\\' | '\0') {
                '_'
            } else {
                c
            }
        })
        .collect();
    // No hidden files, and stay well below the 255-byte file name limit.
    let cleaned = cleaned.trim_start_matches('.');
    let cleaned = if cleaned.len() > 200 {
        let keep_ext = cleaned
            .rsplit_once('.')
            .map(|(_, ext)| ext)
            .filter(|ext| ext.len() <= 16)
            .unwrap_or("");
        let head = crate::rich_html::truncate_utf8(cleaned, 200 - keep_ext.len() - 1);
        if keep_ext.is_empty() {
            head.to_string()
        } else {
            format!("{head}.{keep_ext}")
        }
    } else {
        cleaned.to_string()
    };
    if cleaned.is_empty() {
        t("mail.core.attachment_fallback_name")
    } else {
        cleaned
    }
}

/// Whether a "plain text" body is really HTML source (starts with a tag and contains common
/// HTML elements). Plain text that merely begins with `<https://…>` does not count.
pub fn looks_like_html(body: &str) -> bool {
    let t = body.trim_start();
    if !t.starts_with('<') {
        return false;
    }
    let head: String = t
        .chars()
        .take(4096)
        .collect::<String>()
        .to_ascii_lowercase();
    [
        "<html",
        "<!doctype",
        "<body",
        "<head",
        "<meta",
        "<style",
        "<div",
        "<table",
        "<p>",
        "<p ",
        "<br",
        "<span",
        "<center",
        "<font",
    ]
    .iter()
    .any(|tag| head.contains(tag))
}

pub(crate) fn make_snippet(body: &str) -> String {
    let cleaned_storage;
    let src = if body.trim_start().starts_with('<') && body.contains('>') {
        cleaned_storage = html_to_reader_text(body);
        cleaned_storage.as_str()
    } else {
        body
    };
    let mut out = String::new();
    for word in src.split_whitespace() {
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(word);
        if out.chars().count() >= 140 {
            break;
        }
    }
    // A single huge "word" (base64, long URL) must not make the snippet unbounded.
    if out.len() > 400 {
        let mut cut = 400;
        while !out.is_char_boundary(cut) {
            cut -= 1;
        }
        out.truncate(cut);
    }
    out
}

fn normalize_newlines(input: &str) -> String {
    let normalized = input.replace("\r\n", "\n").replace('\r', "\n");
    collapse_blank_lines(&normalized)
}

/// A plain-text part as HTML, for a mail whose other parts are HTML.
fn text_as_html(text: &str) -> String {
    let mut html = String::with_capacity(text.len() + 16);
    html.push_str("<div>");
    for (i, line) in text.lines().enumerate() {
        if i > 0 {
            html.push_str("<br>\n");
        }
        crate::rich_html::push_html_escaped(&mut html, line);
    }
    html.push_str("</div>");
    html
}

/// Converts HTML email bodies into clean, readable plain paragraphs for the `vexel-ui` reader.
pub fn html_to_reader_text(html: &str) -> String {
    let html = crate::rich_html::truncate_utf8(html, MAX_READER_HTML_BYTES);
    let mut out = String::with_capacity(html.len() / 2);
    let bytes = html.as_bytes();
    let mut i = 0;
    let mut skip_depth: usize = 0;
    let mut skip_tag: Option<&'static str> = None;
    let mut next_gt = crate::rich_html::NextGt::default();
    let mut comment_end = crate::rich_html::CommentEnd::default();

    while i < bytes.len() {
        if bytes[i] == b'<' {
            // HTML comment <!-- ... -->
            if html[i..].starts_with("<!--") {
                if let Some(len) = comment_end.find(html, i) {
                    i += len;
                    continue;
                }
                // Unterminated comment: skip just this tag instead of dropping the rest.
                match next_gt.find(html, i) {
                    Some(gt) => {
                        i += gt + 1;
                        continue;
                    }
                    None => break,
                }
            }
            if let Some(rel_end) = next_gt.find(html, i) {
                let raw_tag = html[i + 1..i + rel_end].trim();
                let is_closing = raw_tag.starts_with('/');
                let name = raw_tag
                    .trim_start_matches('/')
                    .split(|c: char| c.is_whitespace() || c == '/')
                    .next()
                    .unwrap_or("")
                    .to_ascii_lowercase();

                if let Some(active_skip) = skip_tag {
                    if is_closing && name == active_skip {
                        skip_depth = skip_depth.saturating_sub(1);
                        if skip_depth == 0 {
                            skip_tag = None;
                        }
                    } else if !is_closing && name == active_skip {
                        skip_depth += 1;
                    }
                } else if !is_closing && matches!(name.as_str(), "style" | "script" | "head") {
                    skip_tag = match name.as_str() {
                        "style" => Some("style"),
                        "script" => Some("script"),
                        _ => Some("head"),
                    };
                    skip_depth = 1;
                } else if skip_tag.is_none() {
                    match name.as_str() {
                        "br" => out.push('\n'),
                        "p" | "div" | "tr" | "h1" | "h2" | "h3" | "h4" | "h5" | "h6"
                        | "blockquote" | "hr" => {
                            if !out.ends_with("\n\n") {
                                if !out.ends_with('\n') {
                                    out.push('\n');
                                }
                                if is_closing
                                    || matches!(name.as_str(), "p" | "h1" | "h2" | "h3" | "hr")
                                {
                                    out.push('\n');
                                }
                            }
                        }
                        "li" if !is_closing => {
                            if !out.ends_with('\n') && !out.is_empty() {
                                out.push('\n');
                            }
                            out.push_str("• ");
                        }
                        "td" | "th" if is_closing => {
                            out.push_str("  ");
                        }
                        _ => {}
                    }
                }
                i += rel_end + 1;
                continue;
            }
        }

        if skip_tag.is_some() {
            let ch = html[i..].chars().next().unwrap_or(' ');
            i += ch.len_utf8();
            continue;
        }

        if bytes[i] == b'&' {
            if let Some(semi) = find_entity_end(&html[i..]) {
                let entity = &html[i + 1..i + semi];
                if let Some(decoded) = decode_html_entity(entity) {
                    out.push(decoded);
                    i += semi + 1;
                    continue;
                }
            }
        }

        let ch = html[i..].chars().next().unwrap_or(' ');
        if ch == '\n' || ch == '\r' || ch == '\t' {
            if !out.ends_with([' ', '\n']) {
                out.push(' ');
            }
        } else {
            out.push(ch);
        }
        i += ch.len_utf8();
    }

    collapse_blank_lines(&out)
}

/// Byte offset of the `;` ending an entity that starts at `s[0] == '&'`, looking at most 13
/// bytes ahead (the longest entity we decode) instead of scanning the whole rest of the mail
/// for every `&`, which made long bodies quadratic.
pub(crate) fn find_entity_end(s: &str) -> Option<usize> {
    s.as_bytes()
        .iter()
        .take(14)
        .position(|&b| b == b';')
        .filter(|&p| p <= 12)
}

/// Decodes `#123` / `#x1F600`. Control characters (NUL, bidi-unsafe C0/C1 codes) are refused,
/// so a mail cannot inject them into the reader text.
pub(crate) fn decode_numeric_entity(entity: &str) -> Option<char> {
    let digits = entity.strip_prefix('#')?;
    let code = match digits.strip_prefix(['x', 'X']) {
        Some(hex) if !hex.is_empty() && hex.bytes().all(|b| b.is_ascii_hexdigit()) => {
            u32::from_str_radix(hex, 16).ok()?
        }
        Some(_) => return None,
        None if !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()) => {
            digits.parse().ok()?
        }
        None => return None,
    };
    char::from_u32(code).filter(|c| !c.is_control() || matches!(c, '\n' | '\t'))
}

/// Upper bound for HTML converted to reader text; larger bodies are cut (the reader shows
/// only a few hundred blocks anyway).
const MAX_READER_HTML_BYTES: usize = 1 << 20;

fn decode_html_entity(entity: &str) -> Option<char> {
    match entity {
        "amp" => Some('&'),
        "lt" => Some('<'),
        "gt" => Some('>'),
        "quot" => Some('"'),
        "apos" | "#39" => Some('\''),
        "nbsp" => Some(' '),
        "ndash" => Some('–'),
        "mdash" => Some('—'),
        "euro" => Some('€'),
        "auml" => Some('ä'),
        "ouml" => Some('ö'),
        "uuml" => Some('ü'),
        "Auml" => Some('Ä'),
        "Ouml" => Some('Ö'),
        "Uuml" => Some('Ü'),
        "szlig" => Some('ß'),
        _ if entity.starts_with('#') => decode_numeric_entity(entity),
        _ => None,
    }
}

fn collapse_blank_lines(input: &str) -> String {
    let mut lines = Vec::new();
    let mut blank_run = 0usize;
    for raw in input.lines() {
        let trimmed = raw.trim_end();
        if trimmed.trim().is_empty() {
            blank_run += 1;
            if blank_run == 1 && !lines.is_empty() {
                lines.push(String::new());
            }
        } else {
            blank_run = 0;
            lines.push(trimmed.to_string());
        }
    }
    while lines.last().is_some_and(|l| l.is_empty()) {
        lines.pop();
    }
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_plain_rfc822_message() {
        let raw = concat!(
            "From: Anna Weber <anna@example.de>\r\n",
            "To: jb@firma.example\r\n",
            "Subject: =?UTF-8?Q?Gr=C3=BC=C3=9Fe_aus_Hamburg?=\r\n",
            "Date: Thu, 18 Dec 2026 16:30:00 +0100\r\n",
            "Content-Type: text/plain; charset=utf-8\r\n",
            "\r\n",
            "Moin!\r\n\r\nDas ist ein Test.\r\n"
        );
        let parsed = parse_rfc822(raw.as_bytes());
        assert_eq!(parsed.sender_name, "Anna Weber");
        assert_eq!(parsed.sender_email, "anna@example.de");
        assert_eq!(parsed.subject, "Grüße aus Hamburg");
        assert!(parsed.body_text.contains("Das ist ein Test."));
        assert_eq!(parsed.recipients, vec!["jb@firma.example"]);
    }

    #[test]
    fn converts_html_email_to_clean_reader_text() {
        let html = r#"
            <html><head><style>body { color: red; }</style><title>Ignore</title></head>
            <body>
              <h1>Willkommen &amp; Moin!</h1>
              <p>Erster Absatz mit &Uuml;mlauten &euro;.</p>
              <ul><li>Punkt Eins</li><li>Punkt Zwei</li></ul>
              <script>alert('x')</script>
            </body></html>
        "#;
        let text = html_to_reader_text(html);
        assert!(!text.contains("color: red"));
        assert!(!text.contains("alert"));
        assert!(text.contains("Willkommen & Moin!"));
        assert!(text.contains("Ümlauten €."));
        assert!(text.contains("• Punkt Eins"));
        assert!(text.contains("• Punkt Zwei"));
    }
}

#[cfg(test)]
mod review_tests {

    #[test]
    fn html_in_text_plain_part_is_treated_as_html() {
        let raw = b"From: PayPal <service@paypal.de>\r\nTo: a@b.de\r\nSubject: Passkeys\r\nMIME-Version: 1.0\r\nContent-Type: text/plain; charset=utf-8\r\n\r\n    <div class=\"x\"><table><tr><td><p>Hallo Welt</p></td></tr></table></div>\r\n";
        let p = parse_rfc822(raw);
        assert!(!p.body_text.contains('<'), "{}", p.body_text);
        assert!(p.body_text.contains("Hallo Welt"));
        assert!(p.snippet.starts_with("Hallo Welt"));
        assert!(p
            .body_html
            .as_deref()
            .is_some_and(|h| h.contains("<table>")));
        assert!(!looks_like_html("<https://example.com>\nHallo"));
    }

    #[test]
    fn unterminated_comments_do_not_make_conversion_quadratic() {
        // Every `<!-- x >` used to search the whole rest of the body for `-->`: minutes for
        // one 1 MiB mail, during sync.
        let mut html = "<!-- x >".repeat((1 << 20) / 8 - 16);
        html.push_str("<p>Ende</p>");
        let started = std::time::Instant::now();
        let text = html_to_reader_text(&html);
        assert_eq!(text.trim(), "Ende");
        assert!(
            started.elapsed() < std::time::Duration::from_secs(20),
            "took {:?}",
            started.elapsed()
        );
    }

    #[test]
    fn threading_ids_are_extracted() {
        let raw = b"From: a@b.de\r\nTo: c@d.de\r\nCc: e@f.de\r\nSubject: x\r\nMessage-ID: <m3@b.de>\r\nReferences: <m1@b.de> <m2@b.de>\r\n\r\nhi\r\n";
        let p = parse_rfc822(raw);
        assert_eq!(p.message_id.as_deref(), Some("m3@b.de"));
        assert_eq!(p.references, vec!["m1@b.de", "m2@b.de"]);
        let head =
            b"Message-ID: <x1@b.de>\r\nReferences: <r1@b.de> <r2@b.de>\r\nSubject: s\r\n\r\n";
        assert_eq!(
            parse_thread_headers(head),
            Some(("x1@b.de".into(), "r1@b.de r2@b.de".into()))
        );
        assert_eq!(p.recipients, vec!["c@d.de", "e@f.de"]);
        assert!(p.reply_to.is_empty());
        // In-Reply-To counts as a reference: alone, or where References lacks it.
        let only_irt = b"Message-ID: <x2@b.de>\r\nIn-Reply-To: <x1@b.de>\r\nSubject: s\r\n\r\n";
        assert_eq!(
            parse_thread_headers(only_irt),
            Some(("x2@b.de".into(), "x1@b.de".into()))
        );
        let both = b"Message-ID: <x3@b.de>\r\nIn-Reply-To: <x2@b.de>\r\nReferences: <x1@b.de> <x2@b.de>\r\n\r\n";
        assert_eq!(
            parse_thread_headers(both),
            Some(("x3@b.de".into(), "x1@b.de x2@b.de".into()))
        );
    }

    #[test]
    fn reply_to_header_is_extracted() {
        let raw = b"From: Shop <noreply@shop.de>\r\nReply-To: Support <support@shop.de>\r\nTo: a@b.de\r\nSubject: x\r\n\r\nhi\r\n";
        let p = parse_rfc822(raw);
        assert_eq!(p.reply_to, vec!["support@shop.de"]);
    }

    use super::*;

    #[test]
    fn plain_text_mail_keeps_plain_body_only() {
        let raw = b"From: Anna <anna@example.org>\r\nTo: ml@example.org\r\nSubject: Test\r\nContent-Type: text/plain; charset=utf-8\r\n\r\nHallo\r\n\r\n> zitat zeile\r\n> zweite\r\n\r\nAntwort\r\n";
        let parsed = parse_rfc822(raw);
        assert!(parsed.body_html.is_none());
        assert!(parsed.body_text.contains("> zitat zeile"));
    }

    #[test]
    fn sanitizes_attachment_names() {
        assert_eq!(sanitize_filename("../../etc/passwd"), "passwd");
        assert_eq!(sanitize_filename(".bashrc"), "bashrc");
        assert_eq!(
            sanitize_filename("rechnung\u{202E}fdp.exe"),
            "rechnungfdp.exe"
        );
        assert_eq!(sanitize_filename(".."), "anhang.bin");
        let long = format!("{}.pdf", "ä".repeat(200));
        let s = sanitize_filename(&long);
        assert!(s.len() <= 200 && s.ends_with(".pdf"), "{s}");
    }

    #[test]
    fn mailto_keeps_plus_addressing() {
        let intent =
            crate::model::parse_mailto_uri("mailto:marius+news@example.org?subject=a+b%20c")
                .unwrap();
        assert_eq!(intent.to, vec!["marius+news@example.org".to_string()]);
        assert_eq!(intent.subject, "a+b c");
    }

    #[test]
    fn list_unsubscribe_and_raw_headers_are_extracted() {
        let raw = b"From: News <news@shop.de>\r\nList-Unsubscribe: <mailto:unsub@shop.de>,\r\n <https://shop.de/unsub?id=42>\r\nSubject: Deal\r\n\r\nHallo\r\n";
        let p = parse_rfc822(raw);
        assert_eq!(
            p.list_unsubscribe.as_deref(),
            Some("https://shop.de/unsub?id=42")
        );
        assert!(p
            .raw_headers
            .as_deref()
            .is_some_and(|h| h.contains("List-Unsubscribe:")));
    }

    #[test]
    fn multipart_mail_gives_html_attachments_invite_and_group_members() {
        let raw = "From: \"Weber, Anna\" <anna@example.de>\r\n\
To: Team: bo@example.de, cy@example.de;, dan@example.de\r\n\
Subject: Plan\r\n\
MIME-Version: 1.0\r\n\
Content-Type: multipart/mixed; boundary=\"outer\"\r\n\
\r\n\
--outer\r\n\
Content-Type: multipart/alternative; boundary=\"alt\"\r\n\
\r\n\
--alt\r\n\
Content-Type: text/plain; charset=utf-8\r\n\
\r\n\
Hallo Team\r\n\
--alt\r\n\
Content-Type: text/html; charset=utf-8\r\n\
\r\n\
<p>Hallo <b>Team</b></p>\r\n\
--alt--\r\n\
--outer\r\n\
Content-Type: application/pdf; name=\"plan.pdf\"\r\n\
Content-Disposition: attachment; filename=\"../plan.pdf\"\r\n\
Content-Transfer-Encoding: base64\r\n\
\r\n\
JVBERi0xLjQ=\r\n\
--outer\r\n\
Content-Type: text/calendar; method=REQUEST\r\n\
Content-Disposition: attachment; filename=\"invite.ics\"\r\n\
\r\n\
BEGIN:VCALENDAR\r\nMETHOD:REQUEST\r\nBEGIN:VEVENT\r\nUID:u1\r\nSUMMARY:Planung\r\n\
DTSTART:20270105T090000Z\r\nDTEND:20270105T100000Z\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n\
--outer--\r\n";
        let parsed = parse_rfc822(raw.as_bytes());
        assert_eq!(parsed.sender_name, "Weber, Anna");
        assert_eq!(
            parsed.recipients,
            vec!["bo@example.de", "cy@example.de", "dan@example.de"]
        );
        assert_eq!(parsed.body_text.trim(), "Hallo Team");
        assert!(parsed
            .body_html
            .as_deref()
            .is_some_and(|h| h.contains("<b>Team</b>")));
        let names: Vec<_> = parsed.attachments.iter().map(|a| &a.filename[..]).collect();
        assert_eq!(names, ["plan.pdf", "invite.ics"]);
        assert_eq!(parsed.attachments[0].mime_type, "application/pdf");
        assert_eq!(parsed.attachments[0].data, b"%PDF-1.4");
        assert_eq!(parsed.attachments[1].mime_type, "text/calendar");
        assert!(parsed.invite.is_some());
    }

    /// A multipart/mixed mail with `parts` as (Content-Type and other headers, body).
    fn mixed(parts: &[(&str, &str)]) -> String {
        let mut raw = String::from(
            "From: anna@example.de\r\nTo: ml@example.de\r\nSubject: Vertrag\r\nMIME-Version: 1.0\r\n\
Content-Type: multipart/mixed; boundary=\"b\"\r\n\r\n",
        );
        for (head, body) in parts {
            raw.push_str(&format!("--b\r\n{head}\r\n\r\n{body}\r\n"));
        }
        raw + "--b--\r\n"
    }

    const PDF: (&str, &str) = (
        "Content-Type: application/pdf; name=\"a.pdf\"\r\nContent-Disposition: inline; filename=\"a.pdf\"\r\nContent-Transfer-Encoding: base64",
        "JVBERi0xLjQ=",
    );

    #[test]
    fn text_after_an_attachment_belongs_to_the_mail() {
        let raw = mixed(&[
            (
                "Content-Type: text/plain; charset=utf-8",
                "Hallo, siehe Anlage:",
            ),
            PDF,
            (
                "Content-Type: text/plain; charset=utf-8",
                "Bitte bis Freitag unterschreiben!",
            ),
        ]);
        let parsed = parse_rfc822(raw.as_bytes());
        assert_eq!(
            parsed.body_text,
            "Hallo, siehe Anlage:\n\nBitte bis Freitag unterschreiben!"
        );
        assert!(parsed.body_html.is_none());
        assert_eq!(parsed.attachments.len(), 1);
        assert!(parsed.snippet.contains("unterschreiben"));
    }

    #[test]
    fn html_around_an_attachment_and_a_text_footer_are_joined() {
        let raw = mixed(&[
            (
                "Content-Type: text/html; charset=utf-8",
                "<html><body><p>Hallo, siehe Anlage:</p></body></html>",
            ),
            PDF,
            (
                "Content-Type: text/html; charset=utf-8",
                "<html><body><p>Bitte bis Freitag</p></body></html>",
            ),
            (
                "Content-Type: text/plain; charset=utf-8",
                "-- \r\nListe <liste@example.de>\r\nAbmelden & mehr",
            ),
        ]);
        let parsed = parse_rfc822(raw.as_bytes());
        for part in [
            "siehe Anlage",
            "Bitte bis Freitag",
            "Liste <liste@example.de>",
            "Abmelden & mehr",
        ] {
            assert!(
                parsed.body_text.contains(part),
                "{part}: {}",
                parsed.body_text
            );
        }
        let html = parsed.body_html.unwrap();
        assert!(
            html.contains("Liste &lt;liste@example.de&gt;<br>"),
            "{html}"
        );
        let shown = format!("{:?}", crate::rich_html::parse_html_blocks(&html));
        assert!(shown.contains("Bitte bis Freitag") && shown.contains("Abmelden & mehr"));
    }

    #[test]
    fn a_picture_between_two_paragraphs_is_offered_as_attachment() {
        let raw = mixed(&[
            ("Content-Type: text/plain; charset=utf-8", "Schau mal:"),
            (
                "Content-Type: image/jpeg; name=\"IMG_1.jpg\"\r\nContent-Disposition: inline; filename=\"IMG_1.jpg\"\r\nContent-Transfer-Encoding: base64",
                "/9j/4AAQ",
            ),
            PDF,
            ("Content-Type: text/plain; charset=utf-8", "Gruß"),
        ]);
        let parsed = parse_rfc822(raw.as_bytes());
        let names: Vec<_> = parsed.attachments.iter().map(|a| &a.filename[..]).collect();
        assert_eq!(names, ["IMG_1.jpg", "a.pdf"]);
        assert_eq!(parsed.body_text, "Schau mal:\n\nGruß");
    }
}
