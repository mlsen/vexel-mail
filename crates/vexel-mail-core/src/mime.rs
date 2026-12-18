use chrono::{DateTime, TimeZone, Utc};
use mail_parser::{MessageParser, MimeHeaders};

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
}

pub fn parse_rfc822(raw: &[u8]) -> ParsedMail {
    let Some(parsed) = MessageParser::default().parse(raw) else {
        let fallback = String::from_utf8_lossy(raw).into_owned();
        return ParsedMail {
            sender_name: "Unbekannt".into(),
            sender_email: "unknown@invalid".into(),
            recipients: vec![],
            subject: "(Unlesbare Nachricht)".into(),
            snippet: make_snippet(&fallback),
            body_text: fallback,
            body_html: None,
            received_at: Utc::now(),
            attachments: vec![],
            invite: None,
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
        .unwrap_or_else(|| ("Unbekannt".into(), "unknown@invalid".into()));

    let recipients: Vec<String> = parsed
        .to()
        .map(|addrs| {
            addrs
                .iter()
                .filter_map(|a| a.address().map(String::from))
                .collect()
        })
        .unwrap_or_default();

    let subject = parsed
        .subject()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("(Kein Betreff)")
        .to_string();

    let received_at = parsed
        .date()
        .and_then(|dt| Utc.timestamp_opt(dt.to_timestamp(), 0).single())
        .unwrap_or_else(Utc::now);

    let body_html = parsed
        .body_html(0)
        .map(|h| h.into_owned())
        .filter(|h| !h.trim().is_empty());

    let body_text = if let Some(plain) = parsed.body_text(0) {
        normalize_newlines(plain.as_ref())
    } else if let Some(ref html) = body_html {
        html_to_reader_text(html)
    } else {
        String::new()
    };

    let snippet = make_snippet(&body_text);

    let mut attachments = Vec::new();
    let mut invite: Option<MeetingInvite> = None;
    for (idx, part) in parsed.attachments().enumerate() {
        let filename = part
            .attachment_name()
            .map(sanitize_filename)
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| format!("anhang-{}.bin", idx + 1));
        let mime_type = part
            .content_type()
            .map(|ct| match &ct.c_subtype {
                Some(sub) => format!("{}/{}", ct.c_type, sub),
                None => ct.c_type.to_string(),
            })
            .unwrap_or_else(|| "application/octet-stream".into());
        let data = part.contents().to_vec();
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
    }
}

pub fn sanitize_filename(name: &str) -> String {
    let base = name.rsplit(['/', '\\']).next().unwrap_or(name).trim();
    let cleaned: String = base
        .chars()
        .map(|c| {
            if c.is_control() || matches!(c, '/' | '\\' | '\0') {
                '_'
            } else {
                c
            }
        })
        .collect();
    if cleaned == "." || cleaned == ".." {
        "anhang.bin".into()
    } else {
        cleaned
    }
}

fn make_snippet(body: &str) -> String {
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
    out
}

fn normalize_newlines(input: &str) -> String {
    let normalized = input.replace("\r\n", "\n").replace('\r', "\n");
    collapse_blank_lines(&normalized)
}

/// Converts HTML email bodies into clean, readable plain paragraphs for the `vexel-ui` reader.
pub fn html_to_reader_text(html: &str) -> String {
    let mut out = String::with_capacity(html.len() / 2);
    let bytes = html.as_bytes();
    let mut i = 0;
    let mut skip_depth: usize = 0;
    let mut skip_tag: Option<&'static str> = None;

    while i < bytes.len() {
        if bytes[i] == b'<' {
            // HTML comment <!-- ... -->
            if html[i..].starts_with("<!--") {
                if let Some(end) = html[i + 4..].find("-->") {
                    i += 4 + end + 3;
                    continue;
                } else {
                    break;
                }
            }
            if let Some(rel_end) = html[i..].find('>') {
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
            if let Some(semi) = html[i..].find(';').filter(|&p| p <= 12) {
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
        _ if entity.starts_with("#x") || entity.starts_with("#X") => {
            u32::from_str_radix(&entity[2..], 16)
                .ok()
                .and_then(char::from_u32)
        }
        _ if entity.starts_with('#') => entity[1..].parse::<u32>().ok().and_then(char::from_u32),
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
            "To: ml@firma.de\r\n",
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
        assert_eq!(parsed.recipients, vec!["ml@firma.de"]);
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
