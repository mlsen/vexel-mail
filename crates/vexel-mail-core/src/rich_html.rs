//! Structured Rich-HTML & Rich-Plaintext block parser for the native `vexel-ui` reader.
//!
//! Converts real-world HTML emails (newsletters, invoices, reply threads, notifications)
//! into clean, lightweight `RichBlock` elements while stripping `<style>`, `<script>`,
//! hidden preheader spam (`display:none`), and zero-width padding characters.

use crate::i18n::{format_time, t};
use crate::mime::{decode_numeric_entity, find_entity_end};
use crate::model::{EventResponseStatus, MeetingInvite};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RichBlock {
    Heading { level: u8, text: String },
    Paragraph { text: String, bold: bool },
    Quote { depth: u8, text: String },
    ListItem { text: String },
    Code { text: String },
    Link { label: String, url: String },
    Image { url: String, alt: String },
    TableRow { cells: Vec<String> },
    Divider,
}

const MAX_HTML_INPUT_BYTES: usize = 196_608;
const MAX_PLAIN_INPUT_BYTES: usize = 48_000;
const MAX_BLOCKS: usize = 220;
/// Remote images per mail shown as blocks (each one is a download).
const MAX_IMAGE_BLOCKS: usize = 60;
const MAX_CHUNK_BYTES: usize = 620;

/// Builds rich reader blocks from a message's optional HTML body (preferred) or plain-text fallback.
pub fn parse_message_blocks(body_html: Option<&str>, body_text: &str) -> Vec<RichBlock> {
    parse_message_blocks_quoted(body_html, body_text).0
}

/// [`parse_message_blocks`], and for every block whether it is quoted material, that is part
/// of an earlier mail cited in this one: text behind `>`, inside a `<blockquote>` or a mail
/// program's quote container, and everything below an Outlook "Von:/From: … Gesendet:/Sent:"
/// header. Links, images and table rows inside a quote count as quoted too, which their
/// block type alone does not tell.
pub fn parse_message_blocks_quoted(
    body_html: Option<&str>,
    body_text: &str,
) -> (Vec<RichBlock>, Vec<bool>) {
    if let Some(html) = body_html.filter(|h| !h.trim().is_empty()) {
        let parsed = parse_html_blocks_quoted(html);
        if !parsed.0.is_empty() {
            return parsed;
        }
    }
    let blocks = parse_plain_blocks(body_text);
    // Plain text has no blocks inside a quote other than the quote itself.
    let mut quoted: Vec<bool> = blocks
        .iter()
        .map(|b| matches!(b, RichBlock::Quote { .. }))
        .collect();
    if blocks.len() >= 2 && is_truncation_notice(&blocks[blocks.len() - 1]) {
        quoted[blocks.len() - 1] = quoted[blocks.len() - 2];
    }
    (blocks, quoted)
}

/// The "text was cut off" paragraph the parsers put at the end of an overlong mail.
fn is_truncation_notice(block: &RichBlock) -> bool {
    matches!(block, RichBlock::Paragraph { text, bold: false }
        if *text == t("mail.core.reader.truncated_plain") || *text == t("mail.core.reader.truncated"))
}

/// Says for the blocks pushed since the last call whether they are quoted: `in_quote` is the
/// quote state of the text they were made from, and a reply header found in that text starts
/// a quote of its own, so whatever follows a `Quote` block in the same batch is quoted too.
fn mark_quoted(quoted: &mut Vec<bool>, out: &[RichBlock], mut in_quote: bool) {
    for block in &out[quoted.len().min(out.len())..] {
        in_quote |= matches!(block, RichBlock::Quote { .. });
        quoted.push(in_quote);
    }
}

/// Parses an HTML email into clean structured `RichBlock`s.
pub fn parse_html_blocks(raw_html: &str) -> Vec<RichBlock> {
    parse_html_blocks_quoted(raw_html).0
}

/// What a table cell holds, in reading order.
enum CellPart {
    Text(String),
    /// A [`RichBlock::Image`].
    Image(RichBlock),
}

/// The texts of a row's cells (given with their cell's number); cells without one are left out.
fn row_cells(parts: &[(usize, CellPart)]) -> Vec<String> {
    let mut out: Vec<(usize, String)> = Vec::new();
    for (no, part) in parts {
        let CellPart::Text(text) = part else {
            continue;
        };
        match out.last_mut().filter(|(last, _)| last == no) {
            Some((_, cell)) => {
                cell.push('\n');
                cell.push_str(text);
            }
            None => out.push((*no, text.clone())),
        }
    }
    out.into_iter().map(|(_, text)| text).collect()
}

fn push_image(out: &mut Vec<RichBlock>, image: RichBlock) {
    if out.len() < MAX_BLOCKS {
        out.push(image);
    }
}

/// [`parse_html_blocks`] with the quoted flag of every block (see
/// [`parse_message_blocks_quoted`]).
fn parse_html_blocks_quoted(raw_html: &str) -> (Vec<RichBlock>, Vec<bool>) {
    let html = truncate_utf8(raw_html, MAX_HTML_INPUT_BYTES);
    let bytes = html.as_bytes();
    let mut i = 0usize;

    let mut out: Vec<RichBlock> = Vec::new();
    // Per block of `out`: is it quoted material? Filled in one step late, because a tag first
    // flushes the text in front of it and only then changes the quote depth.
    let mut quoted: Vec<bool> = Vec::new();
    let mut step_in_quote = false;
    let mut cur_text = String::new();

    // Active tag state stacks
    let mut skip_tag: Option<(String, usize)> = None; // (tag_name, nesting)
    let mut next_gt = NextGt::default();
    let mut comment_end = CommentEnd::default();
    let mut heading_level: Option<u8> = None;
    let mut quote_depth: u8 = 0;
    let mut div_depth: usize = 0;
    let mut quote_div_depths: Vec<usize> = Vec::new();
    let mut outlook_tail_quote_depth: u8 = 0;
    let mut just_opened_outlook_header = false;
    let mut in_li = false;
    let mut in_pre = false;
    let mut bold_depth: usize = 0;
    let mut para_has_non_bold = false;
    let mut para_has_bold = false;

    // Active anchor `<a href="...">label</a>`
    let mut active_link_url: Option<String> = None;
    let mut active_link_label = String::new();
    let mut pending_links: Vec<(String, String)> = Vec::new();

    // Table row accumulator (only emitted as TableRow when 2..=4 concise cells exist)
    let mut in_tr = false;
    let mut in_td = false;
    let mut tr_parts: Vec<(usize, CellPart)> = Vec::new();
    let mut cell_no = 0usize;
    let mut td_buf = String::new();

    let flush_current = |out: &mut Vec<RichBlock>,
                         cur_text: &mut String,
                         pending_links: &mut Vec<(String, String)>,
                         heading_level: Option<u8>,
                         quote_depth: u8,
                         outlook_tail_quote_depth: &mut u8,
                         just_opened_outlook_header: &mut bool,
                         in_li: bool,
                         in_pre: bool,
                         para_all_bold: bool| {
        if out.len() >= MAX_BLOCKS {
            cur_text.clear();
            pending_links.clear();
            return;
        }
        let cleaned = if in_pre {
            clean_pre_text(cur_text)
        } else {
            clean_inline_text(cur_text)
        };
        cur_text.clear();

        if !cleaned.is_empty() {
            // Detect Outlook / Thunderbird inline reply headers even when no wrapper div ID exists
            if quote_depth == 0 && !in_pre && is_reply_header_block(&cleaned) {
                if *just_opened_outlook_header {
                    *just_opened_outlook_header = false;
                } else {
                    *outlook_tail_quote_depth = outlook_tail_quote_depth.saturating_add(1).min(3);
                    push_block(out, RichBlock::Divider);
                }
            } else {
                *just_opened_outlook_header = false;
            }

            let effective_quote_depth =
                quote_depth.saturating_add(*outlook_tail_quote_depth).min(3);

            if in_pre {
                for chunk in split_chunks(&cleaned, MAX_CHUNK_BYTES) {
                    push_block(out, RichBlock::Code { text: chunk });
                }
            } else if let Some(lvl) = heading_level {
                if effective_quote_depth > 0 {
                    for chunk in split_chunks(&cleaned, MAX_CHUNK_BYTES) {
                        push_block(
                            out,
                            RichBlock::Quote {
                                depth: effective_quote_depth,
                                text: chunk,
                            },
                        );
                    }
                } else {
                    push_block(
                        out,
                        RichBlock::Heading {
                            level: lvl,
                            text: cleaned,
                        },
                    );
                }
            } else if effective_quote_depth > 0 {
                for chunk in split_chunks(&cleaned, MAX_CHUNK_BYTES) {
                    push_block(
                        out,
                        RichBlock::Quote {
                            depth: effective_quote_depth,
                            text: chunk,
                        },
                    );
                }
            } else if let Some((gt_depth, stripped)) = strip_leading_gt_quote(&cleaned) {
                for chunk in split_chunks(&stripped, MAX_CHUNK_BYTES) {
                    push_block(
                        out,
                        RichBlock::Quote {
                            depth: gt_depth,
                            text: chunk,
                        },
                    );
                }
            } else if in_li {
                for chunk in split_chunks(&cleaned, MAX_CHUNK_BYTES) {
                    push_block(out, RichBlock::ListItem { text: chunk });
                }
            } else {
                // If the entire paragraph is simply the label of a single link, emit only the Link block
                let single_link_match =
                    pending_links.len() == 1 && clean_inline_text(&pending_links[0].0) == cleaned;
                if !single_link_match {
                    for chunk in split_chunks(&cleaned, MAX_CHUNK_BYTES) {
                        push_block(
                            out,
                            RichBlock::Paragraph {
                                text: chunk,
                                bold: para_all_bold,
                            },
                        );
                    }
                }
            }
        }

        for (label, url) in pending_links.drain(..) {
            let lbl = clean_inline_text(&label);
            let display = if lbl.is_empty() {
                shorten_url_label(&url)
            } else {
                lbl
            };
            push_block(
                out,
                RichBlock::Link {
                    label: display,
                    url,
                },
            );
        }
    };

    while i < bytes.len() && out.len() < MAX_BLOCKS {
        mark_quoted(&mut quoted, &out, step_in_quote);
        step_in_quote = quote_depth > 0 || outlook_tail_quote_depth > 0;
        if bytes[i] == b'<' {
            // HTML comment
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
                let is_self_closing = raw_tag.ends_with('/');
                let tag_body = raw_tag.trim_start_matches('/').trim_end_matches('/').trim();
                let name = tag_body
                    .split(|c: char| c.is_whitespace() || c == '/')
                    .next()
                    .unwrap_or("")
                    .to_ascii_lowercase();
                let attrs = tag_body.get(name.len()..).unwrap_or("").trim();

                if let Some((sk_name, depth)) = skip_tag.as_mut() {
                    if skip_ended_implicitly(sk_name, *depth, &name, is_closing) {
                        // `<td style=display:none>` without `</td>` ends at the next cell/row:
                        // stop skipping and handle this tag normally.
                        skip_tag = None;
                    } else {
                        if is_closing && name == *sk_name {
                            *depth = depth.saturating_sub(1);
                            if *depth == 0 {
                                skip_tag = None;
                            }
                        } else if !is_closing && !is_self_closing && name == *sk_name {
                            *depth += 1;
                        }
                        i += rel_end + 1;
                        continue;
                    }
                }

                // Skip invisible / non-content containers. Void elements (a hidden tracking
                // `<img>`) have no end tag: skipping "until </img>" swallowed the whole rest
                // of the mail.
                if !is_closing
                    && !is_self_closing
                    && !is_void_element(&name)
                    && (matches!(
                        name.as_str(),
                        "style" | "script" | "head" | "noscript" | "svg" | "title"
                    ) || has_hidden_style(attrs))
                {
                    skip_tag = Some((name, 1));
                    i += rel_end + 1;
                    continue;
                }

                // Block boundaries inside a table cell: keep them as line breaks, otherwise
                // `<td><p>Name</p><p>Straße</p></td>` became "NameStraße".
                if in_td
                    && matches!(
                        name.as_str(),
                        "p" | "div"
                            | "h1"
                            | "h2"
                            | "h3"
                            | "h4"
                            | "h5"
                            | "h6"
                            | "li"
                            | "ul"
                            | "ol"
                            | "blockquote"
                            | "section"
                            | "article"
                            | "header"
                            | "footer"
                            | "hr"
                            | "table"
                    )
                    && !td_buf.ends_with('\n')
                {
                    td_buf.push('\n');
                }

                match name.as_str() {
                    "br" => {
                        if in_td {
                            td_buf.push('\n');
                        } else if in_pre {
                            cur_text.push('\n');
                        } else if !cur_text.trim().is_empty() {
                            // Keep short line breaks inside a paragraph without fragmenting
                            cur_text.push('\n');
                        }
                    }
                    "hr" => {
                        let all_bold = para_has_bold && !para_has_non_bold;
                        flush_current(
                            &mut out,
                            &mut cur_text,
                            &mut pending_links,
                            heading_level,
                            quote_depth,
                            &mut outlook_tail_quote_depth,
                            &mut just_opened_outlook_header,
                            in_li,
                            in_pre,
                            all_bold,
                        );
                        para_has_bold = false;
                        para_has_non_bold = false;
                        push_block(&mut out, RichBlock::Divider);
                    }
                    "h1" | "h2" | "h3" | "h4" | "h5" | "h6" => {
                        let all_bold = para_has_bold && !para_has_non_bold;
                        flush_current(
                            &mut out,
                            &mut cur_text,
                            &mut pending_links,
                            heading_level,
                            quote_depth,
                            &mut outlook_tail_quote_depth,
                            &mut just_opened_outlook_header,
                            in_li,
                            in_pre,
                            all_bold,
                        );
                        para_has_bold = false;
                        para_has_non_bold = false;
                        if is_closing {
                            heading_level = None;
                        } else {
                            let lvl = name.as_bytes().get(1).map(|b| b - b'0').unwrap_or(2);
                            heading_level = Some(lvl.clamp(1, 6));
                        }
                    }
                    "blockquote" => {
                        let all_bold = para_has_bold && !para_has_non_bold;
                        flush_current(
                            &mut out,
                            &mut cur_text,
                            &mut pending_links,
                            heading_level,
                            quote_depth,
                            &mut outlook_tail_quote_depth,
                            &mut just_opened_outlook_header,
                            in_li,
                            in_pre,
                            all_bold,
                        );
                        para_has_bold = false;
                        para_has_non_bold = false;
                        if is_closing {
                            quote_depth = quote_depth.saturating_sub(1);
                        } else {
                            quote_depth = quote_depth.saturating_add(1);
                        }
                    }
                    "pre" => {
                        let all_bold = para_has_bold && !para_has_non_bold;
                        flush_current(
                            &mut out,
                            &mut cur_text,
                            &mut pending_links,
                            heading_level,
                            quote_depth,
                            &mut outlook_tail_quote_depth,
                            &mut just_opened_outlook_header,
                            in_li,
                            in_pre,
                            all_bold,
                        );
                        para_has_bold = false;
                        para_has_non_bold = false;
                        in_pre = !is_closing;
                    }
                    "li" => {
                        let all_bold = para_has_bold && !para_has_non_bold;
                        flush_current(
                            &mut out,
                            &mut cur_text,
                            &mut pending_links,
                            heading_level,
                            quote_depth,
                            &mut outlook_tail_quote_depth,
                            &mut just_opened_outlook_header,
                            in_li,
                            in_pre,
                            all_bold,
                        );
                        para_has_bold = false;
                        para_has_non_bold = false;
                        in_li = !is_closing;
                    }
                    "div" => {
                        let all_bold = para_has_bold && !para_has_non_bold;
                        flush_current(
                            &mut out,
                            &mut cur_text,
                            &mut pending_links,
                            heading_level,
                            quote_depth,
                            &mut outlook_tail_quote_depth,
                            &mut just_opened_outlook_header,
                            in_li,
                            in_pre,
                            all_bold,
                        );
                        para_has_bold = false;
                        para_has_non_bold = false;
                        if is_closing {
                            if quote_div_depths.last().copied() == Some(div_depth) {
                                quote_div_depths.pop();
                                quote_depth = quote_depth.saturating_sub(1);
                            }
                            div_depth = div_depth.saturating_sub(1);
                        } else if !is_self_closing {
                            div_depth += 1;
                            if is_outlook_tail_quote_div(attrs) {
                                outlook_tail_quote_depth =
                                    outlook_tail_quote_depth.saturating_add(1).min(3);
                                just_opened_outlook_header = true;
                                push_block(&mut out, RichBlock::Divider);
                            } else if is_quote_container_div(attrs) {
                                quote_div_depths.push(div_depth);
                                quote_depth = quote_depth.saturating_add(1);
                            }
                        }
                    }
                    "p" | "section" | "article" | "header" | "footer" | "ul" | "ol" => {
                        let all_bold = para_has_bold && !para_has_non_bold;
                        flush_current(
                            &mut out,
                            &mut cur_text,
                            &mut pending_links,
                            heading_level,
                            quote_depth,
                            &mut outlook_tail_quote_depth,
                            &mut just_opened_outlook_header,
                            in_li,
                            in_pre,
                            all_bold,
                        );
                        para_has_bold = false;
                        para_has_non_bold = false;
                        if is_closing && matches!(name.as_str(), "ul" | "ol") {
                            in_li = false;
                        }
                    }
                    "b" | "strong" => {
                        if is_closing {
                            bold_depth = bold_depth.saturating_sub(1);
                        } else if !is_self_closing {
                            bold_depth += 1;
                        }
                    }
                    "a" => {
                        if is_closing {
                            if let Some(url) = active_link_url.take() {
                                let lbl = clean_inline_text(&active_link_label);
                                if !lbl.is_empty() || url.starts_with("http") {
                                    // Deduplicate identical URLs within the same block
                                    if !pending_links.iter().any(|(_, u)| u == &url) {
                                        pending_links.push((lbl, url));
                                    }
                                }
                            }
                            active_link_label.clear();
                        } else if !is_self_closing {
                            if let Some(href) = extract_attr(attrs, "href") {
                                let href = decode_entities_in_str(href.trim());
                                if href.starts_with("https://")
                                    || href.starts_with("http://")
                                    || href.starts_with("mailto:")
                                {
                                    active_link_url = Some(href);
                                    active_link_label.clear();
                                }
                            }
                        }
                    }
                    "tr" => {
                        if !is_closing {
                            let all_bold = para_has_bold && !para_has_non_bold;
                            flush_current(
                                &mut out,
                                &mut cur_text,
                                &mut pending_links,
                                heading_level,
                                quote_depth,
                                &mut outlook_tail_quote_depth,
                                &mut just_opened_outlook_header,
                                in_li,
                                in_pre,
                                all_bold,
                            );
                            para_has_bold = false;
                            para_has_non_bold = false;
                            // A row nested inside a cell of an outer row (layout tables): emit
                            // what the outer row collected so far instead of dropping it.
                            if in_tr {
                                if in_td {
                                    let cell = clean_inline_text(&td_buf);
                                    if !cell.is_empty() {
                                        tr_parts.push((cell_no, CellPart::Text(cell)));
                                    }
                                    td_buf.clear();
                                    in_td = false;
                                }
                                for (_, part) in tr_parts.drain(..) {
                                    match part {
                                        CellPart::Text(cell) => cur_text.push_str(&cell),
                                        CellPart::Image(image) => {
                                            push_image(&mut out, image);
                                            continue;
                                        }
                                    }
                                    flush_current(
                                        &mut out,
                                        &mut cur_text,
                                        &mut pending_links,
                                        heading_level,
                                        quote_depth,
                                        &mut outlook_tail_quote_depth,
                                        &mut just_opened_outlook_header,
                                        in_li,
                                        in_pre,
                                        false,
                                    );
                                }
                            }
                            in_tr = true;
                            tr_parts.clear();
                        } else {
                            if in_td {
                                let cell = clean_inline_text(&td_buf);
                                if !cell.is_empty() {
                                    tr_parts.push((cell_no, CellPart::Text(cell)));
                                }
                                td_buf.clear();
                                in_td = false;
                            }
                            // Treat 2..=4 concise cells as a real data table row;
                            // single-cell layout tables flow as normal paragraphs.
                            let cells = row_cells(&tr_parts);
                            if (2..=4).contains(&cells.len())
                                && cells.iter().all(|c| c.len() <= 120)
                            {
                                for (_, part) in tr_parts.drain(..) {
                                    if let CellPart::Image(image) = part {
                                        push_image(&mut out, image);
                                    }
                                }
                                let cells =
                                    cells.into_iter().map(|c| c.replace('\n', " · ")).collect();
                                push_block(&mut out, RichBlock::TableRow { cells });
                                // Also emit any links found inside that row
                                for (label, url) in pending_links.drain(..) {
                                    let display = if label.is_empty() {
                                        shorten_url_label(&url)
                                    } else {
                                        label
                                    };
                                    push_block(
                                        &mut out,
                                        RichBlock::Link {
                                            label: display,
                                            url,
                                        },
                                    );
                                }
                            } else {
                                for (_, part) in tr_parts.drain(..) {
                                    match part {
                                        CellPart::Text(cell) => cur_text.push_str(&cell),
                                        CellPart::Image(image) => {
                                            push_image(&mut out, image);
                                            continue;
                                        }
                                    }
                                    let all_bold = para_has_bold && !para_has_non_bold;
                                    flush_current(
                                        &mut out,
                                        &mut cur_text,
                                        &mut pending_links,
                                        heading_level,
                                        quote_depth,
                                        &mut outlook_tail_quote_depth,
                                        &mut just_opened_outlook_header,
                                        in_li,
                                        in_pre,
                                        all_bold,
                                    );
                                    para_has_bold = false;
                                    para_has_non_bold = false;
                                }
                            }
                            in_tr = false;
                        }
                    }
                    "td" | "th" => {
                        if in_tr {
                            if !is_closing {
                                if in_td {
                                    let cell = clean_inline_text(&td_buf);
                                    if !cell.is_empty() {
                                        tr_parts.push((cell_no, CellPart::Text(cell)));
                                    }
                                    td_buf.clear();
                                }
                                cell_no += 1;
                                in_td = true;
                            } else if in_td {
                                let cell = clean_inline_text(&td_buf);
                                if !cell.is_empty() {
                                    tr_parts.push((cell_no, CellPart::Text(cell)));
                                }
                                td_buf.clear();
                                in_td = false;
                            }
                        } else {
                            let all_bold = para_has_bold && !para_has_non_bold;
                            flush_current(
                                &mut out,
                                &mut cur_text,
                                &mut pending_links,
                                heading_level,
                                quote_depth,
                                &mut outlook_tail_quote_depth,
                                &mut just_opened_outlook_header,
                                in_li,
                                in_pre,
                                all_bold,
                            );
                            para_has_bold = false;
                            para_has_non_bold = false;
                        }
                    }
                    "img" => {
                        let alt_clean = extract_attr(attrs, "alt")
                            .map(|a| clean_inline_text(&decode_entities_in_str(a)))
                            .unwrap_or_default();
                        if active_link_url.is_some()
                            && alt_clean.len() >= 3
                            && active_link_label.trim().is_empty()
                        {
                            active_link_label.push_str(&alt_clean);
                        }
                        if let Some(src) = extract_attr(attrs, "src") {
                            let url = decode_entities_in_str(src.trim());
                            let low = url.to_ascii_lowercase();
                            let remote = (low.starts_with("https://")
                                || low.starts_with("http://"))
                                && !is_tiny_tracking_pixel(attrs);
                            let image_blocks = out
                                .iter()
                                .filter(|b| matches!(b, RichBlock::Image { .. }))
                                .count()
                                + tr_parts
                                    .iter()
                                    .filter(|(_, p)| matches!(p, CellPart::Image(_)))
                                    .count();
                            // Icons and emoji images sit in the text (as their alt text); an
                            // image block would split the sentence apart.
                            if remote && (is_inline_icon(attrs) || image_blocks >= MAX_IMAGE_BLOCKS)
                            {
                                if !alt_clean.is_empty() && active_link_url.is_none() {
                                    let target = if in_td { &mut td_buf } else { &mut cur_text };
                                    if !target.is_empty() && !target.ends_with(' ') {
                                        target.push(' ');
                                    }
                                    target.push_str(&alt_clean);
                                }
                            } else if remote && in_td {
                                let text = clean_inline_text(&td_buf);
                                if !text.is_empty() {
                                    tr_parts.push((cell_no, CellPart::Text(text)));
                                }
                                td_buf.clear();
                                let image = RichBlock::Image {
                                    url,
                                    alt: alt_clean,
                                };
                                tr_parts.push((cell_no, CellPart::Image(image)));
                            } else if remote {
                                let all_bold = para_has_bold && !para_has_non_bold;
                                flush_current(
                                    &mut out,
                                    &mut cur_text,
                                    &mut pending_links,
                                    heading_level,
                                    quote_depth,
                                    &mut outlook_tail_quote_depth,
                                    &mut just_opened_outlook_header,
                                    in_li,
                                    in_pre,
                                    all_bold,
                                );
                                para_has_bold = false;
                                para_has_non_bold = false;
                                push_image(
                                    &mut out,
                                    RichBlock::Image {
                                        url,
                                        alt: alt_clean,
                                    },
                                );
                            }
                        }
                    }
                    _ => {}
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

        let ch = if bytes[i] == b'&' {
            if let Some(semi) = find_entity_end(&html[i..]) {
                let entity = &html[i + 1..i + semi];
                if let Some(decoded) = decode_entity(entity) {
                    i += semi + 1;
                    decoded
                } else {
                    i += 1;
                    '&'
                }
            } else {
                i += 1;
                '&'
            }
        } else {
            let c = html[i..].chars().next().unwrap_or(' ');
            i += c.len_utf8();
            c
        };

        if is_invisible_padding_char(ch) {
            continue;
        }

        let target = if in_td { &mut td_buf } else { &mut cur_text };
        if in_pre {
            target.push(ch);
        } else if ch == '\n' || ch == '\r' || ch == '\t' {
            if !target.ends_with([' ', '\n']) {
                target.push(' ');
            }
        } else {
            target.push(ch);
            if !ch.is_whitespace() {
                if bold_depth > 0 {
                    para_has_bold = true;
                } else {
                    para_has_non_bold = true;
                }
            }
        }

        if active_link_url.is_some() {
            if ch == '\n' || ch == '\r' || ch == '\t' {
                if !active_link_label.ends_with(' ') {
                    active_link_label.push(' ');
                }
            } else {
                active_link_label.push(ch);
            }
        }
    }

    mark_quoted(&mut quoted, &out, step_in_quote);
    let all_bold = para_has_bold && !para_has_non_bold;
    let end_in_quote = quote_depth > 0 || outlook_tail_quote_depth > 0;
    flush_current(
        &mut out,
        &mut cur_text,
        &mut pending_links,
        heading_level,
        quote_depth,
        &mut outlook_tail_quote_depth,
        &mut just_opened_outlook_header,
        in_li,
        in_pre,
        all_bold,
    );
    mark_quoted(&mut quoted, &out, end_in_quote);

    if raw_html.len() > MAX_HTML_INPUT_BYTES || out.len() >= MAX_BLOCKS {
        out.push(RichBlock::Paragraph {
            text: t("mail.core.reader.truncated"),
            bold: false,
        });
        // The notice belongs to whatever was cut off.
        quoted.push(quoted.last().copied().unwrap_or(false));
    }
    // A `Quote` block says so itself, also where it was made from unquoted text (a paragraph
    // of `>` lines).
    for (flag, block) in quoted.iter_mut().zip(&out) {
        *flag |= matches!(block, RichBlock::Quote { .. });
    }

    (out, quoted)
}

/// Parses plain-text emails into rich blocks (detecting `>` quotes, Outlook/Exchange reply threads,
/// indented code blocks, bullets, and URLs).
pub fn parse_plain_blocks(raw_text: &str) -> Vec<RichBlock> {
    let text = truncate_utf8(raw_text, MAX_PLAIN_INPUT_BYTES);
    let mut out: Vec<RichBlock> = Vec::new();
    let mut tail_quote_depth: u8 = 0;

    let mut plain_buf: Vec<&str> = Vec::new();
    let mut quote_buf: Vec<String> = Vec::new();
    let mut quote_buf_depth: u8 = 0;

    let flush_quote_buf = |out: &mut Vec<RichBlock>, buf: &mut Vec<String>, depth: &mut u8| {
        if !buf.is_empty() && *depth > 0 {
            let joined = buf.join("\n");
            let trimmed = joined.trim();
            if !trimmed.is_empty() {
                for chunk in split_chunks(trimmed, MAX_CHUNK_BYTES) {
                    push_block(
                        out,
                        RichBlock::Quote {
                            depth: (*depth).clamp(1, 3),
                            text: chunk,
                        },
                    );
                }
            }
            buf.clear();
            *depth = 0;
        }
    };

    let flush_plain_buf =
        |out: &mut Vec<RichBlock>, buf: &mut Vec<&str>, tail_quote_depth: &mut u8| {
            if buf.is_empty() || out.len() >= MAX_BLOCKS {
                buf.clear();
                return;
            }
            let joined = buf.join("\n");
            buf.clear();
            let trimmed = joined.trim();
            if trimmed.is_empty() {
                return;
            }

            if is_reply_header_block(trimmed) {
                *tail_quote_depth = tail_quote_depth.saturating_add(1).min(3);
                push_block(out, RichBlock::Divider);
            }

            if *tail_quote_depth > 0 {
                for chunk in split_chunks(trimmed, MAX_CHUNK_BYTES) {
                    push_block(
                        out,
                        RichBlock::Quote {
                            depth: *tail_quote_depth,
                            text: chunk,
                        },
                    );
                }
                return;
            }

            // Indented code/metrics block
            if trimmed.lines().any(|l| l.starts_with("  ")) {
                for chunk in split_chunks(trimmed, MAX_CHUNK_BYTES) {
                    push_block(out, RichBlock::Code { text: chunk });
                }
                return;
            }

            // Bullet list lines
            if trimmed
                .lines()
                .all(|l| l.trim_start().starts_with("• ") || l.trim_start().starts_with("- "))
            {
                for line in trimmed.lines() {
                    let item = line
                        .trim_start()
                        .trim_start_matches("• ")
                        .trim_start_matches("- ")
                        .trim();
                    if !item.is_empty() {
                        push_block(
                            out,
                            RichBlock::ListItem {
                                text: item.to_string(),
                            },
                        );
                    }
                }
                return;
            }

            let urls = extract_plain_urls(trimmed);
            for chunk in split_chunks(trimmed, MAX_CHUNK_BYTES) {
                push_block(
                    out,
                    RichBlock::Paragraph {
                        text: chunk,
                        bold: false,
                    },
                );
            }
            for url in urls {
                push_block(
                    out,
                    RichBlock::Link {
                        label: shorten_url_label(&url),
                        url,
                    },
                );
            }
        };

    let all_lines: Vec<&str> = text.lines().collect();
    for (line_idx, raw_line) in all_lines.iter().copied().enumerate() {
        if out.len() >= MAX_BLOCKS {
            break;
        }
        let line = raw_line.trim_end();
        let ltrim = line.trim_start();

        if ltrim.is_empty() {
            flush_quote_buf(&mut out, &mut quote_buf, &mut quote_buf_depth);
            flush_plain_buf(&mut out, &mut plain_buf, &mut tail_quote_depth);
            continue;
        }

        // Horizontal rule line (`______`, `------`). Only Outlook's separator in front of a
        // quoted "Von:/From:" header starts a quote; any other rule (signature/newsletter
        // dividers) used to turn the whole rest of the mail into a quote.
        if ltrim.len() >= 12 && ltrim.chars().all(|c| c == '_' || c == '-') {
            flush_quote_buf(&mut out, &mut quote_buf, &mut quote_buf_depth);
            flush_plain_buf(&mut out, &mut plain_buf, &mut tail_quote_depth);
            let header_follows = all_lines
                .iter()
                .skip(line_idx + 1)
                .map(|l| l.trim())
                .filter(|l| !l.is_empty())
                .take(2)
                .any(|l| {
                    let lower = l.to_lowercase();
                    lower.starts_with("von:")
                        || lower.starts_with("from:")
                        || lower.starts_with("gesendet:")
                        || lower.starts_with("sent:")
                });
            if header_follows {
                tail_quote_depth = tail_quote_depth.saturating_add(1).min(3);
            }
            push_block(&mut out, RichBlock::Divider);
            continue;
        }

        if ltrim.starts_with('>') {
            flush_plain_buf(&mut out, &mut plain_buf, &mut tail_quote_depth);
            let gt_depth = (ltrim.chars().take_while(|&c| c == '>').count() as u8)
                .saturating_add(tail_quote_depth)
                .clamp(1, 3);
            if quote_buf_depth != 0 && quote_buf_depth != gt_depth {
                flush_quote_buf(&mut out, &mut quote_buf, &mut quote_buf_depth);
            }
            quote_buf_depth = gt_depth;
            let content = ltrim.trim_start_matches('>').trim_start();
            quote_buf.push(content.to_string());
            continue;
        }

        flush_quote_buf(&mut out, &mut quote_buf, &mut quote_buf_depth);
        plain_buf.push(line);
    }

    flush_quote_buf(&mut out, &mut quote_buf, &mut quote_buf_depth);
    flush_plain_buf(&mut out, &mut plain_buf, &mut tail_quote_depth);
    // Say that text is missing, as the HTML path does: a long mail that just stops reads as
    // if the sender had written no more.
    if raw_text.len() > MAX_PLAIN_INPUT_BYTES || out.len() >= MAX_BLOCKS {
        out.push(RichBlock::Paragraph {
            text: t("mail.core.reader.truncated_plain"),
            bold: false,
        });
    }
    out
}

/// Returns `true` if the composed body uses Markdown-style rich formatting
/// (`**bold**`, `*italic*`, `` `code` ``, `> quote`, `- list`, `[label](url)`).
pub fn has_markdown_formatting(text: &str) -> bool {
    !markdown_image_refs(text).is_empty()
        || text.contains("**")
        || text.contains('`')
        || text.lines().any(|l| {
            let t = l.trim_start();
            t.starts_with("> ") || t.starts_with("- ") || t.starts_with("* ")
        })
        || has_inline_italic(text)
}

fn has_inline_italic(text: &str) -> bool {
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'*'
            && (i == 0 || bytes[i - 1] != b'*')
            && i + 1 < bytes.len()
            && bytes[i + 1] != b'*'
            && !bytes[i + 1].is_ascii_whitespace()
        {
            if let Some(rel) = text[i + 1..].find('*') {
                if rel > 0 {
                    return true;
                }
            }
        }
        i += 1;
    }
    false
}

/// Converts simple Markdown composed in `vexel-mail` (`**bold**`, `*italic*`, `` `code` ``,
/// `> quote`, `- list`, `[label](https://...)`) into clean, email-client-safe HTML.
pub fn markdown_to_email_html(text: &str) -> String {
    wrap_email_html(&markdown_to_html_fragment(text))
}

/// Wraps an HTML body fragment in the document (charset, base font) outgoing mails use.
pub fn wrap_email_html(fragment: &str) -> String {
    format!(
        "<!DOCTYPE html><html><head><meta charset=\"utf-8\"></head><body style=\"font-family:Inter,-apple-system,Segoe UI,sans-serif;font-size:14px;line-height:1.55;color:#1e1e2e;\">{fragment}</body></html>"
    )
}

/// `markdown_to_email_html` without the surrounding document.
pub fn markdown_to_html_fragment(text: &str) -> String {
    let mut html = String::with_capacity(text.len() * 2 + 128);

    let mut in_list = false;
    let mut in_quote = false;
    let mut para_buf: Vec<String> = Vec::new();

    let flush_para = |html: &mut String, para_buf: &mut Vec<String>| {
        if !para_buf.is_empty() {
            html.push_str("<p style=\"margin:0 0 10px 0;\">");
            html.push_str(&para_buf.join("<br/>"));
            html.push_str("</p>");
            para_buf.clear();
        }
    };

    for raw_line in text.replace("\r\n", "\n").lines() {
        let trimmed = raw_line.trim();
        if trimmed.is_empty() {
            flush_para(&mut html, &mut para_buf);
            if in_list {
                html.push_str("</ul>");
                in_list = false;
            }
            if in_quote {
                html.push_str("</blockquote>");
                in_quote = false;
            }
            continue;
        }

        if let Some(rest) = trimmed.strip_prefix("> ") {
            flush_para(&mut html, &mut para_buf);
            if in_list {
                html.push_str("</ul>");
                in_list = false;
            }
            if !in_quote {
                html.push_str("<blockquote style=\"margin:0 0 10px 0;padding:6px 12px;border-left:3px solid #8839ef;color:#5c5f77;background:#f5f7fb;\">");
                in_quote = true;
            } else {
                html.push_str("<br/>");
            }
            html.push_str(&render_inline_md(rest));
            continue;
        }
        if in_quote {
            html.push_str("</blockquote>");
            in_quote = false;
        }

        if let Some(item) = trimmed
            .strip_prefix("- ")
            .or_else(|| trimmed.strip_prefix("• "))
        {
            flush_para(&mut html, &mut para_buf);
            if !in_list {
                html.push_str("<ul style=\"margin:0 0 10px 0;padding-left:20px;\">");
                in_list = true;
            }
            html.push_str("<li>");
            html.push_str(&render_inline_md(item));
            html.push_str("</li>");
            continue;
        }
        if in_list {
            html.push_str("</ul>");
            in_list = false;
        }

        para_buf.push(render_inline_md(raw_line));
    }

    flush_para(&mut html, &mut para_buf);
    if in_list {
        html.push_str("</ul>");
    }
    if in_quote {
        html.push_str("</blockquote>");
    }
    html
}

/// Targets of the Markdown images (`![alt](target)`) of a text, in order.
pub fn markdown_image_refs(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut rest = text;
    while let Some(pos) = rest.find("![") {
        let after = &rest[pos + 2..];
        match parse_md_image(after) {
            Some((_, target, used)) => {
                out.push(target.to_string());
                rest = &after[used..];
            }
            None => rest = after,
        }
    }
    out
}

/// `alt](target)` → (alt, target, bytes consumed). Single-line only.
fn parse_md_image(after_bang_bracket: &str) -> Option<(&str, &str, usize)> {
    let close_b = after_bang_bracket.find("](")?;
    let alt = &after_bang_bracket[..close_b];
    if alt.contains('\n') {
        return None;
    }
    let tail = &after_bang_bracket[close_b + 2..];
    let close_p = tail.find(')')?;
    let target = tail[..close_p].trim();
    if target.is_empty() || target.contains('\n') {
        return None;
    }
    Some((alt, target, close_b + 2 + close_p + 1))
}

/// Replaces Markdown images by `[Bild: alt]` for the plain-text part of a mail (a local
/// path means nothing to the recipient).
pub fn strip_markdown_images(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(pos) = rest.find("![") {
        out.push_str(&rest[..pos]);
        let after = &rest[pos + 2..];
        match parse_md_image(after) {
            Some((alt, target, used)) => {
                let name = if alt.trim().is_empty() {
                    target.rsplit('/').next().unwrap_or(target)
                } else {
                    alt.trim()
                };
                out.push_str(&format!("[Bild: {name}]"));
                rest = &after[used..];
            }
            None => {
                out.push_str("![");
                rest = after;
            }
        }
    }
    out.push_str(rest);
    out
}

fn render_inline_md(input: &str) -> String {
    let mut out = String::with_capacity(input.len() + 32);
    let bytes = input.as_bytes();
    let mut i = 0;

    while i < bytes.len() {
        // Inline code: `...`
        if bytes[i] == b'`' {
            if let Some(rel) = input[i + 1..].find('`') {
                if rel > 0 {
                    out.push_str("<code style=\"font-family:JetBrains Mono,monospace;font-size:12.5px;background:#e6e9ef;padding:1px 4px;border-radius:3px;\">");
                    push_html_escaped(&mut out, &input[i + 1..i + 1 + rel]);
                    out.push_str("</code>");
                    i += rel + 2;
                    continue;
                }
            }
        }
        // Bold: **...**
        if input[i..].starts_with("**") {
            if let Some(rel) = input[i + 2..].find("**") {
                if rel > 0 {
                    out.push_str("<strong>");
                    out.push_str(&render_inline_md(&input[i + 2..i + 2 + rel]));
                    out.push_str("</strong>");
                    i += rel + 4;
                    continue;
                }
            }
        }
        // Italic: *...*
        if bytes[i] == b'*' && (i + 1 < bytes.len() && !bytes[i + 1].is_ascii_whitespace()) {
            if let Some(rel) = input[i + 1..].find('*') {
                if rel > 0 {
                    out.push_str("<em>");
                    push_html_escaped(&mut out, &input[i + 1..i + 1 + rel]);
                    out.push_str("</em>");
                    i += rel + 2;
                    continue;
                }
            }
        }
        // Image: ![alt](path or https://…) – local files are embedded when the mail is built.
        if input[i..].starts_with("![") {
            if let Some((alt, target, used)) = parse_md_image(&input[i + 2..]) {
                out.push_str("<img src=\"");
                push_html_escaped(&mut out, target);
                out.push_str("\" alt=\"");
                push_html_escaped(&mut out, alt);
                out.push_str("\" style=\"max-width:100%;height:auto;\">");
                i += 2 + used;
                continue;
            }
        }
        // Markdown link: [label](https://...)
        if bytes[i] == b'[' {
            if let Some(close_b) = input[i + 1..].find("](") {
                let after_open = i + 1 + close_b + 2;
                if let Some(close_p) = input[after_open..].find(')') {
                    let label = &input[i + 1..i + 1 + close_b];
                    let url = &input[after_open..after_open + close_p];
                    if url.starts_with("https://") || url.starts_with("http://") {
                        out.push_str("<a href=\"");
                        push_html_escaped(&mut out, url);
                        out.push_str("\">");
                        push_html_escaped(&mut out, label);
                        out.push_str("</a>");
                        i = after_open + close_p + 1;
                        continue;
                    }
                }
            }
        }

        let ch = input[i..].chars().next().unwrap_or(' ');
        push_html_escaped_char(&mut out, ch);
        i += ch.len_utf8();
    }
    out
}

pub(crate) fn push_html_escaped(out: &mut String, s: &str) {
    for ch in s.chars() {
        push_html_escaped_char(out, ch);
    }
}

fn push_html_escaped_char(out: &mut String, ch: char) {
    match ch {
        '&' => out.push_str("&amp;"),
        '<' => out.push_str("&lt;"),
        '>' => out.push_str("&gt;"),
        '"' => out.push_str("&quot;"),
        _ => out.push(ch),
    }
}

/// Counts external HTTP(S) images embedded in an HTML email (skipping 1x1 tracking pixels),
/// so the reader can show a privacy notice without leaking IP/open tracking.
pub fn count_external_images(raw_html: &str) -> usize {
    let html = truncate_utf8(raw_html, MAX_HTML_INPUT_BYTES);
    let lower = html.to_ascii_lowercase();
    let mut i = 0usize;
    let mut count = 0usize;
    while let Some(pos) = lower[i..].find("<img") {
        let abs = i + pos;
        let Some(rel_end) = html[abs..].find('>') else {
            break;
        };
        let tag = &html[abs + 4..abs + rel_end];
        if let Some(src) = extract_attr(tag, "src") {
            let s = src.trim().to_ascii_lowercase();
            if (s.starts_with("https://") || s.starts_with("http://"))
                && !is_tiny_tracking_pixel(tag)
            {
                count += 1;
            }
        }
        i = abs + rel_end + 1;
    }
    count
}

/// Declared at most icon size (`width`/`height` attributes, px), or a mere line or spacer.
fn is_inline_icon(attrs: &str) -> bool {
    let px = |name: &str| {
        extract_attr(attrs, name)
            .map(|v| v.trim().trim_end_matches("px").trim())
            .and_then(|v| v.parse::<f32>().ok())
    };
    match (px("width"), px("height")) {
        (Some(w), Some(h)) => (w <= 40.0 && h <= 40.0) || w <= 8.0 || h <= 8.0,
        (Some(d), None) | (None, Some(d)) => d <= 24.0,
        (None, None) => false,
    }
}

fn is_tiny_tracking_pixel(attrs: &str) -> bool {
    let w = extract_attr(attrs, "width").map(str::trim);
    let h = extract_attr(attrs, "height").map(str::trim);
    matches!(w, Some("0" | "1" | "0px" | "1px")) || matches!(h, Some("0" | "1" | "0px" | "1px"))
}

/// Parses an iCalendar (`.ics` / `text/calendar`) payload into a compact `MeetingInvite`.
/// Splits an ICS content line into (name with parameters, value). The separator is the first
/// ':' outside a quoted parameter value (`DTSTART;TZID="(UTC+01:00) Berlin":2026…` must not
/// split inside the quotes).
fn split_ics_line(line: &str) -> Option<(&str, &str)> {
    let mut in_quotes = false;
    let colon = line.char_indices().find_map(|(i, c)| match c {
        '"' => {
            in_quotes = !in_quotes;
            None
        }
        ':' if !in_quotes => Some(i),
        _ => None,
    })?;
    Some((&line[..colon], &line[colon + 1..]))
}

/// Value of parameter `name` in an ICS property name (`DTSTART;TZID="W. Europe":…`).
fn ics_param(key_raw: &str, name: &str) -> Option<String> {
    let mut rest = key_raw.split_once(';')?.1;
    while !rest.is_empty() {
        let (pname, after) = rest.split_once('=')?;
        let (value, next) = if let Some(quoted) = after.strip_prefix('"') {
            let end = quoted.find('"')?;
            let next = quoted[end + 1..].strip_prefix(';').unwrap_or("");
            (&quoted[..end], next)
        } else {
            after.split_once(';').unwrap_or((after, ""))
        };
        if pname.trim().eq_ignore_ascii_case(name) {
            return Some(value.trim().to_string());
        }
        rest = next;
    }
    None
}

/// One STANDARD/DAYLIGHT block of a VTIMEZONE.
#[derive(Debug, Clone)]
struct IcsTzRule {
    /// First onset, in local wall time before the switch.
    onset: chrono::NaiveDateTime,
    offset_from: i32,
    offset_to: i32,
    /// Yearly recurrence `(month, nth weekday: 1..=5 or -1..=-5, weekday, until)`.
    yearly: Option<(u32, i32, chrono::Weekday, Option<chrono::NaiveDateTime>)>,
    rdates: Vec<chrono::NaiveDateTime>,
}

#[derive(Debug, Clone)]
struct IcsTimezone {
    tzid: String,
    rules: Vec<IcsTzRule>,
}

impl IcsTimezone {
    /// UTC offset (seconds) in effect at a local wall-clock time: the rule whose latest onset
    /// at or before `t` is most recent wins.
    fn offset_at(&self, t: chrono::NaiveDateTime) -> Option<i32> {
        use chrono::Datelike;
        let mut best: Option<(chrono::NaiveDateTime, i32)> = None;
        let mut consider = |onset: chrono::NaiveDateTime, off: i32| {
            if onset <= t && best.is_none_or(|(b, _)| onset > b) {
                best = Some((onset, off));
            }
        };
        for r in &self.rules {
            consider(r.onset, r.offset_to);
            for &rd in &r.rdates {
                consider(rd, r.offset_to);
            }
            if let Some((month, nth, wd, until)) = r.yearly {
                for year in [t.year() - 1, t.year()] {
                    let Some(day) = nth_weekday_of_month(year, month, nth, wd) else {
                        continue;
                    };
                    let onset = day.and_time(r.onset.time());
                    if onset >= r.onset && until.is_none_or(|u| onset <= u) {
                        consider(onset, r.offset_to);
                    }
                }
            }
        }
        best.map(|(_, off)| off).or_else(|| {
            // Before every onset: the earliest rule's "from" offset.
            self.rules
                .iter()
                .min_by_key(|r| r.onset)
                .map(|r| r.offset_from)
        })
    }
}

fn nth_weekday_of_month(
    year: i32,
    month: u32,
    nth: i32,
    wd: chrono::Weekday,
) -> Option<chrono::NaiveDate> {
    use chrono::{Datelike, NaiveDate};
    if nth > 0 {
        let first = NaiveDate::from_ymd_opt(year, month, 1)?;
        let shift = (7 + wd.num_days_from_monday() - first.weekday().num_days_from_monday()) % 7;
        let day = 1 + shift + (nth as u32 - 1) * 7;
        NaiveDate::from_ymd_opt(year, month, day)
    } else if nth < 0 {
        let (ny, nm) = if month == 12 {
            (year + 1, 1)
        } else {
            (year, month + 1)
        };
        let last = NaiveDate::from_ymd_opt(ny, nm, 1)?.pred_opt()?;
        let shift = (7 + last.weekday().num_days_from_monday() - wd.num_days_from_monday()) % 7;
        let day = last.day() as i32 - shift as i32 - (-nth - 1) * 7;
        u32::try_from(day)
            .ok()
            .and_then(|d| NaiveDate::from_ymd_opt(year, month, d))
    } else {
        None
    }
}

/// `+0100` / `-0430` / `+010000` → seconds east of UTC.
fn parse_utc_offset(v: &str) -> Option<i32> {
    let v = v.trim();
    let (sign, digits) = match v.as_bytes().first()? {
        b'+' => (1, &v[1..]),
        b'-' => (-1, &v[1..]),
        _ => return None,
    };
    if !(digits.len() == 4 || digits.len() == 6) || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let n = |a: usize, b: usize| digits.get(a..b).and_then(|x| x.parse::<i32>().ok());
    Some(sign * (n(0, 2)? * 3600 + n(2, 4)? * 60 + n(4, 6).unwrap_or(0)))
}

fn parse_ics_naive(v: &str) -> Option<chrono::NaiveDateTime> {
    let digits: String = v.chars().filter(|c| c.is_ascii_digit()).collect();
    let n = |a: usize, b: usize| digits.get(a..b).and_then(|x| x.parse::<u32>().ok());
    chrono::NaiveDate::from_ymd_opt(n(0, 4)? as i32, n(4, 6)?, n(6, 8)?)?.and_hms_opt(
        n(8, 10).unwrap_or(0),
        n(10, 12).unwrap_or(0),
        n(12, 14).unwrap_or(0),
    )
}

/// `FREQ=YEARLY;BYMONTH=10;BYDAY=-1SU[;UNTIL=…]` → (month, nth, weekday, until).
fn parse_yearly_rrule(
    v: &str,
) -> Option<(u32, i32, chrono::Weekday, Option<chrono::NaiveDateTime>)> {
    use chrono::Weekday;
    let (mut yearly, mut month, mut byday, mut until) = (false, None, None, None);
    for part in v.split(';') {
        let (k, val) = part.split_once('=')?;
        match k.trim().to_ascii_uppercase().as_str() {
            "FREQ" => yearly = val.eq_ignore_ascii_case("YEARLY"),
            "BYMONTH" => month = val.trim().parse::<u32>().ok(),
            "BYDAY" => byday = Some(val.trim().to_ascii_uppercase()),
            "UNTIL" => until = parse_ics_naive(val),
            "INTERVAL" if val.trim() != "1" => return None,
            _ => {}
        }
    }
    let byday = byday?;
    if !yearly || byday.len() < 3 {
        return None;
    }
    let (num, wd) = byday.split_at(byday.len() - 2);
    let nth = num
        .parse::<i32>()
        .ok()
        .filter(|n| (1..=5).contains(&n.abs()))?;
    let wd = match wd {
        "MO" => Weekday::Mon,
        "TU" => Weekday::Tue,
        "WE" => Weekday::Wed,
        "TH" => Weekday::Thu,
        "FR" => Weekday::Fri,
        "SA" => Weekday::Sat,
        "SU" => Weekday::Sun,
        _ => return None,
    };
    Some((month.filter(|m| (1..=12).contains(m))?, nth, wd, until))
}

#[derive(Default)]
struct PendingTzRule {
    onset: Option<chrono::NaiveDateTime>,
    offset_from: Option<i32>,
    offset_to: Option<i32>,
    rrule: Option<String>,
    rdates: Vec<chrono::NaiveDateTime>,
}

/// Collects the VTIMEZONE definitions of an (unfolded) calendar.
fn parse_vtimezones(unfolded: &str) -> Vec<IcsTimezone> {
    let mut zones = Vec::new();
    let mut zone: Option<IcsTimezone> = None;
    let mut rule: Option<PendingTzRule> = None;
    for raw in unfolded.lines() {
        let line = raw.trim();
        let Some((key_raw, val)) = split_ics_line(line) else {
            continue;
        };
        let key = key_raw.split(';').next().unwrap_or("").to_ascii_uppercase();
        let val_up = val.trim().to_ascii_uppercase();
        match (key.as_str(), val_up.as_str()) {
            ("BEGIN", "VTIMEZONE") => {
                zone = Some(IcsTimezone {
                    tzid: String::new(),
                    rules: Vec::new(),
                })
            }
            ("END", "VTIMEZONE") => {
                if let Some(z) = zone
                    .take()
                    .filter(|z| !z.tzid.is_empty() && !z.rules.is_empty())
                {
                    zones.push(z);
                }
            }
            ("BEGIN", "STANDARD" | "DAYLIGHT") if zone.is_some() => {
                rule = Some(PendingTzRule::default())
            }
            ("END", "STANDARD" | "DAYLIGHT") => {
                if let (Some(z), Some(r)) = (zone.as_mut(), rule.take()) {
                    if let (Some(onset), Some(to)) = (r.onset, r.offset_to) {
                        z.rules.push(IcsTzRule {
                            onset,
                            offset_from: r.offset_from.unwrap_or(to),
                            offset_to: to,
                            yearly: r.rrule.as_deref().and_then(parse_yearly_rrule),
                            rdates: r.rdates,
                        });
                    }
                }
            }
            ("TZID", _) if rule.is_none() => {
                if let Some(z) = zone.as_mut() {
                    z.tzid = val.trim().trim_matches('"').to_string();
                }
            }
            ("DTSTART", _) => {
                if let Some(r) = rule.as_mut() {
                    r.onset = parse_ics_naive(val);
                }
            }
            ("TZOFFSETFROM", _) => {
                if let Some(r) = rule.as_mut() {
                    r.offset_from = parse_utc_offset(val);
                }
            }
            ("TZOFFSETTO", _) => {
                if let Some(r) = rule.as_mut() {
                    r.offset_to = parse_utc_offset(val);
                }
            }
            ("RRULE", _) => {
                if let Some(r) = rule.as_mut() {
                    r.rrule = Some(val.trim().to_string());
                }
            }
            ("RDATE", _) => {
                if let Some(r) = rule.as_mut() {
                    r.rdates.extend(val.split(',').filter_map(parse_ics_naive));
                }
            }
            _ => {}
        }
    }
    zones
}

pub fn parse_ics_invite(ics: &str) -> Option<MeetingInvite> {
    // Unfold RFC 5545 folded lines (CRLF/LF followed by space or tab)
    let unfolded = ics
        .replace("\r\n ", "")
        .replace("\r\n\t", "")
        .replace("\n ", "")
        .replace("\n\t", "");

    let mut in_vevent = false;
    let mut summary = String::new();
    let mut location = String::new();
    let mut dtstart = String::new();
    let mut dtend = String::new();
    let mut start_tzid: Option<String> = None;
    let mut end_tzid: Option<String> = None;
    let mut meeting_url: Option<String> = None;

    for raw_line in unfolded.lines() {
        let line = raw_line.trim();
        let upper = line.to_ascii_uppercase();
        if upper == "BEGIN:VEVENT" {
            in_vevent = true;
            continue;
        }
        if upper == "END:VEVENT" {
            break;
        }
        if !in_vevent {
            continue;
        }
        let Some((key_raw, val_raw)) = split_ics_line(line) else {
            continue;
        };
        let key = key_raw.split(';').next().unwrap_or("").to_ascii_uppercase();
        let val = val_raw
            .replace("\\n", " ")
            .replace("\\N", " ")
            .replace("\\,", ",")
            .replace("\\;", ";")
            .replace("\\\\", "\\")
            .trim()
            .to_string();
        match key.as_str() {
            "SUMMARY" if summary.is_empty() => summary = val,
            "LOCATION" if location.is_empty() => {
                if meeting_url.is_none() && looks_like_meeting_url(&val) {
                    meeting_url = Some(val.clone());
                }
                location = val;
            }
            "DTSTART" if dtstart.is_empty() => {
                start_tzid = ics_param(key_raw, "TZID");
                dtstart = val;
            }
            "DTEND" if dtend.is_empty() => {
                end_tzid = ics_param(key_raw, "TZID");
                dtend = val;
            }
            "URL" | "X-MICROSOFT-SKYPETEAMSMEETINGURL" if meeting_url.is_none() => {
                if val.starts_with("https://") || val.starts_with("http://") {
                    meeting_url = Some(val);
                }
            }
            "DESCRIPTION" if meeting_url.is_none() => {
                for u in extract_plain_urls(&val) {
                    if looks_like_meeting_url(&u) {
                        meeting_url = Some(u);
                        break;
                    }
                }
            }
            _ => {}
        }
    }

    if summary.is_empty() && dtstart.is_empty() {
        return None;
    }

    let zones = parse_vtimezones(&unfolded);
    let zone = |tzid: &Option<String>| {
        let tzid = tzid.as_deref()?;
        zones.iter().find(|z| z.tzid == tzid)
    };
    let when_label = format_ics_when(
        parse_ics_datetime(&dtstart, zone(&start_tzid)),
        parse_ics_datetime(&dtend, zone(&end_tzid).or(zone(&start_tzid))),
    );
    Some(MeetingInvite {
        title: if summary.is_empty() {
            t("mail.core.invite.untitled")
        } else {
            summary
        },
        when_label,
        location: if location.is_empty() {
            t("mail.core.invite.no_location")
        } else {
            location
        },
        event_id: None,
        meeting_url,
        status: EventResponseStatus::None,
    })
}

/// Host of an http(s) URL: lowercase, without userinfo (`https://bank.de@evil.io` → `evil.io`),
/// port and a leading `www.`.
fn url_host(url: &str) -> Option<String> {
    // Browsers drop tabs and line breaks anywhere in a URL before reading it.
    let url: String = url
        .chars()
        .filter(|c| !matches!(c, '\t' | '\n' | '\r'))
        .collect();
    let rest = url
        .trim()
        .split_once("://")
        .filter(|(scheme, _)| {
            scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https")
        })?
        .1;
    // Browsers read `\` like `/` here: `https://evil.io\@bank.de` goes to evil.io.
    let authority = rest.split(['/', '\\', '?', '#']).next()?;
    let host = authority.rsplit('@').next()?;
    let host = host
        .split(':')
        .next()?
        .trim_end_matches('.')
        .to_ascii_lowercase();
    let host = host.strip_prefix("www.").unwrap_or(&host).to_string();
    (!host.is_empty()).then_some(host)
}

/// If a link's visible text looks like a URL/domain that differs from where the link really
/// goes ("www.sparkasse.de" → `https://sparkasse-login.example`), returns the real host so the
/// reader can warn instead of showing the deceptive label alone.
pub fn link_label_mismatch(label: &str, url: &str) -> Option<String> {
    let real = url_host(url)?;
    let label = label.trim().trim_end_matches(['/', '.']);
    let shown = if label.contains("://") {
        url_host(label)?
    } else {
        let cand = label.split('/').next()?.to_ascii_lowercase();
        let tld = cand.rsplit('.').next()?;
        let domain_like = cand.contains('.')
            && tld.len() >= 2
            && tld.chars().all(|c| c.is_ascii_alphabetic())
            && cand
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '.');
        if !domain_like {
            return None;
        }
        cand.strip_prefix("www.").unwrap_or(&cand).to_string()
    };
    let related = real == shown
        || real.ends_with(&format!(".{shown}"))
        || shown.ends_with(&format!(".{real}"));
    (!related).then_some(real)
}

fn looks_like_meeting_url(s: &str) -> bool {
    let lower = s.to_ascii_lowercase();
    (lower.starts_with("https://") || lower.starts_with("http://"))
        && (lower.contains("teams.microsoft.com")
            || lower.contains("zoom.us")
            || lower.contains("meet.google.com")
            || lower.contains("webex.com")
            || lower.contains("jitsi"))
}

/// Parses an ICS DATE / DATE-TIME value into a local date and optional time. UTC values
/// (`…Z`) and times with a TZID whose VTIMEZONE is in the invite are converted to local time;
/// floating times (and unknown zones) are shown as written.
fn parse_ics_datetime(
    raw: &str,
    zone: Option<&IcsTimezone>,
) -> Option<(chrono::NaiveDate, Option<chrono::NaiveTime>)> {
    use chrono::{Duration, Local, NaiveDate, NaiveTime, TimeZone, Utc};
    let raw = raw.trim();
    let digits: String = raw.chars().filter(|c| c.is_ascii_digit()).collect();
    let num = |a: usize, b: usize| digits.get(a..b)?.parse::<u32>().ok();
    let date = NaiveDate::from_ymd_opt(num(0, 4)? as i32, num(4, 6)?, num(6, 8)?)?;
    if digits.len() < 12 {
        return Some((date, None));
    }
    let time = NaiveTime::from_hms_opt(num(8, 10)?, num(10, 12)?, num(12, 14).unwrap_or(0))?;
    let wall = date.and_time(time);
    let utc = if raw.ends_with('Z') || raw.ends_with('z') {
        Some(wall)
    } else {
        zone.and_then(|z| z.offset_at(wall))
            .map(|off| wall - Duration::seconds(i64::from(off)))
    };
    match utc {
        Some(utc) => {
            let local = Utc
                .from_utc_datetime(&utc)
                .with_timezone(&Local)
                .naive_local();
            Some((local.date(), Some(local.time())))
        }
        None => Some((date, Some(time))),
    }
}

type IcsWhen = Option<(chrono::NaiveDate, Option<chrono::NaiveTime>)>;

fn format_ics_when(start: IcsWhen, end: IcsWhen) -> String {
    use chrono::Timelike;
    let d = crate::model::format_display_date;
    let tm = |time: chrono::NaiveTime| format_time(time.hour(), time.minute());
    match (start, end) {
        (Some((d1, Some(t1))), Some((d2, Some(t2)))) if d1 == d2 => {
            format!("{} · {} – {}", d(d1), tm(t1), tm(t2))
        }
        (Some((d1, Some(t1))), Some((d2, Some(t2)))) => {
            format!("{} {} – {} {}", d(d1), tm(t1), d(d2), tm(t2))
        }
        (Some((d1, Some(t1))), _) => format!("{} · {}", d(d1), tm(t1)),
        // All-day: DTEND is exclusive.
        (Some((d1, None)), Some((d2, None))) if d2.pred_opt().is_some_and(|last| last > d1) => {
            format!(
                "{} – {} · {}",
                d(d1),
                d(d2.pred_opt().unwrap_or(d2)),
                t("mail.core.date.all_day")
            )
        }
        (Some((d1, None)), _) => format!("{} · {}", d(d1), t("mail.core.date.all_day")),
        _ => t("mail.core.invite.event"),
    }
}

/// Produces a standalone UTF-8 HTML document with `<script>` stripped for safe viewing via "Browser".
pub fn sanitize_html_for_browser(subject: &str, raw_html: &str) -> String {
    let mut cleaned = String::with_capacity(raw_html.len() + 256);
    let lower = raw_html.to_ascii_lowercase();
    let mut i = 0usize;
    while i < raw_html.len() {
        if let Some(start) = lower[i..].find("<script") {
            cleaned.push_str(&raw_html[i..i + start]);
            let after_start = i + start;
            if let Some(end) = lower[after_start..].find("</script>") {
                i = after_start + end + "</script>".len();
            } else {
                break;
            }
        } else {
            cleaned.push_str(&raw_html[i..]);
            break;
        }
    }

    let cleaned = neutralize_meta_refresh(&cleaned);

    let safe_title = subject
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;");

    // The tag stripping above is best effort only. The real protection is this prologue,
    // which comes before any mail content:
    // - The BOM forces UTF-8. The body was already decoded to UTF-8, so a leftover
    //   `<meta charset="iso-8859-1">` would otherwise garble umlauts.
    // - The CSP forbids every script: inline, `on*=` handlers, `javascript:` URLs, plus frames,
    //   forms, plugins and `<base>`. Images stay allowed, because loading them is what the user
    //   asked for by opening the mail in the browser.
    let prologue = "\u{FEFF}<!DOCTYPE html><meta charset=\"utf-8\"><meta http-equiv=\"Content-Security-Policy\" content=\"default-src 'none'; img-src * data: cid:; style-src * 'unsafe-inline'; font-src * data:; base-uri 'none'; form-action 'none'\"><meta name=\"referrer\" content=\"no-referrer\">";
    if lower.contains("<html") {
        format!("{prologue}\n<!-- VEXEL Mail Preview: {safe_title} -->\n{cleaned}")
    } else {
        format!(
            "{prologue}<html><head><title>{safe_title}</title><style>body{{font-family:Inter,system-ui,sans-serif;max-width:780px;margin:24px auto;padding:0 18px;line-height:1.55;color:#1e1e2e;background:#eff1f5;}}</style></head><body>{cleaned}</body></html>"
        )
    }
}

/// Disables `<meta http-equiv="refresh">` redirects (CSP does not cover them).
fn neutralize_meta_refresh(html: &str) -> String {
    let lower = html.to_ascii_lowercase();
    let mut out = String::with_capacity(html.len());
    let mut i = 0;
    while let Some(pos) = lower[i..].find("http-equiv") {
        let at = i + pos;
        let tail = lower[at + "http-equiv".len()..].trim_start();
        let tail = tail.strip_prefix('=').unwrap_or(tail).trim_start();
        let tail = tail.trim_start_matches(['"', '\'']);
        out.push_str(&html[i..at]);
        if tail.starts_with("refresh") {
            out.push_str("data-blocked");
        } else {
            out.push_str(&html[at..at + "http-equiv".len()]);
        }
        i = at + "http-equiv".len();
    }
    out.push_str(&html[i..]);
    out
}

fn is_void_element(name: &str) -> bool {
    matches!(
        name,
        "img"
            | "br"
            | "hr"
            | "meta"
            | "link"
            | "input"
            | "wbr"
            | "area"
            | "col"
            | "source"
            | "base"
            | "embed"
            | "param"
            | "track"
    )
}

/// Whether a skipped element with an optional end tag (`td`, `li`, `p`, …) ended implicitly
/// at the tag `name`: a sibling start tag, or the end of an enclosing container.
fn skip_ended_implicitly(skipped: &str, depth: usize, name: &str, is_closing: bool) -> bool {
    let closes_parent = |parents: &[&str]| is_closing && parents.contains(&name);
    match skipped {
        "td" | "th" => {
            (!is_closing && depth == 1 && matches!(name, "td" | "th" | "tr"))
                || closes_parent(&["tr", "tbody", "thead", "tfoot", "table", "body", "html"])
        }
        "tr" => {
            (!is_closing && depth == 1 && name == "tr")
                || closes_parent(&["tbody", "thead", "tfoot", "table", "body", "html"])
        }
        "li" => {
            (!is_closing && depth == 1 && name == "li")
                || closes_parent(&["ul", "ol", "body", "html"])
        }
        "option" => (!is_closing && depth == 1 && name == "option") || closes_parent(&["select"]),
        "p" => {
            (!is_closing
                && matches!(
                    name,
                    "p" | "div"
                        | "table"
                        | "ul"
                        | "ol"
                        | "h1"
                        | "h2"
                        | "h3"
                        | "h4"
                        | "h5"
                        | "h6"
                        | "blockquote"
                        | "pre"
                        | "hr"
                ))
                || closes_parent(&["div", "td", "th", "li", "body", "html", "blockquote"])
        }
        _ => false,
    }
}

/// Finds the `>` closing a tag that starts at `i`, remembering the result: for a body with
/// many `<` but no later `>` the naive per-`<` scan to the end of the input was quadratic.
#[derive(Default)]
pub(crate) struct NextGt {
    /// Absolute position of the last `>` found, or `usize::MAX` if none is left.
    pos: Option<usize>,
}

impl NextGt {
    /// Returns the offset of the next `>` relative to `i`.
    pub(crate) fn find(&mut self, html: &str, i: usize) -> Option<usize> {
        match self.pos {
            Some(usize::MAX) => return None,
            Some(p) if p > i => return Some(p - i),
            _ => {}
        }
        match html[i..].find('>') {
            Some(rel) => {
                self.pos = Some(i + rel);
                Some(rel)
            }
            None => {
                self.pos = Some(usize::MAX);
                None
            }
        }
    }
}

/// Finds the `-->` ending a comment, remembering when none is left: a body full of comments
/// that are never closed made every one of them search the whole rest of the input.
#[derive(Default)]
pub(crate) struct CommentEnd {
    none_left: bool,
}

impl CommentEnd {
    /// Length of the comment starting at `i` (`<!--` up to and including its `-->`).
    pub(crate) fn find(&mut self, html: &str, i: usize) -> Option<usize> {
        if self.none_left {
            return None;
        }
        match html.get(i + 4..).and_then(|rest| rest.find("-->")) {
            Some(end) => Some(4 + end + 3),
            None => {
                self.none_left = true;
                None
            }
        }
    }
}

fn push_block(out: &mut Vec<RichBlock>, block: RichBlock) {
    if out.len() >= MAX_BLOCKS {
        return;
    }
    // Avoid consecutive duplicate dividers or identical consecutive links
    if matches!(block, RichBlock::Divider) && matches!(out.last(), Some(RichBlock::Divider)) {
        return;
    }
    if let RichBlock::Link { ref url, .. } = block {
        if let Some(RichBlock::Link { url: prev_url, .. }) = out.last() {
            if prev_url == url {
                return;
            }
        }
    }
    // Merge adjacent Quote chunks of identical depth up to MAX_CHUNK_BYTES so multi-paragraph
    // replies render as cohesive panels rather than tiny fragmented boxes.
    if let RichBlock::Quote {
        depth,
        text: ref new_text,
    } = block
    {
        if let Some(RichBlock::Quote {
            depth: prev_depth,
            text: prev_text,
        }) = out.last_mut()
        {
            if *prev_depth == depth && prev_text.len() + new_text.len() + 2 <= MAX_CHUNK_BYTES {
                prev_text.push_str("\n\n");
                prev_text.push_str(new_text);
                return;
            }
        }
    }
    out.push(block);
}

/// Detects Outlook / OWA / Word-HTML reply/forward header divs whose following sibling blocks
/// all belong to the quoted message thread.
fn is_outlook_tail_quote_div(attrs: &str) -> bool {
    if let Some(id) = extract_attr(attrs, "id") {
        let lower = id.to_ascii_lowercase();
        if lower == "divrplyfwdmsg"
            || lower == "x_divrplyfwdmsg"
            || lower == "mail-editor-reference-message-container"
            || lower == "x_mail-editor-reference-message-container"
        {
            return true;
        }
    }
    if let Some(class) = extract_attr(attrs, "class") {
        let lower = class.to_ascii_lowercase();
        if lower.contains("outlookmessageheader") {
            return true;
        }
    }
    if let Some(style) = extract_attr(attrs, "style") {
        let compact: String = style
            .chars()
            .filter(|c| !c.is_whitespace())
            .map(|c| c.to_ascii_lowercase())
            .collect();
        // Classic Outlook Word-HTML reply header bar:
        // `border:none;border-top:solid #E1E1E1 1.0pt;padding:3.0pt 0cm 0cm 0cm`
        if compact.contains("border-top:solid") && compact.contains("padding:3.0pt") {
            return true;
        }
    }
    false
}

/// Detects wrapper `<div>`s used by Gmail, Yahoo, Apple Mail, Thunderbird, Fastmail, and
/// Outlook inline quotes (`border-left:solid ...`).
fn is_quote_container_div(attrs: &str) -> bool {
    if let Some(class) = extract_attr(attrs, "class") {
        let lower = class.to_ascii_lowercase();
        if lower.contains("gmail_quote")
            || lower.contains("yahoo_quoted")
            || lower.contains("protonmail_quote")
            || lower.contains("moz-cite-prefix")
        {
            return true;
        }
    }
    if let Some(style) = extract_attr(attrs, "style") {
        let compact: String = style
            .chars()
            .filter(|c| !c.is_whitespace())
            .map(|c| c.to_ascii_lowercase())
            .collect();
        if compact.contains("border-left:")
            && !compact.contains("border-left:none")
            && !compact.contains("border-left:0")
        {
            return true;
        }
    }
    false
}

/// Detects text-level reply/forward header blocks (German & English) inside Outlook/Thunderbird mails.
fn is_reply_header_block(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    if lower.contains("-----ursprüngliche nachricht-----")
        || lower.contains("-----original message-----")
        || lower.contains("-----weitergeleitete nachricht-----")
        || lower.contains("-----forwarded message-----")
        || lower.contains("begin forwarded message:")
        || lower.contains("anfang der weitergeleiteten nachricht:")
    {
        return true;
    }
    let has_from = lower.starts_with("von:")
        || lower.starts_with("from:")
        || lower.contains("\nvon:")
        || lower.contains("\nfrom:");
    let has_date_or_subj = lower.contains("gesendet:")
        || lower.contains("sent:")
        || lower.contains("betreff:")
        || lower.contains("subject:")
        || lower.contains("datum:");
    has_from && has_date_or_subj
}

fn strip_leading_gt_quote(text: &str) -> Option<(u8, String)> {
    let lines: Vec<&str> = text.lines().filter(|l| !l.trim().is_empty()).collect();
    if lines.is_empty() || !lines.iter().all(|l| l.trim_start().starts_with('>')) {
        return None;
    }
    let depth = lines[0]
        .trim_start()
        .chars()
        .take_while(|&c| c == '>')
        .count()
        .clamp(1, 3) as u8;
    let stripped = lines
        .into_iter()
        .map(|l| l.trim_start().trim_start_matches('>').trim_start())
        .collect::<Vec<_>>()
        .join("\n");
    if stripped.trim().is_empty() {
        None
    } else {
        Some((depth, stripped))
    }
}

fn extract_attr<'a>(attrs: &'a str, name: &str) -> Option<&'a str> {
    let lower = attrs.to_ascii_lowercase();
    let mut search_from = 0usize;
    while let Some(pos) = lower[search_from..].find(name) {
        let abs = search_from + pos;
        let before_ok = abs == 0
            || attrs.as_bytes()[abs - 1].is_ascii_whitespace()
            || attrs.as_bytes()[abs - 1] == b'"'
            || attrs.as_bytes()[abs - 1] == b'\'';
        let after = abs + name.len();
        if before_ok {
            let rest = attrs[after..].trim_start();
            if let Some(after_eq) = rest.strip_prefix('=') {
                let val_start = after_eq.trim_start();
                if let Some(quoted) = val_start.strip_prefix('"') {
                    return quoted.split('"').next();
                } else if let Some(quoted) = val_start.strip_prefix('\'') {
                    return quoted.split('\'').next();
                } else {
                    return val_start.split_whitespace().next();
                }
            }
        }
        search_from = after;
    }
    None
}

fn has_hidden_style(attrs: &str) -> bool {
    let Some(style) = extract_attr(attrs, "style") else {
        return false;
    };
    let compact: String = style
        .chars()
        .filter(|c| !c.is_whitespace())
        .map(|c| c.to_ascii_lowercase())
        .collect();
    compact.contains("display:none")
        || compact.contains("visibility:hidden")
        || compact.contains("max-height:0")
        || compact.contains("font-size:0px")
        || compact.contains("font-size:0;")
        || compact.ends_with("font-size:0")
        || compact.contains("opacity:0;")
}

fn extract_plain_urls(text: &str) -> Vec<String> {
    let mut urls = Vec::new();
    for token in text.split_whitespace() {
        let cleaned = token
            .trim_matches(|c: char| matches!(c, '<' | '>' | '(' | ')' | '[' | ']' | '"' | '\''))
            .trim_end_matches(['.', ',', ';', ':', '!', '?']);
        if (cleaned.starts_with("https://") || cleaned.starts_with("http://"))
            && cleaned.len() > 10
            && !urls.iter().any(|u| u == cleaned)
        {
            urls.push(cleaned.to_string());
        }
    }
    urls
}

fn shorten_url_label(url: &str) -> String {
    let stripped = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"))
        .or_else(|| url.strip_prefix("mailto:"))
        .unwrap_or(url);
    if stripped.chars().count() <= 58 {
        stripped.to_string()
    } else {
        let prefix: String = stripped.chars().take(55).collect();
        format!("{prefix}…")
    }
}

fn is_invisible_padding_char(ch: char) -> bool {
    matches!(
        ch,
        '\u{00AD}' | '\u{034F}' | '\u{200B}' | '\u{200C}' | '\u{200D}' | '\u{2060}' | '\u{FEFF}'
    )
}

fn decode_entity(entity: &str) -> Option<char> {
    match entity {
        "amp" => Some('&'),
        "lt" => Some('<'),
        "gt" => Some('>'),
        "quot" => Some('"'),
        "apos" | "#39" => Some('\''),
        "bdquo" => Some('„'),
        "ldquo" => Some('“'),
        "rdquo" => Some('”'),
        "lsquo" => Some('‘'),
        "rsquo" => Some('’'),
        "sbquo" => Some('‚'),
        "laquo" => Some('«'),
        "raquo" => Some('»'),
        "lsaquo" => Some('‹'),
        "rsaquo" => Some('›'),
        "nbsp" | "ensp" | "emsp" | "thinsp" => Some(' '),
        "ndash" => Some('–'),
        "mdash" => Some('—'),
        "hellip" => Some('…'),
        "bull" => Some('•'),
        "middot" => Some('·'),
        "copy" => Some('©'),
        "reg" => Some('®'),
        "trade" => Some('™'),
        "euro" => Some('€'),
        "times" => Some('×'),
        "sect" => Some('§'),
        "deg" => Some('°'),
        "plusmn" => Some('±'),
        "rarr" => Some('→'),
        "larr" => Some('←'),
        "auml" => Some('ä'),
        "ouml" => Some('ö'),
        "uuml" => Some('ü'),
        "Auml" => Some('Ä'),
        "Ouml" => Some('Ö'),
        "Uuml" => Some('Ü'),
        "szlig" => Some('ß'),
        "zwnj" | "zwj" | "shy" => Some('\u{200B}'),
        _ if entity.starts_with('#') => decode_numeric_entity(entity),
        _ => None,
    }
}

fn decode_entities_in_str(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'&' {
            if let Some(semi) = find_entity_end(&s[i..]) {
                if let Some(c) = decode_entity(&s[i + 1..i + semi]) {
                    if !is_invisible_padding_char(c) {
                        out.push(c);
                    }
                    i += semi + 1;
                    continue;
                }
            }
        }
        let ch = s[i..].chars().next().unwrap_or(' ');
        if !is_invisible_padding_char(ch) {
            out.push(ch);
        }
        i += ch.len_utf8();
    }
    out
}

fn clean_inline_text(raw: &str) -> String {
    let mut lines = Vec::new();
    for line in raw.lines() {
        let collapsed: String = line.split_whitespace().collect::<Vec<_>>().join(" ");
        if !collapsed.is_empty() {
            lines.push(collapsed);
        }
    }
    lines.join("\n")
}

fn clean_pre_text(raw: &str) -> String {
    raw.replace("\r\n", "\n")
        .replace('\r', "\n")
        .trim_matches('\n')
        .to_string()
}

pub(crate) fn truncate_utf8(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

fn split_chunks(text: &str, max_bytes: usize) -> Vec<String> {
    if text.len() <= max_bytes {
        return vec![text.to_string()];
    }
    let mut out = Vec::new();
    let mut buf = String::new();
    for line in text.lines() {
        if !buf.is_empty() && buf.len() + line.len() + 1 > max_bytes {
            out.push(std::mem::take(&mut buf));
        }
        if line.len() <= max_bytes {
            if !buf.is_empty() {
                buf.push('\n');
            }
            buf.push_str(line);
        } else {
            for word in line.split_whitespace() {
                if !buf.is_empty() && buf.len() + word.len() + 1 > max_bytes {
                    out.push(std::mem::take(&mut buf));
                }
                if !buf.is_empty() {
                    buf.push(' ');
                }
                buf.push_str(word);
            }
        }
    }
    if !buf.is_empty() {
        out.push(buf);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn block_texts(blocks: &[RichBlock]) -> String {
        format!("{blocks:?}")
    }

    #[test]
    fn quoted_flags_cover_links_images_and_tables_inside_quotes() {
        let html = r#"<p>Antwort mit <a href="https://example.org/neu">Link</a>.</p>
            <blockquote><p>Zitat mit <a href="https://example.org/alt">Link</a>.</p>
            <img src="https://example.org/bild.png" width="300" height="200" alt="Bild">
            <table><tr><td>Menge</td><td>200</td></tr></table></blockquote>
            <p>Nachsatz</p>"#;
        let (blocks, quoted) = parse_message_blocks_quoted(Some(html), "");
        assert_eq!(blocks.len(), quoted.len());
        let flag_of = |wanted: &dyn Fn(&RichBlock) -> bool| {
            let i = blocks.iter().position(wanted).expect("block");
            quoted[i]
        };
        assert!(!flag_of(
            &|b| matches!(b, RichBlock::Paragraph { text, .. } if text.starts_with("Antwort"))
        ));
        assert!(!flag_of(
            &|b| matches!(b, RichBlock::Link { url, .. } if url.ends_with("/neu"))
        ));
        assert!(flag_of(&|b| matches!(b, RichBlock::Quote { .. })));
        assert!(flag_of(
            &|b| matches!(b, RichBlock::Link { url, .. } if url.ends_with("/alt"))
        ));
        assert!(flag_of(&|b| matches!(b, RichBlock::Image { .. })));
        assert!(flag_of(&|b| matches!(b, RichBlock::TableRow { .. })));
        assert!(!flag_of(
            &|b| matches!(b, RichBlock::Paragraph { text, .. } if text == "Nachsatz")
        ));

        // Below an Outlook header everything is the quoted mail, also the header's own link.
        let outlook = r#"<p>Danke.</p><p><b>Von:</b> Erika Mustermann &lt;<a href="mailto:erika@example.org">erika@example.org</a>&gt;<br>
            <b>Gesendet:</b> Donnerstag, 12. März 2026 14:07<br><b>Betreff:</b> Angebot</p>
            <p>Text der alten Mail</p><pre>Code der alten Mail</pre>"#;
        let (blocks, quoted) = parse_message_blocks_quoted(Some(outlook), "");
        let first_quote = blocks
            .iter()
            .position(|b| matches!(b, RichBlock::Quote { .. }))
            .unwrap();
        assert!(
            quoted[first_quote..].iter().all(|q| *q),
            "{blocks:?} {quoted:?}"
        );
        assert!(quoted[..first_quote].iter().all(|q| !*q));
        assert!(blocks[first_quote..]
            .iter()
            .any(|b| matches!(b, RichBlock::Link { .. })));
        assert!(matches!(blocks.last(), Some(RichBlock::Code { .. })));

        // Plain text: only the quote blocks themselves.
        let (blocks, quoted) = parse_message_blocks_quoted(None, "Ja.\n\n> Kommst du?\n");
        assert_eq!(blocks.len(), 2);
        assert_eq!(quoted, [false, true]);
    }

    #[test]
    fn unterminated_comments_do_not_make_parsing_quadratic() {
        let mut html = "<!-- x >".repeat(MAX_HTML_INPUT_BYTES / 8 - 16);
        html.push_str("<p>Ende</p>");
        let started = std::time::Instant::now();
        let dbg = block_texts(&parse_html_blocks(&html));
        assert!(dbg.contains("Ende"), "{dbg}");
        assert!(
            started.elapsed() < std::time::Duration::from_secs(5),
            "took {:?}",
            started.elapsed()
        );
        // A closed comment after unclosed-looking ones is still skipped as a whole.
        let dbg = block_texts(&parse_html_blocks("<!-- a > b --><p>Sichtbar</p>"));
        assert!(dbg.contains("Sichtbar") && !dbg.contains(" b "), "{dbg}");
    }

    #[test]
    fn a_shortened_plain_text_mail_says_so() {
        let short = parse_plain_blocks("Hallo\n\nWelt");
        assert!(!block_texts(&short).contains("gekürzt"));
        let last_is_note = |blocks: &[RichBlock]| matches!(blocks.last(), Some(RichBlock::Paragraph { text, .. }) if text.contains("gekürzt"));
        // More text than the reader takes in.
        let long = "Ein Satz mit etwas Text.\n".repeat(MAX_PLAIN_INPUT_BYTES / 20);
        assert!(last_is_note(&parse_plain_blocks(&long)));
        // More paragraphs than the reader shows.
        let many = "Absatz\n\n".repeat(MAX_BLOCKS + 50);
        let blocks = parse_plain_blocks(&many);
        assert_eq!(blocks.len(), MAX_BLOCKS + 1);
        assert!(last_is_note(&blocks));
    }

    #[test]
    fn hidden_tracking_pixel_does_not_swallow_rest_of_mail() {
        let html = r#"<p>Hallo</p><img src="https://t.example/p.gif" width=1 height=1 style="display:none"><p>Wichtiger Inhalt</p>"#;
        let dbg = block_texts(&parse_html_blocks(html));
        assert!(dbg.contains("Wichtiger Inhalt"), "{dbg}");
    }

    #[test]
    fn hidden_cell_without_end_tag_ends_at_next_cell() {
        let html = r#"<table><tr><td style="display:none">preheader<td>Sichtbar</td></tr></table><p>Danach</p>"#;
        let dbg = block_texts(&parse_html_blocks(html));
        assert!(dbg.contains("Sichtbar"), "{dbg}");
        assert!(dbg.contains("Danach"), "{dbg}");
        assert!(!dbg.contains("preheader"), "{dbg}");
    }

    #[test]
    fn unterminated_comment_keeps_following_content() {
        let dbg = block_texts(&parse_html_blocks("<p>Start</p><!-- kaputt <p>Rest</p>"));
        assert!(dbg.contains("Rest"), "{dbg}");
    }

    #[test]
    fn many_lt_and_amp_without_terminators_stay_fast() {
        let body = "a<b &c ".repeat(200_000);
        let t = std::time::Instant::now();
        let _ = crate::mime::html_to_reader_text(&body);
        let _ = parse_html_blocks(&body);
        assert!(
            t.elapsed() < std::time::Duration::from_secs(3),
            "{:?}",
            t.elapsed()
        );
    }

    #[test]
    fn numeric_entities_refuse_control_chars() {
        assert_eq!(decode_numeric_entity("#0"), None);
        assert_eq!(decode_numeric_entity("#x1b"), None);
        assert_eq!(decode_numeric_entity("#228"), Some('ä'));
        assert_eq!(decode_numeric_entity("#x1F600"), Some('😀'));
        assert_eq!(decode_numeric_entity("#x+1"), None);
    }

    #[test]
    fn browser_preview_forces_utf8_csp_and_blocks_refresh() {
        let html = r#"<html><head><meta charset="iso-8859-1"><meta http-equiv="Refresh" content="0;url=https://evil.example"></head><body><img src=x onerror=alert(1)>Grüße</body></html>"#;
        let out = sanitize_html_for_browser("Test", html);
        assert!(out.starts_with('\u{FEFF}'));
        let csp = out.find("Content-Security-Policy").unwrap();
        assert!(csp < out.find("<img").unwrap());
        assert!(out.contains("default-src 'none'"));
        assert!(!out.to_ascii_lowercase().contains("http-equiv=\"refresh\""));
        assert!(out.contains("Grüße"));
    }

    #[test]
    fn parses_headings_quotes_lists_tables_links_and_strips_hidden_preheader() {
        let html = r#"
            <html><head><style>.x{color:red}</style></head><body>
              <div style="display: none; max-height: 0;">Invisible Preheader Spam</div>
              <h1>Bestellung #42</h1>
              <p>Hallo <b>Jonas</b>, dein Paket ist unterwegs.</p>
              <blockquote>Vorherige Nachricht vom Support</blockquote>
              <ul><li>Item A</li><li>Item B</li></ul>
              <table>
                <tr><td>Artikel</td><td>Preis</td></tr>
                <tr><td>ThinkPad Dock</td><td>199,00 &euro;</td></tr>
              </table>
              <p><a href="https://example.org/track?id=42&amp;lang=de">Sendung verfolgen</a></p>
              <hr/>
              <script>evil()</script>
            </body></html>
        "#;

        let blocks = parse_html_blocks(html);
        assert!(!blocks
            .iter()
            .any(|b| format!("{b:?}").contains("Preheader")));
        assert!(!blocks.iter().any(|b| format!("{b:?}").contains("evil")));

        assert!(blocks.contains(&RichBlock::Heading {
            level: 1,
            text: "Bestellung #42".into()
        }));
        assert!(blocks.contains(&RichBlock::Quote {
            depth: 1,
            text: "Vorherige Nachricht vom Support".into()
        }));
        assert!(blocks.contains(&RichBlock::ListItem {
            text: "Item A".into()
        }));
        assert!(blocks.contains(&RichBlock::TableRow {
            cells: vec!["ThinkPad Dock".into(), "199,00 €".into()]
        }));
        assert!(blocks.contains(&RichBlock::Link {
            label: "Sendung verfolgen".into(),
            url: "https://example.org/track?id=42&lang=de".into()
        }));
        assert!(blocks.contains(&RichBlock::Divider));
    }

    #[test]
    fn parses_plain_text_quotes_and_urls() {
        let plain = "Moin!\n\n> Zitierter Text\n\nSchau mal auf https://vexel-os.org/docs vorbei.";
        let blocks = parse_plain_blocks(plain);
        assert!(blocks.contains(&RichBlock::Quote {
            depth: 1,
            text: "Zitierter Text".into()
        }));
        assert!(blocks.iter().any(|b| matches!(
            b,
            RichBlock::Link { url, .. } if url == "https://vexel-os.org/docs"
        )));
    }

    #[test]
    fn parses_outlook_and_gmail_html_quotes_and_typographic_entities() {
        let outlook_html = r#"
            <html><body>
              <div class="elementToProof">Passt perfekt, &bdquo;Danke&ldquo;!</div>
              <div id="appendonsend"></div>
              <hr/>
              <div id="divRplyFwdMsg">
                <b>Von:</b> Kathrin &lt;k@firma.example&gt;<br/>
                <b>Gesendet:</b> Freitag, 18. Dezember 2026 10:15<br/>
                <b>Betreff:</b> Teams-Meeting
              </div>
              <div>
                <p class="MsoNormal">Hattest du seinerzeit nicht Teams eingerichtet?</p>
                <div style="border:none;border-top:solid #E1E1E1 1.0pt;padding:3.0pt 0cm 0cm 0cm">
                  <p><b>Von:</b> Jonas<br/><b>Gesendet:</b> Donnerstag</p>
                </div>
                <p>Alte Antwort von gestern.</p>
              </div>
            </body></html>
        "#;
        let blocks = parse_html_blocks(outlook_html);
        assert!(blocks.iter().any(|b| matches!(
            b,
            RichBlock::Paragraph { text, .. } if text == "Passt perfekt, „Danke“!"
        )));
        assert!(blocks.iter().any(|b| matches!(
            b,
            RichBlock::Quote { depth: 1, text } if text.contains("Hattest du seinerzeit")
        )));
        assert!(blocks.iter().any(|b| matches!(
            b,
            RichBlock::Quote { depth: 2, text } if text.contains("Alte Antwort von gestern")
        )));

        let plain_mixed = "Am 18.12. schrieb Max:\n> Zeile eins\n> Zeile zwei\n\nMeine Antwort";
        let pblocks = parse_plain_blocks(plain_mixed);
        assert!(pblocks.iter().any(|b| matches!(
            b,
            RichBlock::Quote { depth: 1, text } if text.contains("Zeile eins") && text.contains("Zeile zwei")
        )));
    }

    #[test]
    fn table_cells_keep_block_breaks_and_nested_tables_keep_outer_cells() {
        let html = "<table><tr><td><p>Max Mustermann</p><p>Hauptstraße 1</p></td></tr></table>";
        let blocks = parse_html_blocks(html);
        let text = format!("{blocks:?}");
        assert!(!text.contains("MustermannHauptstraße"), "{text}");
        assert!(
            text.contains("Max Mustermann") && text.contains("Hauptstraße 1"),
            "{text}"
        );

        let nested = "<table><tr><td>Außen links</td><td><table><tr><td>Innen A</td><td>Innen B</td></tr></table></td></tr></table>";
        let text = format!("{:?}", parse_html_blocks(nested));
        assert!(text.contains("Außen links"), "outer cell lost: {text}");
        assert!(
            text.contains("Innen A") && text.contains("Innen B"),
            "{text}"
        );
    }

    #[test]
    fn plain_rule_lines_only_quote_before_reply_headers() {
        let sig = "Hallo\n\n--------------------\nFirma GmbH\nTel 123\n";
        assert!(
            !parse_plain_blocks(sig)
                .iter()
                .any(|b| matches!(b, RichBlock::Quote { .. })),
            "a signature divider must not quote the rest"
        );
        let reply = "Danke!\n\n________________________________\nVon: Max <m@x.de>\nGesendet: Montag\nBetreff: Test\n\nAlter Text\n";
        assert!(parse_plain_blocks(reply)
            .iter()
            .any(|b| matches!(b, RichBlock::Quote { .. })));
    }

    #[test]
    fn deceptive_link_labels_are_detected() {
        assert_eq!(
            link_label_mismatch("www.sparkasse.de", "https://sparkasse-login.example/x"),
            Some("sparkasse-login.example".into())
        );
        // A backslash ends the host for a browser, so this goes to evil.io, not bank.de.
        assert_eq!(
            link_label_mismatch("bank.de", "https://evil.io\\@bank.de/login"),
            Some("evil.io".into())
        );
        assert_eq!(
            link_label_mismatch("bank.de", "https://evil.io\t\\@bank.de"),
            Some("evil.io".into())
        );
        assert_eq!(
            link_label_mismatch("https://paypal.com", "https://paypal.com@evil.io/"),
            Some("evil.io".into())
        );
        assert_eq!(
            link_label_mismatch("paypal.com", "https://www.paypal.com/de"),
            None
        );
        assert_eq!(link_label_mismatch("Hier klicken", "https://evil.io"), None);
        assert_eq!(
            link_label_mismatch("login.paypal.com", "https://paypal.com"),
            None
        );
        assert_eq!(
            link_label_mismatch("paypal.com", "https://paypal.com.evil.io"),
            Some("paypal.com.evil.io".into())
        );
    }

    #[test]
    fn parses_ics_invite_and_counts_external_images() {
        let ics = "BEGIN:VCALENDAR\r\nBEGIN:VEVENT\r\nSUMMARY:Weekly Sync\r\nDTSTART:20261220T090000Z\r\nDTEND:20261220T094500Z\r\nLOCATION:Raum 4\r\nX-MICROSOFT-SKYPETEAMSMEETINGURL:https://teams.microsoft.com/l/meetup-join/abc\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n";
        let inv = parse_ics_invite(ics).unwrap();
        assert_eq!(inv.title, "Weekly Sync");
        assert_eq!(inv.location, "Raum 4");
        // UTC times are shown in local time.
        let local = |h: u32, m: u32| {
            use chrono::TimeZone;
            chrono::Utc
                .with_ymd_and_hms(2026, 12, 20, h, m, 0)
                .unwrap()
                .with_timezone(&chrono::Local)
        };
        assert_eq!(
            inv.when_label,
            format!(
                "{} · {} – {}",
                local(9, 0).format("%d.%m.%Y"),
                local(9, 0).format("%H:%M"),
                local(9, 45).format("%H:%M")
            )
        );
        let tz = "BEGIN:VEVENT\r\nSUMMARY:x\r\nDTSTART;TZID=\"(UTC+01:00) Berlin\":20261220T100000\r\nDTEND;TZID=\"(UTC+01:00) Berlin\":20261220T104500\r\nEND:VEVENT\r\n";
        assert_eq!(
            parse_ics_invite(tz).unwrap().when_label,
            "20.12.2026 · 10:00 – 10:45"
        );
        // TZID with its VTIMEZONE (as Outlook sends it): converted via the zone's rules.
        let vtz = |tzid: &str, std: &str, dst: &str, start: &str| {
            format!(
                "BEGIN:VCALENDAR\r\nBEGIN:VTIMEZONE\r\nTZID:{tzid}\r\n\
                 BEGIN:STANDARD\r\nDTSTART:16010101T030000\r\nTZOFFSETFROM:{dst}\r\nTZOFFSETTO:{std}\r\n\
                 RRULE:FREQ=YEARLY;BYDAY=-1SU;BYMONTH=10\r\nEND:STANDARD\r\n\
                 BEGIN:DAYLIGHT\r\nDTSTART:16010101T020000\r\nTZOFFSETFROM:{std}\r\nTZOFFSETTO:{dst}\r\n\
                 RRULE:FREQ=YEARLY;BYDAY=-1SU;BYMONTH=3\r\nEND:DAYLIGHT\r\nEND:VTIMEZONE\r\n\
                 BEGIN:VEVENT\r\nSUMMARY:x\r\nDTSTART;TZID=\"{tzid}\":{start}\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n"
            )
        };
        let utc_label = |y, mo, d, h| {
            use chrono::TimeZone;
            let t = chrono::Utc
                .with_ymd_and_hms(y, mo, d, h, 0, 0)
                .unwrap()
                .with_timezone(&chrono::Local);
            format!("{} · {}", t.format("%d.%m.%Y"), t.format("%H:%M"))
        };
        let berlin = |start: &str| vtz("W. Europe Standard Time", "+0100", "+0200", start);
        assert_eq!(
            parse_ics_invite(&berlin("20261220T100000"))
                .unwrap()
                .when_label,
            utc_label(2026, 12, 20, 9)
        );
        assert_eq!(
            parse_ics_invite(&berlin("20260720T100000"))
                .unwrap()
                .when_label,
            utc_label(2026, 7, 20, 8)
        );
        // Last Sunday of March 2026 is the 29th: the day before is still winter time.
        assert_eq!(
            parse_ics_invite(&berlin("20260328T100000"))
                .unwrap()
                .when_label,
            utc_label(2026, 3, 28, 9)
        );
        assert_eq!(
            parse_ics_invite(&berlin("20260329T100000"))
                .unwrap()
                .when_label,
            utc_label(2026, 3, 29, 8)
        );
        let ny = vtz("Eastern", "-0500", "-0400", "20261220T100000");
        assert_eq!(
            parse_ics_invite(&ny).unwrap().when_label,
            utc_label(2026, 12, 20, 15)
        );
        let allday = "BEGIN:VEVENT\r\nSUMMARY:x\r\nDTSTART;VALUE=DATE:20261220\r\nDTEND;VALUE=DATE:20261223\r\nEND:VEVENT\r\n";
        assert_eq!(
            parse_ics_invite(allday).unwrap().when_label,
            "20.12.2026 – 22.12.2026 · Ganztägig"
        );
        assert!(inv
            .meeting_url
            .as_deref()
            .unwrap()
            .contains("teams.microsoft.com"));

        let html = r#"<img src="https://cdn.example.com/banner.png" width="600"><img src="https://track.example.com/p.gif" width="1" height="1"><img src="cid:inline1">"#;
        assert_eq!(count_external_images(html), 1);

        let mailto = crate::model::parse_mailto_uri(
            "mailto:alice@example.com,bob@example.com?cc=carol@example.com&subject=Hallo%20Welt&body=Zeile1%0AZeile2",
        )
        .unwrap();
        assert_eq!(mailto.to, vec!["alice@example.com", "bob@example.com"]);
        assert_eq!(mailto.cc, vec!["carol@example.com"]);
        assert_eq!(mailto.subject, "Hallo Welt");
        assert_eq!(mailto.body, "Zeile1\nZeile2");
    }

    #[test]
    fn converts_composed_markdown_to_email_html() {
        let md = "Hallo **Jonas**,\n\nhier ist *kursiv* und `cargo test`.\n\n> Ein Zitat\n\n- Punkt 1\n- Punkt 2";
        assert!(has_markdown_formatting(md));
        let html = markdown_to_email_html(md);
        assert!(html.contains("<strong>Jonas</strong>"));
        assert!(html.contains("<em>kursiv</em>"));
        assert!(html.contains("cargo test</code>"));
        assert!(html.contains("<blockquote"));
        assert!(html.contains("<li>Punkt 1</li>"));
    }
}

/// One VEVENT (or one expanded occurrence) of a calendar object, times in UTC.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IcsEvent {
    pub uid: String,
    /// RECURRENCE-ID of an occurrence (expanded series), as written.
    pub recurrence_id: Option<String>,
    pub summary: String,
    pub location: String,
    pub description: String,
    pub organizer_name: String,
    pub organizer_email: String,
    pub start: chrono::DateTime<chrono::Utc>,
    pub end: chrono::DateTime<chrono::Utc>,
    /// All-day: `start`/`end` are midnights of the (UTC-labelled) dates, end exclusive.
    pub all_day: bool,
    pub cancelled: bool,
    pub url: Option<String>,
}

/// Parses every VEVENT of an iCalendar text (CalDAV objects, .ics files). Times with a TZID
/// use the object's VTIMEZONE, `…Z` is UTC, floating times are taken as local time.
pub fn parse_ics_events(ics: &str) -> Vec<IcsEvent> {
    let unfolded = unfold_ics(ics);
    let zones = parse_vtimezones(&unfolded);
    parse_vevents(&unfolded, &zones)
        .into_iter()
        .map(|(event, _)| event)
        .collect()
}

/// Like [`parse_ics_events`], with every series that is given as one entry (`RRULE`, `RDATE`)
/// replaced by its occurrences within `[from, to)`: exceptions left out, moved ones as moved.
/// An occurrence has its time as `recurrence_id`, in UTC. A rule that cannot be worked out
/// leaves the first occurrence.
pub(crate) fn expand_ics_events(
    ics: &str,
    from: chrono::DateTime<chrono::Utc>,
    to: chrono::DateTime<chrono::Utc>,
) -> Vec<IcsEvent> {
    use crate::recurrence::Rule;
    use chrono::{DateTime, Utc};
    use std::collections::HashSet;

    let unfolded = unfold_ics(ics);
    let zones = parse_vtimezones(&unfolded);
    let mut events = parse_vevents(&unfolded, &zones);
    let id_of = |at: DateTime<Utc>, all_day: bool| {
        if all_day {
            at.format("%Y%m%d").to_string()
        } else {
            crate::ical_edit::utc_stamp(at)
        }
    };
    let instant = |(_, key, value): &IcsProp, value_part: Option<&str>| {
        ics_to_utc(
            &zones,
            value_part.unwrap_or(value),
            ics_param(key, "TZID").as_deref(),
            is_date_value(key),
        )
    };

    let mut out = Vec::new();
    // The occurrences given as entries of their own, by series.
    let mut moved: HashSet<(String, DateTime<Utc>)> = HashSet::new();
    let series: HashSet<String> = events
        .iter()
        .filter(|(ev, props)| {
            ev.recurrence_id.is_none() && props.iter().any(|(n, ..)| n == "RRULE" || n == "RDATE")
        })
        .map(|(ev, _)| ev.uid.clone())
        .collect();
    for (ev, props) in &mut events {
        if let Some((at, all_day)) = props
            .iter()
            .find(|(n, ..)| n == "RECURRENCE-ID" && series.contains(&ev.uid))
            .and_then(|p| instant(p, None))
        {
            ev.recurrence_id = Some(id_of(at, all_day));
            moved.insert((ev.uid.clone(), at));
        }
    }
    for (ev, props) in events {
        if ev.recurrence_id.is_some() || !series.contains(&ev.uid) {
            out.push(ev);
            continue;
        }
        let values = |name: &'static str| {
            props
                .iter()
                .filter(move |(n, ..)| n == name)
                .flat_map(|p| p.2.split(',').map(move |v| (p, v)))
        };
        let mut starts: Vec<DateTime<Utc>> = vec![ev.start];
        if let Some((_, _, rule)) = props.iter().find(|(n, ..)| n == "RRULE") {
            let Some(rule) = Rule::parse(rule) else {
                tracing::debug!(%rule, "recurrence rule not supported");
                out.push(ev);
                continue;
            };
            let Some((_, key, raw)) = props.iter().find(|(n, ..)| n == "DTSTART") else {
                continue;
            };
            let tzid = ics_param(key, "TZID");
            let in_utc = raw.trim().ends_with(['Z', 'z']);
            let to_utc = |wall: chrono::NaiveDateTime| {
                if ev.all_day || in_utc {
                    Some(wall.and_utc())
                } else {
                    wall_to_utc(&zones, wall, tzid.as_deref())
                }
            };
            // UNTIL is a date (that day included), a UTC time, or the event's own wall time.
            let until = rule.until.as_deref().map(str::trim);
            let until_wall = until.and_then(parse_ics_naive);
            let past_until = |wall: chrono::NaiveDateTime| match (until, until_wall) {
                (Some(raw), Some(limit)) if raw.len() > 8 => {
                    if raw.ends_with(['Z', 'z']) && !ev.all_day {
                        to_utc(wall).is_some_and(|at| at > limit.and_utc())
                    } else {
                        wall > limit
                    }
                }
                (_, Some(limit)) => wall.date() > limit.date(),
                _ => false,
            };
            let Some(first) = parse_ics_naive(raw) else {
                continue;
            };
            // A day more: wall time may be ahead of UTC.
            let last = to.naive_utc() + chrono::Duration::days(1);
            starts.extend(
                rule.occurrences(first, last, past_until)
                    .into_iter()
                    .skip(1)
                    .filter_map(to_utc),
            );
        }
        starts.extend(values("RDATE").filter_map(|(p, v)| {
            // A PERIOD is "start/end".
            instant(p, v.split('/').next()).map(|(at, _)| at)
        }));
        let excluded: HashSet<DateTime<Utc>> = values("EXDATE")
            .filter_map(|(p, v)| instant(p, Some(v)).map(|(at, _)| at))
            .collect();
        starts.sort_unstable();
        starts.dedup();
        let length = ev.end - ev.start;
        for start in starts {
            let end = start + length;
            // An event without a length counts at its start.
            let in_window = start < to && (end > from || start >= from);
            if in_window && !excluded.contains(&start) && !moved.contains(&(ev.uid.clone(), start))
            {
                out.push(IcsEvent {
                    recurrence_id: Some(id_of(start, ev.all_day)),
                    start,
                    end,
                    ..ev.clone()
                });
            }
        }
    }
    out
}

/// A property of a component: upper-case name, name with parameters as written, value.
type IcsProp = (String, String, String);

fn unfold_ics(ics: &str) -> String {
    ics.replace("\r\n ", "")
        .replace("\r\n\t", "")
        .replace("\n ", "")
        .replace("\n\t", "")
}

/// The events of an unfolded calendar, each with its own properties.
fn parse_vevents(unfolded: &str, zones: &[IcsTimezone]) -> Vec<(IcsEvent, Vec<IcsProp>)> {
    use chrono::Duration;

    let unescape = |v: &str| {
        v.replace("\\n", "\n")
            .replace("\\N", "\n")
            .replace("\\,", ",")
            .replace("\\;", ";")
            .replace("\\\\", "\\")
    };
    let to_utc =
        |raw: &str, tzid: Option<&str>, is_date: bool| ics_to_utc(zones, raw, tzid, is_date);
    // "PT1H30M", "P1D", "P1W"
    let parse_duration = |v: &str| -> Option<Duration> {
        let v = v.trim().trim_start_matches(['+', 'P']);
        let mut total = Duration::zero();
        let mut num = String::new();
        for c in v.chars() {
            match c {
                '0'..='9' => num.push(c),
                'T' => {}
                'W' | 'D' | 'H' | 'M' | 'S' => {
                    let n: i64 = num.parse().ok()?;
                    num.clear();
                    total += match c {
                        'W' => Duration::weeks(n),
                        'D' => Duration::days(n),
                        'H' => Duration::hours(n),
                        'M' => Duration::minutes(n),
                        _ => Duration::seconds(n),
                    };
                }
                _ => return None,
            }
        }
        Some(total)
    };

    let mut out = Vec::new();
    let mut depth_other = 0usize;
    let mut cur: Option<Vec<IcsProp>> = None;
    for raw_line in unfolded.lines() {
        let line = raw_line.trim_end_matches('\r');
        let upper = line.to_ascii_uppercase();
        if upper == "BEGIN:VEVENT" {
            cur = Some(Vec::new());
            depth_other = 0;
            continue;
        }
        let Some(props) = cur.as_mut() else {
            continue;
        };
        if upper.starts_with("BEGIN:") {
            depth_other += 1;
            continue;
        }
        if upper.starts_with("END:") && depth_other > 0 {
            depth_other -= 1;
            continue;
        }
        if upper == "END:VEVENT" {
            let props = cur.take().unwrap_or_default();
            let get = |name: &str| props.iter().find(|(n, _, _)| n == name);
            let time_of = |(_, key, v): &IcsProp| {
                to_utc(v, ics_param(key, "TZID").as_deref(), is_date_value(key))
            };
            let Some((start, all_day)) = get("DTSTART").and_then(time_of) else {
                continue;
            };
            let end = get("DTEND")
                .and_then(time_of)
                .map(|(e, _)| e)
                .or_else(|| {
                    get("DURATION")
                        .and_then(|(_, _, v)| parse_duration(v))
                        .map(|d| start + d)
                })
                .unwrap_or(if all_day {
                    start + Duration::days(1)
                } else {
                    start + Duration::hours(1)
                });
            let (organizer_name, organizer_email) = get("ORGANIZER")
                .map(|(_, key, v)| {
                    let cn = ics_param(key, "CN").unwrap_or_default();
                    let mail = v
                        .trim()
                        .strip_prefix("mailto:")
                        .or_else(|| v.trim().strip_prefix("MAILTO:"))
                        .unwrap_or(v.trim())
                        .to_string();
                    (if cn.is_empty() { mail.clone() } else { cn }, mail)
                })
                .unwrap_or_default();
            let text = |name: &str| get(name).map(|(_, _, v)| unescape(v)).unwrap_or_default();
            let description = text("DESCRIPTION");
            let url = get("URL")
                .map(|(_, _, v)| v.trim().to_string())
                .or_else(|| find_meeting_url(&description))
                .filter(|u| !u.is_empty());
            let event = IcsEvent {
                uid: text("UID"),
                recurrence_id: get("RECURRENCE-ID").map(|(_, _, v)| v.trim().to_string()),
                summary: text("SUMMARY"),
                location: text("LOCATION"),
                description,
                organizer_name,
                organizer_email,
                start,
                end: end.max(start),
                all_day,
                cancelled: text("STATUS").eq_ignore_ascii_case("CANCELLED"),
                url,
            };
            out.push((event, props));
            continue;
        }
        if depth_other > 0 {
            continue;
        }
        let Some((key, value)) = split_ics_line(line) else {
            continue;
        };
        let name = key.split(';').next().unwrap_or(key);
        props.push((
            name.to_ascii_uppercase(),
            key.to_string(),
            value.to_string(),
        ));
    }
    out
}

/// `(value, TZID, VALUE=DATE)` → `(utc, all_day)`. Times with a TZID use `zones`, `…Z` is
/// UTC, floating times (and unknown TZIDs) are taken as local time.
fn ics_to_utc(
    zones: &[IcsTimezone],
    raw: &str,
    tzid: Option<&str>,
    is_date: bool,
) -> Option<(chrono::DateTime<chrono::Utc>, bool)> {
    use chrono::{NaiveDate, NaiveTime};
    let raw = raw.trim();
    let digits: String = raw.chars().filter(|c| c.is_ascii_digit()).collect();
    let num = |a: usize, b: usize| digits.get(a..b)?.parse::<u32>().ok();
    let date = NaiveDate::from_ymd_opt(num(0, 4)? as i32, num(4, 6)?, num(6, 8)?)?;
    if is_date || digits.len() < 12 {
        return Some((date.and_hms_opt(0, 0, 0)?.and_utc(), true));
    }
    let time = NaiveTime::from_hms_opt(num(8, 10)?, num(10, 12)?, num(12, 14).unwrap_or(0))?;
    let wall = date.and_time(time);
    if raw.ends_with('Z') || raw.ends_with('z') {
        return Some((wall.and_utc(), false));
    }
    wall_to_utc(zones, wall, tzid).map(|at| (at, false))
}

fn wall_to_utc(
    zones: &[IcsTimezone],
    wall: chrono::NaiveDateTime,
    tzid: Option<&str>,
) -> Option<chrono::DateTime<chrono::Utc>> {
    use chrono::{Duration, Local, TimeZone};
    let zone = tzid.and_then(|id| zones.iter().find(|z| z.tzid == id));
    if let Some(off) = zone.and_then(|z| z.offset_at(wall)) {
        return Some((wall - Duration::seconds(i64::from(off))).and_utc());
    }
    let local = |wall| Local.from_local_datetime(&wall).earliest();
    // The hour that is skipped when summer time begins: as if the clock had not changed.
    local(wall)
        .or_else(|| local(wall - Duration::hours(1)).map(|at| at + Duration::hours(1)))
        .map(|at| at.with_timezone(&chrono::Utc))
}

/// UTC instant of a DATE / DATE-TIME property value of the (unfolded) calendar `ics`, e.g. a
/// RECURRENCE-ID: `params` as written (`TZID=…`, `VALUE=DATE`), TZIDs resolved with the
/// calendar's VTIMEZONEs. Dates give their UTC midnight.
pub(crate) fn ics_instant(
    ics: &str,
    params: &str,
    value: &str,
) -> Option<chrono::DateTime<chrono::Utc>> {
    let zones = parse_vtimezones(ics);
    let key = format!(";{params}");
    ics_to_utc(
        &zones,
        value,
        ics_param(&key, "TZID").as_deref(),
        is_date_value(&key),
    )
    .map(|(t, _)| t)
}

/// Whether the property `key` (name with parameters) holds a date without a time.
fn is_date_value(key: &str) -> bool {
    ics_param(key, "VALUE").is_some_and(|v| v.eq_ignore_ascii_case("DATE"))
}

/// First http(s) link in a text that looks like an online meeting.
fn find_meeting_url(text: &str) -> Option<String> {
    text.split_whitespace()
        .map(|w| w.trim_matches(|c: char| matches!(c, '<' | '>' | '(' | ')' | '"' | ',')))
        .find(|w| {
            (w.starts_with("https://") || w.starts_with("http://")) && looks_like_meeting_url(w)
        })
        .map(str::to_string)
}

#[cfg(test)]
mod ics_event_tests {
    use super::*;

    #[test]
    fn parses_events_with_timezones_all_day_and_alarms() {
        let ics = "BEGIN:VCALENDAR\r\nBEGIN:VTIMEZONE\r\nTZID:Europe/Berlin\r\nBEGIN:STANDARD\r\nDTSTART:19701025T030000\r\nTZOFFSETFROM:+0200\r\nTZOFFSETTO:+0100\r\nRRULE:FREQ=YEARLY;BYMONTH=10;BYDAY=-1SU\r\nEND:STANDARD\r\nBEGIN:DAYLIGHT\r\nDTSTART:19700329T020000\r\nTZOFFSETFROM:+0100\r\nTZOFFSETTO:+0200\r\nRRULE:FREQ=YEARLY;BYMONTH=3;BYDAY=-1SU\r\nEND:DAYLIGHT\r\nEND:VTIMEZONE\r\nBEGIN:VEVENT\r\nUID:a1\r\nSUMMARY:Review\\, Q1\r\nDTSTART;TZID=Europe/Berlin:20261215T100000\r\nDTEND;TZID=Europe/Berlin:20261215T110000\r\nLOCATION:Raum B2\r\nORGANIZER;CN=\"Anna W\":mailto:anna@x.de\r\nBEGIN:VALARM\r\nDESCRIPTION:Alarm\r\nTRIGGER:-PT15M\r\nEND:VALARM\r\nEND:VEVENT\r\nBEGIN:VEVENT\r\nUID:a2\r\nSUMMARY:Urlaub\r\nDTSTART;VALUE=DATE:20261224\r\nDTEND;VALUE=DATE:20261227\r\nEND:VEVENT\r\nBEGIN:VEVENT\r\nUID:a3\r\nSUMMARY:Call\r\nDTSTART:20261216T090000Z\r\nDURATION:PT30M\r\nRECURRENCE-ID:20261216T090000Z\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n";
        let evs = parse_ics_events(ics);
        assert_eq!(evs.len(), 3);
        assert_eq!(evs[0].summary, "Review, Q1");
        assert_eq!(
            evs[0].description, "",
            "VALARM text must not leak into the event"
        );
        assert_eq!(evs[0].start.to_rfc3339(), "2026-12-15T09:00:00+00:00");
        assert_eq!(evs[0].end.to_rfc3339(), "2026-12-15T10:00:00+00:00");
        assert_eq!(evs[0].organizer_name, "Anna W");
        assert_eq!(evs[0].organizer_email, "anna@x.de");
        assert!(evs[1].all_day);
        assert_eq!(evs[1].start.to_rfc3339(), "2026-12-24T00:00:00+00:00");
        assert_eq!(evs[1].end.to_rfc3339(), "2026-12-27T00:00:00+00:00");
        assert_eq!(evs[2].end.to_rfc3339(), "2026-12-16T09:30:00+00:00");
        assert_eq!(evs[2].recurrence_id.as_deref(), Some("20261216T090000Z"));
    }

    /// A calendar with the zone `tzid` (Berlin rules) and `events`.
    fn calendar(tzid: &str, events: &str) -> String {
        format!("BEGIN:VCALENDAR\r\nBEGIN:VTIMEZONE\r\nTZID:{tzid}\r\nBEGIN:STANDARD\r\nDTSTART:19701025T030000\r\nTZOFFSETFROM:+0200\r\nTZOFFSETTO:+0100\r\nRRULE:FREQ=YEARLY;BYMONTH=10;BYDAY=-1SU\r\nEND:STANDARD\r\nBEGIN:DAYLIGHT\r\nDTSTART:19700329T020000\r\nTZOFFSETFROM:+0100\r\nTZOFFSETTO:+0200\r\nRRULE:FREQ=YEARLY;BYMONTH=3;BYDAY=-1SU\r\nEND:DAYLIGHT\r\nEND:VTIMEZONE\r\n{events}END:VCALENDAR\r\n")
    }

    #[test]
    fn a_colon_or_semicolon_in_a_quoted_parameter_is_part_of_it() {
        for tzid in ["(UTC+01:00) Amsterdam, Berlin", "Berlin; Europa: Mitte"] {
            let ics = calendar(
                tzid,
                &format!("BEGIN:VEVENT\r\nUID:a\r\nSUMMARY:Termin\r\nDTSTART;TZID=\"{tzid}\":20260715T100000\r\nORGANIZER;CN=\"Weber; Anna: IT\":mailto:anna@x.de\r\nEND:VEVENT\r\n"),
            );
            let events = parse_ics_events(&ics);
            assert_eq!(events.len(), 1, "{tzid}");
            assert_eq!(events[0].start.to_rfc3339(), "2026-07-15T08:00:00+00:00");
            assert_eq!(events[0].organizer_name, "Weber; Anna: IT");
            assert_eq!(events[0].organizer_email, "anna@x.de");
        }
    }

    #[test]
    fn a_series_is_expanded_with_its_exceptions() {
        let utc = |s: &str| {
            chrono::DateTime::parse_from_rfc3339(s)
                .unwrap()
                .with_timezone(&chrono::Utc)
        };
        let ics = calendar(
            "Europe/Berlin",
            "BEGIN:VEVENT\r\nUID:s\r\nSUMMARY:Team\r\nRECURRENCE-ID;TZID=Europe/Berlin:20261028T100000\r\nDTSTART;TZID=Europe/Berlin:20261029T140000\r\nDTEND;TZID=Europe/Berlin:20261029T150000\r\nEND:VEVENT\r\nBEGIN:VEVENT\r\nUID:s\r\nSUMMARY:Team\r\nDTSTART;TZID=Europe/Berlin:20250903T100000\r\nDTEND;TZID=Europe/Berlin:20250903T110000\r\nRRULE:FREQ=WEEKLY;UNTIL=20261118T090000Z\r\nEXDATE;TZID=Europe/Berlin:20261104T100000,20260101T100000\r\nRDATE;TZID=Europe/Berlin:20261113T080000\r\nEND:VEVENT\r\nBEGIN:VEVENT\r\nUID:one\r\nSUMMARY:Einmal\r\nDTSTART:20261020T090000Z\r\nEND:VEVENT\r\n",
        );
        let events = expand_ics_events(
            &ics,
            utc("2026-10-15T00:00:00Z"),
            utc("2027-10-15T00:00:00Z"),
        );
        let mut seen: Vec<(String, String)> = events
            .iter()
            .map(|e| {
                (
                    e.start.format("%m-%d %H:%M").to_string(),
                    e.recurrence_id.clone().unwrap_or_default(),
                )
            })
            .collect();
        seen.sort();
        let expected = [
            ("10-20 09:00", ""),
            // 10 o'clock in Berlin, before and after the clocks change.
            ("10-21 08:00", "20261021T080000Z"),
            ("10-29 13:00", "20261028T090000Z"),
            ("11-11 09:00", "20261111T090000Z"),
            ("11-13 07:00", "20261113T070000Z"),
            ("11-18 09:00", "20261118T090000Z"),
        ];
        assert_eq!(seen, expected.map(|(a, b)| (a.to_string(), b.to_string())));
        assert!(events.iter().all(|e| (e.end - e.start).num_minutes() == 60));

        // All day, and a rule that is not worked out.
        let ics = "BEGIN:VCALENDAR\r\nBEGIN:VEVENT\r\nUID:b\r\nSUMMARY:Geburtstag\r\nDTSTART;VALUE=DATE:19801224\r\nRRULE:FREQ=YEARLY\r\nEND:VEVENT\r\nBEGIN:VEVENT\r\nUID:h\r\nSUMMARY:X\r\nDTSTART:20261224T090000Z\r\nRRULE:FREQ=HOURLY\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n";
        let events = expand_ics_events(
            ics,
            utc("2026-10-15T00:00:00Z"),
            utc("2027-10-15T00:00:00Z"),
        );
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].recurrence_id.as_deref(), Some("20261224"));
        assert_eq!(events[0].start, utc("2026-12-24T00:00:00Z"));
        assert_eq!(events[0].end, utc("2026-12-25T00:00:00Z"));
        assert!(events[0].all_day);
        assert_eq!(events[1].recurrence_id, None);
    }
}

/// A print-ready HTML page of a mail: header block (subject, `rows` like Von/An/Datum) and the
/// body. Scripts, refresh redirects and every non-`data:` image are removed, so printing or
/// converting it to PDF loads nothing from the network (no tracking pixels).
pub fn print_view_html(
    subject: &str,
    rows: &[(&str, String)],
    body_html: Option<&str>,
    body_text: &str,
) -> String {
    let esc = |s: &str| {
        let mut out = String::with_capacity(s.len());
        push_html_escaped(&mut out, s);
        out
    };
    let mut head_rows = String::new();
    for (label, value) in rows.iter().filter(|(_, v)| !v.trim().is_empty()) {
        head_rows.push_str(&format!(
            "<tr><th>{}</th><td>{}</td></tr>",
            esc(label),
            esc(value)
        ));
    }
    let body = match body_html {
        Some(html) => {
            let cleaned = strip_script_blocks(html);
            let cleaned = neutralize_meta_refresh(&cleaned);
            crate::outgoing_html::rewrite_img_srcs(&cleaned, |src| {
                Ok((!src.trim_start().to_ascii_lowercase().starts_with("data:")).then(String::new))
            })
            .unwrap_or(cleaned)
        }
        None => format!("<div class=\"plain\">{}</div>", esc(body_text)),
    };
    format!(
        "\u{FEFF}<!DOCTYPE html><html><head><meta charset=\"utf-8\"><meta http-equiv=\"Content-Security-Policy\" content=\"default-src 'none'; img-src data:; style-src 'unsafe-inline'; base-uri 'none'; form-action 'none'\"><title>{title}</title><style>@page{{margin:16mm 14mm;}}body{{font-family:Inter,system-ui,sans-serif;font-size:11pt;line-height:1.5;color:#111;background:#fff;margin:0;}}.vx-head{{border-bottom:1.5px solid #444;padding-bottom:8px;margin-bottom:14px;}}.vx-head h1{{font-size:15pt;margin:0 0 6px 0;}}.vx-head table{{border-collapse:collapse;font-size:9.5pt;}}.vx-head th{{text-align:left;color:#555;font-weight:600;padding:1px 12px 1px 0;vertical-align:top;white-space:nowrap;}}.vx-head td{{padding:1px 0;}}.plain{{white-space:pre-wrap;word-wrap:break-word;}}img{{max-width:100%;}}</style></head><body><div class=\"vx-head\"><h1>{title}</h1><table>{head_rows}</table></div>{body}</body></html>",
        title = esc(subject),
    )
}

/// Removes `<script>…</script>` blocks (best effort; the CSP is the real protection).
fn strip_script_blocks(raw_html: &str) -> String {
    let mut cleaned = String::with_capacity(raw_html.len());
    let lower = raw_html.to_ascii_lowercase();
    let mut i = 0usize;
    while let Some(start) = lower[i..].find("<script") {
        cleaned.push_str(&raw_html[i..i + start]);
        match lower[i + start..].find("</script>") {
            Some(end) => i = i + start + end + "</script>".len(),
            None => return cleaned,
        }
    }
    cleaned.push_str(&raw_html[i..]);
    cleaned
}

#[cfg(test)]
mod print_tests {
    use super::*;

    #[test]
    fn print_view_blocks_remote_content() {
        let html = print_view_html(
            "Rechnung <42>",
            &[("Von", "Anna <a@x.de>".into()), ("Cc", String::new())],
            Some("<p>Hallo</p><img src=\"https://track.example/p.gif\"><img src='data:image/png;base64,AA'><script>alert(1)</script>"),
            "",
        );
        assert!(html.contains("<h1>Rechnung &lt;42&gt;</h1>"));
        assert!(html.contains("Anna &lt;a@x.de&gt;"));
        assert!(!html.contains("<th>Cc</th>"));
        assert!(!html.contains("track.example"));
        assert!(html.contains("data:image/png"));
        assert!(!html.contains("alert(1)"));
        let plain = print_view_html("S", &[], None, "a < b\nzweite");
        assert!(plain.contains("a &lt; b\nzweite"));
    }
}

#[cfg(test)]
mod image_block_tests {
    use super::*;

    #[test]
    fn icons_stay_in_the_sentence_and_photos_become_blocks() {
        let html = r#"<p>Hallo <img src="https://x/smile.png" width="16" height="16" alt="🙂"> Welt</p><p><img src="https://x/photo.jpg" width="600" alt="Foto"></p>"#;
        let blocks = parse_message_blocks(Some(html), "");
        let images: Vec<_> = blocks
            .iter()
            .filter_map(|b| match b {
                RichBlock::Image { url, .. } => Some(url.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(images, vec!["https://x/photo.jpg"]);
        assert!(blocks.iter().any(
            |b| matches!(b, RichBlock::Paragraph { text, .. } if text.contains("Hallo 🙂 Welt"))
        ));
    }

    #[test]
    fn images_in_table_cells_are_shown() {
        let kinds = |html: &str| -> Vec<String> {
            parse_message_blocks(Some(html), "")
                .iter()
                .map(|b| match b {
                    RichBlock::Image { url, alt } => {
                        format!("img {} {alt}", url.rsplit('/').next().unwrap())
                    }
                    RichBlock::Paragraph { text, .. } => format!("p {text}"),
                    RichBlock::TableRow { cells } => format!("row {}", cells.join("|")),
                    RichBlock::Link { label, .. } => format!("a {label}"),
                    other => format!("{other:?}"),
                })
                .collect()
        };
        // A newsletter: nested layout tables, the picture between two texts.
        assert_eq!(
            kinds(
                r#"<table><tr><td><table><tr><td><img src="https://x/top.jpg" width="600" height="300" alt="Angebot"></td></tr><tr><td><p>Hallo</p><img src="https://x/mid.jpg" alt=""><p>Bis bald</p></td></tr></table></td></tr></table>"#
            ),
            [
                "img top.jpg Angebot",
                "p Hallo",
                "img mid.jpg ",
                "p Bis bald"
            ]
        );
        // Two pictures next to each other are no data row made of their alt texts.
        assert_eq!(
            kinds(
                r#"<table><tr><td><img src="https://x/a.jpg" alt="Hose"></td><td><img src="https://x/b.jpg" alt="Hemd"></td></tr></table>"#
            ),
            ["img a.jpg Hose", "img b.jpg Hemd"]
        );
        // A real table keeps its rows, icons and spacers stay text.
        assert_eq!(
            kinds(
                r#"<table><tr><td><img src="https://x/t.jpg" width="80"></td><td>Hose</td><td>19 €</td></tr><tr><td><img src="https://x/ok.png" width="16" height="16" alt="ok"></td><td>Hemd</td><td><img src="https://x/gap.gif" width="600" height="5">9 €</td></tr></table>"#
            ),
            ["img t.jpg ", "row Hose|19 €", "row ok|Hemd|9 €"]
        );
    }

    #[test]
    fn image_blocks_are_capped() {
        let html: String = (0..200)
            .map(|i| format!(r#"<p><img src="https://x/{i}.png" alt=""></p>"#))
            .collect();
        let blocks = parse_message_blocks(Some(&html), "");
        let n = blocks
            .iter()
            .filter(|b| matches!(b, RichBlock::Image { .. }))
            .count();
        assert_eq!(n, MAX_IMAGE_BLOCKS);
    }
}
