use vexel_mail_core::i18n::{t, tf, tn};
use vexel_ui::{Canvas, Color, TextAlign, TextEngine, TextInput, TextStyle, UiRect};

use crate::settings::SettingsPage;
use crate::views::AppMode;

use super::{FocusTarget, MailRenderInput, MailRenderer, RenderCtx, UiHit};

impl MailRenderer {
    #[allow(unused_variables)]
    pub(super) fn render_toolbar(
        &mut self,
        canvas: &mut Canvas,
        text: &mut TextEngine,
        input: &MailRenderInput<'_>,
        search_input: &mut TextInput,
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

        canvas.fill_rect(0.0, 0.0, w, toolbar_h, c_surface);
        canvas.fill_rect(0.0, toolbar_h - 1.0, w, 1.0, c_border_soft);

        let btn_h = (26.0 * s).round();
        let btn_y = ((toolbar_h - btn_h) * 0.5).round();
        let pad_x = (10.0 * s).round();
        let mut cursor_x = pad_x;

        let (primary_lbl, primary_hit) = match input.mode {
            AppMode::Mail => (t("mail.ui.toolbar.compose"), UiHit::ComposeBtn),
            AppMode::Calendar => (t("mail.ui.toolbar.new_event"), UiHit::NewEventBtn),
            AppMode::Contacts => (t("mail.ui.toolbar.new_contact"), UiHit::NewContactBtn),
        };
        let compose_w = (92.0 * s).round();
        let compose_rect = UiRect::new(cursor_x, btn_y, compose_w, btn_h);
        canvas.fill_rounded_rect(
            compose_rect.x,
            compose_rect.y,
            compose_rect.w,
            compose_rect.h,
            5.0 * s,
            c_accent,
        );
        text.draw_text(
            canvas,
            &primary_lbl,
            compose_rect.x as i32,
            compose_rect.y as i32,
            compose_rect.w as i32,
            compose_rect.h as i32,
            TextStyle {
                font_family: ui_font,
                size: 11.8 * s,
                bold: true,
                color: c_accent_text,
                align: TextAlign::Center,
                ..TextStyle::default()
            },
        );
        self.hits.push((compose_rect, primary_hit));
        cursor_x += compose_w + 8.0 * s;

        // Mode Switcher Segmented Pill (Mail | Kalender | Kontakte)
        let mode_items = [
            (t("mail.ui.toolbar.mode_mail"), AppMode::Mail, 46.0 * s),
            (
                t("mail.ui.toolbar.mode_calendar"),
                AppMode::Calendar,
                68.0 * s,
            ),
            (
                t("mail.ui.toolbar.mode_contacts"),
                AppMode::Contacts,
                68.0 * s,
            ),
        ];
        let seg_total_w: f32 = mode_items.iter().map(|(_, _, mw)| *mw).sum::<f32>() + 4.0 * s;
        canvas.fill_rounded_rect(cursor_x, btn_y, seg_total_w, btn_h, 5.0 * s, c_bg);
        canvas.stroke_rounded_rect(
            cursor_x,
            btn_y,
            seg_total_w,
            btn_h,
            5.0 * s,
            1.0,
            c_border_soft,
        );
        let mut mx_tab = cursor_x + 2.0 * s;
        for (lbl, mode_val, mw) in mode_items {
            let r = UiRect::new(mx_tab, btn_y + 2.0 * s, mw, btn_h - 4.0 * s);
            let active = input.mode == mode_val;
            if active {
                canvas.fill_rounded_rect(r.x, r.y, r.w, r.h, 4.0 * s, c_accent_soft);
            } else if r.contains(mx, my) {
                canvas.fill_rounded_rect(r.x, r.y, r.w, r.h, 4.0 * s, c_hover);
            }
            text.draw_text(
                canvas,
                &lbl,
                r.x as i32,
                r.y as i32,
                r.w as i32,
                r.h as i32,
                TextStyle {
                    font_family: ui_font,
                    size: 11.2 * s,
                    bold: active,
                    color: if active { c_accent } else { c_text_sec },
                    align: TextAlign::Center,
                    ..TextStyle::default()
                },
            );
            self.hits.push((r, UiHit::SetMode(mode_val)));
            mx_tab += mw;
        }
        cursor_x += seg_total_w + 8.0 * s;

        // Right-hand group: sync state, then the accounts / settings entry. Theme and density
        // are no longer toolbar buttons: they are set once (and follow VEXEL DE by default).
        let set_w = btn_h;
        let set_rect = UiRect::new(w - pad_x - set_w, btn_y, set_w, btn_h);
        if set_rect.contains(mx, my) {
            canvas.fill_rounded_rect(
                set_rect.x,
                set_rect.y,
                set_rect.w,
                set_rect.h,
                5.0 * s,
                c_hover,
            );
        }
        draw_gear_icon(
            canvas,
            set_rect.x + set_w * 0.5,
            set_rect.y + btn_h * 0.5,
            7.5 * s,
            c_text_sec,
        );
        self.hits
            .push((set_rect, UiHit::SettingsOpen(SettingsPage::General)));

        let sync_lbl = if input.syncing {
            t("mail.ui.toolbar.syncing")
        } else if let Some(when) = input.last_sync {
            tf("mail.ui.toolbar.updated", &[("time", when)])
        } else {
            t("mail.ui.toolbar.fetch")
        };
        let sync_style = TextStyle {
            font_family: ui_font,
            size: 11.2 * s,
            color: if input.syncing { c_accent } else { c_text_sec },
            ..TextStyle::default()
        };
        let icon_only = cursor_x + 320.0 * s > set_rect.x;
        let sync_w = if icon_only {
            btn_h
        } else {
            (text.measure_width(&sync_lbl, sync_style) + 32.0 * s).round()
        };
        let sync_rect = UiRect::new(set_rect.x - 6.0 * s - sync_w, btn_y, sync_w, btn_h);
        if sync_rect.contains(mx, my) {
            canvas.fill_rounded_rect(
                sync_rect.x,
                sync_rect.y,
                sync_rect.w,
                sync_rect.h,
                5.0 * s,
                c_hover,
            );
        }
        let icon_cx = sync_rect.x + if icon_only { btn_h * 0.5 } else { 14.0 * s };
        draw_sync_icon(
            canvas,
            icon_cx,
            sync_rect.y + btn_h * 0.5,
            5.2 * s,
            if input.syncing { c_accent } else { c_ok },
            s,
        );
        if !icon_only {
            text.draw_text(
                canvas,
                &sync_lbl,
                (sync_rect.x + 25.0 * s) as i32,
                sync_rect.y as i32,
                (sync_rect.w - 27.0 * s) as i32,
                sync_rect.h as i32,
                sync_style,
            );
        }
        self.hits.push((sync_rect, UiHit::SyncBtn));

        // Search fills the gap between the mode switcher and the right-hand group, centred,
        // at most 420 px wide.
        let gap_l = cursor_x;
        let gap_r = sync_rect.x - 10.0 * s;
        let search_w = (gap_r - gap_l).min(420.0 * s).max(60.0 * s).round();
        let search_x = (gap_l + ((gap_r - gap_l) - search_w).max(0.0) * 0.5).round();

        search_input.focused = input.focus == FocusTarget::Search;
        let search_placeholder = match input.mode {
            AppMode::Mail => t("mail.ui.toolbar.search_mail"),
            AppMode::Calendar => t("mail.ui.toolbar.filter_events"),
            AppMode::Contacts => t("mail.ui.toolbar.search_contacts"),
        };
        let search_res = search_input.render(
            canvas,
            text,
            search_x,
            btn_y,
            search_w,
            btn_h,
            s,
            theme,
            &search_placeholder,
            11.8 * s,
            None,
        );
        self.hits.push((search_res.box_rect, UiHit::SearchBox));
        // The clear button sits inside the box; later hits win the hit test.
        if let Some(clear) = search_res.action_rect.filter(|_| !search_input.is_empty()) {
            self.hits.push((clear, UiHit::SearchClear));
        }
        if !search_input.focused && search_input.is_empty() && search_w > 160.0 * s {
            // Key cap for the "/" shortcut instead of "[/]" in the placeholder text.
            let kc = 16.0 * s;
            let kx = search_res.box_rect.x + search_res.box_rect.w - kc - 6.0 * s;
            let ky = search_res.box_rect.y + (search_res.box_rect.h - kc) * 0.5;
            canvas.stroke_rounded_rect(kx, ky, kc, kc, 3.0 * s, 1.0, c_border);
            text.draw_text(
                canvas,
                "/",
                kx as i32,
                ky as i32,
                kc as i32,
                kc as i32,
                TextStyle {
                    font_family: ui_font,
                    size: 10.0 * s,
                    color: c_text_muted,
                    align: TextAlign::Center,
                    ..TextStyle::default()
                },
            );
        }
    }

    #[allow(unused_variables)]
    pub(super) fn render_statusbar_and_toasts(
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

        let st_y = h - status_h;
        canvas.fill_rect(0.0, st_y, w, status_h, c_titlebar);
        canvas.fill_rect(0.0, st_y, w, 1.0, c_border_soft);

        let status_owned;
        let left_status = if let Some(url) = input.hovered_url {
            status_owned = tf("mail.ui.status.open_link", &[("url", url)]);
            status_owned.as_str()
        } else if input.status_msg.is_empty() {
            // Idle: what the current view holds, not which libraries are loaded.
            status_owned = idle_status_text(input);
            status_owned.as_str()
        } else {
            input.status_msg
        };
        if !left_status.is_empty() {
            let dot_sz = 6.0 * s;
            canvas.fill_rounded_rect(
                10.0 * s,
                st_y + (status_h - dot_sz) * 0.5,
                dot_sz,
                dot_sz,
                dot_sz * 0.5,
                if input.syncing { c_accent } else { c_ok },
            );
        }
        // Shortcuts of the current view; the left status text gets whatever room they leave
        // (both used to claim >50 % of the width and overlapped on long status messages).
        // The full list lives in Einstellungen › Tastenkürzel.
        let right_hints = t("mail.ui.status.shortcuts");
        let hints_style = TextStyle {
            font_family: ui_font,
            size: 10.4 * s,
            color: c_text_muted,
            align: TextAlign::Right,
            ..TextStyle::default()
        };
        let hints_w = text.measure_width(&right_hints, hints_style);
        let show_hints = hints_w < w * 0.55;
        let left_w = if show_hints {
            w - hints_w - 60.0 * s
        } else {
            w - 32.0 * s
        };
        text.draw_text_ellipsized(
            canvas,
            left_status,
            (22.0 * s) as i32,
            st_y as i32,
            left_w.max(40.0 * s) as i32,
            status_h as i32,
            TextStyle {
                font_family: if input.hovered_url.is_some() {
                    mono_font
                } else {
                    ui_font
                },
                monospace: input.hovered_url.is_some(),
                size: 10.6 * s,
                color: if input.hovered_url.is_some() {
                    c_info
                } else {
                    c_text_muted
                },
                ..TextStyle::default()
            },
        );

        if show_hints {
            text.draw_text(
                canvas,
                &right_hints,
                (w * 0.40) as i32,
                st_y as i32,
                (w * 0.60 - 10.0 * s) as i32,
                status_h as i32,
                hints_style,
            );
        }

        // Undo toast: floats above the status bar while a delete/archive/move is undoable.
        if let Some(label) = input.undo_label.filter(|_| input.mode == AppMode::Mail) {
            let label_style = TextStyle {
                font_family: ui_font,
                size: 12.0 * s,
                color: c_text,
                ..TextStyle::default()
            };
            let btn_lbl = t("mail.ui.status.undo");
            let btn_style = TextStyle {
                font_family: ui_font,
                size: 12.0 * s,
                bold: true,
                color: c_accent,
                align: TextAlign::Center,
                ..TextStyle::default()
            };
            let lw = text.measure_width(label, label_style);
            let bw = text.measure_width(&btn_lbl, btn_style) + 20.0 * s;
            let th = 36.0 * s;
            let tw = (lw + bw + 44.0 * s).min(w - 24.0 * s);
            let tx = ((w - tw) * 0.5).round();
            let ty = st_y - th - 12.0 * s;
            canvas.fill_rounded_rect(tx, ty, tw, th, 8.0 * s, c_titlebar);
            canvas.stroke_rounded_rect(tx, ty, tw, th, 8.0 * s, 1.0, c_accent_border);
            text.draw_text_ellipsized(
                canvas,
                label,
                (tx + 16.0 * s) as i32,
                ty as i32,
                (tw - bw - 32.0 * s).max(20.0 * s) as i32,
                th as i32,
                label_style,
            );
            let br = UiRect::new(tx + tw - bw - 8.0 * s, ty + 5.0 * s, bw, th - 10.0 * s);
            if br.contains(mx, my) {
                canvas.fill_rounded_rect(br.x, br.y, br.w, br.h, 5.0 * s, c_accent_soft);
            }
            text.draw_text(
                canvas,
                &btn_lbl,
                br.x as i32,
                br.y as i32,
                br.w as i32,
                br.h as i32,
                btn_style,
            );
            // The whole toast swallows clicks, so a near miss doesn't select the mail below.
            self.hits
                .push((UiRect::new(tx, ty, tw, th), UiHit::ToastBody));
            self.hits.push((br, UiHit::Undo));
        }
    }
}

/// Status bar text while nothing else is reported: the size of the current view.
fn idle_status_text(input: &MailRenderInput<'_>) -> String {
    match input.mode {
        AppMode::Mail => {
            // The list header already counts the mails.
            match input.messages.iter().filter(|(m, _)| m.unread).count() {
                0 if input.messages.is_empty() => String::new(),
                0 => t("mail.ui.status.all_read"),
                n => tn("mail.ui.status.unread", n),
            }
        }
        // Agenda and contact list carry their own counts.
        AppMode::Calendar | AppMode::Contacts => String::new(),
    }
}

/// Cog wheel for the settings button: ring with eight teeth.
fn draw_gear_icon(canvas: &mut Canvas, cx: f32, cy: f32, r: f32, col: Color) {
    use std::f32::consts::PI;
    canvas.fill_annular_sector(cx, cy, r * 0.3, r * 0.74, 0.0, 2.0 * PI, col);
    for i in 0..8 {
        let a = i as f32 * PI / 4.0 - PI / 14.0;
        canvas.fill_annular_sector(cx, cy, r * 0.6, r, a, PI / 7.0, col);
    }
}

/// Circular-arrows "refresh" mark for the sync button.
fn draw_sync_icon(canvas: &mut Canvas, cx: f32, cy: f32, r: f32, col: Color, s: f32) {
    use std::f32::consts::PI;
    let sw = 1.5 * s;
    canvas.draw_arc(cx, cy, r, -PI * 0.15, PI * 0.8, sw, col);
    canvas.draw_arc(cx, cy, r, PI * 0.85, PI * 0.8, sw, col);
    // Arrow heads at the end of both arcs.
    for end in [PI * 0.65, PI * 1.65] {
        let (ex, ey) = (cx + r * end.cos(), cy + r * end.sin());
        let tangent = end + PI * 0.5;
        for side in [-0.6f32, 0.6] {
            let a = tangent + PI + side;
            canvas.draw_line_aa(
                ex,
                ey,
                ex + 2.6 * s * a.cos(),
                ey + 2.6 * s * a.sin(),
                sw,
                col,
            );
        }
    }
}
