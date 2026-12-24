use std::cell::RefCell;
use std::rc::Rc;

use vexel_mail_core::i18n::{t, tf, tn, tnf};
use vexel_mail_core::rich_html::parse_message_blocks_quoted;
use vexel_mail_core::{count_external_images, EventResponseStatus, FolderRole, Message, RichBlock};
use vexel_protocol::Theme;
use vexel_ui::{
    Canvas, Color, ScrollbarMetrics, TextAlign, TextEngine, TextInput, TextStyle, UiRect,
};

use super::quote_fold::{is_forward_subject, quoted_tail_start, signature_blocks};
use super::{
    account_color, clip_hits_to, clip_label, draw_subtle_button, wrap_line_segments, CachedText,
    FocusTarget, MailRenderInput, MailRenderer, RenderCtx, UiHit,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct ReaderPos {
    pub block: usize,
    pub byte: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReaderSelection {
    pub anchor: ReaderPos,
    pub focus: ReaderPos,
}

impl ReaderSelection {
    pub fn ordered(self) -> (ReaderPos, ReaderPos) {
        if self.anchor <= self.focus {
            (self.anchor, self.focus)
        } else {
            (self.focus, self.anchor)
        }
    }

    pub fn is_empty(self) -> bool {
        self.anchor == self.focus
    }
}

pub struct ReaderFindState {
    pub open: bool,
    pub input: TextInput,
    pub current: usize,
}

impl ReaderFindState {
    pub fn new() -> Self {
        Self {
            open: false,
            input: TextInput::new(),
            current: 0,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct ReaderFindMatch {
    pub block: usize,
    pub start: usize,
    pub end: usize,
    pub y_off: f32,
}

pub(super) struct CachedReaderBlock {
    y_off: f32,
    pub(super) height: f32,
    join_top: bool,
    join_bottom: bool,
    block: RichBlock,
    pub(super) plain_text: String,
    pub(super) lines: Vec<(usize, usize)>,
    x_off: f32,
    y_text_off: f32,
    line_h: f32,
    font_size: f32,
    bold: bool,
    monospace: bool,
    /// The lines of each cell of a table row.
    pub(super) cells: Vec<Vec<(usize, usize)>>,
    /// Part of the sender's signature: drawn in a quieter colour.
    pub(super) dim: bool,
}

/// The quoted tail of a mail (the earlier mails cited at its end), folded away behind a
/// toggle until asked for. The blocks are laid out as if shown; folding leaves them out and
/// moves up what follows.
pub(super) struct QuoteFold {
    /// First block of the tail.
    pub(super) first_block: usize,
    /// Top of the toggle row, which stands in front of the tail.
    y: f32,
    /// Height the tail takes below the toggle row.
    hidden_h: f32,
}

/// Height of the "show quoted text" toggle and the gap below it (unscaled).
const QUOTE_TOGGLE_H: f32 = 22.0;
const QUOTE_TOGGLE_GAP: f32 = 10.0;

/// A chip of the reader's attachment list, positioned relative to the list's top left.
pub(super) struct AttachmentChip {
    label: String,
    /// Index into the mail's attachments; `None` is "save all".
    attachment: Option<usize>,
    /// Downloaded: the chip opens the file and has a "save as" button at its end.
    local: bool,
    x: f32,
    row: usize,
    w: f32,
}

pub(super) struct ReaderLayoutCache {
    message_id: String,
    /// Cheap content fingerprint: a sync that fills in the body/invite/attachments of the open
    /// mail must invalidate the layout, not only a different message id. Lengths of the
    /// bodies, invitation and security banner present, attachments and how many are local.
    content_key: (usize, usize, bool, bool, usize, usize),
    external_images: usize,
    images_allowed: bool,
    images_rev: u64,
    has_html: bool,
    body_max_w: i32,
    scale_tenths: u32,
    pub(super) blocks: Vec<CachedReaderBlock>,
    pub(super) fold: Option<QuoteFold>,
    /// Find-bar matches for the last query: searched once per query and layout, not on
    /// every frame. Replaced together with the layout.
    find: RefCell<Option<(String, Rc<[ReaderFindMatch]>)>>,
    attachments_y: f32,
    /// The attachment chips, laid out once: drawing and the scroll range use the same rows.
    chips: Vec<AttachmentChip>,
    total_h: f32,
}

impl MailRenderer {
    pub fn reader_content_rect(&self) -> UiRect {
        self.reader_content_rect
    }

    /// Whether one of `matches` lies in the quoted text that is folded away right now.
    pub fn reader_fold_hides(&self, matches: &[ReaderFindMatch]) -> bool {
        self.reader_hidden_from
            .is_some_and(|first| matches.iter().any(|m| m.block >= first))
    }

    /// The folded quote of the open mail is about to be shown (before the next frame is
    /// drawn): scrolling and clicks reckon with the unfolded text from now on.
    pub fn reader_unfold_quote(&mut self) {
        self.reader_hidden_from = None;
        self.reader_max_scroll = self.reader_max_scroll_unfolded;
    }

    pub fn reader_image_urls(&self) -> Vec<String> {
        let Some(layout) = self.reader_cache.as_ref() else {
            return Vec::new();
        };
        layout
            .blocks
            .iter()
            .filter_map(|b| match &b.block {
                RichBlock::Image { url, .. } => Some(url.clone()),
                _ => None,
            })
            .collect()
    }

    /// Maps a screen pointer position inside the reader pane to a `(block, byte)` cursor.
    pub fn reader_point_to_pos(
        &self,
        px: f32,
        py: f32,
        text: &mut TextEngine,
        theme: &Theme,
    ) -> Option<ReaderPos> {
        let layout = self.reader_cache.as_ref()?;
        if layout.blocks.is_empty() {
            return None;
        }
        let content_y = py - self.reader_content_rect.y + self.reader_last_scroll;
        // Find the block containing `content_y`, or nearest text-bearing block.
        let mut best_idx: Option<usize> = None;
        let mut best_dist = f32::MAX;
        // Blocks of a folded quote are not on screen.
        let shown = self.reader_hidden_from.unwrap_or(layout.blocks.len());
        for (idx, entry) in layout.blocks.iter().enumerate().take(shown) {
            if entry.plain_text.is_empty() || entry.lines.is_empty() {
                continue;
            }
            let top = entry.y_off;
            let bot = entry.y_off + entry.height;
            if content_y >= top && content_y <= bot {
                best_idx = Some(idx);
                break;
            }
            let dist = if content_y < top {
                top - content_y
            } else {
                content_y - bot
            };
            if dist < best_dist {
                best_dist = dist;
                best_idx = Some(idx);
            }
        }
        let block_idx = best_idx?;
        let entry = &layout.blocks[block_idx];
        let rel_y = content_y - (entry.y_off + entry.y_text_off);
        let line_idx = if rel_y <= 0.0 {
            0
        } else {
            ((rel_y / entry.line_h.max(1.0)).floor() as usize)
                .min(entry.lines.len().saturating_sub(1))
        };
        let (l_start, l_end) = entry.lines[line_idx];
        let seg = &entry.plain_text[l_start..l_end];
        let rel_x = (px - (self.reader_text_x + entry.x_off)).max(0.0);
        let ui_font = Some(theme.typography.ui_font.as_str());
        let mono_font = Some(theme.typography.mono_font.as_str());
        let style = TextStyle {
            font_family: if entry.monospace { mono_font } else { ui_font },
            monospace: entry.monospace,
            size: entry.font_size,
            bold: entry.bold,
            ..TextStyle::default()
        };
        let off = text.byte_offset_for_x(seg, rel_x, style);
        Some(ReaderPos {
            block: block_idx,
            byte: (l_start + off).min(entry.plain_text.len()),
        })
    }

    pub fn reader_word_bounds(&self, pos: ReaderPos) -> Option<(ReaderPos, ReaderPos)> {
        let entry = self.reader_cache.as_ref()?.blocks.get(pos.block)?;
        let s = entry.plain_text.as_str();
        if s.is_empty() {
            return None;
        }
        let idx = pos.byte.min(s.len());
        let mut start = idx;
        for (i, ch) in s[..idx].char_indices().rev() {
            if ch.is_alphanumeric() || ch == '_' || ch == '-' {
                start = i;
            } else {
                break;
            }
        }
        let mut end = idx;
        for (i, ch) in s[idx..].char_indices() {
            if ch.is_alphanumeric() || ch == '_' || ch == '-' {
                end = idx + i + ch.len_utf8();
            } else {
                break;
            }
        }
        if start == end {
            return None;
        }
        Some((
            ReaderPos {
                block: pos.block,
                byte: start,
            },
            ReaderPos {
                block: pos.block,
                byte: end,
            },
        ))
    }

    pub fn reader_block_bounds(&self, pos: ReaderPos) -> Option<(ReaderPos, ReaderPos)> {
        let entry = self.reader_cache.as_ref()?.blocks.get(pos.block)?;
        if entry.plain_text.is_empty() {
            return None;
        }
        Some((
            ReaderPos {
                block: pos.block,
                byte: 0,
            },
            ReaderPos {
                block: pos.block,
                byte: entry.plain_text.len(),
            },
        ))
    }

    pub fn reader_selected_text(&self, sel: ReaderSelection) -> Option<String> {
        if sel.is_empty() {
            return None;
        }
        let layout = self.reader_cache.as_ref()?;
        let (start, end) = sel.ordered();
        let mut parts = Vec::new();
        let last_block = end.block.min(layout.blocks.len().saturating_sub(1));
        for b_idx in start.block..=last_block {
            let entry = &layout.blocks[b_idx];
            if entry.plain_text.is_empty() {
                continue;
            }
            let s = if b_idx == start.block {
                clamp_boundary(&entry.plain_text, start.byte)
            } else {
                0
            };
            let e = if b_idx == end.block {
                clamp_boundary(&entry.plain_text, end.byte)
            } else {
                entry.plain_text.len()
            };
            if e > s {
                parts.push(entry.plain_text[s..e].to_string());
            }
        }
        if parts.is_empty() {
            None
        } else {
            Some(parts.join("\n\n"))
        }
    }

    /// Case-insensitive substring matches across all reader blocks.
    pub fn reader_find_matches(&self, query: &str) -> Rc<[ReaderFindMatch]> {
        let q = query.trim().to_lowercase();
        let Some(layout) = self.reader_cache.as_ref().filter(|_| !q.is_empty()) else {
            return Rc::from([]);
        };
        if let Some((cached_q, hits)) = layout.find.borrow().as_ref() {
            if *cached_q == q {
                return hits.clone();
            }
        }
        let mut matches = Vec::new();
        for (b_idx, entry) in layout.blocks.iter().enumerate() {
            if entry.plain_text.is_empty() {
                continue;
            }
            for (start, end) in find_case_insensitive_ranges(&entry.plain_text, &q) {
                // The row the match starts on: the last one that begins at or before it (a
                // match at the start of a wrapped row belongs to that row, not the one above).
                let line_idx = entry
                    .lines
                    .iter()
                    .rposition(|&(ls, _)| ls <= start)
                    .unwrap_or(0);
                let y_off = entry.y_off + entry.y_text_off + line_idx as f32 * entry.line_h;
                matches.push(ReaderFindMatch {
                    block: b_idx,
                    start,
                    end,
                    y_off,
                });
            }
        }
        let matches: Rc<[ReaderFindMatch]> = matches.into();
        *layout.find.borrow_mut() = Some((q, matches.clone()));
        matches
    }

    pub(super) fn render_reader_pane(
        &mut self,
        canvas: &mut Canvas,
        text: &mut TextEngine,
        input: &MailRenderInput<'_>,
        quick_reply_input: &mut TextInput,
        reader_find: &mut ReaderFindState,
        ctx: &RenderCtx<'_>,
    ) {
        let RenderCtx {
            theme,
            s,
            body_y,
            body_h,
            reader_x,
            reader_w,
            mx,
            my,
            c_bg,
            c_surface,
            c_titlebar,
            c_crust,
            c_border_soft,
            c_hover,
            c_accent,
            c_accent_soft,
            c_accent_border,
            c_accent_text,
            c_text,
            c_text_sec,
            c_text_muted,
            c_ok,
            c_warn,
            c_err,
            c_info,
            acc_palette,
            ui_font,
            mono_font,
            ..
        } = *ctx;

        let selected_msg = input.selected_message;

        // No quick reply under a draft: it's continued with "Bearbeiten".
        let quick_h = if selected_msg.is_some_and(|m| m.folder_role == FolderRole::Drafts) {
            0.0
        } else {
            (44.0 * s).round()
        };
        let reader_top_h = (body_h - quick_h).max(1.0);
        self.reader_viewport = UiRect::new(reader_x, body_y, reader_w, reader_top_h);

        if input.multi_selected.len() >= 2 {
            self.reader_max_scroll = 0.0;
            // No mail text on screen: a click must not start a selection in the hidden one.
            self.reader_content_rect = UiRect::default();
            let n = input.multi_selected.len();
            let unread_any = input
                .messages
                .iter()
                .any(|(m, _)| m.unread && input.multi_selected.contains(&m.id));
            let flagged_all = input
                .messages
                .iter()
                .filter(|(m, _)| input.multi_selected.contains(&m.id))
                .all(|(m, _)| m.flagged);
            let spam_all = input
                .messages
                .iter()
                .filter(|(m, _)| input.multi_selected.contains(&m.id))
                .all(|(m, _)| m.folder_role == FolderRole::Spam);
            let cy = body_y + (body_h * 0.32).max(40.0 * s);
            text.draw_text(
                canvas,
                &tn("mail.ui.selection.selected", n),
                reader_x as i32,
                cy as i32,
                reader_w as i32,
                (28.0 * s) as i32,
                TextStyle {
                    font_family: ui_font,
                    size: 16.0 * s,
                    bold: true,
                    color: c_text,
                    align: TextAlign::Center,
                    ..TextStyle::default()
                },
            );
            text.draw_text(
                canvas,
                &t("mail.ui.selection.hint"),
                reader_x as i32,
                (cy + 28.0 * s) as i32,
                reader_w as i32,
                (20.0 * s) as i32,
                TextStyle {
                    font_family: ui_font,
                    size: 10.8 * s,
                    color: c_text_muted,
                    align: TextAlign::Center,
                    ..TextStyle::default()
                },
            );
            let actions: [(String, UiHit, Color); 7] = [
                (t("mail.ui.selection.archive"), UiHit::ArchiveBtn, c_text),
                (t("mail.ui.selection.delete"), UiHit::DeleteBtn, c_err),
                (t("mail.ui.selection.move"), UiHit::MoveBtn, c_text),
                (
                    if unread_any {
                        t("mail.ui.selection.mark_read")
                    } else {
                        t("mail.ui.selection.mark_unread")
                    },
                    UiHit::ToggleUnreadBtn,
                    c_text,
                ),
                (
                    if flagged_all {
                        t("mail.ui.selection.unflag")
                    } else {
                        t("mail.ui.selection.flag")
                    },
                    UiHit::FlagBtn,
                    c_text,
                ),
                (
                    if spam_all {
                        t("mail.ui.selection.not_spam")
                    } else {
                        t("mail.ui.selection.spam")
                    },
                    UiHit::SpamBtn,
                    c_text,
                ),
                (
                    t("mail.ui.selection.clear"),
                    UiHit::ClearSelection,
                    c_text_sec,
                ),
            ];
            let bw = 150.0 * s;
            let bh = 28.0 * s;
            let gap = 8.0 * s;
            let cols = (((reader_w - 32.0 * s + gap) / (bw + gap)).floor() as usize).clamp(1, 3);
            let grid_w = cols as f32 * bw + (cols as f32 - 1.0) * gap;
            let gx = reader_x + (reader_w - grid_w) * 0.5;
            let gy = cy + 62.0 * s;
            for (i, (label, hit, fg)) in actions.into_iter().enumerate() {
                let r = UiRect::new(
                    gx + (i % cols) as f32 * (bw + gap),
                    gy + (i / cols) as f32 * (bh + gap),
                    bw,
                    bh,
                );
                draw_subtle_button(
                    canvas,
                    text,
                    r,
                    &label,
                    r.contains(mx, my),
                    c_bg,
                    c_hover,
                    c_border_soft,
                    fg,
                    ui_font,
                    11.6 * s,
                    s,
                );
                self.hits.push((r, hit));
            }
        } else if let Some(msg) = selected_msg {
            let pad = (18.0 * s).round();
            let header_h = (114.0 * s).round();
            let find_bar_h = if reader_find.open {
                (34.0 * s).round()
            } else {
                0.0
            };

            // Reader scrollable body FIRST (opaque Reader Header, Find Bar & Quick Reply drawn AFTER so scrolled blocks clip cleanly!)
            let reader_hits_start = self.hits.len();
            let content_y0 = body_y + header_h + find_bar_h;
            let content_h_avail = (reader_top_h - header_h - find_bar_h).max(1.0);
            let body_max_w = (reader_w - pad * 2.0 - 10.0 * s).max(120.0 * s) as i32;
            let scale_tenths = (s * 10.0).round() as u32;
            let has_html = msg.body_html.is_some();

            let content_key = (
                msg.body_text.len(),
                msg.body_html.as_deref().map_or(0, str::len),
                msg.invite.is_some(),
                msg.crypto.is_some(),
                msg.attachments.len(),
                msg.attachments
                    .iter()
                    .filter(|a| a.local_path.is_some())
                    .count(),
            );
            let cache_hit = self.reader_cache.as_ref().is_some_and(|c| {
                c.message_id == msg.id
                    && c.content_key == content_key
                    && c.has_html == has_html
                    && c.images_allowed == input.remote_images_allowed
                    && (!input.remote_images_allowed || c.images_rev == input.remote_images_rev)
                    && c.body_max_w == body_max_w
                    && c.scale_tenths == scale_tenths
            });

            if !cache_hit {
                let (parsed_blocks, quoted) =
                    parse_message_blocks_quoted(msg.body_html.as_deref(), &msg.body_text);
                let tail_start =
                    quoted_tail_start(&parsed_blocks, &quoted, is_forward_subject(&msg.subject));
                let signature = signature_blocks(&parsed_blocks, &quoted, tail_start);
                let mut fold_y = None;
                let mut blocks = Vec::with_capacity(parsed_blocks.len());
                let mut cur_y = 14.0 * s;
                if msg.invite.is_some() {
                    cur_y += 76.0 * s + 12.0 * s;
                }
                // Counting scans up to 1 MiB of HTML: do it once per layout, not per frame.
                let external_images = msg
                    .body_html
                    .as_deref()
                    .map(count_external_images)
                    .unwrap_or(0);
                if external_images > 0 && !input.remote_images_allowed {
                    cur_y += 30.0 * s + 10.0 * s;
                }
                if msg.crypto.is_some() {
                    cur_y += 30.0 * s + 10.0 * s;
                }
                let block_count = parsed_blocks.len();
                let mut quote_depths: Vec<Option<u8>> = Vec::with_capacity(block_count);
                for b in &parsed_blocks {
                    quote_depths.push(match b {
                        RichBlock::Quote { depth, .. } => Some(*depth),
                        _ => None,
                    });
                }
                for (idx, block) in parsed_blocks.into_iter().enumerate() {
                    if tail_start == Some(idx) {
                        fold_y = Some(cur_y);
                        cur_y += (QUOTE_TOGGLE_H + QUOTE_TOGGLE_GAP) * s;
                    }
                    let cur_qd = quote_depths[idx];
                    let join_top = cur_qd.is_some() && idx > 0 && quote_depths[idx - 1] == cur_qd;
                    let join_bottom = cur_qd.is_some()
                        && idx + 1 < block_count
                        && quote_depths[idx + 1] == cur_qd;
                    let (mut block_h, mut gap_after, layout_meta) = layout_rich_block(
                        text,
                        &block,
                        body_max_w,
                        join_top,
                        input.remote_images_allowed,
                        input.remote_images,
                        ui_font,
                        mono_font,
                        s,
                    );
                    if join_top {
                        block_h = (block_h - 3.0 * s).max(16.0 * s);
                    }
                    if join_bottom {
                        block_h = (block_h - 3.0 * s).max(16.0 * s);
                        gap_after = 0.0;
                    }
                    blocks.push(CachedReaderBlock {
                        y_off: cur_y,
                        height: block_h,
                        join_top,
                        join_bottom,
                        block,
                        plain_text: layout_meta.plain_text,
                        lines: layout_meta.lines,
                        x_off: layout_meta.x_off,
                        y_text_off: layout_meta.y_text_off,
                        line_h: layout_meta.line_h,
                        font_size: layout_meta.font_size,
                        bold: layout_meta.bold,
                        monospace: layout_meta.monospace,
                        cells: layout_meta.cells,
                        dim: signature.as_ref().is_some_and(|sig| sig.contains(&idx)),
                    });
                    cur_y += block_h + gap_after;
                }
                let fold = tail_start.zip(fold_y).map(|(first_block, y)| QuoteFold {
                    first_block,
                    y,
                    hidden_h: cur_y - y - (QUOTE_TOGGLE_H + QUOTE_TOGGLE_GAP) * s,
                });
                let attachments_y = cur_y;
                let chips =
                    layout_attachment_chips(text, &msg.attachments, body_max_w as f32, ui_font, s);
                if let Some(last) = chips.last() {
                    // One 30 px row per line of chips.
                    cur_y += 18.0 * s + (last.row + 1) as f32 * 30.0 * s;
                }
                self.reader_cache = Some(ReaderLayoutCache {
                    message_id: msg.id.clone(),
                    content_key,
                    external_images,
                    images_allowed: input.remote_images_allowed,
                    images_rev: input.remote_images_rev,
                    has_html,
                    body_max_w,
                    scale_tenths,
                    blocks,
                    fold,
                    find: RefCell::new(None),
                    attachments_y,
                    chips,
                    total_h: cur_y + 12.0 * s,
                });
            }

            let find_matches = if reader_find.open {
                self.reader_find_matches(reader_find.input.text())
            } else {
                Rc::from([])
            };
            if !find_matches.is_empty() && reader_find.current >= find_matches.len() {
                reader_find.current = 0;
            }

            let layout = self.reader_cache.as_ref().expect("reader_cache populated");
            // The quoted tail stays folded until asked for; what follows it moves up.
            let folded = layout.fold.as_ref().filter(|_| !input.quotes_expanded);
            let fold_shift = folded.map_or(0.0, |f| f.hidden_h);
            self.reader_hidden_from = folded.map(|f| f.first_block);
            let conv_row_h = 38.0 * s;
            let conv_y = layout.total_h - fold_shift;
            let conv_h = if input.conversation.is_empty() {
                0.0
            } else {
                34.0 * s + input.conversation.len() as f32 * conv_row_h + 10.0 * s
            };
            let total_h = layout.total_h - fold_shift + conv_h;
            self.reader_max_scroll = (total_h - content_h_avail).max(0.0);
            self.reader_max_scroll_unfolded = (layout.total_h + conv_h - content_h_avail).max(0.0);
            let r_scroll = input.reader_scroll.clamp(0.0, self.reader_max_scroll);

            let rx = reader_x + pad;
            let clip_bottom = content_y0 + content_h_avail;
            self.reader_content_rect = UiRect::new(reader_x, content_y0, reader_w, content_h_avail);
            self.reader_text_x = rx;
            self.reader_last_scroll = r_scroll;

            let mut banner_y = content_y0 + 14.0 * s - r_scroll;

            // Optional Meeting Invite Card (with RSVP + Meeting Join)
            if let Some(inv) = &msg.invite {
                let card_h = 76.0 * s;
                if banner_y + card_h > content_y0 && banner_y < clip_bottom {
                    canvas.fill_rounded_rect(
                        rx,
                        banner_y,
                        body_max_w as f32,
                        card_h,
                        6.0 * s,
                        c_surface,
                    );
                    canvas.fill_rounded_rect(rx, banner_y, 3.5 * s, card_h, 2.0 * s, c_accent);
                    canvas.stroke_rounded_rect(
                        rx,
                        banner_y,
                        body_max_w as f32,
                        card_h,
                        6.0 * s,
                        1.0,
                        c_accent_border,
                    );
                    text.draw_ellipsized(
                        canvas,
                        &tf("mail.ui.reader.invite_title", &[("title", &inv.title)]),
                        (rx + 12.0 * s) as i32,
                        (banner_y + 7.0 * s) as i32,
                        (body_max_w as f32 - 24.0 * s) as i32,
                        (18.0 * s) as i32,
                        TextStyle {
                            font_family: ui_font,
                            size: 12.2 * s,
                            bold: true,
                            color: c_text,
                            ..TextStyle::default()
                        },
                    );
                    text.draw_ellipsized(
                        canvas,
                        &if inv.location.trim().is_empty() {
                            inv.when_label.clone()
                        } else {
                            format!("{}  ·  {}", inv.when_label, inv.location)
                        },
                        (rx + 12.0 * s) as i32,
                        (banner_y + 26.0 * s) as i32,
                        (body_max_w as f32 - 24.0 * s) as i32,
                        (16.0 * s) as i32,
                        TextStyle {
                            font_family: ui_font,
                            size: 11.0 * s,
                            color: c_text_sec,
                            ..TextStyle::default()
                        },
                    );
                    let mut bx = rx + 12.0 * s;
                    let by = banner_y + 46.0 * s;
                    let bh = 22.0 * s;
                    // Narrow reader: icon-only RSVP buttons (and join) so the row stays
                    // inside the card instead of running past its edge.
                    let avail = body_max_w as f32 - 24.0 * s;
                    let full_need = if inv.event_id.is_some() {
                        3.0 * 84.0
                    } else {
                        0.0
                    } + if inv.meeting_url.is_some() { 94.0 } else { 0.0 };
                    let compact = full_need * s > avail;
                    let join_w = if compact && (3.0 * 38.0 + 94.0) * s > avail {
                        32.0 * s
                    } else {
                        94.0 * s
                    };
                    if let Some(ref ev_id) = inv.event_id {
                        for (lbl, short, st, col) in [
                            (
                                t("mail.ui.reader.accept"),
                                "✓",
                                EventResponseStatus::Accepted,
                                c_ok,
                            ),
                            (
                                t("mail.ui.reader.tentative"),
                                "?",
                                EventResponseStatus::Tentative,
                                c_warn,
                            ),
                            (
                                t("mail.ui.reader.decline"),
                                "✕",
                                EventResponseStatus::Declined,
                                c_err,
                            ),
                        ] {
                            let lbl = if compact { short } else { lbl.as_str() };
                            let bw = if compact { 32.0 * s } else { 78.0 * s };
                            let r = UiRect::new(bx, by, bw, bh);
                            let active = inv.status == st;
                            draw_subtle_button(
                                canvas,
                                text,
                                r,
                                lbl,
                                r.contains(mx, my) || active,
                                if active { col.with_alpha(36) } else { c_bg },
                                col.with_alpha(48),
                                if active { col } else { c_border_soft },
                                if active { col } else { c_text_sec },
                                ui_font,
                                10.4 * s,
                                s,
                            );
                            self.hits.push((r, UiHit::RespondEvent(ev_id.clone(), st)));
                            bx += bw + 6.0 * s;
                        }
                    }
                    if let Some(ref url) = inv.meeting_url {
                        let jr = UiRect::new(bx, by, join_w, bh);
                        canvas.fill_rounded_rect(jr.x, jr.y, jr.w, jr.h, 4.0 * s, c_accent);
                        text.draw_text(
                            canvas,
                            &if join_w < 90.0 * s {
                                "↗".to_string()
                            } else {
                                t("mail.ui.reader.join")
                            },
                            jr.x as i32,
                            jr.y as i32,
                            jr.w as i32,
                            jr.h as i32,
                            TextStyle {
                                font_family: ui_font,
                                size: 10.6 * s,
                                bold: true,
                                color: c_accent_text,
                                align: TextAlign::Center,
                                ..TextStyle::default()
                            },
                        );
                        self.hits.push((jr, UiHit::OpenUrl(url.clone())));
                    }
                }
                banner_y += card_h + 12.0 * s;
            }

            // OpenPGP / S/MIME status (and "Entschlüsseln" for wrapped content)
            if let Some(crypto) = &msg.crypto {
                let bh = 30.0 * s;
                if banner_y + bh > content_y0 && banner_y < clip_bottom {
                    let col = if crypto.is_warning() {
                        c_err
                    } else if crypto.signature.as_ref().is_some_and(|sig| {
                        sig.status == vexel_mail_core::model::SignatureStatus::Valid
                    }) || crypto.encrypted && !crypto.wrapped
                    {
                        c_ok
                    } else {
                        c_info
                    };
                    canvas.fill_rounded_rect(
                        rx,
                        banner_y,
                        body_max_w as f32,
                        bh,
                        5.0 * s,
                        col.with_alpha(22),
                    );
                    canvas.stroke_rounded_rect(
                        rx,
                        banner_y,
                        body_max_w as f32,
                        bh,
                        5.0 * s,
                        1.0,
                        col.with_alpha(70),
                    );
                    let btn_w = if crypto.wrapped { 112.0 * s } else { 0.0 };
                    let label = if crypto.wrapped {
                        if crypto.encrypted {
                            tf("mail.ui.reader.encrypted", &[("kind", crypto.kind.label())])
                        } else {
                            tf(
                                "mail.ui.reader.signed_wrapped",
                                &[("kind", crypto.kind.label())],
                            )
                        }
                    } else {
                        crypto.summary(&msg.sender_email)
                    };
                    text.draw_ellipsized(
                        canvas,
                        &label,
                        (rx + 10.0 * s) as i32,
                        banner_y as i32,
                        (body_max_w as f32 - btn_w - 20.0 * s).max(60.0) as i32,
                        bh as i32,
                        TextStyle {
                            font_family: ui_font,
                            size: 11.0 * s,
                            color: col,
                            ..TextStyle::default()
                        },
                    );
                    if crypto.wrapped {
                        let br = UiRect::new(
                            rx + body_max_w as f32 - btn_w - 6.0 * s,
                            banner_y + 4.0 * s,
                            btn_w,
                            22.0 * s,
                        );
                        draw_subtle_button(
                            canvas,
                            text,
                            br,
                            &if crypto.encrypted {
                                t("mail.ui.reader.decrypt")
                            } else {
                                t("mail.ui.reader.open_content")
                            },
                            br.contains(mx, my),
                            c_bg,
                            col.with_alpha(36),
                            c_border_soft,
                            col,
                            ui_font,
                            10.4 * s,
                            s,
                        );
                        self.hits.push((br, UiHit::OpenEncrypted));
                    }
                }
                banner_y += bh + 10.0 * s;
            }

            // Blocked External Images Privacy Banner
            let blocked_imgs = self.reader_cache.as_ref().map_or(0, |c| c.external_images);
            if blocked_imgs > 0 && !input.remote_images_allowed {
                let bh = 30.0 * s;
                if banner_y + bh > content_y0 && banner_y < clip_bottom {
                    canvas.fill_rounded_rect(
                        rx,
                        banner_y,
                        body_max_w as f32,
                        bh,
                        5.0 * s,
                        c_info.with_alpha(22),
                    );
                    canvas.stroke_rounded_rect(
                        rx,
                        banner_y,
                        body_max_w as f32,
                        bh,
                        5.0 * s,
                        1.0,
                        c_info.with_alpha(70),
                    );
                    let load_w = 88.0 * s;
                    let trust_w = 132.0 * s;
                    let open_w = 112.0 * s;
                    let show_trust = body_max_w as f32 >= 480.0 * s;
                    let show_browser = body_max_w as f32 >= 360.0 * s;
                    let mut right_x = rx + body_max_w as f32 - 6.0 * s;
                    if show_browser {
                        let br =
                            UiRect::new(right_x - open_w, banner_y + 4.0 * s, open_w, 22.0 * s);
                        draw_subtle_button(
                            canvas,
                            text,
                            br,
                            &t("mail.ui.reader.load_in_browser"),
                            br.contains(mx, my),
                            c_bg,
                            c_info.with_alpha(36),
                            c_border_soft,
                            c_info,
                            ui_font,
                            10.2 * s,
                            s,
                        );
                        self.hits.push((br, UiHit::OpenHtmlInBrowser));
                        right_x = br.x - 5.0 * s;
                    }
                    if show_trust {
                        let tr =
                            UiRect::new(right_x - trust_w, banner_y + 4.0 * s, trust_w, 22.0 * s);
                        draw_subtle_button(
                            canvas,
                            text,
                            tr,
                            &t("mail.ui.reader.always_sender"),
                            tr.contains(mx, my),
                            c_bg,
                            c_accent_soft,
                            c_border_soft,
                            c_text,
                            ui_font,
                            10.2 * s,
                            s,
                        );
                        self.hits.push((tr, UiHit::TrustImageSender));
                        right_x = tr.x - 5.0 * s;
                    }
                    let lr = UiRect::new(right_x - load_w, banner_y + 4.0 * s, load_w, 22.0 * s);
                    draw_subtle_button(
                        canvas,
                        text,
                        lr,
                        &t("mail.ui.reader.load_images"),
                        lr.contains(mx, my),
                        c_bg,
                        c_info.with_alpha(48),
                        c_info.with_alpha(120),
                        c_info,
                        ui_font,
                        10.2 * s,
                        s,
                    );
                    self.hits.push((lr, UiHit::LoadRemoteImages));
                    right_x = lr.x - 8.0 * s;

                    let label = tn("mail.ui.reader.blocked_images", blocked_imgs);
                    text.draw_ellipsized(
                        canvas,
                        &label,
                        (rx + 10.0 * s) as i32,
                        banner_y as i32,
                        (right_x - (rx + 10.0 * s)).max(40.0) as i32,
                        bh as i32,
                        TextStyle {
                            font_family: ui_font,
                            size: 11.0 * s,
                            color: c_info,
                            ..TextStyle::default()
                        },
                    );
                }
            }

            // Draw ONLY visible rich blocks
            let ordered_sel = input
                .reader_selection
                .filter(|s| !s.is_empty())
                .map(|s| s.ordered());
            let active_find = if reader_find.open && !find_matches.is_empty() {
                Some(reader_find.current)
            } else {
                None
            };
            for (b_idx, entry) in layout.blocks.iter().enumerate() {
                if folded.is_some_and(|f| b_idx >= f.first_block) {
                    break;
                }
                let ry = content_y0 + entry.y_off - r_scroll;
                if ry + entry.height <= content_y0 {
                    continue;
                }
                if ry >= clip_bottom {
                    break;
                }
                let sel_range = ordered_sel.and_then(|(st, en)| {
                    if b_idx < st.block || b_idx > en.block || entry.plain_text.is_empty() {
                        return None;
                    }
                    let a = if b_idx == st.block {
                        clamp_boundary(&entry.plain_text, st.byte)
                    } else {
                        0
                    };
                    let b = if b_idx == en.block {
                        clamp_boundary(&entry.plain_text, en.byte)
                    } else {
                        entry.plain_text.len()
                    };
                    (b > a).then_some((a, b))
                });
                let block_matches: Vec<(usize, usize, bool)> = find_matches
                    .iter()
                    .enumerate()
                    .filter(|(_, m)| m.block == b_idx)
                    .map(|(mi, m)| (m.start, m.end, active_find == Some(mi)))
                    .collect();
                if let Some((hit_rect, url)) = draw_rich_block(
                    canvas,
                    text,
                    entry,
                    rx,
                    ry,
                    body_max_w as f32,
                    content_y0,
                    clip_bottom,
                    (mx, my),
                    sel_range,
                    &block_matches,
                    input.remote_images_allowed,
                    input.remote_images,
                    ui_font,
                    mono_font,
                    c_surface,
                    c_crust,
                    c_border_soft,
                    c_accent,
                    c_info,
                    c_warn,
                    if entry.dim { c_text_muted } else { c_text },
                    c_text_sec,
                    s,
                ) {
                    self.hits.push((hit_rect, UiHit::OpenUrl(url)));
                }
            }

            // Toggle in front of the quoted tail: "···  Zitierten Text anzeigen / ausblenden".
            if let Some(fold) = &layout.fold {
                let ty = content_y0 + fold.y - r_scroll;
                let th = QUOTE_TOGGLE_H * s;
                if ty + th > content_y0 && ty < clip_bottom {
                    let label = if folded.is_some() {
                        t("mail.ui.reader.show_quoted")
                    } else {
                        t("mail.ui.reader.hide_quoted")
                    };
                    let style = TextStyle {
                        font_family: ui_font,
                        size: 10.8 * s,
                        color: c_text_sec,
                        ..TextStyle::default()
                    };
                    let dots_w = 30.0 * s;
                    let tw = (text.measure_width(&label, style) + dots_w + 12.0 * s)
                        .min(body_max_w as f32);
                    let r = UiRect::new(rx, ty, tw, th);
                    let hovered = r.contains(mx, my);
                    canvas.fill_rounded_rect(
                        r.x,
                        r.y,
                        r.w,
                        r.h,
                        th * 0.5,
                        if hovered { c_hover } else { c_surface },
                    );
                    canvas.stroke_rounded_rect(r.x, r.y, r.w, r.h, th * 0.5, 1.0, c_border_soft);
                    let dot = (3.0 * s).round();
                    for i in 0..3 {
                        canvas.fill_rounded_rect(
                            r.x + 10.0 * s + i as f32 * 5.5 * s,
                            (r.y + (th - dot) * 0.5).round(),
                            dot,
                            dot,
                            dot * 0.5,
                            if hovered { c_text } else { c_text_sec },
                        );
                    }
                    text.draw_ellipsized(
                        canvas,
                        &label,
                        (r.x + dots_w) as i32,
                        r.y as i32,
                        (r.w - dots_w - 8.0 * s).max(1.0) as i32,
                        r.h as i32,
                        TextStyle {
                            color: if hovered { c_text } else { c_text_sec },
                            ..style
                        },
                    );
                    self.hits.push((r, UiHit::ToggleQuotedText));
                }
            }

            // Attachments chips
            let chips_y = content_y0 + layout.attachments_y - fold_shift - r_scroll;
            if !layout.chips.is_empty() && chips_y < clip_bottom {
                canvas.fill_rect(rx, chips_y, body_max_w as f32, 1.0, c_border_soft);
                let chip_h = 25.0 * s;
                let save_w = ATTACHMENT_SAVE_W * s;
                for chip in &layout.chips {
                    let (ax, ry, aw) = (
                        rx + chip.x,
                        chips_y + 10.0 * s + chip.row as f32 * 30.0 * s,
                        chip.w,
                    );
                    if ry + chip_h <= content_y0 || ry >= clip_bottom {
                        continue;
                    }
                    let local = chip
                        .attachment
                        .and_then(|i| msg.attachments.get(i))
                        .and_then(|a| a.local_path.as_ref())
                        .filter(|_| chip.local);
                    let extra = if local.is_some() { save_w } else { 0.0 };
                    let chip_r = UiRect::new(ax, ry, aw, chip_h);
                    // A chip that is not downloaded yet does nothing: no hover either.
                    let clickable = local.is_some() || chip.attachment.is_none();
                    let hovered = clickable && chip_r.contains(mx, my);
                    canvas.fill_rounded_rect(
                        ax,
                        ry,
                        aw,
                        chip_h,
                        6.0 * s,
                        if hovered { c_hover } else { c_surface },
                    );
                    canvas.stroke_rounded_rect(
                        ax,
                        ry,
                        aw,
                        chip_h,
                        6.0 * s,
                        1.0,
                        if hovered { c_accent } else { c_border_soft },
                    );
                    text.draw_ellipsized(
                        canvas,
                        &chip.label,
                        (ax + 9.0 * s) as i32,
                        ry as i32,
                        (aw - 18.0 * s - extra) as i32,
                        chip_h as i32,
                        TextStyle {
                            font_family: ui_font,
                            size: 11.2 * s,
                            color: if chip.attachment.is_none() {
                                c_accent
                            } else {
                                c_text
                            },
                            ..TextStyle::default()
                        },
                    );
                    match (chip.attachment, local) {
                        (Some(i), Some(lp)) => {
                            // Chip body opens, the ↓ at its end saves ("Speichern unter").
                            let save_r = UiRect::new(ax + aw - save_w, ry, save_w, chip_h);
                            canvas.fill_rect(save_r.x, ry + 5.0 * s, 1.0, 15.0 * s, c_border_soft);
                            if save_r.contains(mx, my) {
                                canvas.fill_rounded_rect(
                                    save_r.x + 2.0 * s,
                                    ry + 3.0 * s,
                                    save_r.w - 5.0 * s,
                                    19.0 * s,
                                    4.0 * s,
                                    c_accent_soft,
                                );
                            }
                            text.draw_text(
                                canvas,
                                "↓",
                                save_r.x as i32,
                                ry as i32,
                                save_r.w as i32,
                                chip_h as i32,
                                TextStyle {
                                    font_family: ui_font,
                                    size: 12.0 * s,
                                    bold: true,
                                    color: c_accent,
                                    align: TextAlign::Center,
                                    ..TextStyle::default()
                                },
                            );
                            self.hits.push((
                                UiRect::new(ax, ry, aw - save_w, chip_h),
                                UiHit::OpenAttachment(lp.clone()),
                            ));
                            self.hits.push((save_r, UiHit::SaveAttachment(i)));
                        }
                        (None, _) => {
                            self.hits.push((chip_r, UiHit::SaveAllAttachments));
                        }
                        _ => {}
                    }
                }
            }

            // Conversation: the other mails of this thread, oldest first.
            if !input.conversation.is_empty() {
                let mut cy = content_y0 + conv_y - r_scroll;
                canvas.fill_rect(rx, cy, body_max_w as f32, 1.0, c_border_soft);
                cy += 8.0 * s;
                if cy + 22.0 * s > content_y0 && cy < clip_bottom {
                    text.draw_text(
                        canvas,
                        &tn("mail.ui.reader.conversation", input.conversation.len()),
                        rx as i32,
                        cy as i32,
                        body_max_w,
                        (20.0 * s) as i32,
                        TextStyle {
                            font_family: ui_font,
                            size: 10.0 * s,
                            bold: true,
                            color: c_text_muted,
                            ..TextStyle::default()
                        },
                    );
                }
                cy += 26.0 * s;
                for other in input.conversation {
                    if cy > clip_bottom {
                        break;
                    }
                    let r = UiRect::new(rx, cy, body_max_w as f32, conv_row_h - 4.0 * s);
                    if r.y + r.h > content_y0 {
                        let hov = r.contains(mx, my);
                        canvas.fill_rounded_rect(
                            r.x,
                            r.y,
                            r.w,
                            r.h,
                            5.0 * s,
                            if hov { c_hover } else { c_surface },
                        );
                        let own = other.folder_role == FolderRole::Sent;
                        let who = if own {
                            tf(
                                "mail.ui.reader.you_to",
                                &[("recipients", &other.recipients.join(", "))],
                            )
                        } else {
                            other.sender_name.clone()
                        };
                        let when = other.formatted_time();
                        let when_w = 70.0 * s;
                        text.draw_ellipsized(
                            canvas,
                            &who,
                            (r.x + 10.0 * s) as i32,
                            (r.y + 2.0 * s) as i32,
                            (r.w * 0.45) as i32,
                            (16.0 * s) as i32,
                            TextStyle {
                                font_family: ui_font,
                                size: 11.4 * s,
                                bold: other.unread,
                                color: if own { c_accent } else { c_text },
                                ..TextStyle::default()
                            },
                        );
                        text.draw_text(
                            canvas,
                            &when,
                            (r.x + r.w - when_w - 8.0 * s) as i32,
                            (r.y + 2.0 * s) as i32,
                            when_w as i32,
                            (16.0 * s) as i32,
                            TextStyle {
                                font_family: ui_font,
                                size: 10.4 * s,
                                color: c_text_muted,
                                align: TextAlign::Right,
                                ..TextStyle::default()
                            },
                        );
                        text.draw_ellipsized(
                            canvas,
                            &other.snippet,
                            (r.x + 10.0 * s) as i32,
                            (r.y + 17.0 * s) as i32,
                            (r.w - 20.0 * s) as i32,
                            (16.0 * s) as i32,
                            TextStyle {
                                font_family: ui_font,
                                size: 10.6 * s,
                                color: c_text_sec,
                                ..TextStyle::default()
                            },
                        );
                        self.hits
                            .push((r, UiHit::OpenConversationMessage(other.id.clone())));
                    }
                    cy += conv_row_h;
                }
            }

            // Reader scrollbar
            if let Some(sb) = ScrollbarMetrics::compute(
                reader_x + reader_w - 8.0 * s,
                content_y0 + 4.0 * s,
                5.0 * s,
                content_h_avail - 8.0 * s,
                total_h as usize,
                content_h_avail as usize,
                r_scroll as usize,
                24.0 * s,
            ) {
                sb.render(canvas, false, false, theme);
            }

            // Links/RSVP buttons scrolled under the header or the quick-reply bar must not be
            // clickable through them.
            clip_hits_to(
                &mut self.hits,
                reader_hits_start,
                UiRect::new(reader_x, content_y0, reader_w, content_h_avail),
            );

            // Opaque Reader Header drawn AFTER scrolled body (clips top scroll overflow cleanly!)
            canvas.fill_rect(reader_x, body_y, reader_w, header_h, c_bg);
            canvas.fill_rect(
                reader_x,
                body_y + header_h - 1.0,
                reader_w,
                1.0,
                c_border_soft,
            );

            // Optional In-Mail Find Bar (Ctrl+F), pinned directly under the reader header
            if reader_find.open {
                let fy = body_y + header_h;
                canvas.fill_rect(reader_x, fy, reader_w, find_bar_h, c_titlebar);
                canvas.fill_rect(
                    reader_x,
                    fy + find_bar_h - 1.0,
                    reader_w,
                    1.0,
                    c_border_soft,
                );
                let btn_h = (22.0 * s).round();
                let btn_y = fy + ((find_bar_h - btn_h) * 0.5).round();
                let close_w = (24.0 * s).round();
                let nav_w = (24.0 * s).round();
                let count_w = (72.0 * s).round();
                let right_end = reader_x + reader_w - pad;
                let close_r = UiRect::new(right_end - close_w, btn_y, close_w, btn_h);
                let next_r = UiRect::new(close_r.x - 4.0 * s - nav_w, btn_y, nav_w, btn_h);
                let prev_r = UiRect::new(next_r.x - 4.0 * s - nav_w, btn_y, nav_w, btn_h);
                let count_x = prev_r.x - 8.0 * s - count_w;
                let input_x = reader_x + pad;
                let input_w = (count_x - input_x - 8.0 * s).max(100.0 * s);

                reader_find.input.focused = input.focus == FocusTarget::ReaderFind;
                let find_res = reader_find.input.render(
                    canvas,
                    text,
                    input_x,
                    btn_y,
                    input_w,
                    btn_h,
                    s,
                    theme,
                    &t("mail.ui.reader.find_placeholder"),
                    11.4 * s,
                    None,
                );
                self.hits.push((find_res.box_rect, UiHit::ReaderFindBox));
                self.hits.extend(super::clear_button_hit(
                    &find_res,
                    &reader_find.input,
                    FocusTarget::ReaderFind,
                ));

                let count_lbl = if reader_find.input.text().trim().is_empty() {
                    String::new()
                } else if find_matches.is_empty() {
                    t("mail.ui.reader.find_no_matches")
                } else {
                    tf(
                        "mail.ui.reader.find_count",
                        &[
                            ("current", &(reader_find.current + 1).to_string()),
                            ("total", &find_matches.len().to_string()),
                        ],
                    )
                };
                if !count_lbl.is_empty() {
                    text.draw_text(
                        canvas,
                        &count_lbl,
                        count_x as i32,
                        btn_y as i32,
                        count_w as i32,
                        btn_h as i32,
                        TextStyle {
                            font_family: ui_font,
                            size: 10.6 * s,
                            color: if find_matches.is_empty() {
                                c_err
                            } else {
                                c_text_sec
                            },
                            align: TextAlign::Right,
                            ..TextStyle::default()
                        },
                    );
                }

                for (r, lbl, hit) in [
                    (prev_r, "↑", UiHit::ReaderFindPrev),
                    (next_r, "↓", UiHit::ReaderFindNext),
                    (close_r, "✕", UiHit::ReaderFindClose),
                ] {
                    draw_subtle_button(
                        canvas,
                        text,
                        r,
                        lbl,
                        r.contains(mx, my),
                        c_surface,
                        c_hover,
                        c_border_soft,
                        c_text_sec,
                        ui_font,
                        11.0 * s,
                        s,
                    );
                    self.hits.push((r, hit));
                }
            }

            // Row 1: Full-width Subject
            let subj_max_w = (reader_w - pad * 2.0).max(80.0 * s);
            text.draw_ellipsized(
                canvas,
                &msg.subject,
                (reader_x + pad) as i32,
                (body_y + 10.0 * s) as i32,
                subj_max_w as i32,
                (26.0 * s) as i32,
                TextStyle {
                    font_family: ui_font,
                    size: 15.0 * s,
                    bold: true,
                    color: c_text,
                    ..TextStyle::default()
                },
            );

            // Row 2: Action buttons bar (Antworten, Allen antworten, Weiterleiten, Stern,
            // Ungelesen, Archivieren, Verschieben, Löschen). In a narrow reader the buttons that don't fit are left out by
            // priority (all stay reachable via shortcuts) instead of running off the edge.
            let act_h = (23.0 * s).round();
            let act_y = body_y + 40.0 * s;
            let gap = 4.0 * s;
            // (label, width, priority: lower = kept longer, hit, label color, font size)
            // The widths fit the German labels; the English ones are all shorter.
            let mut actions: Vec<(String, f32, u8, UiHit, Color, f32)> = vec![
                if msg.folder_role == FolderRole::Drafts {
                    (
                        t("mail.ui.reader.edit"),
                        72.0,
                        0,
                        UiHit::EditDraft,
                        c_accent,
                        10.8,
                    )
                } else {
                    (
                        t("mail.ui.reader.reply"),
                        68.0,
                        0,
                        UiHit::ReplyBtn,
                        c_text,
                        10.8,
                    )
                },
                (
                    t("mail.ui.reader.reply_all"),
                    96.0,
                    6,
                    UiHit::ReplyAllBtn,
                    c_text,
                    10.8,
                ),
                (
                    t("mail.ui.reader.forward"),
                    78.0,
                    4,
                    UiHit::ForwardBtn,
                    c_text,
                    10.8,
                ),
                (
                    if msg.flagged { "★" } else { "☆" }.to_string(),
                    24.0,
                    3,
                    UiHit::FlagBtn,
                    if msg.flagged { c_warn } else { c_text_sec },
                    12.2,
                ),
                (
                    if msg.unread {
                        t("mail.ui.reader.mark_read")
                    } else {
                        t("mail.ui.reader.mark_unread")
                    },
                    64.0,
                    7,
                    UiHit::ToggleUnreadBtn,
                    c_text_sec,
                    10.5,
                ),
                (
                    t("mail.ui.reader.archive"),
                    72.0,
                    1,
                    UiHit::ArchiveBtn,
                    c_text_sec,
                    10.5,
                ),
                (
                    t("mail.ui.reader.move"),
                    88.0,
                    5,
                    UiHit::MoveBtn,
                    c_text_sec,
                    10.5,
                ),
                (
                    t("mail.ui.reader.delete"),
                    52.0,
                    2,
                    UiHit::DeleteBtn,
                    c_text_sec,
                    10.5,
                ),
                if msg.folder_role == FolderRole::Spam {
                    (
                        t("mail.ui.reader.not_spam"),
                        66.0,
                        3,
                        UiHit::SpamBtn,
                        c_text_sec,
                        10.5,
                    )
                } else {
                    (
                        t("mail.ui.reader.spam"),
                        44.0,
                        8,
                        UiHit::SpamBtn,
                        c_text_sec,
                        10.5,
                    )
                },
                (
                    t("mail.ui.reader.print"),
                    58.0,
                    9,
                    UiHit::PrintBtn,
                    c_text_sec,
                    10.5,
                ),
                (
                    t("mail.ui.reader.source"),
                    64.0,
                    10,
                    UiHit::ViewSource,
                    c_text_sec,
                    10.5,
                ),
            ];
            // Unsubscribing from spam only confirms the address to the sender.
            if msg.list_unsubscribe.is_some() && msg.folder_role != FolderRole::Spam {
                actions.push((
                    t("mail.ui.reader.unsubscribe"),
                    78.0,
                    5,
                    UiHit::Unsubscribe,
                    c_info,
                    10.5,
                ));
            }
            // Not offered: answering/reading state/spam for a draft, spam for sent mail.
            let offered = |hit: &UiHit| match msg.folder_role {
                FolderRole::Drafts => !matches!(
                    hit,
                    UiHit::ReplyAllBtn | UiHit::ToggleUnreadBtn | UiHit::SpamBtn
                ),
                FolderRole::Sent => !matches!(hit, UiHit::SpamBtn),
                _ => true,
            };
            let avail_w = reader_w - pad * 2.0;
            let mut by_priority: Vec<usize> = (0..actions.len())
                .filter(|&i| offered(&actions[i].3))
                .collect();
            by_priority.sort_by_key(|&i| actions[i].2);
            let mut shown = vec![false; actions.len()];
            let mut used_w = 0.0;
            for i in by_priority {
                let w = (actions[i].1 * s).round() + gap;
                if used_w + w - gap <= avail_w {
                    used_w += w;
                    shown[i] = true;
                }
            }
            let mut ax = reader_x + pad;
            for (i, (label, w, _, hit, fg, size)) in actions.iter().enumerate() {
                if !shown[i] {
                    continue;
                }
                let r = UiRect::new(ax, act_y, (w * s).round(), act_h);
                ax += r.w + gap;
                let hovered = r.contains(mx, my);
                let is_delete = matches!(hit, UiHit::DeleteBtn);
                draw_subtle_button(
                    canvas,
                    text,
                    r,
                    label,
                    hovered,
                    c_surface,
                    if is_delete {
                        c_err.with_alpha(36)
                    } else {
                        c_hover
                    },
                    c_border_soft,
                    if is_delete && hovered { c_err } else { *fg },
                    ui_font,
                    size * s,
                    s,
                );
                self.hits.push((r, hit.clone()));
            }
            let actions_end_x = ax - gap;

            if msg.body_html.is_some() {
                let html_w = (72.0 * s).round();
                let html_r = UiRect::new(reader_x + reader_w - pad - html_w, act_y, html_w, act_h);
                if html_r.x > actions_end_x + 6.0 * s {
                    draw_subtle_button(
                        canvas,
                        text,
                        html_r,
                        &t("mail.ui.reader.browser"),
                        html_r.contains(mx, my),
                        c_surface,
                        c_info.with_alpha(36),
                        c_border_soft,
                        c_info,
                        ui_font,
                        10.6 * s,
                        s,
                    );
                    self.hits.push((html_r, UiHit::OpenHtmlInBrowser));
                }
            }

            // Row 3: Sender avatar + metadata row
            let meta_y = body_y + 72.0 * s;
            let av_sz = 30.0 * s;
            let proto_col = account_color(
                input.accounts,
                input.account_colors,
                &msg.account_id,
                &acc_palette,
            );
            canvas.fill_rounded_rect(
                reader_x + pad,
                meta_y,
                av_sz,
                av_sz,
                7.0 * s,
                proto_col.with_alpha(40),
            );
            text.draw_text(
                canvas,
                &msg.sender_initials(),
                (reader_x + pad) as i32,
                meta_y as i32,
                av_sz as i32,
                av_sz as i32,
                TextStyle {
                    font_family: ui_font,
                    size: 11.2 * s,
                    bold: true,
                    color: proto_col,
                    align: TextAlign::Center,
                    ..TextStyle::default()
                },
            );

            // Which account the mail came in on (only worth saying with several), right of
            // the sender; the sender's name ends before it.
            let acc_style = TextStyle {
                font_family: ui_font,
                size: 10.8 * s,
                color: c_text_muted,
                align: TextAlign::Right,
                ..TextStyle::default()
            };
            let acc_label = input
                .accounts
                .iter()
                .find(|a| a.id == msg.account_id)
                .filter(|_| input.accounts.len() > 1)
                .map(|acc| {
                    let w = text
                        .measure_width(acc.display_name(), acc_style)
                        .min(104.0 * s);
                    (acc, w)
                });
            let sender_x = reader_x + pad + av_sz + 10.0 * s;
            // What the two lines next to the avatar have. In a narrow reader the account
            // label goes before the sender's name is squeezed (the two used to overlap).
            let row_w = (reader_x + reader_w - pad - sender_x).max(1.0);
            let acc_label = acc_label.filter(|(_, w)| row_w - (w + 30.0 * s) >= 90.0 * s);
            let acc_reserved = acc_label.map_or(0.0, |(_, w)| w + 30.0 * s);
            let sender_w = (row_w - acc_reserved).max(1.0);
            text.draw_ellipsized(
                canvas,
                &msg.sender_name,
                sender_x as i32,
                meta_y as i32,
                sender_w as i32,
                (15.0 * s) as i32,
                TextStyle {
                    font_family: ui_font,
                    size: 12.2 * s,
                    bold: true,
                    color: c_text,
                    ..TextStyle::default()
                },
            );
            // Long recipient lists (mailing lists, all-hands) were joined and shaped in full
            // every frame; show the first few and a count.
            let to_str = if msg.recipients.len() > 3 {
                tnf(
                    "mail.ui.reader.recipients_more",
                    msg.recipients.len() - 3,
                    &[("recipients", &msg.recipients[..3].join(", "))],
                )
            } else {
                msg.recipients.join(", ")
            };
            let addr_line = format!("{}  →  {}", msg.sender_email, to_str);
            let ts = msg.formatted_reader_time();
            let ts_style = TextStyle {
                font_family: ui_font,
                size: 10.8 * s,
                color: c_text_muted,
                align: TextAlign::Right,
                ..TextStyle::default()
            };
            // The addresses end before the date; too little room, and only the date is shown.
            let addr_w = row_w - text.measure_width(&ts, ts_style).min(110.0 * s) - 12.0 * s;
            if addr_w >= 48.0 * s {
                text.draw_ellipsized(
                    canvas,
                    &addr_line,
                    sender_x as i32,
                    (meta_y + 15.0 * s) as i32,
                    addr_w as i32,
                    (15.0 * s) as i32,
                    TextStyle {
                        font_family: ui_font,
                        size: 10.8 * s,
                        color: c_text_muted,
                        ..TextStyle::default()
                    },
                );
            }

            if let Some((acc, name_w)) = acc_label {
                let right = reader_x + reader_w - pad;
                text.draw_ellipsized(
                    canvas,
                    acc.display_name(),
                    (right - name_w - 1.0 * s) as i32,
                    meta_y as i32,
                    (name_w + 1.0 * s) as i32,
                    (15.0 * s) as i32,
                    acc_style,
                );
                let dot = 6.0 * s;
                canvas.fill_rounded_rect(
                    right - name_w - dot - 6.0 * s,
                    meta_y + (15.0 * s - dot) * 0.5,
                    dot,
                    dot,
                    dot * 0.5,
                    account_color(input.accounts, input.account_colors, &acc.id, &acc_palette),
                );
            }
            text.draw_text(
                canvas,
                &ts,
                (reader_x + reader_w - pad - 110.0 * s) as i32,
                (meta_y + 16.0 * s) as i32,
                (110.0 * s) as i32,
                (15.0 * s) as i32,
                ts_style,
            );

            // Quick Reply Bar docked at bottom of Reader
            if quick_h > 0.0 {
                let qr_y = body_y + reader_top_h;
                canvas.fill_rect(reader_x, qr_y, reader_w, quick_h, c_surface);
                canvas.fill_rect(reader_x, qr_y, reader_w, 1.0, c_border_soft);

                let send_w = (76.0 * s).round();
                let input_h = (28.0 * s).round();
                let input_y = qr_y + (quick_h - input_h) * 0.5;
                let input_w = (reader_w - pad * 2.0 - send_w - 8.0 * s).max(80.0 * s);

                quick_reply_input.focused = input.focus == FocusTarget::QuickReply;
                let qr_placeholder = tf(
                    "mail.ui.reader.quick_reply",
                    &[("name", &quick_reply_party(msg))],
                );
                let qr_res = quick_reply_input.render(
                    canvas,
                    text,
                    reader_x + pad,
                    input_y,
                    input_w,
                    input_h,
                    s,
                    theme,
                    &qr_placeholder,
                    12.0 * s,
                    None,
                );
                self.hits.push((qr_res.box_rect, UiHit::QuickReplyBox));
                self.hits.extend(super::clear_button_hit(
                    &qr_res,
                    quick_reply_input,
                    FocusTarget::QuickReply,
                ));

                let send_r =
                    UiRect::new(reader_x + pad + input_w + 8.0 * s, input_y, send_w, input_h);
                canvas.fill_rounded_rect(send_r.x, send_r.y, send_r.w, send_r.h, 5.0 * s, c_accent);
                text.draw_text(
                    canvas,
                    &t("mail.ui.reader.send"),
                    send_r.x as i32,
                    send_r.y as i32,
                    send_r.w as i32,
                    send_r.h as i32,
                    TextStyle {
                        font_family: ui_font,
                        size: 12.0 * s,
                        bold: true,
                        color: c_accent_text,
                        align: TextAlign::Center,
                        ..TextStyle::default()
                    },
                );
                self.hits.push((send_r, UiHit::QuickReplySend));
            }
        } else {
            self.reader_max_scroll = 0.0;
            self.reader_content_rect = UiRect::default();
            text.draw_text(
                canvas,
                &t("mail.ui.reader.nothing_selected"),
                reader_x as i32,
                (body_y + body_h * 0.45) as i32,
                reader_w as i32,
                (26.0 * s) as i32,
                TextStyle {
                    font_family: ui_font,
                    size: 13.0 * s,
                    color: c_text_muted,
                    align: TextAlign::Center,
                    ..TextStyle::default()
                },
            );
        }
    }
}

/// Width of the "save as" button at the end of a downloaded attachment's chip (unscaled).
const ATTACHMENT_SAVE_W: f32 = 26.0;

/// Lays out the reader's attachment chips, wrapping into rows of `max_w`: one chip per
/// attachment and, with two or more downloaded ones, "save all".
fn layout_attachment_chips(
    text: &mut TextEngine,
    attachments: &[vexel_mail_core::model::Attachment],
    max_w: f32,
    ui_font: Option<&str>,
    s: f32,
) -> Vec<AttachmentChip> {
    let style = TextStyle {
        font_family: ui_font,
        size: 11.2 * s,
        ..TextStyle::default()
    };
    let mut chips: Vec<AttachmentChip> = attachments
        .iter()
        .enumerate()
        .map(|(i, att)| AttachmentChip {
            label: clip_label(&format!("📎 {} ({})", att.filename, att.formatted_size()))
                .into_owned(),
            attachment: Some(i),
            local: att.local_path.is_some(),
            x: 0.0,
            row: 0,
            w: 0.0,
        })
        .collect();
    if chips.iter().filter(|c| c.local).count() >= 2 {
        chips.push(AttachmentChip {
            label: t("mail.ui.reader.save_all"),
            attachment: None,
            local: false,
            x: 0.0,
            row: 0,
            w: 0.0,
        });
    }
    let (mut x, mut row) = (0.0f32, 0usize);
    for chip in &mut chips {
        let extra = if chip.local {
            ATTACHMENT_SAVE_W * s
        } else {
            0.0
        };
        chip.w = (text.measure_width(&chip.label, style) + 20.0 * s + extra).min(max_w);
        if x > 0.0 && x + chip.w > max_w {
            x = 0.0;
            row += 1;
        }
        chip.x = x;
        chip.row = row;
        x += chip.w + 8.0 * s;
    }
    chips
}

/// Whom the quick reply goes to: the sender, or for an own mail its first recipient (name
/// only) and how many more.
fn quick_reply_party(msg: &Message) -> String {
    if !msg.is_own_mail() || msg.recipients.is_empty() {
        return msg.sender_name.clone();
    }
    let first = msg.recipients[0].trim();
    let first = match first.find('<') {
        Some(pos) if pos > 0 => first[..pos].trim().trim_matches('"'),
        _ => first,
    };
    match msg.recipients.len() {
        1 => first.to_string(),
        n => format!("{first} +{}", n - 1),
    }
}

struct BlockTextLayout {
    plain_text: String,
    lines: Vec<(usize, usize)>,
    x_off: f32,
    y_text_off: f32,
    line_h: f32,
    font_size: f32,
    bold: bool,
    monospace: bool,
    /// The lines of each cell of a table row.
    cells: Vec<Vec<(usize, usize)>>,
}

/// Height of a table row whose cells need one line each (unscaled).
const TABLE_ROW_H: f32 = 28.0;

fn clamp_boundary(s: &str, idx: usize) -> usize {
    let mut i = idx.min(s.len());
    while i > 0 && !s.is_char_boundary(i) {
        i -= 1;
    }
    i
}

/// Splits `s` on explicit newlines and soft-wraps each paragraph to `max_w`.
fn wrap_multiline_segments(
    text: &mut TextEngine,
    s: &str,
    max_w: f32,
    style: TextStyle<'_>,
) -> Vec<(usize, usize)> {
    if s.is_empty() {
        return Vec::new();
    }
    let mut out = Vec::new();
    let mut offset = 0usize;
    for part in s.split('\n') {
        let trimmed_part = part.strip_suffix('\r').unwrap_or(part);
        let segs = wrap_line_segments(text, trimmed_part, max_w, style);
        for (a, b) in segs {
            out.push((offset + a, offset + b));
        }
        offset += part.len() + 1;
    }
    out
}

/// Finds all case-insensitive non-overlapping byte ranges of `needle_lower` in `hay`.
fn find_case_insensitive_ranges(hay: &str, needle_lower: &str) -> Vec<(usize, usize)> {
    if needle_lower.is_empty() || hay.is_empty() {
        return Vec::new();
    }
    let mut lower = String::with_capacity(hay.len());
    let mut map: Vec<usize> = Vec::with_capacity(hay.len() + 1);
    for (orig_idx, ch) in hay.char_indices() {
        for lc in ch.to_lowercase() {
            let len = lc.len_utf8();
            for _ in 0..len {
                map.push(orig_idx);
            }
            lower.push(lc);
        }
    }
    map.push(hay.len());

    let mut out = Vec::new();
    let mut from = 0usize;
    while let Some(pos) = lower[from..].find(needle_lower) {
        let start_l = from + pos;
        let end_l = start_l + needle_lower.len();
        let orig_start = map[start_l];
        let orig_end = map[end_l];
        if orig_end > orig_start {
            out.push((orig_start, orig_end));
        }
        from = end_l;
    }
    out
}

#[allow(clippy::too_many_arguments)]
fn layout_rich_block(
    text: &mut TextEngine,
    block: &RichBlock,
    body_max_w: i32,
    join_top: bool,
    remote_images_allowed: bool,
    remote_images: &crate::images::RemoteImageCache,
    ui_font: Option<&str>,
    mono_font: Option<&str>,
    s: f32,
) -> (f32, f32, BlockTextLayout) {
    match block {
        RichBlock::Heading { level, text: t } => {
            let size = match level {
                1 => 16.0 * s,
                2 => 14.4 * s,
                _ => 13.0 * s,
            };
            let line_h = (size * 1.32).round().max(1.0);
            let style = TextStyle {
                font_family: ui_font,
                size,
                bold: true,
                ..TextStyle::default()
            };
            let lines = wrap_multiline_segments(text, t, body_max_w as f32, style);
            let h = (lines.len().max(1) as f32 * line_h) + 4.0 * s;
            (
                h,
                9.0 * s,
                BlockTextLayout {
                    plain_text: t.clone(),
                    lines,
                    x_off: 0.0,
                    y_text_off: 0.0,
                    line_h,
                    font_size: size,
                    bold: true,
                    monospace: false,
                    cells: Vec::new(),
                },
            )
        }
        RichBlock::Paragraph { text: t, bold } => {
            let size = 12.8 * s;
            let line_h = (size * 1.46).round().max(1.0);
            let style = TextStyle {
                font_family: ui_font,
                size,
                bold: *bold,
                ..TextStyle::default()
            };
            let lines = wrap_multiline_segments(text, t, body_max_w as f32, style);
            let h = lines.len().max(1) as f32 * line_h;
            (
                h,
                11.0 * s,
                BlockTextLayout {
                    plain_text: t.clone(),
                    lines,
                    x_off: 0.0,
                    y_text_off: 0.0,
                    line_h,
                    font_size: size,
                    bold: *bold,
                    monospace: false,
                    cells: Vec::new(),
                },
            )
        }
        RichBlock::Quote { depth, text: t } => {
            let indent = ((*depth).saturating_sub(1) as f32) * 10.0 * s;
            let inner_w = (body_max_w as f32 - indent - 22.0 * s).max(80.0);
            let size = 12.1 * s;
            let line_h = (size * 1.42).round().max(1.0);
            let style = TextStyle {
                font_family: ui_font,
                size,
                ..TextStyle::default()
            };
            let lines = wrap_multiline_segments(text, t, inner_w, style);
            let h = lines.len().max(1) as f32 * line_h + 14.0 * s;
            let pad_top = if join_top { 4.0 * s } else { 7.0 * s };
            (
                h,
                10.0 * s,
                BlockTextLayout {
                    plain_text: t.clone(),
                    lines,
                    x_off: indent + 12.0 * s,
                    y_text_off: pad_top,
                    line_h,
                    font_size: size,
                    bold: false,
                    monospace: false,
                    cells: Vec::new(),
                },
            )
        }
        RichBlock::ListItem { text: t } => {
            let inner_w = (body_max_w as f32 - 18.0 * s).max(80.0);
            let size = 12.5 * s;
            let line_h = (size * 1.42).round().max(1.0);
            let style = TextStyle {
                font_family: ui_font,
                size,
                ..TextStyle::default()
            };
            let lines = wrap_multiline_segments(text, t, inner_w, style);
            let h = lines.len().max(1) as f32 * line_h;
            (
                h,
                6.0 * s,
                BlockTextLayout {
                    plain_text: t.clone(),
                    lines,
                    x_off: 16.0 * s,
                    y_text_off: 0.0,
                    line_h,
                    font_size: size,
                    bold: false,
                    monospace: false,
                    cells: Vec::new(),
                },
            )
        }
        RichBlock::Code { text: t } => {
            let inner_w = (body_max_w as f32 - 20.0 * s).max(80.0);
            let size = 11.4 * s;
            let line_h = (size * 1.45).round().max(1.0);
            let style = TextStyle {
                font_family: mono_font,
                monospace: true,
                size,
                ..TextStyle::default()
            };
            let lines = wrap_multiline_segments(text, t, inner_w, style);
            let h = lines.len().max(1) as f32 * line_h + 18.0 * s;
            (
                h,
                11.0 * s,
                BlockTextLayout {
                    plain_text: t.clone(),
                    lines,
                    x_off: 10.0 * s,
                    y_text_off: 9.0 * s,
                    line_h,
                    font_size: size,
                    bold: false,
                    monospace: true,
                    cells: Vec::new(),
                },
            )
        }
        RichBlock::Link { label, .. } => {
            let h = 25.0 * s;
            let lines = if label.is_empty() {
                Vec::new()
            } else {
                vec![(0, label.len())]
            };
            (
                h,
                7.0 * s,
                BlockTextLayout {
                    plain_text: label.clone(),
                    lines,
                    x_off: 9.0 * s,
                    y_text_off: 0.0,
                    line_h: h,
                    font_size: 11.8 * s,
                    bold: false,
                    monospace: false,
                    cells: Vec::new(),
                },
            )
        }
        RichBlock::Image { url, alt } => {
            // Blocked images show what they are, if the mail says so.
            if !remote_images_allowed && alt.is_empty() {
                return (
                    0.0,
                    0.0,
                    BlockTextLayout {
                        plain_text: String::new(),
                        lines: Vec::new(),
                        x_off: 0.0,
                        y_text_off: 0.0,
                        line_h: 12.0 * s,
                        font_size: 11.0 * s,
                        bold: false,
                        monospace: false,
                        cells: Vec::new(),
                    },
                );
            }
            let h = match remote_images.get(url).filter(|_| remote_images_allowed) {
                Some(crate::images::ImageEntry::Ready(img)) if img.width > 0 && img.height > 0 => {
                    let max_w = (body_max_w as f32).max(80.0);
                    let max_h = 420.0 * s;
                    let scale = (max_w / img.width as f32)
                        .min(max_h / img.height as f32)
                        .min(1.0);
                    (img.height as f32 * scale).max(24.0 * s).round()
                }
                _ => (34.0 * s).round(),
            };
            (
                h,
                10.0 * s,
                BlockTextLayout {
                    plain_text: alt.clone(),
                    lines: if alt.is_empty() {
                        Vec::new()
                    } else {
                        vec![(0, alt.len())]
                    },
                    x_off: 0.0,
                    y_text_off: 0.0,
                    line_h: h,
                    font_size: 11.0 * s,
                    bold: false,
                    monospace: false,
                    cells: Vec::new(),
                },
            )
        }
        RichBlock::TableRow { cells } => {
            let size = 11.5 * s;
            let line_h = (size * 1.42).round().max(1.0);
            let inner_w = (body_max_w as f32 / cells.len().max(1) as f32 - 16.0 * s).max(20.0);
            let wrapped: Vec<Vec<(usize, usize)>> = cells
                .iter()
                .enumerate()
                .map(|(idx, cell)| {
                    let style = TextStyle {
                        font_family: ui_font,
                        size,
                        bold: idx == 0,
                        ..TextStyle::default()
                    };
                    wrap_multiline_segments(text, cell, inner_w, style)
                })
                .collect();
            // As high as its highest cell.
            let rows = wrapped.iter().map(Vec::len).max().unwrap_or(0).max(1);
            let h = TABLE_ROW_H * s + (rows - 1) as f32 * line_h;
            let joined = cells.join("  ");
            let lines = if joined.is_empty() {
                Vec::new()
            } else {
                vec![(0, joined.len())]
            };
            (
                h,
                4.0 * s,
                BlockTextLayout {
                    plain_text: joined,
                    // Selected and found as a whole.
                    lines,
                    x_off: 8.0 * s,
                    y_text_off: 0.0,
                    line_h: h,
                    font_size: size,
                    bold: false,
                    monospace: false,
                    cells: wrapped,
                },
            )
        }
        RichBlock::Divider => (
            12.0 * s,
            8.0 * s,
            BlockTextLayout {
                plain_text: String::new(),
                lines: Vec::new(),
                x_off: 0.0,
                y_text_off: 0.0,
                line_h: 12.0 * s,
                font_size: 12.0 * s,
                bold: false,
                monospace: false,
                cells: Vec::new(),
            },
        ),
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_highlighted_lines(
    canvas: &mut Canvas,
    text: &mut TextEngine,
    entry: &CachedReaderBlock,
    x: f32,
    y0: f32,
    max_w: f32,
    clip_top: f32,
    clip_bottom: f32,
    style: TextStyle<'_>,
    sel_range: Option<(usize, usize)>,
    find_matches: &[(usize, usize, bool)],
    c_accent: Color,
    c_warn: Color,
) {
    let lh = entry.line_h;
    for (li, &(ls, le)) in entry.lines.iter().enumerate() {
        let ly = y0 + li as f32 * lh;
        if ly + lh <= clip_top {
            continue;
        }
        if ly >= clip_bottom {
            break;
        }
        let seg = &entry.plain_text[ls..le];
        // Find-in-mail highlights
        for &(ms, me, is_active) in find_matches {
            let hs = ms.max(ls);
            let he = me.min(le);
            if he > hs {
                let x0 = text.measure_line(&entry.plain_text[ls..hs], style);
                let x1 = text.measure_line(&entry.plain_text[ls..he], style);
                let col = if is_active {
                    c_warn.with_alpha(155)
                } else {
                    c_warn.with_alpha(65)
                };
                canvas.fill_rounded_rect(x + x0, ly + 1.0, (x1 - x0).max(2.0), lh - 2.0, 2.0, col);
            }
        }
        // Selection highlight
        if let Some((ss, se)) = sel_range {
            let hs = ss.max(ls);
            let he = se.min(le);
            if he > hs {
                let x0 = text.measure_line(&entry.plain_text[ls..hs], style);
                let x1 = text.measure_line(&entry.plain_text[ls..he], style);
                canvas.fill_rounded_rect(
                    x + x0,
                    ly + 1.0,
                    (x1 - x0).max(2.0),
                    lh - 2.0,
                    2.0,
                    c_accent.with_alpha(95),
                );
            }
        }
        if !seg.is_empty() {
            // In pieces the text engine caches: a row of a wide reader is longer than that.
            text.draw_line(
                canvas,
                seg,
                x as i32,
                ly as i32,
                max_w as i32,
                lh as i32,
                style,
            );
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_rich_block(
    canvas: &mut Canvas,
    text: &mut TextEngine,
    entry: &CachedReaderBlock,
    rx: f32,
    ry: f32,
    max_w: f32,
    clip_top: f32,
    clip_bottom: f32,
    pointer: (f32, f32),
    sel_range: Option<(usize, usize)>,
    find_matches: &[(usize, usize, bool)],
    remote_images_allowed: bool,
    remote_images: &crate::images::RemoteImageCache,
    ui_font: Option<&str>,
    mono_font: Option<&str>,
    c_surface: Color,
    c_crust: Color,
    c_border_soft: Color,
    c_accent: Color,
    c_info: Color,
    c_warn: Color,
    c_text: Color,
    c_text_sec: Color,
    s: f32,
) -> Option<(UiRect, String)> {
    let (mx, my) = pointer;
    let block_h = entry.height;
    let join_top = entry.join_top;
    let join_bottom = entry.join_bottom;
    match &entry.block {
        RichBlock::Heading { level, .. } => {
            let (size, color) = match level {
                1 => (16.0 * s, c_text),
                2 => (14.4 * s, c_text),
                _ => (13.0 * s, c_accent),
            };
            draw_highlighted_lines(
                canvas,
                text,
                entry,
                rx + entry.x_off,
                ry + entry.y_text_off,
                max_w,
                clip_top,
                clip_bottom,
                TextStyle {
                    font_family: ui_font,
                    size,
                    bold: true,
                    color,
                    ..TextStyle::default()
                },
                sel_range,
                find_matches,
                c_accent,
                c_warn,
            );
            None
        }
        RichBlock::Paragraph { bold, .. } => {
            draw_highlighted_lines(
                canvas,
                text,
                entry,
                rx + entry.x_off,
                ry + entry.y_text_off,
                max_w,
                clip_top,
                clip_bottom,
                TextStyle {
                    font_family: ui_font,
                    size: 12.8 * s,
                    bold: *bold,
                    color: c_text,
                    ..TextStyle::default()
                },
                sel_range,
                find_matches,
                c_accent,
                c_warn,
            );
            None
        }
        RichBlock::Quote { depth, .. } => {
            let indent = ((*depth).saturating_sub(1) as f32) * 10.0 * s;
            let qx = rx + indent;
            let qw = (max_w - indent).max(80.0);
            let bar_col = match depth {
                1 => c_accent,
                2 => c_info,
                _ => c_warn,
            };
            let vis_y0 = ry.max(clip_top);
            let vis_y1 = (ry + block_h).min(clip_bottom);
            if vis_y1 > vis_y0 {
                let r_top = if join_top { 0.0 } else { 5.0 * s };
                let r_bot = if join_bottom { 0.0 } else { 5.0 * s };
                canvas.fill_rounded_rect_corners(
                    qx,
                    vis_y0,
                    qw,
                    vis_y1 - vis_y0,
                    r_top,
                    r_top,
                    r_bot,
                    r_bot,
                    c_surface.with_alpha(140),
                );
                canvas.fill_rounded_rect_corners(
                    qx,
                    vis_y0,
                    3.0 * s,
                    vis_y1 - vis_y0,
                    if join_top { 0.0 } else { 1.5 * s },
                    0.0,
                    0.0,
                    if join_bottom { 0.0 } else { 1.5 * s },
                    bar_col,
                );
            }
            let inner_w = (max_w - indent - 22.0 * s).max(80.0);
            draw_highlighted_lines(
                canvas,
                text,
                entry,
                rx + entry.x_off,
                ry + entry.y_text_off,
                inner_w,
                clip_top,
                clip_bottom,
                TextStyle {
                    font_family: ui_font,
                    size: 12.1 * s,
                    color: c_text_sec,
                    ..TextStyle::default()
                },
                sel_range,
                find_matches,
                c_accent,
                c_warn,
            );
            None
        }
        RichBlock::ListItem { .. } => {
            let dot_sz = 4.5 * s;
            if ry + 6.5 * s >= clip_top && ry + 6.5 * s + dot_sz <= clip_bottom {
                canvas.fill_rounded_rect(
                    rx + 4.0 * s,
                    ry + 6.5 * s,
                    dot_sz,
                    dot_sz,
                    dot_sz * 0.5,
                    c_accent,
                );
            }
            let inner_w = (max_w - 18.0 * s).max(60.0);
            draw_highlighted_lines(
                canvas,
                text,
                entry,
                rx + entry.x_off,
                ry + entry.y_text_off,
                inner_w,
                clip_top,
                clip_bottom,
                TextStyle {
                    font_family: ui_font,
                    size: 12.5 * s,
                    color: c_text,
                    ..TextStyle::default()
                },
                sel_range,
                find_matches,
                c_accent,
                c_warn,
            );
            None
        }
        RichBlock::Code { .. } => {
            let vis_y0 = ry.max(clip_top);
            let vis_y1 = (ry + block_h).min(clip_bottom);
            if vis_y1 > vis_y0 {
                canvas.fill_rounded_rect(rx, vis_y0, max_w, vis_y1 - vis_y0, 6.0 * s, c_crust);
                canvas.stroke_rounded_rect(
                    rx,
                    vis_y0,
                    max_w,
                    vis_y1 - vis_y0,
                    6.0 * s,
                    1.0,
                    c_border_soft,
                );
            }
            let inner_w = (max_w - 20.0 * s).max(60.0);
            draw_highlighted_lines(
                canvas,
                text,
                entry,
                rx + entry.x_off,
                ry + entry.y_text_off,
                inner_w,
                clip_top,
                clip_bottom,
                TextStyle {
                    font_family: mono_font,
                    monospace: true,
                    size: 11.4 * s,
                    color: c_text_sec,
                    ..TextStyle::default()
                },
                sel_range,
                find_matches,
                c_accent,
                c_warn,
            );
            None
        }
        RichBlock::Link { label, url } => {
            if ry < clip_top || ry + block_h > clip_bottom {
                return None;
            }
            // Deceptive label ("www.bank.de" linking elsewhere): show the real target, in warn
            // colours.
            let mismatch = vexel_mail_core::link_label_mismatch(label, url);
            let display = match &mismatch {
                Some(real) => format!("⚠  {label}  →  {real}"),
                None => format!("↗  {label}"),
            };
            // A bare URL as label can be very long; it is cut off by the pill anyway.
            let display = clip_label(&display);
            let link_col = if mismatch.is_some() { c_warn } else { c_info };
            let measured = text.measure_width(
                &display,
                TextStyle {
                    font_family: ui_font,
                    size: 11.8 * s,
                    ..TextStyle::default()
                },
            );
            let pill_w = (measured + 20.0 * s).min(max_w);
            let rect = UiRect::new(rx, ry, pill_w, block_h);
            let hovered = rect.contains(mx, my);
            let find_hit = !find_matches.is_empty();
            canvas.fill_rounded_rect(
                rect.x,
                rect.y,
                rect.w,
                rect.h,
                5.0 * s,
                if find_hit {
                    c_warn.with_alpha(90)
                } else {
                    link_col.with_alpha(if hovered { 48 } else { 24 })
                },
            );
            canvas.stroke_rounded_rect(
                rect.x,
                rect.y,
                rect.w,
                rect.h,
                5.0 * s,
                1.0,
                link_col.with_alpha(if hovered { 150 } else { 65 }),
            );
            text.draw_ellipsized(
                canvas,
                &display,
                (rect.x + 9.0 * s) as i32,
                rect.y as i32,
                (rect.w - 18.0 * s) as i32,
                rect.h as i32,
                TextStyle {
                    font_family: ui_font,
                    size: 11.8 * s,
                    bold: hovered,
                    color: link_col,
                    ..TextStyle::default()
                },
            );
            Some((rect, url.clone()))
        }
        RichBlock::Image { url, alt } => {
            if block_h <= 0.0 || ry + block_h <= clip_top || ry >= clip_bottom {
                return None;
            }
            match remote_images.get(url).filter(|_| remote_images_allowed) {
                Some(crate::images::ImageEntry::Ready(img)) if img.width > 0 && img.height > 0 => {
                    let max_h = 420.0 * s;
                    let scale = (max_w / img.width as f32)
                        .min(max_h / img.height as f32)
                        .min(1.0);
                    let dw = (img.width as f32 * scale).round().max(1.0) as u32;
                    let dh = (img.height as f32 * scale).round().max(1.0) as u32;
                    // Draw just the rows inside the pane, so an image scrolled half out of
                    // view stays half visible instead of vanishing.
                    let row0 = (clip_top - ry).max(0.0).ceil() as u32;
                    let row1 = ((clip_bottom - ry).floor().max(0.0) as u32).min(dh);
                    if row1 > row0 {
                        img.with_scaled(dw, dh, |px| {
                            let stride = dw as usize * 4;
                            if let Some(rows) =
                                px.get(row0 as usize * stride..row1 as usize * stride)
                            {
                                let h = (row1 - row0) as i32;
                                canvas.draw_rgba_scaled(
                                    rows,
                                    dw,
                                    row1 - row0,
                                    rx as i32,
                                    (ry + row0 as f32) as i32,
                                    dw as i32,
                                    h,
                                );
                            }
                        });
                        if row0 == 0 && row1 == dh {
                            canvas.stroke_rounded_rect(
                                rx,
                                ry,
                                dw as f32,
                                dh as f32,
                                4.0 * s,
                                1.0,
                                c_border_soft,
                            );
                        }
                    }
                }
                entry => {
                    let vis_y0 = ry.max(clip_top);
                    let vis_y1 = (ry + block_h).min(clip_bottom);
                    if vis_y1 > vis_y0 {
                        canvas.fill_rounded_rect(
                            rx,
                            vis_y0,
                            max_w,
                            vis_y1 - vis_y0,
                            5.0 * s,
                            c_surface,
                        );
                        canvas.stroke_rounded_rect(
                            rx,
                            vis_y0,
                            max_w,
                            vis_y1 - vis_y0,
                            5.0 * s,
                            1.0,
                            c_border_soft,
                        );
                        let lbl = match entry {
                            Some(crate::images::ImageEntry::Failed) => {
                                if alt.is_empty() {
                                    t("mail.ui.reader.image_failed")
                                } else {
                                    format!("🖼 {alt}")
                                }
                            }
                            _ if !remote_images_allowed => format!("🖼 {alt}"),
                            _ => t("mail.ui.reader.image_loading"),
                        };
                        text.draw_ellipsized(
                            canvas,
                            &lbl,
                            (rx + 10.0 * s) as i32,
                            ry as i32,
                            (max_w - 20.0 * s).max(40.0) as i32,
                            block_h as i32,
                            TextStyle {
                                font_family: ui_font,
                                size: 11.0 * s,
                                color: c_text_sec,
                                ..TextStyle::default()
                            },
                        );
                    }
                }
            }
            None
        }
        RichBlock::TableRow { cells } => {
            let vis_y0 = ry.max(clip_top);
            let vis_y1 = (ry + block_h).min(clip_bottom);
            if vis_y1 <= vis_y0 || cells.is_empty() {
                return None;
            }
            let vis_h = vis_y1 - vis_y0;
            let bg = if !find_matches.is_empty() {
                c_warn.with_alpha(65)
            } else if sel_range.is_some() {
                c_accent.with_alpha(60)
            } else {
                c_surface.with_alpha(150)
            };
            canvas.fill_rounded_rect(rx, vis_y0, max_w, vis_h, 5.0 * s, bg);
            canvas.stroke_rounded_rect(rx, vis_y0, max_w, vis_h, 5.0 * s, 1.0, c_border_soft);
            let size = entry.font_size;
            let line_h = (size * 1.42).round().max(1.0);
            let text_y = ry + (TABLE_ROW_H * s - line_h) * 0.5;
            let col_w = max_w / cells.len() as f32;
            for (idx, (cell, lines)) in cells.iter().zip(&entry.cells).enumerate() {
                let cx = rx + (idx as f32) * col_w;
                if idx > 0 {
                    let y0 = (ry + 5.0 * s).max(clip_top);
                    let y1 = (ry + block_h - 5.0 * s).min(clip_bottom);
                    canvas.fill_rect(cx, y0, 1.0, (y1 - y0).max(0.0), c_border_soft);
                }
                for (li, &(ls, le)) in lines.iter().enumerate() {
                    let ly = text_y + li as f32 * line_h;
                    if ly + line_h <= clip_top || ly >= clip_bottom {
                        continue;
                    }
                    text.draw_line(
                        canvas,
                        &cell[ls..le],
                        (cx + 8.0 * s) as i32,
                        ly as i32,
                        (col_w - 16.0 * s).max(20.0) as i32,
                        line_h as i32,
                        TextStyle {
                            font_family: ui_font,
                            size,
                            bold: idx == 0,
                            color: if idx == 0 { c_text } else { c_text_sec },
                            ..TextStyle::default()
                        },
                    );
                }
            }
            None
        }
        RichBlock::Divider => {
            let ly = ry + block_h * 0.5;
            if ly >= clip_top && ly <= clip_bottom {
                canvas.fill_rect(rx, ly, max_w, 1.0, c_border_soft);
            }
            None
        }
    }
}
