use vexel_mail_core::i18n::{t, tn};
use vexel_mail_core::{FolderSelection, ListFilter};
use vexel_ui::{
    Canvas, Color, ScrollbarMetrics, TextAlign, TextEngine, TextInput, TextStyle, UiRect,
};

use super::{
    account_color, clip_hits_to, draw_subtle_button, MailRenderInput, MailRenderer, RenderCtx,
    UiHit,
};

impl MailRenderer {
    pub(super) fn render_mail_list(
        &mut self,
        canvas: &mut Canvas,
        text: &mut TextEngine,
        input: &MailRenderInput<'_>,
        search_input: &TextInput,
        ctx: &RenderCtx<'_>,
    ) {
        let RenderCtx {
            theme,
            s,
            body_y,
            body_h,
            sidebar_w,
            list_w,
            mx,
            my,
            c_surface,
            c_border_soft,
            c_hover,
            c_accent,
            c_accent_soft,
            c_accent_border,
            c_text,
            c_text_sec,
            c_text_muted,
            c_warn,
            c_info,
            acc_palette,
            ui_font,
            ..
        } = *ctx;

        let list_x = sidebar_w;
        canvas.fill_rect(list_x + list_w - 1.0, body_y, 1.0, body_h, c_border_soft);

        let filter_h = (32.0 * s).round();

        // Mail list cards area (drawn BEFORE opaque filter bar & toolbar so scrolled cards clip cleanly underneath!)
        let list_hits_start = self.hits.len();
        let cards_y = body_y + filter_h;
        let cards_h = (body_h - filter_h).max(1.0);
        self.list_viewport = UiRect::new(list_x, cards_y, list_w - 1.0, cards_h);

        let card_h = if input.compact { 68.0 * s } else { 82.0 * s };
        let card_gap = 4.0 * s;
        // Footer button below the last card: fetch older mail from the server, or run the
        // current search on the server (mails that were never synced).
        let searching = !search_input.text().trim().is_empty();
        let footer = if searching {
            Some((t("mail.ui.list.search_server"), UiHit::SearchServer))
        } else if *input.selection != FolderSelection::UnifiedFlagged && input.can_load_older {
            Some((t("mail.ui.list.load_older"), UiHit::LoadOlder))
        } else {
            None
        };
        let footer_h = if footer.is_some() { 40.0 * s } else { 0.0 };
        let empty_h = if input.messages.is_empty() {
            64.0 * s
        } else {
            0.0
        };
        let content_h =
            (input.messages.len() as f32) * (card_h + card_gap) + 12.0 * s + footer_h + empty_h;
        self.list_max_scroll = (content_h - cards_h).max(0.0);
        let scroll = input.list_scroll.clamp(0.0, self.list_max_scroll);

        if input.messages.is_empty() {
            let empty_lbl = if searching {
                t("mail.ui.list.no_results")
            } else {
                match input.filter {
                    ListFilter::Unread => t("mail.ui.list.empty_unread"),
                    ListFilter::Flagged => t("mail.ui.list.empty_flagged"),
                    ListFilter::All => t("mail.ui.list.empty_folder"),
                }
            };
            text.draw_text(
                canvas,
                &empty_lbl,
                list_x as i32,
                (cards_y + 32.0 * s) as i32,
                list_w as i32,
                (24.0 * s) as i32,
                TextStyle {
                    font_family: ui_font,
                    size: 12.5 * s,
                    color: c_text_muted,
                    align: TextAlign::Center,
                    ..TextStyle::default()
                },
            );
        } else {
            let mut cy = cards_y + 6.0 * s - scroll;
            let cx = list_x + 6.0 * s;
            let cw = list_w - 18.0 * s;

            for (msg, att_count) in input.messages {
                if cy + card_h >= cards_y && cy <= cards_y + cards_h {
                    let card_rect = UiRect::new(cx, cy, cw, card_h);
                    let selected = if input.multi_selected.is_empty() {
                        input.selected_id == Some(msg.id.as_str())
                    } else {
                        input.multi_selected.contains(&msg.id)
                    };
                    let hovered = card_rect.contains(mx, my) && self.list_viewport.contains(mx, my);

                    if selected {
                        canvas.fill_rounded_rect(cx, cy, cw, card_h, 6.0 * s, c_accent_soft);
                        canvas.stroke_rounded_rect(
                            cx,
                            cy,
                            cw,
                            card_h,
                            6.0 * s,
                            1.0,
                            c_accent_border,
                        );
                    } else if hovered {
                        canvas.fill_rounded_rect(cx, cy, cw, card_h, 6.0 * s, c_hover);
                    }

                    // Line 1: dot + sender + timestamp
                    let pad = 9.0 * s;
                    let line1_y = cy + (if input.compact { 6.0 } else { 8.0 }) * s;
                    let line_h = 16.0 * s;

                    let dot_col = if msg.unread {
                        c_accent
                    } else {
                        account_color(
                            input.accounts,
                            input.account_colors,
                            &msg.account_id,
                            &acc_palette,
                        )
                    };
                    let dot_sz = 6.5 * s;
                    canvas.fill_rounded_rect(
                        cx + pad,
                        line1_y + (line_h - dot_sz) * 0.5,
                        dot_sz,
                        dot_sz,
                        dot_sz * 0.5,
                        dot_col,
                    );

                    let time_s = msg.formatted_time();
                    let time_w = 56.0 * s;
                    text.draw_text_ellipsized(
                        canvas,
                        &msg.list_party(),
                        (cx + pad + 11.0 * s) as i32,
                        line1_y as i32,
                        (cw - pad * 2.0 - 14.0 * s - time_w) as i32,
                        line_h as i32,
                        TextStyle {
                            font_family: ui_font,
                            size: 12.0 * s,
                            bold: msg.unread,
                            color: if msg.unread { c_text } else { c_text_sec },
                            ..TextStyle::default()
                        },
                    );
                    text.draw_text(
                        canvas,
                        &time_s,
                        (cx + cw - pad - time_w) as i32,
                        line1_y as i32,
                        time_w as i32,
                        line_h as i32,
                        TextStyle {
                            font_family: ui_font,
                            size: 10.5 * s,
                            color: c_text_muted,
                            align: TextAlign::Right,
                            ..TextStyle::default()
                        },
                    );

                    // Line 2: subject. Compact mode has no chip row: star and paperclip
                    // sit at the end of the subject instead of disappearing.
                    let line2_y = line1_y + line_h + 1.0 * s;
                    let thread_n = input.thread_counts.get(&msg.id).copied().unwrap_or(1);
                    let thread_w = if thread_n > 1 { 24.0 * s } else { 0.0 };
                    let mark_w = 16.0 * s;
                    let marks: Vec<(&str, Color)> = if input.compact {
                        [
                            (*att_count > 0).then_some(("📎", c_text_muted)),
                            msg.flagged.then_some(("★", c_warn)),
                        ]
                        .into_iter()
                        .flatten()
                        .collect()
                    } else {
                        Vec::new()
                    };
                    let marks_w = marks.len() as f32 * mark_w + thread_w;
                    if thread_n > 1 {
                        let tx = cx + cw - pad - thread_w;
                        let ty = line2_y + 1.5 * s;
                        let th = (line_h - 3.0 * s).max(12.0 * s);
                        canvas.fill_rounded_rect(
                            tx,
                            ty,
                            thread_w - 2.0 * s,
                            th,
                            th * 0.5,
                            c_accent_soft,
                        );
                        text.draw_text(
                            canvas,
                            &thread_n.to_string(),
                            tx as i32,
                            ty as i32,
                            (thread_w - 2.0 * s) as i32,
                            th as i32,
                            TextStyle {
                                font_family: ui_font,
                                size: 9.8 * s,
                                bold: true,
                                color: c_accent,
                                align: TextAlign::Center,
                                ..TextStyle::default()
                            },
                        );
                    }
                    for (i, (mark, color)) in marks.iter().enumerate() {
                        text.draw_text(
                            canvas,
                            mark,
                            (cx + cw - pad - marks_w + i as f32 * mark_w) as i32,
                            line2_y as i32,
                            mark_w as i32,
                            line_h as i32,
                            TextStyle {
                                font_family: ui_font,
                                size: 11.0 * s,
                                color: *color,
                                align: TextAlign::Right,
                                ..TextStyle::default()
                            },
                        );
                    }
                    text.draw_text_ellipsized(
                        canvas,
                        &msg.subject,
                        (cx + pad) as i32,
                        line2_y as i32,
                        (cw - pad * 2.0 - marks_w) as i32,
                        line_h as i32,
                        TextStyle {
                            font_family: ui_font,
                            size: 12.0 * s,
                            bold: msg.unread,
                            color: c_text,
                            ..TextStyle::default()
                        },
                    );

                    // Line 3: snippet
                    let line3_y = line2_y + line_h + 1.0 * s;
                    text.draw_text_ellipsized(
                        canvas,
                        &msg.snippet,
                        (cx + pad) as i32,
                        line3_y as i32,
                        (cw - pad * 2.0) as i32,
                        (15.0 * s) as i32,
                        TextStyle {
                            font_family: ui_font,
                            size: 11.0 * s,
                            color: c_text_muted,
                            ..TextStyle::default()
                        },
                    );

                    // Line 4 (comfortable mode): account (colour dot + name) + attachment + star
                    if !input.compact {
                        let line4_y = line3_y + 16.0 * s;
                        let mut bx = cx + pad;
                        if input.accounts.len() > 1 {
                            let dot = 6.0 * s;
                            canvas.fill_rounded_rect(
                                bx,
                                line4_y + (14.0 * s - dot) * 0.5,
                                dot,
                                dot,
                                dot * 0.5,
                                account_color(
                                    input.accounts,
                                    input.account_colors,
                                    &msg.account_id,
                                    &acc_palette,
                                ),
                            );
                            let acc_name = input
                                .accounts
                                .iter()
                                .find(|a| a.id == msg.account_id)
                                .map(|a| a.display_name())
                                .unwrap_or_default();
                            let name_style = TextStyle {
                                font_family: ui_font,
                                size: 10.4 * s,
                                color: c_text_muted,
                                ..TextStyle::default()
                            };
                            let name_w = text.measure_width(acc_name, name_style).min(cw * 0.45);
                            text.draw_text_ellipsized(
                                canvas,
                                acc_name,
                                (bx + dot + 5.0 * s) as i32,
                                line4_y as i32,
                                (name_w + 2.0 * s) as i32,
                                (14.0 * s) as i32,
                                name_style,
                            );
                            bx += dot + 5.0 * s + name_w + 10.0 * s;
                        }
                        if *att_count > 0 {
                            let att_lbl = tn("mail.ui.list.attachments", *att_count);
                            let aw = 46.0 * s;
                            canvas.fill_rounded_rect(bx, line4_y, aw, 14.0 * s, 4.0 * s, c_surface);
                            text.draw_text(
                                canvas,
                                &att_lbl,
                                bx as i32,
                                line4_y as i32,
                                aw as i32,
                                (14.0 * s) as i32,
                                TextStyle {
                                    font_family: ui_font,
                                    size: 9.8 * s,
                                    color: c_text_sec,
                                    align: TextAlign::Center,
                                    ..TextStyle::default()
                                },
                            );
                            bx += aw + 6.0 * s;
                        }
                        if msg.flagged {
                            text.draw_text(
                                canvas,
                                "★",
                                bx as i32,
                                (line4_y - 1.0 * s) as i32,
                                (16.0 * s) as i32,
                                (15.0 * s) as i32,
                                TextStyle {
                                    font_family: ui_font,
                                    size: 11.5 * s,
                                    color: c_warn,
                                    ..TextStyle::default()
                                },
                            );
                        }
                    }

                    // Clip hit rect to visible viewport
                    let vis_y0 = cy.max(cards_y);
                    let vis_y1 = (cy + card_h).min(cards_y + cards_h);
                    if vis_y1 > vis_y0 {
                        self.hits.push((
                            UiRect::new(cx, vis_y0, cw, vis_y1 - vis_y0),
                            UiHit::SelectMessage(msg.id.clone()),
                        ));
                    }
                }
                cy += card_h + card_gap;
            }
        }

        if let Some((label, hit)) = footer {
            let fy = cards_y + 6.0 * s - scroll
                + (input.messages.len() as f32) * (card_h + card_gap)
                + empty_h;
            let r = UiRect::new(list_x + 14.0 * s, fy + 4.0 * s, list_w - 34.0 * s, 28.0 * s);
            if r.y + r.h > cards_y && r.y < cards_y + cards_h {
                draw_subtle_button(
                    canvas,
                    text,
                    r,
                    &label,
                    r.contains(mx, my),
                    c_surface,
                    c_hover,
                    c_border_soft,
                    if searching { c_info } else { c_text_sec },
                    ui_font,
                    11.2 * s,
                    s,
                );
                self.hits.push((r, hit));
            }
        }

        // List scrollbar
        if let Some(sb) = ScrollbarMetrics::compute(
            list_x + list_w - 8.0 * s,
            cards_y + 4.0 * s,
            5.0 * s,
            cards_h - 8.0 * s,
            content_h as usize,
            cards_h as usize,
            scroll as usize,
            24.0 * s,
        ) {
            sb.render(canvas, false, false, theme);
        }

        // Half-scrolled cards are painted over by the filter bar; their hit rects must not
        // reach under it either.
        clip_hits_to(&mut self.hits, list_hits_start, self.list_viewport);

        // Opaque Filter Bar drawn AFTER scrolled mail cards (clips top overflow cleanly!)
        canvas.fill_rect(list_x, body_y, list_w - 1.0, filter_h, c_surface);
        canvas.fill_rect(
            list_x,
            body_y + filter_h - 1.0,
            list_w - 1.0,
            1.0,
            c_border_soft,
        );

        let mut fx = list_x + 8.0 * s;
        let fy = body_y + (filter_h - 21.0 * s) * 0.5;
        for (lbl, flt, pw) in [
            (t("mail.ui.list.filter_all"), ListFilter::All, 40.0 * s),
            (
                t("mail.ui.list.filter_unread"),
                ListFilter::Unread,
                72.0 * s,
            ),
            (
                t("mail.ui.list.filter_flagged"),
                ListFilter::Flagged,
                60.0 * s,
            ),
        ] {
            let rect = UiRect::new(fx, fy, pw, 21.0 * s);
            let active = input.filter == flt;
            if active {
                canvas.fill_rounded_rect(rect.x, rect.y, rect.w, rect.h, 5.0 * s, c_accent_soft);
            } else if rect.contains(mx, my) {
                canvas.fill_rounded_rect(rect.x, rect.y, rect.w, rect.h, 5.0 * s, c_hover);
            }
            text.draw_text(
                canvas,
                &lbl,
                rect.x as i32,
                rect.y as i32,
                rect.w as i32,
                rect.h as i32,
                TextStyle {
                    font_family: ui_font,
                    size: 11.0 * s,
                    bold: active,
                    color: if active { c_accent } else { c_text_sec },
                    align: TextAlign::Center,
                    ..TextStyle::default()
                },
            );
            self.hits.push((rect, UiHit::SetFilter(flt)));
            fx += pw + 4.0 * s;
        }
        // Thread grouping toggle pill
        let thr_w = 54.0 * s;
        if fx + thr_w + 36.0 * s <= list_x + list_w {
            let rect = UiRect::new(fx, fy, thr_w, 21.0 * s);
            if input.group_threads {
                canvas.fill_rounded_rect(rect.x, rect.y, rect.w, rect.h, 5.0 * s, c_accent_soft);
            } else if rect.contains(mx, my) {
                canvas.fill_rounded_rect(rect.x, rect.y, rect.w, rect.h, 5.0 * s, c_hover);
            }
            text.draw_text(
                canvas,
                &t("mail.ui.list.threads"),
                rect.x as i32,
                rect.y as i32,
                rect.w as i32,
                rect.h as i32,
                TextStyle {
                    font_family: ui_font,
                    size: 10.6 * s,
                    bold: input.group_threads,
                    color: if input.group_threads {
                        c_accent
                    } else {
                        c_text_muted
                    },
                    align: TextAlign::Center,
                    ..TextStyle::default()
                },
            );
            self.hits.push((rect, UiHit::ToggleThreads));
            fx += thr_w + 4.0 * s;
        }

        let count_lbl = if input.group_threads {
            tn("mail.ui.list.conversations", input.messages.len())
        } else {
            tn("mail.ui.list.count", input.messages.len())
        };
        let count_style = TextStyle {
            font_family: ui_font,
            size: 10.5 * s,
            color: c_text_muted,
            align: TextAlign::Right,
            ..TextStyle::default()
        };
        // Only when it doesn't collide with the filter pills (narrow list column); the bare
        // number when the label is too long ("5 conversations" next to the Threads pill).
        let count_right = list_x + list_w - 8.0 * s;
        let fits = |text: &mut TextEngine, lbl: &str| {
            count_right - text.measure_width(lbl, count_style) > fx + 4.0 * s
        };
        let count_lbl = if fits(text, &count_lbl) {
            Some(count_lbl)
        } else {
            let n = input.messages.len().to_string();
            fits(text, &n).then_some(n)
        };
        if let Some(count_lbl) = count_lbl {
            let count_w = text.measure_width(&count_lbl, count_style);
            // At least the old 70 px box; wider for longer texts ("1,234 messages").
            let box_w = (count_w + 4.0 * s).max(70.0 * s);
            text.draw_text(
                canvas,
                &count_lbl,
                (count_right - box_w) as i32,
                body_y as i32,
                box_w as i32,
                filter_h as i32,
                count_style,
            );
        }
    }
}
