//! Which part of a mail the reader folds away: the earlier mails quoted at its end.
//!
//! Works on the blocks of `parse_message_blocks_quoted`, which already tell quoted text from
//! new text (`>` lines, `<blockquote>`, the quote containers of Gmail & Co., everything below
//! an Outlook "Von:/From: … Gesendet:/Sent:" header). Here it is only decided where the tail
//! begins; the mail's own text, and with it replying, forwarding, printing and the source
//! view, is not touched.

use std::ops::Range;

use vexel_mail_core::RichBlock;

/// First block of the quoted tail of a mail: the run of quoted blocks that reaches to the end
/// of the mail, together with the line that introduces it ("Am … schrieb …:", "On … wrote:").
///
/// `None` when nothing is folded:
/// - no quote at the end. A quote followed by new text is an inline reply and stays visible;
///   only what is quoted after the last new text is the tail.
/// - the mail has no text of its own in front of the tail (there would be nothing left).
/// - a forwarded mail (`forwarded`: its subject says so, or the tail starts with a
///   "forwarded message" marker): there the quoted mail is the content.
pub(crate) fn quoted_tail_start(
    blocks: &[RichBlock],
    quoted: &[bool],
    forwarded: bool,
) -> Option<usize> {
    if forwarded || blocks.len() != quoted.len() {
        return None;
    }
    // Rules count for whichever side they stand on: Outlook draws one above its header, and
    // the parser puts one in front of every header it finds.
    let in_tail = |i: usize| quoted[i] || matches!(blocks[i], RichBlock::Divider);
    let mut start = blocks.len();
    while start > 0 && in_tail(start - 1) {
        start -= 1;
    }
    let first_quoted = (start..blocks.len()).find(|&i| quoted[i])?;
    if block_text(&blocks[first_quoted]).is_some_and(is_forward_marker) {
        return None;
    }

    // The line that introduces the quote stands in front of it as a paragraph of its own,
    // in HTML mails possibly followed by the link of the address it names.
    let mut intro = start;
    while intro > 0 && is_address_link(&blocks[intro - 1]) {
        intro -= 1;
    }
    if intro > 0 {
        if let RichBlock::Paragraph { text, .. } = &blocks[intro - 1] {
            if is_forward_marker(text) {
                return None;
            }
            if is_attribution_line(text) {
                start = intro - 1;
            }
        }
    }

    let has_own_content = blocks[..start]
        .iter()
        .any(|b| !matches!(b, RichBlock::Divider));
    has_own_content.then_some(start)
}

/// Whether a mail with this subject is a forwarded one ("WG: …", "Fwd: …").
pub(crate) fn is_forward_subject(subject: &str) -> bool {
    let subject = subject.trim_start();
    ["fwd:", "fw:", "wg:", "wtr:"].iter().any(|p| {
        subject
            .get(..p.len())
            .is_some_and(|head| head.eq_ignore_ascii_case(p))
    })
}

/// The sender's signature in front of the quoted tail (or at the end of a mail without one):
/// from the paragraph that starts with the `-- ` separator line. Only a short run of the
/// mail's own blocks counts, so a stray "--" high up does not grey out the rest.
pub(crate) fn signature_blocks(
    blocks: &[RichBlock],
    quoted: &[bool],
    tail_start: Option<usize>,
) -> Option<Range<usize>> {
    const MAX_SIGNATURE_BLOCKS: usize = 8;
    let end = tail_start.unwrap_or(blocks.len()).min(blocks.len());
    if blocks.len() != quoted.len() {
        return None;
    }
    let first = end.saturating_sub(MAX_SIGNATURE_BLOCKS);
    let start = (first..end).rev().find(|&i| {
        !quoted[i]
            && matches!(&blocks[i], RichBlock::Paragraph { text, .. }
                if text.lines().next().is_some_and(|l| l.trim_end() == "--"))
    })?;
    (start..end).all(|i| !quoted[i]).then_some(start..end)
}

fn block_text(block: &RichBlock) -> Option<&str> {
    match block {
        RichBlock::Heading { text, .. }
        | RichBlock::Paragraph { text, .. }
        | RichBlock::Quote { text, .. }
        | RichBlock::ListItem { text }
        | RichBlock::Code { text } => Some(text),
        _ => None,
    }
}

/// A `mailto:` link, as HTML mails have it behind the address in "Am … schrieb Name <a@b>:".
fn is_address_link(block: &RichBlock) -> bool {
    matches!(block, RichBlock::Link { url, .. } if url.starts_with("mailto:"))
}

/// "Am 12.03.2026 um 14:07 schrieb Erika Mustermann:", "On Thu, Mar 12, 2026 at 2:07 PM Jane
/// Doe <jane@example.org> wrote:" and their relatives: a short paragraph that ends in a colon
/// and says that somebody wrote. Mail programs break the line where they please, so up to
/// three lines count.
fn is_attribution_line(text: &str) -> bool {
    let text = text.trim();
    if text.len() > 320 || text.lines().count() > 3 {
        return false;
    }
    // French puts a blank in front of the colon; some programs use the full-width one.
    let Some(body) = text.strip_suffix(':').or_else(|| text.strip_suffix('：')) else {
        return false;
    };
    let lower = body.to_lowercase();
    let words: Vec<&str> = lower
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .collect();
    const WROTE: [&str; 9] = [
        "schrieb",
        "geschrieben",
        "wrote",
        "writes",
        "écrit",
        "escribió",
        "scritto",
        "schreef",
        "skrev",
    ];
    words.iter().any(|w| WROTE.contains(w))
}

/// The line mail programs put above a forwarded mail.
fn is_forward_marker(text: &str) -> bool {
    let lower = text.to_lowercase();
    // Only at the top of the block: a reply that quotes a forward further down is still a
    // reply.
    let head: String = lower.lines().take(2).collect::<Vec<_>>().join(" ");
    [
        "weitergeleitete nachricht",
        "forwarded message",
        "anfang der weitergeleiteten",
        "original-nachricht weitergeleitet",
    ]
    .iter()
    .any(|marker| head.contains(marker))
}

#[cfg(test)]
mod tests {
    use super::*;
    use vexel_mail_core::rich_html::parse_message_blocks_quoted;

    /// What stays visible and what is folded, as block texts.
    fn split(html: Option<&str>, text: &str, subject: &str) -> (Vec<String>, Vec<String>) {
        let (blocks, quoted) = parse_message_blocks_quoted(html, text);
        let start = quoted_tail_start(&blocks, &quoted, is_forward_subject(subject));
        let label = |b: &RichBlock| match b {
            RichBlock::Divider => "---".to_string(),
            RichBlock::Link { url, .. } => format!("link {url}"),
            RichBlock::Image { url, .. } => format!("image {url}"),
            RichBlock::TableRow { cells } => cells.join(" | "),
            other => block_text(other).unwrap_or_default().to_string(),
        };
        let cut = start.unwrap_or(blocks.len());
        (
            blocks[..cut].iter().map(label).collect(),
            blocks[cut..].iter().map(label).collect(),
        )
    }

    fn folded_plain(text: &str) -> (Vec<String>, Vec<String>) {
        split(None, text, "Re: Angebot")
    }

    #[test]
    fn german_plain_reply_folds_from_the_attribution_line() {
        let (shown, folded) = folded_plain(
            "Hallo Erika,\n\ndas passt mir gut, bis Donnerstag.\n\nViele Grüße\nMax\n\n\
             Am 12.03.2026 um 14:07 schrieb Erika Mustermann:\n\
             > Hallo Max,\n>\n> hast du am Donnerstag Zeit?\n>\n\
             >> Am 11.03.2026 um 09:00 schrieb Max Mustermann:\n>> Lass uns telefonieren.\n",
        );
        assert_eq!(
            shown,
            [
                "Hallo Erika,",
                "das passt mir gut, bis Donnerstag.",
                "Viele Grüße\nMax"
            ]
        );
        assert_eq!(
            folded[0],
            "Am 12.03.2026 um 14:07 schrieb Erika Mustermann:"
        );
        assert!(folded.iter().any(|b| b.contains("Lass uns telefonieren.")));
    }

    #[test]
    fn english_plain_reply_with_a_wrapped_attribution_line() {
        let (shown, folded) = folded_plain(
            "Sounds good, see you then.\n\n\
             On Thu, Mar 12, 2026 at 2:07 PM Jane Doe <jane.doe@example.org>\nwrote:\n\n\
             > Are you free on Thursday?\n> Jane\n",
        );
        assert_eq!(shown, ["Sounds good, see you then."]);
        assert_eq!(folded.len(), 2);
        assert!(folded[0].ends_with("wrote:"));
        assert_eq!(folded[1], "Are you free on Thursday?\nJane");
    }

    #[test]
    fn other_wordings_of_the_attribution_line() {
        for line in [
            "Erika Mustermann <erika@example.org> schrieb am Do., 12. März 2026, 14:07:",
            "Erika Mustermann hat am 12. März 2026 um 14:07 geschrieben:",
            "Am Do., 12. März 2026 um 14:07 Uhr schrieb Erika Mustermann\n<erika@example.org>:",
            "On 12/03/2026 14:07, Jane Doe wrote:",
            "Jane Doe <jane@example.org> writes:",
            "Le 12 mars 2026 à 14:07, Jeanne Dupont <jeanne@example.org> a écrit :",
        ] {
            assert!(is_attribution_line(line), "{line}");
        }
        for line in [
            "Ich schrieb ihm gestern.",
            "Zur Info:",
            "Die Punkte im Einzelnen:",
            "Wrote the report yesterday, see below.",
        ] {
            assert!(!is_attribution_line(line), "{line}");
        }
    }

    #[test]
    fn inline_replies_stay_visible() {
        // Answers between the quoted paragraphs, the signature last: nothing is the tail.
        let (shown, folded) = folded_plain(
            "Am 12.03.2026 um 14:07 schrieb Erika Mustermann:\n\
             > Hast du am Donnerstag Zeit?\n\nJa, ab 15 Uhr.\n\n\
             > Bringst du die Unterlagen mit?\n\nMache ich.\n\nGruß\nMax\n",
        );
        assert!(folded.is_empty(), "{folded:?}");
        assert_eq!(shown.len(), 6);

        // English, and the rest of the old mail left standing below the last answer: only
        // that rest is folded, the quotes that were answered are not.
        let (shown, folded) = folded_plain(
            "On 12/03/2026 14:07, Jane Doe wrote:\n\
             > Are you free on Thursday?\n\nYes, from 3 pm.\n\n\
             > Will you bring the documents?\n\nI will.\n\n\
             > Thanks,\n> Jane\n",
        );
        assert_eq!(folded, ["Thanks,\nJane"]);
        assert!(shown.contains(&"Are you free on Thursday?".to_string()));
        assert!(shown.contains(&"I will.".to_string()));
    }

    #[test]
    fn outlook_header_blocks_in_plain_text() {
        let (shown, folded) = folded_plain(
            "Hallo Herr Mustermann,\n\nanbei das Angebot.\n\nMit freundlichen Grüßen\nErika Mustermann\n\n\
             -----Ursprüngliche Nachricht-----\n\
             Von: Max Mustermann <max@example.org>\n\
             Gesendet: Donnerstag, 12. März 2026 14:07\n\
             An: Erika Mustermann <erika@example.org>\n\
             Betreff: Angebot\n\n\
             Hallo Frau Mustermann,\n\nkönnen Sie mir ein Angebot schicken?\n\n\
             Von: Erika Mustermann <erika@example.org>\n\
             Gesendet: Mittwoch, 11. März 2026 09:00\n\
             An: Max Mustermann <max@example.org>\n\
             Betreff: Angebot\n\nGerne.\n",
        );
        assert_eq!(shown.len(), 3, "{shown:?}");
        assert_eq!(shown[2], "Mit freundlichen Grüßen\nErika Mustermann");
        assert_eq!(folded[0], "---");
        assert!(folded[1].starts_with("-----Ursprüngliche Nachricht-----"));
        assert!(folded.last().unwrap().contains("Gerne."));

        let (shown, folded) = folded_plain(
            "Thanks, that works.\n\n\
             ________________________________\n\
             From: Jane Doe <jane.doe@example.org>\n\
             Sent: Thursday, March 12, 2026 2:07 PM\n\
             To: John Doe <john.doe@example.org>\n\
             Subject: Quote\n\nCould you send me a quote?\n",
        );
        assert_eq!(shown, ["Thanks, that works."]);
        assert_eq!(folded[0], "---");
        assert!(folded[1].starts_with("From: Jane Doe"));
        assert!(folded
            .last()
            .unwrap()
            .contains("Could you send me a quote?"));
    }

    #[test]
    fn outlook_html_reply_folds_links_and_tables_of_the_quoted_mail_too() {
        let html = r#"<html><body><div class="WordSection1">
            <p class="MsoNormal">Hallo Herr Mustermann,</p>
            <p class="MsoNormal">anbei das Angebot, Details unter <a href="https://example.org/angebot">example.org/angebot</a>.</p>
            <p class="MsoNormal">Mit freundlichen Grüßen<br>Erika Mustermann</p>
            <div style="border:none;border-top:solid #E1E1E1 1.0pt;padding:3.0pt 0cm 0cm 0cm">
            <p class="MsoNormal"><b>Von:</b> Max Mustermann &lt;<a href="mailto:max@example.org">max@example.org</a>&gt;<br>
            <b>Gesendet:</b> Donnerstag, 12. März 2026 14:07<br>
            <b>An:</b> Erika Mustermann &lt;erika@example.org&gt;<br>
            <b>Betreff:</b> Angebot</p></div>
            <p class="MsoNormal">Hallo Frau Mustermann,</p>
            <p class="MsoNormal">die Mengen stehen <a href="https://example.org/mengen">hier</a>:</p>
            <table><tr><td>Schrauben</td><td>200</td></tr><tr><td>Muttern</td><td>150</td></tr></table>
            <p class="MsoNormal"><b>From:</b> Erika Mustermann<br><b>Sent:</b> Wednesday, March 11, 2026 9:00 AM<br>
            <b>To:</b> Max Mustermann<br><b>Subject:</b> Angebot</p>
            <p class="MsoNormal">Gerne.</p>
            </div></body></html>"#;
        let (shown, folded) = split(Some(html), "", "AW: Angebot");
        assert_eq!(
            shown,
            [
                "Hallo Herr Mustermann,",
                "anbei das Angebot, Details unter example.org/angebot.",
                "link https://example.org/angebot",
                "Mit freundlichen Grüßen\nErika Mustermann",
            ]
        );
        assert_eq!(folded[0], "---");
        assert!(folded[1].starts_with("Von: Max Mustermann"), "{folded:?}");
        assert!(folded.contains(&"link https://example.org/mengen".to_string()));
        assert!(folded.contains(&"Schrauben | 200".to_string()));
        assert!(folded.last().unwrap().contains("Gerne."));
    }

    #[test]
    fn gmail_and_thunderbird_html_replies() {
        let gmail = r#"<div dir="ltr">Passt, bis Donnerstag!</div><br>
            <div class="gmail_quote gmail_quote_container"><div dir="ltr" class="gmail_attr">Am Do., 12. März 2026 um 14:07 Uhr schrieb Erika Mustermann &lt;<a href="mailto:erika@example.org">erika@example.org</a>&gt;:<br></div>
            <blockquote class="gmail_quote" style="margin:0px 0px 0px 0.8ex;border-left:1px solid rgb(204,204,204);padding-left:1ex">
            <div>Hast du am Donnerstag Zeit?</div><div><a href="https://example.org/termin">Terminvorschlag</a></div></blockquote></div>"#;
        let (shown, folded) = split(Some(gmail), "", "Re: Termin");
        assert_eq!(shown, ["Passt, bis Donnerstag!"]);
        assert!(folded[0].contains("schrieb Erika Mustermann"), "{folded:?}");
        assert!(folded.contains(&"link https://example.org/termin".to_string()));

        let thunderbird = r#"<html><body><p>Sounds good.</p>
            <div class="moz-cite-prefix">On 12/03/2026 14:07, Jane Doe wrote:<br></div>
            <blockquote type="cite"><p>Are you free on Thursday?</p></blockquote></body></html>"#;
        let (shown, folded) = split(Some(thunderbird), "", "Re: Meeting");
        assert_eq!(shown, ["Sounds good."]);
        assert_eq!(folded.len(), 1, "{folded:?}");
        assert!(folded[0].starts_with("On 12/03/2026 14:07, Jane Doe wrote:"));

        // The attribution line outside the quote, its address a link of its own.
        let apple = r#"<div>Klingt gut.</div><div><br></div>
            <div>Am 12.03.2026 um 14:07 schrieb Erika Mustermann &lt;<a href="mailto:erika@example.org">erika@example.org</a>&gt;:</div>
            <blockquote type="cite"><div>Hast du am Donnerstag Zeit?</div></blockquote>"#;
        let (shown, folded) = split(Some(apple), "", "Re: Termin");
        assert_eq!(shown, ["Klingt gut."]);
        assert_eq!(folded.len(), 3, "{folded:?}");
    }

    #[test]
    fn html_inline_reply_and_a_link_as_the_answer_stay_visible() {
        let html = r#"<div class="moz-cite-prefix">Am 12.03.2026 um 14:07 schrieb Erika Mustermann:</div>
            <blockquote type="cite"><p>Wo finde ich die Unterlagen?</p></blockquote>
            <p><a href="https://example.org/unterlagen">https://example.org/unterlagen</a></p>"#;
        let (shown, folded) = split(Some(html), "", "Re: Unterlagen");
        assert!(folded.is_empty(), "{folded:?}");
        assert_eq!(
            shown.last().map(String::as_str),
            Some("link https://example.org/unterlagen")
        );
    }

    #[test]
    fn forwards_and_mails_that_are_all_quote_are_not_folded() {
        let outlook_forward = "Zur Info.\n\n\
             Von: Max Mustermann <max@example.org>\n\
             Gesendet: Donnerstag, 12. März 2026 14:07\n\
             An: Erika Mustermann <erika@example.org>\n\
             Betreff: Angebot\n\nHier das Angebot.\n";
        assert!(split(None, outlook_forward, "WG: Angebot").1.is_empty());
        assert!(!split(None, outlook_forward, "AW: Angebot").1.is_empty());

        let gmail_forward = r#"<div dir="ltr">FYI</div><br><div class="gmail_quote">
            <div dir="ltr" class="gmail_attr">---------- Forwarded message ---------<br>From: Jane Doe &lt;jane@example.org&gt;<br>Subject: Quote<br></div>
            <div>Here is the quote.</div></div>"#;
        assert!(split(Some(gmail_forward), "", "Quote").1.is_empty());

        let apple_forward = "Zur Info.\n\n\
             > Anfang der weitergeleiteten Nachricht:\n>\n> Von: Max Mustermann\n> Betreff: Angebot\n>\n> Hier das Angebot.\n";
        assert!(split(None, apple_forward, "Angebot").1.is_empty());

        // Nothing but a quote: folding would leave an empty mail.
        assert!(folded_plain("> Hast du Zeit?\n> Erika\n").1.is_empty());
        // No quote at all.
        assert!(folded_plain("Hallo,\n\nbis morgen.\n").1.is_empty());
    }

    #[test]
    fn signature_between_text_and_quote_is_found() {
        let text = "Passt.\n\n-- \nMax Mustermann\nBeispiel GmbH\n\n\
                    Am 12.03.2026 um 14:07 schrieb Erika Mustermann:\n> Hast du Zeit?\n";
        let (blocks, quoted) = parse_message_blocks_quoted(None, text);
        let tail = quoted_tail_start(&blocks, &quoted, false);
        assert_eq!(tail, Some(2));
        assert_eq!(signature_blocks(&blocks, &quoted, tail), Some(1..2));

        // Without a quote the signature runs to the end; without a separator there is none.
        let (blocks, quoted) = parse_message_blocks_quoted(None, "Passt.\n\n-- \nMax\n");
        assert_eq!(signature_blocks(&blocks, &quoted, None), Some(1..2));
        let (blocks, quoted) = parse_message_blocks_quoted(None, "Passt.\n\nGruß\nMax\n");
        assert_eq!(signature_blocks(&blocks, &quoted, None), None);
    }

    #[test]
    fn forward_subjects() {
        for s in ["WG: Angebot", "Fwd: Quote", "FW: Quote", "wtr: Angebot"] {
            assert!(is_forward_subject(s), "{s}");
        }
        for s in ["AW: WG: Angebot", "Re: Fwd: Quote", "Angebot", "Wgt"] {
            assert!(!is_forward_subject(s), "{s}");
        }
    }
}
