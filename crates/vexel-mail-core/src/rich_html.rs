//! Structured Rich-HTML & Rich-Plaintext block parser for the native `vexel-ui` reader.
//!
//! Converts real-world HTML emails (newsletters, invoices, reply threads, notifications)
//! into clean, lightweight `RichBlock` elements while stripping `<style>`, `<script>`,
//! hidden preheader spam (`display:none`), and zero-width padding characters.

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
    TableRow { cells: Vec<String> },
    Divider,
}

const MAX_HTML_INPUT_BYTES: usize = 196_608;
const MAX_BLOCKS: usize = 220;
const MAX_CHUNK_BYTES: usize = 620;

/// Builds rich reader blocks from a message's optional HTML body (preferred) or plain-text fallback.
pub fn parse_message_blocks(body_html: Option<&str>, body_text: &str) -> Vec<RichBlock> {
    if let Some(html) = body_html.filter(|h| !h.trim().is_empty()) {
        let blocks = parse_html_blocks(html);
        if !blocks.is_empty() {
            return blocks;
        }
    }
    parse_plain_blocks(body_text)
}

/// Parses an HTML email into clean structured `RichBlock`s.
pub fn parse_html_blocks(raw_html: &str) -> Vec<RichBlock> {
    let html = truncate_utf8(raw_html, MAX_HTML_INPUT_BYTES);
    let bytes = html.as_bytes();
    let mut i = 0usize;

    let mut out: Vec<RichBlock> = Vec::new();
    let mut cur_text = String::new();

    // Active tag state stacks
    let mut skip_tag: Option<(String, usize)> = None; // (tag_name, nesting)
    let mut next_gt = NextGt::default();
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
    let mut tr_cells: Vec<String> = Vec::new();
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
        if bytes[i] == b'<' {
            // HTML comment
            if html[i..].starts_with("<!--") {
                if let Some(end) = html[i + 4..].find("-->") {
                    i += 4 + end + 3;
                    continue;
                }
                // Unterminated comment: skip just this tag instead of dropping the rest.
                match html[i..].find('>') {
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
                                        tr_cells.push(cell);
                                    }
                                    td_buf.clear();
                                    in_td = false;
                                }
                                for cell in tr_cells.drain(..) {
                                    cur_text.push_str(&cell);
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
                            tr_cells.clear();
                        } else {
                            if in_td {
                                let cell = clean_inline_text(&td_buf);
                                if !cell.is_empty() {
                                    tr_cells.push(cell);
                                }
                                td_buf.clear();
                                in_td = false;
                            }
                            // Treat 2..=4 concise cells as a real data table row;
                            // single-cell layout tables flow as normal paragraphs.
                            if tr_cells.len() >= 2
                                && tr_cells.len() <= 4
                                && tr_cells.iter().all(|c| c.len() <= 120)
                            {
                                let cells =
                                    tr_cells.drain(..).map(|c| c.replace('\n', " · ")).collect();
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
                                for cell in tr_cells.drain(..) {
                                    cur_text.push_str(&cell);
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
                                        tr_cells.push(cell);
                                    }
                                    td_buf.clear();
                                }
                                in_td = true;
                            } else if in_td {
                                let cell = clean_inline_text(&td_buf);
                                if !cell.is_empty() {
                                    tr_cells.push(cell);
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
                    "img" if active_link_url.is_some() => {
                        // Use meaningful alt text from non-tracking images if inside a link
                        if let Some(alt) = extract_attr(attrs, "alt") {
                            let alt = clean_inline_text(&decode_entities_in_str(alt));
                            if alt.len() >= 3 && active_link_label.trim().is_empty() {
                                active_link_label.push_str(&alt);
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

    if raw_html.len() > MAX_HTML_INPUT_BYTES || out.len() >= MAX_BLOCKS {
        out.push(RichBlock::Paragraph {
            text: "— Nachricht gekürzt · Klicke oben auf „Browser“ für die vollständige HTML-Ansicht —"
                .into(),
            bold: false,
        });
    }

    out
}

/// Parses plain-text emails into rich blocks (detecting `>` quotes, Outlook/Exchange reply threads,
/// indented code blocks, bullets, and URLs).
pub fn parse_plain_blocks(raw_text: &str) -> Vec<RichBlock> {
    let text = truncate_utf8(raw_text, 48_000);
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
    out
}

/// Returns `true` if the composed body uses Markdown-style rich formatting
/// (`**bold**`, `*italic*`, `` `code` ``, `> quote`, `- list`, `[label](url)`).
pub fn has_markdown_formatting(text: &str) -> bool {
    text.contains("**")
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
    let mut html = String::with_capacity(text.len() * 2 + 128);
    html.push_str(
        "<!DOCTYPE html><html><head><meta charset=\"utf-8\"></head><body style=\"font-family:Inter,-apple-system,Segoe UI,sans-serif;font-size:14px;line-height:1.55;color:#1e1e2e;\">",
    );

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
    html.push_str("</body></html>");
    html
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

fn push_html_escaped(out: &mut String, s: &str) {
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

fn is_tiny_tracking_pixel(attrs: &str) -> bool {
    let w = extract_attr(attrs, "width").map(str::trim);
    let h = extract_attr(attrs, "height").map(str::trim);
    matches!(w, Some("0" | "1" | "0px" | "1px")) || matches!(h, Some("0" | "1" | "0px" | "1px"))
}

/// Parses an iCalendar (`.ics` / `text/calendar`) payload into a compact `MeetingInvite`.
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
        // The name/value separator is the first ':' outside a quoted parameter value
        // (`DTSTART;TZID="(UTC+01:00) Berlin":2026…` must not split inside the quotes).
        let Some(colon) = ({
            let mut in_quotes = false;
            line.char_indices().find_map(|(i, c)| match c {
                '"' => {
                    in_quotes = !in_quotes;
                    None
                }
                ':' if !in_quotes => Some(i),
                _ => None,
            })
        }) else {
            continue;
        };
        let (key_raw, val_raw) = (&line[..colon], &line[colon + 1..]);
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
            "DTSTART" if dtstart.is_empty() => dtstart = val,
            "DTEND" if dtend.is_empty() => dtend = val,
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

    let when_label = format_ics_when(&dtstart, &dtend);
    Some(MeetingInvite {
        title: if summary.is_empty() {
            "Termineinladung".into()
        } else {
            summary
        },
        when_label,
        location: if location.is_empty() {
            "Online / kein Ort".into()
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
    let rest = url
        .trim()
        .split_once("://")
        .filter(|(scheme, _)| {
            scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https")
        })?
        .1;
    let authority = rest.split(['/', '?', '#']).next()?;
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
/// (`…Z`) are converted to local time (they were shown unconverted, an hour or two off).
/// Floating/TZID times are shown as written (no tz database; usually the sender's local zone).
fn parse_ics_datetime(raw: &str) -> Option<(chrono::NaiveDate, Option<chrono::NaiveTime>)> {
    use chrono::{Local, NaiveDate, NaiveTime, TimeZone, Utc};
    let raw = raw.trim();
    let digits: String = raw.chars().filter(|c| c.is_ascii_digit()).collect();
    let num = |a: usize, b: usize| digits.get(a..b)?.parse::<u32>().ok();
    let date = NaiveDate::from_ymd_opt(num(0, 4)? as i32, num(4, 6)?, num(6, 8)?)?;
    if digits.len() < 12 {
        return Some((date, None));
    }
    let time = NaiveTime::from_hms_opt(num(8, 10)?, num(10, 12)?, num(12, 14).unwrap_or(0))?;
    if raw.ends_with('Z') || raw.ends_with('z') {
        let local = Utc
            .from_utc_datetime(&date.and_time(time))
            .with_timezone(&Local)
            .naive_local();
        return Some((local.date(), Some(local.time())));
    }
    Some((date, Some(time)))
}

fn format_ics_when(start: &str, end: &str) -> String {
    let d = |date: chrono::NaiveDate| date.format("%d.%m.%Y").to_string();
    let t = |time: chrono::NaiveTime| time.format("%H:%M").to_string();
    match (parse_ics_datetime(start), parse_ics_datetime(end)) {
        (Some((d1, Some(t1))), Some((d2, Some(t2)))) if d1 == d2 => {
            format!("{} · {} – {}", d(d1), t(t1), t(t2))
        }
        (Some((d1, Some(t1))), Some((d2, Some(t2)))) => {
            format!("{} {} – {} {}", d(d1), t(t1), d(d2), t(t2))
        }
        (Some((d1, Some(t1))), _) => format!("{} · {}", d(d1), t(t1)),
        // All-day: DTEND is exclusive.
        (Some((d1, None)), Some((d2, None))) if d2.pred_opt().is_some_and(|last| last > d1) => {
            format!("{} – {} · Ganztägig", d(d1), d(d2.pred_opt().unwrap_or(d2)))
        }
        (Some((d1, None)), _) => format!("{} · Ganztägig", d(d1)),
        _ => "Termin".into(),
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
              <p>Hallo <b>Marius</b>, dein Paket ist unterwegs.</p>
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
                <b>Von:</b> Kathrin &lt;k@firma.de&gt;<br/>
                <b>Gesendet:</b> Freitag, 18. Dezember 2026 10:15<br/>
                <b>Betreff:</b> Teams-Meeting
              </div>
              <div>
                <p class="MsoNormal">Hattest du seinerzeit nicht Teams eingerichtet?</p>
                <div style="border:none;border-top:solid #E1E1E1 1.0pt;padding:3.0pt 0cm 0cm 0cm">
                  <p><b>Von:</b> Marius<br/><b>Gesendet:</b> Donnerstag</p>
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
        let md = "Hallo **Marius**,\n\nhier ist *kursiv* und `cargo test`.\n\n> Ein Zitat\n\n- Punkt 1\n- Punkt 2";
        assert!(has_markdown_formatting(md));
        let html = markdown_to_email_html(md);
        assert!(html.contains("<strong>Marius</strong>"));
        assert!(html.contains("<em>kursiv</em>"));
        assert!(html.contains("cargo test</code>"));
        assert!(html.contains("<blockquote"));
        assert!(html.contains("<li>Punkt 1</li>"));
    }
}
