use vexel_mail_core::i18n::t;
use vexel_mail_core::{Folder, FolderRole, FolderSelection, ProtocolKind};
use vexel_ui::{Canvas, TextAlign, TextEngine, TextStyle, UiRect};

use super::{
    account_color, badge_label, badge_width, draw_section_label, MailRenderInput, MailRenderer,
    RenderCtx, UiHit,
};

impl MailRenderer {
    #[allow(unused_variables)]
    pub(super) fn render_sidebar(
        &mut self,
        canvas: &mut Canvas,
        text: &mut TextEngine,
        input: &MailRenderInput<'_>,
        ctx: &RenderCtx<'_>,
    ) {
        let RenderCtx {
            theme,
            w,
            h,
            s,
            toolbar_h,
            status_h,
            body_y,
            body_h,
            sidebar_w,
            list_w,
            reader_x,
            reader_w,
            mx,
            my,
            c_bg,
            c_surface,
            c_titlebar,
            c_crust,
            c_border,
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
        } = *ctx;

        canvas.fill_rect(0.0, body_y, sidebar_w, body_h, c_titlebar);
        canvas.fill_rect(sidebar_w - 1.0, body_y, 1.0, body_h, c_border_soft);

        let mut sy = body_y + 10.0 * s;
        let sx = 8.0 * s;
        let sw = sidebar_w - 16.0 * s;
        let row_h = if input.compact { 25.0 * s } else { 28.0 * s };

        sy = draw_section_label(
            canvas,
            text,
            &t("mail.ui.sidebar.mailboxes"),
            sx,
            sy,
            sw,
            c_text_muted,
            ui_font,
            s,
        );

        let unified_items: &[(String, FolderSelection, Option<usize>, bool)] = &[
            (
                t("mail.folder.all_inboxes"),
                FolderSelection::UnifiedInbox,
                (input.counts.unread_inbox > 0).then_some(input.counts.unread_inbox),
                true,
            ),
            (
                t("mail.folder.flagged"),
                FolderSelection::UnifiedFlagged,
                (input.counts.flagged_total > 0).then_some(input.counts.flagged_total),
                false,
            ),
            (
                t("mail.folder.sent"),
                FolderSelection::UnifiedSent,
                (input.counts.sent_total > 0).then_some(input.counts.sent_total),
                false,
            ),
            (
                t("mail.folder.drafts"),
                FolderSelection::UnifiedDrafts,
                (input.counts.drafts_total > 0).then_some(input.counts.drafts_total),
                false,
            ),
            (
                t("mail.folder.archive"),
                FolderSelection::UnifiedArchive,
                None,
                false,
            ),
            (
                t("mail.folder.trash"),
                FolderSelection::UnifiedTrash,
                None,
                false,
            ),
        ];

        for (label, sel, badge, accent_badge) in unified_items {
            let rect = UiRect::new(sx, sy, sw, row_h);
            let active = input.selection == sel;
            let hovered = rect.contains(mx, my);
            if active {
                canvas.fill_rounded_rect(rect.x, rect.y, rect.w, rect.h, 6.0 * s, c_accent_soft);
            } else if hovered {
                canvas.fill_rounded_rect(rect.x, rect.y, rect.w, rect.h, 6.0 * s, c_hover);
            }
            let badge_w = badge.map_or(0.0, |n| {
                badge_width(&badge_label(n as u64), 22.0, s) + 4.0 * s
            });
            text.draw_text_ellipsized(
                canvas,
                label,
                (rect.x + 8.0 * s) as i32,
                rect.y as i32,
                (rect.w - 14.0 * s - badge_w) as i32,
                rect.h as i32,
                TextStyle {
                    font_family: ui_font,
                    size: 12.0 * s,
                    bold: active,
                    color: if active { c_accent } else { c_text_sec },
                    ..TextStyle::default()
                },
            );
            if let Some(count) = badge {
                let bh = 16.0 * s;
                let label = badge_label(*count as u64);
                let bw = badge_width(&label, 22.0, s);
                let bx = rect.x + rect.w - bw - 6.0 * s;
                let by = rect.y + (rect.h - bh) * 0.5;
                canvas.fill_rounded_rect(
                    bx,
                    by,
                    bw,
                    bh,
                    bh * 0.5,
                    if *accent_badge {
                        c_accent_soft
                    } else {
                        c_surface
                    },
                );
                text.draw_text(
                    canvas,
                    &label,
                    bx as i32,
                    by as i32,
                    bw as i32,
                    bh as i32,
                    TextStyle {
                        font_family: mono_font,
                        monospace: true,
                        size: 10.0 * s,
                        bold: true,
                        color: if *accent_badge { c_accent } else { c_text_sec },
                        align: TextAlign::Center,
                    },
                );
            }
            self.hits.push((rect, UiHit::SelectFolder(sel.clone())));
            sy += row_h + 2.0 * s;
        }

        // Outbox: only while mails are waiting for a connection.
        if !input.outbox.is_empty() {
            let rect = UiRect::new(sx, sy, sw, row_h);
            if rect.contains(mx, my) {
                canvas.fill_rounded_rect(rect.x, rect.y, rect.w, rect.h, 6.0 * s, c_hover);
            }
            let label = badge_label(input.outbox.len() as u64);
            let bw = badge_width(&label, 22.0, s);
            text.draw_text_ellipsized(
                canvas,
                &t("mail.ui.sidebar.outbox"),
                (rect.x + 8.0 * s) as i32,
                rect.y as i32,
                (rect.w - 18.0 * s - bw) as i32,
                rect.h as i32,
                TextStyle {
                    font_family: ui_font,
                    size: 12.0 * s,
                    bold: true,
                    color: c_warn,
                    ..TextStyle::default()
                },
            );
            let bh = 16.0 * s;
            let bx = rect.x + rect.w - bw - 6.0 * s;
            let by = rect.y + (rect.h - bh) * 0.5;
            canvas.fill_rounded_rect(bx, by, bw, bh, bh * 0.5, c_warn.with_alpha(40));
            text.draw_text(
                canvas,
                &label,
                bx as i32,
                by as i32,
                bw as i32,
                bh as i32,
                TextStyle {
                    font_family: mono_font,
                    monospace: true,
                    size: 10.0 * s,
                    bold: true,
                    color: c_warn,
                    align: TextAlign::Center,
                },
            );
            self.hits.push((rect, UiHit::OpenOutbox));
            sy += row_h + 2.0 * s;
        }

        sy += 10.0 * s;
        sy = draw_section_label(
            canvas,
            text,
            &t("mail.ui.sidebar.accounts"),
            sx,
            sy,
            sw,
            c_text_muted,
            ui_font,
            s,
        );

        for acc in input.accounts {
            let sel = FolderSelection::AccountInbox(acc.id.clone());
            let rect = UiRect::new(sx, sy, sw, row_h);
            let active = input.selection == &sel;
            let hovered = rect.contains(mx, my);
            if active {
                canvas.fill_rounded_rect(rect.x, rect.y, rect.w, rect.h, 6.0 * s, c_accent_soft);
            } else if hovered {
                canvas.fill_rounded_rect(rect.x, rect.y, rect.w, rect.h, 6.0 * s, c_hover);
            }

            let dot_col =
                account_color(input.accounts, input.account_colors, &acc.id, &acc_palette);
            let dot_sz = 7.0 * s;
            canvas.fill_rounded_rect(
                rect.x + 8.0 * s,
                rect.y + (rect.h - dot_sz) * 0.5,
                dot_sz,
                dot_sz,
                dot_sz * 0.5,
                dot_col,
            );

            let acc_unread = input.account_unread.get(&acc.id).copied().unwrap_or(0);
            let acc_label = badge_label(acc_unread as u64);
            let acc_badge_w = badge_width(&acc_label, 20.0, s);
            let unread_w = if acc_unread > 0 {
                acc_badge_w + 2.0 * s
            } else {
                0.0
            };
            text.draw_text_ellipsized(
                canvas,
                acc.display_name(),
                (rect.x + 21.0 * s) as i32,
                rect.y as i32,
                (rect.w - 30.0 * s - unread_w) as i32,
                rect.h as i32,
                TextStyle {
                    font_family: ui_font,
                    size: 11.8 * s,
                    bold: active || acc_unread > 0,
                    color: if active {
                        c_accent
                    } else if acc_unread > 0 {
                        c_text
                    } else {
                        c_text_sec
                    },
                    ..TextStyle::default()
                },
            );

            if acc_unread > 0 {
                let bx = rect.x + rect.w - acc_badge_w - 6.0 * s;
                let by = rect.y + (rect.h - 15.0 * s) * 0.5;
                canvas.fill_rounded_rect(bx, by, acc_badge_w, 15.0 * s, 7.5 * s, c_accent_soft);
                text.draw_text(
                    canvas,
                    &acc_label,
                    bx as i32,
                    by as i32,
                    acc_badge_w as i32,
                    (15.0 * s) as i32,
                    TextStyle {
                        font_family: mono_font,
                        monospace: true,
                        size: 9.4 * s,
                        bold: true,
                        color: c_accent,
                        align: TextAlign::Center,
                    },
                );
            }

            self.hits.push((rect, UiHit::SelectFolder(sel)));
            sy += row_h + 2.0 * s;
        }

        // Custom Folders
        let custom_folders: Vec<&Folder> = input
            .folders
            .iter()
            // Junk is listed too: it is synced, and false positives must be findable.
            .filter(|f| matches!(f.role, FolderRole::Custom | FolderRole::Spam))
            .collect();
        let any_remote = input
            .accounts
            .iter()
            .any(|a| matches!(a.protocol, ProtocolKind::Imap | ProtocolKind::Exchange365));
        if (!custom_folders.is_empty() || any_remote) && sy + 40.0 * s < body_y + body_h {
            sy += 10.0 * s;
            let label_y = sy;
            sy = draw_section_label(
                canvas,
                text,
                &t("mail.ui.sidebar.folders"),
                sx,
                sy,
                sw,
                c_text_muted,
                ui_font,
                s,
            );
            if any_remote {
                let manage_w = 64.0 * s;
                let mr = UiRect::new(sx + sw - manage_w, label_y, manage_w, 18.0 * s);
                let hov = mr.contains(mx, my);
                text.draw_text(
                    canvas,
                    &t("mail.ui.sidebar.manage"),
                    mr.x as i32,
                    mr.y as i32,
                    (mr.w - 6.0 * s) as i32,
                    mr.h as i32,
                    TextStyle {
                        font_family: ui_font,
                        size: 10.0 * s,
                        bold: hov,
                        color: if hov { c_accent } else { c_text_muted },
                        align: TextAlign::Right,
                        ..TextStyle::default()
                    },
                );
                self.hits.push((mr, UiHit::ManageFolders));
            }
            for folder in custom_folders {
                if sy + row_h > body_y + body_h - 6.0 * s {
                    break;
                }
                let sel = FolderSelection::CustomFolder {
                    account_id: folder.account_id.clone(),
                    folder_id: folder.id.clone(),
                };
                let rect = UiRect::new(sx, sy, sw, row_h);
                let active = input.selection == &sel;
                if active {
                    canvas.fill_rounded_rect(
                        rect.x,
                        rect.y,
                        rect.w,
                        rect.h,
                        6.0 * s,
                        c_accent_soft,
                    );
                } else if rect.contains(mx, my) {
                    canvas.fill_rounded_rect(rect.x, rect.y, rect.w, rect.h, 6.0 * s, c_hover);
                }
                let f_label = badge_label(folder.unread_count as u64);
                let f_badge_inner = badge_width(&f_label, 20.0, s);
                let f_badge_w = if folder.unread_count > 0 {
                    f_badge_inner + 4.0 * s
                } else {
                    0.0
                };
                text.draw_text_ellipsized(
                    canvas,
                    &folder.display_name(),
                    (rect.x + 10.0 * s) as i32,
                    rect.y as i32,
                    (rect.w - 18.0 * s - f_badge_w) as i32,
                    rect.h as i32,
                    TextStyle {
                        font_family: ui_font,
                        size: 11.8 * s,
                        bold: active || folder.unread_count > 0,
                        color: if active {
                            c_accent
                        } else if folder.unread_count > 0 {
                            c_text
                        } else {
                            c_text_sec
                        },
                        ..TextStyle::default()
                    },
                );
                if folder.unread_count > 0 {
                    let bx = rect.x + rect.w - f_badge_inner - 6.0 * s;
                    let by = rect.y + (rect.h - 15.0 * s) * 0.5;
                    canvas.fill_rounded_rect(bx, by, f_badge_inner, 15.0 * s, 7.5 * s, c_surface);
                    text.draw_text(
                        canvas,
                        &f_label,
                        bx as i32,
                        by as i32,
                        f_badge_inner as i32,
                        (15.0 * s) as i32,
                        TextStyle {
                            font_family: mono_font,
                            monospace: true,
                            size: 9.4 * s,
                            bold: true,
                            color: c_text_sec,
                            align: TextAlign::Center,
                        },
                    );
                }
                self.hits.push((rect, UiHit::SelectFolder(sel)));
                sy += row_h + 2.0 * s;
            }
        }
    }
}
