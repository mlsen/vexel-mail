use chrono::{Datelike, Local, Timelike};
use vexel_mail_core::i18n::{format_time, t, tf, tn, tnf};
use vexel_mail_core::{
    Account, AutoReplyStatus, ExternalAudience, Folder, FolderRole, OutboxItem, OutboxKind,
};
use vexel_ui::{Canvas, Color, TextAlign, TextEngine, TextInput, TextStyle, UiRect};

use crate::ui::{draw_subtle_button, CachedText, FocusTarget, UiHit};

use super::{audience_label, draw_modal_row_input, ViewPalette};

pub struct MoveFolderModalState {
    pub open: bool,
    /// The mails the dialog was opened for (the open one or a multi-selection).
    pub message_ids: Vec<String>,
    pub account_id: String,
    /// The folder all of them are in: not offered as a target.
    pub from_folder_id: Option<String>,
}

impl MoveFolderModalState {
    pub fn new() -> Self {
        Self {
            open: false,
            message_ids: Vec::new(),
            account_id: String::new(),
            from_folder_id: None,
        }
    }
}

/// Out-of-office editor of a Microsoft 365 account (opened from Konten → Verwalten).
pub struct AutoReplyModalState {
    pub open: bool,
    pub account_id: String,
    /// Waiting for the current settings from the server.
    pub loading: bool,
    pub status: AutoReplyStatus,
    pub audience: ExternalAudience,
    pub start: TextInput,
    pub end: TextInput,
    pub internal: TextInput,
    pub external: TextInput,
    pub error_msg: Option<String>,
}

impl AutoReplyModalState {
    pub fn new() -> Self {
        let input = || {
            let mut t = TextInput::new();
            t.focused = false;
            t
        };
        Self {
            open: false,
            account_id: String::new(),
            loading: false,
            status: AutoReplyStatus::Disabled,
            audience: ExternalAudience::All,
            start: input(),
            end: input(),
            internal: input(),
            external: input(),
            error_msg: None,
        }
    }

    /// The settings of `account_id` could not be loaded.
    pub fn loading_failed(&mut self, account_id: &str, err: &str) {
        if self.open && self.loading && self.account_id == account_id {
            self.loading = false;
            self.error_msg = Some(err.to_string());
        }
    }
}

/// "Ordner verwalten": create, rename and delete an account's own folders.
pub struct FolderModalState {
    pub open: bool,
    pub account_id: String,
    pub name: TextInput,
    /// Folder being renamed (its name is in `name`); `None` = the input creates a new folder.
    pub renaming: Option<String>,
    pub error_msg: Option<String>,
}

impl FolderModalState {
    pub fn new() -> Self {
        let mut name = TextInput::new();
        name.focused = false;
        Self {
            open: false,
            account_id: String::new(),
            name,
            renaming: None,
            error_msg: None,
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub fn render_move_folder_modal(
    canvas: &mut Canvas,
    text: &mut TextEngine,
    pal: &ViewPalette<'_>,
    modal: &MoveFolderModalState,
    folders: &[Folder],
    pointer: (f32, f32),
    w: f32,
    h: f32,
    s: f32,
    hits: &mut Vec<(UiRect, UiHit)>,
) {
    let (mx, my) = pointer;
    let acc_folders: Vec<&Folder> = folders
        .iter()
        .filter(|f| {
            f.account_id == modal.account_id && modal.from_folder_id.as_ref() != Some(&f.id)
        })
        .collect();
    let row_h = 28.0 * s;
    let row_step = row_h + 4.0 * s;
    // All folders must be reachable (the old `take(12)` silently hid the rest): when they don't
    // fit below each other, lay them out in columns.
    let rows_fit = (((h - 48.0 * s - 56.0 * s) / row_step).floor() as usize).max(1);
    let col_w = 300.0 * s;
    let max_cols = (((w - 32.0 * s) / col_w).floor() as usize).max(1);
    let cols = acc_folders.len().div_ceil(rows_fit).clamp(1, max_cols);
    let rows = acc_folders.len().div_ceil(cols).max(1);
    let mw = (col_w * cols as f32 + 40.0 * s).min(w - 32.0 * s);
    let col_inner_w = (mw - 24.0 * s - (cols as f32 - 1.0) * 8.0 * s) / cols as f32;
    let mh = (56.0 * s + rows as f32 * row_step).min(h - 32.0 * s);
    let mx0 = ((w - mw) * 0.5).max(16.0 * s);
    let my0 = ((h - mh) * 0.5).max(16.0 * s);

    canvas.fill_rect(0.0, 0.0, w, h, Color::rgba(10, 12, 20, 130));
    canvas.fill_rounded_rect(mx0, my0, mw, mh, 8.0 * s, pal.titlebar);
    canvas.stroke_rounded_rect(mx0, my0, mw, mh, 8.0 * s, 1.0, pal.accent_border);

    let head_h = 34.0 * s;
    canvas.fill_rounded_rect_corners(
        mx0 + 1.0,
        my0 + 1.0,
        mw - 2.0,
        head_h,
        7.0 * s,
        7.0 * s,
        0.0,
        0.0,
        pal.surface,
    );
    let title = match modal.message_ids.len() {
        0 | 1 => t("mail.views.move.title"),
        n => tn("mail.views.move.title_many", n),
    };
    text.draw_text(
        canvas,
        &title,
        (mx0 + 12.0 * s) as i32,
        my0 as i32,
        (mw - 48.0 * s) as i32,
        head_h as i32,
        TextStyle {
            font_family: pal.ui_font,
            size: 12.4 * s,
            bold: true,
            color: pal.text,
            ..TextStyle::default()
        },
    );
    let close_r = UiRect::new(mx0 + mw - 28.0 * s, my0 + 5.0 * s, 22.0 * s, 22.0 * s);
    text.draw_text(
        canvas,
        "✕",
        close_r.x as i32,
        close_r.y as i32,
        close_r.w as i32,
        close_r.h as i32,
        TextStyle {
            font_family: pal.ui_font,
            size: 12.0 * s,
            color: pal.text_sec,
            align: TextAlign::Center,
            ..TextStyle::default()
        },
    );
    hits.push((close_r, UiHit::MoveModalClose));

    let top = my0 + head_h + 10.0 * s;
    for (i, f) in acc_folders.into_iter().enumerate() {
        let (col, row) = (i / rows, i % rows);
        let r = UiRect::new(
            mx0 + 12.0 * s + col as f32 * (col_inner_w + 8.0 * s),
            top + row as f32 * row_step,
            col_inner_w,
            row_h,
        );
        // Below the dialog in this column; the next column starts at the top again.
        if r.y + r.h > my0 + mh {
            continue;
        }
        if r.contains(mx, my) {
            canvas.fill_rounded_rect(r.x, r.y, r.w, r.h, 5.0 * s, pal.accent_soft);
        } else {
            canvas.fill_rounded_rect(r.x, r.y, r.w, r.h, 5.0 * s, pal.bg);
        }
        text.draw_ellipsized(
            canvas,
            &f.display_name(),
            (r.x + 10.0 * s) as i32,
            r.y as i32,
            (r.w - 20.0 * s) as i32,
            r.h as i32,
            TextStyle {
                font_family: pal.ui_font,
                size: 12.0 * s,
                color: if r.contains(mx, my) {
                    pal.accent
                } else {
                    pal.text
                },
                ..TextStyle::default()
            },
        );
        hits.push((r, UiHit::MoveToFolder(f.id.clone())));
    }
}

#[allow(clippy::too_many_arguments)]
pub fn render_folder_modal(
    canvas: &mut Canvas,
    text: &mut TextEngine,
    pal: &ViewPalette<'_>,
    modal: &mut FolderModalState,
    accounts: &[Account],
    folders: &[Folder],
    armed_delete: Option<&UiHit>,
    focus: FocusTarget,
    pointer: (f32, f32),
    w: f32,
    h: f32,
    s: f32,
    hits: &mut Vec<(UiRect, UiHit)>,
) {
    let (mx, my) = pointer;
    let own: Vec<&Folder> = folders
        .iter()
        .filter(|f| f.account_id == modal.account_id && f.role == FolderRole::Custom)
        .collect();
    let account_name = accounts
        .iter()
        .find(|a| a.id == modal.account_id)
        .map(|a| a.name.as_str())
        .unwrap_or("–");
    let row_h = 30.0 * s;
    let head_h = 34.0 * s;
    let mw = (460.0 * s).min(w - 32.0 * s);
    let list_max = ((h - 220.0 * s) / row_h).floor().max(1.0) as usize;
    let shown = own.len().min(list_max);
    let mh = head_h + 44.0 * s + (shown.max(1) as f32) * row_h + 92.0 * s;
    let mx0 = ((w - mw) * 0.5).max(16.0 * s);
    let my0 = ((h - mh) * 0.5).max(16.0 * s);

    canvas.fill_rect(0.0, 0.0, w, h, Color::rgba(10, 12, 20, 130));
    canvas.fill_rounded_rect(mx0, my0, mw, mh, 8.0 * s, pal.titlebar);
    canvas.stroke_rounded_rect(mx0, my0, mw, mh, 8.0 * s, 1.0, pal.accent_border);
    canvas.fill_rounded_rect_corners(
        mx0 + 1.0,
        my0 + 1.0,
        mw - 2.0,
        head_h,
        7.0 * s,
        7.0 * s,
        0.0,
        0.0,
        pal.surface,
    );
    text.draw_text(
        canvas,
        &t("mail.views.folders.title"),
        (mx0 + 12.0 * s) as i32,
        my0 as i32,
        (mw - 48.0 * s) as i32,
        head_h as i32,
        TextStyle {
            font_family: pal.ui_font,
            size: 12.4 * s,
            bold: true,
            color: pal.text,
            ..TextStyle::default()
        },
    );
    let close_r = UiRect::new(mx0 + mw - 28.0 * s, my0 + 5.0 * s, 22.0 * s, 22.0 * s);
    text.draw_text(
        canvas,
        "✕",
        close_r.x as i32,
        close_r.y as i32,
        close_r.w as i32,
        close_r.h as i32,
        TextStyle {
            font_family: pal.ui_font,
            size: 12.0 * s,
            color: pal.text_sec,
            align: TextAlign::Center,
            ..TextStyle::default()
        },
    );
    hits.push((close_r, UiHit::FolderModalClose));

    // Account (click cycles through the mail accounts).
    let mut y = my0 + head_h + 10.0 * s;
    let acc_r = UiRect::new(mx0 + 12.0 * s, y, mw - 24.0 * s, 26.0 * s);
    draw_subtle_button(
        canvas,
        text,
        acc_r,
        &tf("mail.views.folders.account", &[("account", account_name)]),
        acc_r.contains(mx, my),
        pal.bg,
        pal.hover,
        pal.border_soft,
        pal.text,
        pal.ui_font,
        11.6 * s,
        s,
    );
    hits.push((acc_r, UiHit::FolderModalCycleAccount));
    y += 34.0 * s;

    if own.is_empty() {
        text.draw_text(
            canvas,
            &t("mail.views.folders.empty"),
            (mx0 + 14.0 * s) as i32,
            y as i32,
            (mw - 28.0 * s) as i32,
            row_h as i32,
            TextStyle {
                font_family: pal.ui_font,
                size: 11.6 * s,
                color: pal.text_muted,
                ..TextStyle::default()
            },
        );
    }
    for f in own.iter().take(shown) {
        let r = UiRect::new(mx0 + 12.0 * s, y, mw - 24.0 * s, row_h - 4.0 * s);
        let renaming = modal.renaming.as_deref() == Some(f.id.as_str());
        canvas.fill_rounded_rect(
            r.x,
            r.y,
            r.w,
            r.h,
            5.0 * s,
            if renaming { pal.accent_soft } else { pal.bg },
        );
        let del_w = 74.0 * s;
        let ren_w = 96.0 * s;
        let del_r = UiRect::new(
            r.x + r.w - del_w - 3.0 * s,
            r.y + 3.0 * s,
            del_w,
            r.h - 6.0 * s,
        );
        let ren_r = UiRect::new(del_r.x - ren_w - 6.0 * s, del_r.y, ren_w, del_r.h);
        text.draw_ellipsized(
            canvas,
            &f.display_name(),
            (r.x + 10.0 * s) as i32,
            r.y as i32,
            (ren_r.x - r.x - 16.0 * s) as i32,
            r.h as i32,
            TextStyle {
                font_family: pal.ui_font,
                size: 12.0 * s,
                color: pal.text,
                ..TextStyle::default()
            },
        );
        draw_subtle_button(
            canvas,
            text,
            ren_r,
            &t("mail.views.folders.rename"),
            ren_r.contains(mx, my),
            pal.surface,
            pal.hover,
            pal.border_soft,
            pal.text_sec,
            pal.ui_font,
            11.0 * s,
            s,
        );
        hits.push((ren_r, UiHit::FolderRenameStart(f.id.clone())));
        let del_hit = UiHit::FolderDelete(f.id.clone());
        let armed = armed_delete == Some(&del_hit);
        draw_subtle_button(
            canvas,
            text,
            del_r,
            &if armed {
                t("mail.views.really")
            } else {
                t("mail.views.delete")
            },
            del_r.contains(mx, my) || armed,
            pal.surface,
            pal.err.with_alpha(36),
            pal.border_soft,
            pal.err,
            pal.ui_font,
            11.0 * s,
            s,
        );
        hits.push((del_r, del_hit));
        y += row_h;
    }
    if own.len() > shown {
        text.draw_text(
            canvas,
            &tf(
                "mail.views.folders.more",
                &[("count", &(own.len() - shown).to_string())],
            ),
            (mx0 + 14.0 * s) as i32,
            y as i32,
            (mw - 28.0 * s) as i32,
            (18.0 * s) as i32,
            TextStyle {
                font_family: pal.ui_font,
                size: 10.8 * s,
                color: pal.text_muted,
                ..TextStyle::default()
            },
        );
    }

    // Name input + create/rename button at the bottom.
    let fy = my0 + mh - 82.0 * s;
    let btn_w = 104.0 * s;
    let fh = 28.0 * s;
    let fw = mw - 36.0 * s - btn_w;
    modal.name.focused = focus == FocusTarget::FolderName;
    let res = modal.name.render(
        canvas,
        text,
        mx0 + 12.0 * s,
        fy,
        fw,
        fh,
        s,
        pal.theme,
        &if modal.renaming.is_some() {
            t("mail.views.folders.new_name_placeholder")
        } else {
            t("mail.views.folders.new_folder_placeholder")
        },
        12.0 * s,
        None,
    );
    hits.push((res.box_rect, UiHit::FolderFieldName));
    hits.extend(crate::ui::clear_button_hit(
        &res,
        &modal.name,
        FocusTarget::FolderName,
    ));
    let ok_r = UiRect::new(mx0 + mw - 12.0 * s - btn_w, fy, btn_w, fh);
    canvas.fill_rounded_rect(ok_r.x, ok_r.y, ok_r.w, ok_r.h, 5.0 * s, pal.accent);
    text.draw_text(
        canvas,
        &if modal.renaming.is_some() {
            t("mail.views.folders.rename")
        } else {
            t("mail.views.folders.create")
        },
        ok_r.x as i32,
        ok_r.y as i32,
        ok_r.w as i32,
        ok_r.h as i32,
        TextStyle {
            font_family: pal.ui_font,
            size: 12.0 * s,
            bold: true,
            color: pal.accent_text,
            align: TextAlign::Center,
            ..TextStyle::default()
        },
    );
    hits.push((ok_r, UiHit::FolderSubmit));
    let note = match &modal.error_msg {
        Some(err) => (err.clone(), pal.err),
        None => (t("mail.views.folders.delete_note"), pal.text_muted),
    };
    text.draw_ellipsized(
        canvas,
        &note.0,
        (mx0 + 14.0 * s) as i32,
        (fy + fh + 8.0 * s) as i32,
        (mw - 28.0 * s) as i32,
        (18.0 * s) as i32,
        TextStyle {
            font_family: pal.ui_font,
            size: 10.8 * s,
            color: note.1,
            ..TextStyle::default()
        },
    );
}

#[allow(clippy::too_many_arguments)]
pub fn render_auto_reply_modal(
    canvas: &mut Canvas,
    text: &mut TextEngine,
    pal: &ViewPalette<'_>,
    modal: &mut AutoReplyModalState,
    account_name: &str,
    focus: FocusTarget,
    pointer: (f32, f32),
    w: f32,
    h: f32,
    s: f32,
    hits: &mut Vec<(UiRect, UiHit)>,
) {
    let (mx, my) = pointer;
    let head_h = 34.0 * s;
    let fh = 28.0 * s;
    let row = fh + 7.0 * s;
    let scheduled = modal.status == AutoReplyStatus::Scheduled;
    let mw = (560.0 * s).min(w - 32.0 * s);
    let mh = head_h
        + 54.0 * s
        + if scheduled { 2.0 * row } else { 0.0 }
        + 2.0 * row
        + 34.0 * s
        + 58.0 * s;
    let mx0 = ((w - mw) * 0.5).max(16.0 * s);
    let my0 = ((h - mh) * 0.5).max(16.0 * s);

    canvas.fill_rect(0.0, 0.0, w, h, Color::rgba(10, 12, 20, 130));
    canvas.fill_rounded_rect(mx0, my0, mw, mh, 8.0 * s, pal.titlebar);
    canvas.stroke_rounded_rect(mx0, my0, mw, mh, 8.0 * s, 1.0, pal.accent_border);
    canvas.fill_rounded_rect_corners(
        mx0 + 1.0,
        my0 + 1.0,
        mw - 2.0,
        head_h,
        7.0 * s,
        7.0 * s,
        0.0,
        0.0,
        pal.surface,
    );
    text.draw_ellipsized(
        canvas,
        &tf("mail.views.auto_reply.title", &[("account", account_name)]),
        (mx0 + 12.0 * s) as i32,
        my0 as i32,
        (mw - 48.0 * s) as i32,
        head_h as i32,
        TextStyle {
            font_family: pal.ui_font,
            size: 12.4 * s,
            bold: true,
            color: pal.text,
            ..TextStyle::default()
        },
    );
    let close_r = UiRect::new(mx0 + mw - 28.0 * s, my0 + 5.0 * s, 22.0 * s, 22.0 * s);
    text.draw_text(
        canvas,
        "✕",
        close_r.x as i32,
        close_r.y as i32,
        close_r.w as i32,
        close_r.h as i32,
        TextStyle {
            font_family: pal.ui_font,
            size: 12.0 * s,
            color: pal.text_sec,
            align: TextAlign::Center,
            ..TextStyle::default()
        },
    );
    hits.push((close_r, UiHit::AutoReplyClose));

    let mut fy = my0 + head_h + 12.0 * s;
    if modal.loading {
        text.draw_text(
            canvas,
            &t("mail.views.auto_reply.loading"),
            (mx0 + 14.0 * s) as i32,
            fy as i32,
            (mw - 28.0 * s) as i32,
            fh as i32,
            TextStyle {
                font_family: pal.ui_font,
                size: 12.0 * s,
                color: pal.text_muted,
                ..TextStyle::default()
            },
        );
        return;
    }

    // Aus / An / Zeitraum
    let seg_w = 110.0 * s;
    for (i, (label, st)) in [
        (t("mail.views.auto_reply.off"), AutoReplyStatus::Disabled),
        (
            t("mail.views.auto_reply.on"),
            AutoReplyStatus::AlwaysEnabled,
        ),
        (
            t("mail.views.auto_reply.scheduled"),
            AutoReplyStatus::Scheduled,
        ),
    ]
    .into_iter()
    .enumerate()
    {
        let r = UiRect::new(mx0 + 14.0 * s + i as f32 * (seg_w + 6.0 * s), fy, seg_w, fh);
        let active = modal.status == st;
        canvas.fill_rounded_rect(
            r.x,
            r.y,
            r.w,
            r.h,
            5.0 * s,
            if active {
                pal.accent
            } else if r.contains(mx, my) {
                pal.hover
            } else {
                pal.bg
            },
        );
        text.draw_text(
            canvas,
            &label,
            r.x as i32,
            r.y as i32,
            r.w as i32,
            r.h as i32,
            TextStyle {
                font_family: pal.ui_font,
                size: 12.0 * s,
                bold: active,
                color: if active { pal.accent_text } else { pal.text },
                align: TextAlign::Center,
                ..TextStyle::default()
            },
        );
        hits.push((r, UiHit::AutoReplySetStatus(st)));
    }
    fy += fh + 14.0 * s;

    let lbl_w = 70.0 * s;
    let lx = mx0 + 14.0 * s;
    let fx = lx + lbl_w;
    let fw = mw - 28.0 * s - lbl_w;
    let rows: Vec<(String, FocusTarget, String)> = if scheduled {
        vec![
            (
                t("mail.views.auto_reply.from"),
                FocusTarget::AutoReplyStart,
                t("mail.views.auto_reply.datetime_placeholder"),
            ),
            (
                t("mail.views.auto_reply.until"),
                FocusTarget::AutoReplyEnd,
                t("mail.views.auto_reply.datetime_placeholder"),
            ),
        ]
    } else {
        Vec::new()
    };
    for (label, ft, placeholder) in rows.into_iter().chain([
        (
            t("mail.views.auto_reply.internal"),
            FocusTarget::AutoReplyInternal,
            t("mail.views.auto_reply.internal_placeholder"),
        ),
        (
            t("mail.views.auto_reply.external"),
            FocusTarget::AutoReplyExternal,
            t("mail.views.auto_reply.external_placeholder"),
        ),
    ]) {
        let input = match ft {
            FocusTarget::AutoReplyStart => &mut modal.start,
            FocusTarget::AutoReplyEnd => &mut modal.end,
            FocusTarget::AutoReplyInternal => &mut modal.internal,
            _ => &mut modal.external,
        };
        draw_modal_row_input(
            canvas,
            text,
            pal,
            &label,
            input,
            ft,
            focus,
            &placeholder,
            UiHit::AutoReplyField(ft),
            lx,
            lbl_w,
            fx,
            fw,
            fh,
            &mut fy,
            s,
            hits,
        );
    }
    let aud_r = UiRect::new(fx, fy, 190.0 * s, 26.0 * s);
    draw_subtle_button(
        canvas,
        text,
        aud_r,
        &audience_label(modal.audience),
        aud_r.contains(mx, my),
        pal.bg,
        pal.hover,
        pal.border_soft,
        pal.text,
        pal.ui_font,
        11.4 * s,
        s,
    );
    hits.push((aud_r, UiHit::AutoReplyCycleAudience));

    let save_w = 120.0 * s;
    let save_r = UiRect::new(
        mx0 + mw - 14.0 * s - save_w,
        my0 + mh - 42.0 * s,
        save_w,
        fh,
    );
    canvas.fill_rounded_rect(save_r.x, save_r.y, save_r.w, save_r.h, 5.0 * s, pal.accent);
    text.draw_text(
        canvas,
        &t("mail.views.save"),
        save_r.x as i32,
        save_r.y as i32,
        save_r.w as i32,
        save_r.h as i32,
        TextStyle {
            font_family: pal.ui_font,
            size: 12.0 * s,
            bold: true,
            color: pal.accent_text,
            align: TextAlign::Center,
            ..TextStyle::default()
        },
    );
    hits.push((save_r, UiHit::AutoReplySave));
    if let Some(err) = &modal.error_msg {
        text.draw_ellipsized(
            canvas,
            err,
            (mx0 + 14.0 * s) as i32,
            save_r.y as i32,
            (save_r.x - mx0 - 24.0 * s) as i32,
            save_r.h as i32,
            TextStyle {
                font_family: pal.ui_font,
                size: 11.0 * s,
                color: pal.err,
                ..TextStyle::default()
            },
        );
    }
}

#[allow(clippy::too_many_arguments)]
pub fn render_outbox_modal(
    canvas: &mut Canvas,
    text: &mut TextEngine,
    pal: &ViewPalette<'_>,
    items: &[OutboxItem],
    armed_delete: Option<&UiHit>,
    pointer: (f32, f32),
    w: f32,
    h: f32,
    s: f32,
    hits: &mut Vec<(UiRect, UiHit)>,
) {
    let (mx, my) = pointer;
    let row_h = 48.0 * s;
    let head_h = 34.0 * s;
    let mw = (560.0 * s).min(w - 32.0 * s);
    let list_max = ((h - 160.0 * s) / row_h).floor().max(1.0) as usize;
    let shown = items.len().min(list_max);
    let mh = head_h + 16.0 * s + (shown.max(1) as f32) * row_h + 56.0 * s;
    let mx0 = ((w - mw) * 0.5).max(16.0 * s);
    let my0 = ((h - mh) * 0.5).max(16.0 * s);

    canvas.fill_rect(0.0, 0.0, w, h, Color::rgba(10, 12, 20, 130));
    canvas.fill_rounded_rect(mx0, my0, mw, mh, 8.0 * s, pal.titlebar);
    canvas.stroke_rounded_rect(mx0, my0, mw, mh, 8.0 * s, 1.0, pal.accent_border);
    canvas.fill_rounded_rect_corners(
        mx0 + 1.0,
        my0 + 1.0,
        mw - 2.0,
        head_h,
        7.0 * s,
        7.0 * s,
        0.0,
        0.0,
        pal.surface,
    );
    text.draw_text(
        canvas,
        &tf(
            "mail.views.outbox.title",
            &[("count", &items.len().to_string())],
        ),
        (mx0 + 12.0 * s) as i32,
        my0 as i32,
        (mw - 48.0 * s) as i32,
        head_h as i32,
        TextStyle {
            font_family: pal.ui_font,
            size: 12.4 * s,
            bold: true,
            color: pal.text,
            ..TextStyle::default()
        },
    );
    let close_r = UiRect::new(mx0 + mw - 28.0 * s, my0 + 5.0 * s, 22.0 * s, 22.0 * s);
    text.draw_text(
        canvas,
        "✕",
        close_r.x as i32,
        close_r.y as i32,
        close_r.w as i32,
        close_r.h as i32,
        TextStyle {
            font_family: pal.ui_font,
            size: 12.0 * s,
            color: pal.text_sec,
            align: TextAlign::Center,
            ..TextStyle::default()
        },
    );
    hits.push((close_r, UiHit::OutboxClose));

    let mut y = my0 + head_h + 8.0 * s;
    if items.is_empty() {
        text.draw_text(
            canvas,
            &t("mail.views.outbox.empty"),
            (mx0 + 14.0 * s) as i32,
            y as i32,
            (mw - 28.0 * s) as i32,
            row_h as i32,
            TextStyle {
                font_family: pal.ui_font,
                size: 11.8 * s,
                color: pal.text_muted,
                ..TextStyle::default()
            },
        );
    }
    for item in items.iter().take(shown) {
        let r = UiRect::new(mx0 + 12.0 * s, y, mw - 24.0 * s, row_h - 6.0 * s);
        canvas.fill_rounded_rect(r.x, r.y, r.w, r.h, 5.0 * s, pal.bg);
        let btn_w = 82.0 * s;
        let del_r = UiRect::new(
            r.x + r.w - btn_w - 6.0 * s,
            r.y + (r.h - 24.0 * s) * 0.5,
            btn_w,
            24.0 * s,
        );
        let edit_r = UiRect::new(del_r.x - btn_w - 6.0 * s, del_r.y, btn_w, del_r.h);
        // Scheduled and rejected mails are only sent on request, one by one.
        let send_r = (item.kind != OutboxKind::Retry)
            .then(|| UiRect::new(edit_r.x - btn_w - 6.0 * s, del_r.y, btn_w, del_r.h));
        let text_w = send_r.unwrap_or(edit_r).x - r.x - 18.0 * s;
        let subject = if item.draft.subject.trim().is_empty() {
            t("mail.views.outbox.no_subject")
        } else {
            item.draft.subject.trim().to_string()
        };
        text.draw_ellipsized(
            canvas,
            &tf(
                "mail.views.outbox.subject_to",
                &[("subject", &subject), ("to", &item.draft.to.join(", "))],
            ),
            (r.x + 10.0 * s) as i32,
            (r.y + 4.0 * s) as i32,
            text_w as i32,
            (18.0 * s) as i32,
            TextStyle {
                font_family: pal.ui_font,
                size: 12.0 * s,
                color: pal.text,
                ..TextStyle::default()
            },
        );
        let next = item.next_attempt_at.with_timezone(&Local);
        let detail = if item.kind == OutboxKind::Held {
            tf("mail.views.outbox.held", &[("error", &item.last_error)])
        } else if item.kind == OutboxKind::Scheduled {
            let d = next.date_naive();
            tf(
                "mail.views.outbox.scheduled",
                &[(
                    "time",
                    &format!(
                        "{} {}",
                        vexel_mail_core::i18n::format_date(d.year(), d.month(), d.day()),
                        format_time(next.hour(), next.minute())
                    ),
                )],
            )
        } else {
            tnf(
                "mail.views.outbox.attempts",
                item.attempts as usize,
                &[
                    ("time", &format_time(next.hour(), next.minute())),
                    ("error", &item.last_error),
                ],
            )
        };
        text.draw_ellipsized(
            canvas,
            &detail,
            (r.x + 10.0 * s) as i32,
            (r.y + 22.0 * s) as i32,
            text_w as i32,
            (16.0 * s) as i32,
            TextStyle {
                font_family: pal.ui_font,
                size: 10.6 * s,
                color: if item.kind == OutboxKind::Held {
                    pal.err
                } else {
                    pal.text_muted
                },
                ..TextStyle::default()
            },
        );
        if let Some(send_r) = send_r {
            draw_subtle_button(
                canvas,
                text,
                send_r,
                &t("mail.views.outbox.send_item"),
                send_r.contains(mx, my),
                pal.surface,
                pal.hover,
                pal.border_soft,
                pal.text_sec,
                pal.ui_font,
                11.0 * s,
                s,
            );
            hits.push((send_r, UiHit::OutboxSendItem(item.id.clone())));
        }
        draw_subtle_button(
            canvas,
            text,
            edit_r,
            &t("mail.views.outbox.edit"),
            edit_r.contains(mx, my),
            pal.surface,
            pal.hover,
            pal.border_soft,
            pal.text_sec,
            pal.ui_font,
            11.0 * s,
            s,
        );
        hits.push((edit_r, UiHit::OutboxEdit(item.id.clone())));
        let del_hit = UiHit::OutboxDelete(item.id.clone());
        let armed = armed_delete == Some(&del_hit);
        draw_subtle_button(
            canvas,
            text,
            del_r,
            &if armed {
                t("mail.views.really")
            } else {
                t("mail.views.delete")
            },
            del_r.contains(mx, my) || armed,
            pal.surface,
            pal.err.with_alpha(36),
            pal.border_soft,
            pal.err,
            pal.ui_font,
            11.0 * s,
            s,
        );
        hits.push((del_r, del_hit));
        y += row_h;
    }

    let send_w = 140.0 * s;
    let send_r = UiRect::new(
        mx0 + mw - 12.0 * s - send_w,
        my0 + mh - 40.0 * s,
        send_w,
        28.0 * s,
    );
    // "Send now" retries the mails that failed offline; scheduled ones keep their time.
    let retries = items.iter().any(|i| i.kind == OutboxKind::Retry);
    if retries {
        canvas.fill_rounded_rect(send_r.x, send_r.y, send_r.w, send_r.h, 5.0 * s, pal.accent);
        text.draw_text(
            canvas,
            &t("mail.views.outbox.send_now"),
            send_r.x as i32,
            send_r.y as i32,
            send_r.w as i32,
            send_r.h as i32,
            TextStyle {
                font_family: pal.ui_font,
                size: 12.0 * s,
                bold: true,
                color: pal.accent_text,
                align: TextAlign::Center,
                ..TextStyle::default()
            },
        );
        hits.push((send_r, UiHit::OutboxSendNow));
    }
    let note = if retries {
        t("mail.views.outbox.auto_send_note")
    } else if items.iter().any(|i| i.kind == OutboxKind::Scheduled) {
        t("mail.views.outbox.scheduled_note")
    } else {
        String::new()
    };
    text.draw_ellipsized(
        canvas,
        &note,
        (mx0 + 14.0 * s) as i32,
        send_r.y as i32,
        (send_r.x - mx0 - 24.0 * s) as i32,
        send_r.h as i32,
        TextStyle {
            font_family: pal.ui_font,
            size: 10.8 * s,
            color: pal.text_muted,
            ..TextStyle::default()
        },
    );
}

pub struct SourceModalState {
    pub open: bool,
    pub subject: String,
    /// Says what is shown: the stored headers are original, the body is the decoded one.
    pub note: String,
    pub lines: Vec<String>,
    pub raw: String,
    pub scroll: f32,
    pub max_scroll: f32,
    pub viewport: UiRect,
}

impl SourceModalState {
    pub fn new() -> Self {
        Self {
            open: false,
            subject: String::new(),
            note: String::new(),
            lines: Vec::new(),
            raw: String::new(),
            scroll: 0.0,
            max_scroll: 0.0,
            viewport: UiRect::default(),
        }
    }

    /// Scrolls by `delta` pixels within the content.
    pub fn scroll_by(&mut self, delta: f32) {
        self.scroll = (self.scroll + delta).clamp(0.0, self.max_scroll);
    }

    pub fn open_for(&mut self, subject: String, source: String, note: String) {
        self.subject = subject;
        self.note = note;
        let mut wrapped = Vec::new();
        const MAX_COLS: usize = 96;
        for line in source.lines() {
            // Byte offsets of every char, once per line: re-counting the rest of a long line
            // for each chunk was quadratic on one-line HTML bodies.
            let starts: Vec<usize> = line.char_indices().map(|(i, _)| i).collect();
            let mut from = 0; // char index where the current row starts
            while starts.len() - from > MAX_COLS {
                let split_byte = starts[from + MAX_COLS];
                let row = &line[starts[from]..split_byte];
                let break_at = row
                    .char_indices()
                    .rev()
                    .find(|&(_, c)| c.is_whitespace() || c == '>' || c == ';')
                    .map(|(i, c)| starts[from] + i + c.len_utf8())
                    .filter(|&end| end - starts[from] >= row.len() / 2)
                    .unwrap_or(split_byte);
                wrapped.push(line[starts[from]..break_at].to_string());
                from = starts.partition_point(|&i| i < break_at);
            }
            if from < starts.len() || line.is_empty() {
                wrapped.push(line[starts.get(from).copied().unwrap_or(0)..].to_string());
            }
        }
        self.lines = wrapped;
        self.raw = source;
        self.scroll = 0.0;
        self.max_scroll = 0.0;
        self.open = true;
    }
}

#[allow(clippy::too_many_arguments)]
pub fn render_source_modal(
    canvas: &mut Canvas,
    text: &mut TextEngine,
    pal: &ViewPalette<'_>,
    modal: &mut SourceModalState,
    pointer: (f32, f32),
    w: f32,
    h: f32,
    s: f32,
    hits: &mut Vec<(UiRect, UiHit)>,
) {
    let (mx, my) = pointer;
    canvas.fill_rect(0.0, 0.0, w, h, Color::rgba(10, 12, 20, 140));
    let mw = (760.0 * s).min(w - 40.0 * s);
    let mh = (560.0 * s).min(h - 60.0 * s);
    let mx0 = ((w - mw) * 0.5).round();
    let my0 = ((h - mh) * 0.5).round();

    canvas.fill_rounded_rect(mx0, my0, mw, mh, 10.0 * s, pal.bg);
    canvas.stroke_rounded_rect(mx0, my0, mw, mh, 10.0 * s, 1.0, pal.border_soft);

    let hdr_h = 38.0 * s;
    canvas.fill_rounded_rect(mx0, my0, mw, hdr_h, 10.0 * s, pal.titlebar);
    canvas.fill_rect(mx0, my0 + hdr_h - 1.0, mw, 1.0, pal.border_soft);

    let title = format!("{} — {}", t("mail.views.source.title"), modal.subject);
    text.draw_ellipsized(
        canvas,
        &title,
        (mx0 + 14.0 * s) as i32,
        my0 as i32,
        (mw - 54.0 * s) as i32,
        hdr_h as i32,
        TextStyle {
            font_family: pal.ui_font,
            size: 12.6 * s,
            bold: true,
            color: pal.text,
            ..TextStyle::default()
        },
    );

    let close_r = UiRect::new(mx0 + mw - 32.0 * s, my0 + 7.0 * s, 24.0 * s, 24.0 * s);
    if close_r.contains(mx, my) {
        canvas.fill_rounded_rect(
            close_r.x,
            close_r.y,
            close_r.w,
            close_r.h,
            5.0 * s,
            pal.hover,
        );
    }
    text.draw_text(
        canvas,
        "✕",
        close_r.x as i32,
        close_r.y as i32,
        close_r.w as i32,
        close_r.h as i32,
        TextStyle {
            font_family: pal.ui_font,
            size: 12.0 * s,
            color: pal.text_muted,
            align: TextAlign::Center,
            ..TextStyle::default()
        },
    );
    hits.push((close_r, UiHit::SourceClose));

    let footer_h = 46.0 * s;
    let body_x = mx0 + 12.0 * s;
    let body_y = my0 + hdr_h + 10.0 * s;
    let body_w = (mw - 24.0 * s).max(120.0 * s);
    let body_h = (mh - hdr_h - footer_h - 16.0 * s).max(80.0 * s);
    modal.viewport = UiRect::new(body_x, body_y, body_w, body_h);

    canvas.fill_rounded_rect(body_x, body_y, body_w, body_h, 6.0 * s, pal.surface);
    canvas.stroke_rounded_rect(
        body_x,
        body_y,
        body_w,
        body_h,
        6.0 * s,
        1.0,
        pal.border_soft,
    );

    let line_h = (16.5 * s).round().max(12.0);
    let pad = 10.0 * s;
    let total_h = modal.lines.len() as f32 * line_h + pad * 2.0;
    modal.max_scroll = (total_h - body_h).max(0.0);
    modal.scroll = modal.scroll.clamp(0.0, modal.max_scroll);

    let header_end = modal
        .lines
        .iter()
        .position(|l| l.trim().is_empty())
        .unwrap_or(0);
    let clip_top = body_y + 4.0 * s;
    let clip_bot = body_y + body_h - 4.0 * s;
    let start_idx = ((modal.scroll - pad).max(0.0) / line_h).floor() as usize;
    for (idx, line) in modal.lines.iter().enumerate().skip(start_idx) {
        let ly = body_y + pad + idx as f32 * line_h - modal.scroll;
        if ly >= clip_bot {
            break;
        }
        if ly + line_h <= clip_top {
            continue;
        }
        let is_hdr = idx < header_end && line.contains(':') && !line.starts_with(' ');
        text.draw_ellipsized(
            canvas,
            line,
            (body_x + pad) as i32,
            ly as i32,
            (body_w - pad * 2.0 - 8.0 * s) as i32,
            line_h as i32,
            TextStyle {
                font_family: pal.mono_font,
                monospace: true,
                size: 10.8 * s,
                color: if is_hdr { pal.info } else { pal.text_sec },
                ..TextStyle::default()
            },
        );
    }

    let copy_w = 104.0 * s;
    let close_btn_w = 104.0 * s;
    let fy = my0 + mh - 36.0 * s;
    let fh = 26.0 * s;
    let close_btn_r = UiRect::new(mx0 + mw - 12.0 * s - close_btn_w, fy, close_btn_w, fh);
    let copy_r = UiRect::new(close_btn_r.x - 8.0 * s - copy_w, fy, copy_w, fh);
    if !modal.note.is_empty() {
        text.draw_ellipsized(
            canvas,
            &modal.note,
            (mx0 + 14.0 * s) as i32,
            fy as i32,
            (copy_r.x - mx0 - 26.0 * s).max(0.0) as i32,
            fh as i32,
            TextStyle {
                font_family: pal.ui_font,
                size: 10.8 * s,
                color: pal.text_muted,
                ..TextStyle::default()
            },
        );
    }
    draw_subtle_button(
        canvas,
        text,
        copy_r,
        &t("mail.views.source.copy"),
        copy_r.contains(mx, my),
        pal.surface,
        pal.accent_soft,
        pal.accent_border,
        pal.accent,
        pal.ui_font,
        11.2 * s,
        s,
    );
    hits.push((copy_r, UiHit::SourceCopy));
    draw_subtle_button(
        canvas,
        text,
        close_btn_r,
        &t("mail.views.source.close"),
        close_btn_r.contains(mx, my),
        pal.surface,
        pal.hover,
        pal.border_soft,
        pal.text,
        pal.ui_font,
        11.2 * s,
        s,
    );
    hits.push((close_btn_r, UiHit::SourceClose));
}

pub struct ContextMenuState {
    pub open: bool,
    pub x: f32,
    pub y: f32,
    /// Label (a shortcut may follow after two spaces), action, and whether it is destructive.
    pub items: Vec<(String, UiHit, bool)>,
    /// Item chosen with the arrow keys.
    pub active: Option<usize>,
}

impl ContextMenuState {
    pub fn new() -> Self {
        Self {
            open: false,
            x: 0.0,
            y: 0.0,
            items: Vec::new(),
            active: None,
        }
    }

    pub fn open_at(&mut self, x: f32, y: f32, items: Vec<(String, UiHit, bool)>) {
        self.x = x;
        self.y = y;
        self.items = items;
        self.active = None;
        self.open = !self.items.is_empty();
    }

    pub fn close(&mut self) {
        self.open = false;
        self.items.clear();
        self.active = None;
    }

    /// Moves the keyboard highlight by `delta`, wrapping around.
    pub fn step(&mut self, delta: isize) {
        let n = self.items.len() as isize;
        if n == 0 {
            return;
        }
        let next = match self.active {
            Some(i) => (i as isize + delta).rem_euclid(n),
            None if delta < 0 => n - 1,
            None => 0,
        };
        self.active = Some(next as usize);
    }

    /// The highlighted item's action.
    pub fn active_hit(&self) -> Option<UiHit> {
        self.active
            .and_then(|i| self.items.get(i))
            .map(|(_, hit, _)| hit.clone())
    }
}

#[allow(clippy::too_many_arguments)]
pub fn render_context_menu(
    canvas: &mut Canvas,
    text: &mut TextEngine,
    pal: &ViewPalette<'_>,
    menu: &ContextMenuState,
    pointer: (f32, f32),
    w: f32,
    h: f32,
    s: f32,
    hits: &mut Vec<(UiRect, UiHit)>,
) {
    if !menu.open || menu.items.is_empty() {
        return;
    }
    let (mx, my) = pointer;
    hits.push((UiRect::new(0.0, 0.0, w, h), UiHit::ContextMenuClose));

    let mw = (188.0 * s).round();
    let row_h = (27.0 * s).round();
    let pad = (5.0 * s).round();
    let mh = menu.items.len() as f32 * row_h + pad * 2.0;
    let x0 = menu.x.min((w - mw - 8.0 * s).max(4.0));
    let y0 = menu.y.min((h - mh - 8.0 * s).max(4.0));

    canvas.fill_rounded_rect(
        x0 + 2.0 * s,
        y0 + 3.0 * s,
        mw,
        mh,
        7.0 * s,
        Color::rgba(0, 0, 0, 75),
    );
    canvas.fill_rounded_rect(x0, y0, mw, mh, 7.0 * s, pal.surface);
    canvas.stroke_rounded_rect(x0, y0, mw, mh, 7.0 * s, 1.0, pal.border_soft);

    for (idx, (label, hit, danger)) in menu.items.iter().enumerate() {
        let r = UiRect::new(
            x0 + 4.0 * s,
            y0 + pad + idx as f32 * row_h,
            mw - 8.0 * s,
            row_h,
        );
        if r.contains(mx, my) || menu.active == Some(idx) {
            canvas.fill_rounded_rect(
                r.x,
                r.y,
                r.w,
                r.h,
                5.0 * s,
                if *danger {
                    pal.err.with_alpha(36)
                } else {
                    pal.accent_soft
                },
            );
        }
        let (label, shortcut) = label
            .split_once("  ")
            .map(|(l, k)| (l.trim_end(), Some(k.trim())))
            .unwrap_or((label.as_str(), None));
        let key_w = if shortcut.is_some() { 22.0 * s } else { 0.0 };
        text.draw_ellipsized(
            canvas,
            label,
            (r.x + 10.0 * s) as i32,
            r.y as i32,
            (r.w - 16.0 * s - key_w) as i32,
            r.h as i32,
            TextStyle {
                font_family: pal.ui_font,
                size: 11.4 * s,
                color: if *danger { pal.err } else { pal.text },
                ..TextStyle::default()
            },
        );
        if let Some(key) = shortcut {
            text.draw_text(
                canvas,
                key,
                (r.x + r.w - 10.0 * s - key_w) as i32,
                r.y as i32,
                key_w as i32,
                r.h as i32,
                TextStyle {
                    font_family: pal.mono_font,
                    monospace: true,
                    size: 10.4 * s,
                    color: pal.text_muted,
                    align: TextAlign::Right,
                    ..TextStyle::default()
                },
            );
        }
        hits.push((r, hit.clone()));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn context_menu_arrow_keys_wrap_and_pick_the_highlighted_action() {
        let mut menu = ContextMenuState::new();
        menu.open_at(
            10.0,
            20.0,
            vec![
                ("Reply".into(), UiHit::ReplyBtn, false),
                ("Archive  e".into(), UiHit::ArchiveBtn, false),
                ("Delete  d".into(), UiHit::DeleteBtn, true),
            ],
        );
        assert!(menu.open);
        assert_eq!(
            menu.active_hit(),
            None,
            "nothing is chosen before a key is pressed"
        );
        menu.step(-1);
        assert_eq!(menu.active_hit(), Some(UiHit::DeleteBtn));
        menu.step(1);
        assert_eq!(menu.active_hit(), Some(UiHit::ReplyBtn));
        menu.step(1);
        assert_eq!(menu.active_hit(), Some(UiHit::ArchiveBtn));
        menu.close();
        assert!(!menu.open && menu.active.is_none() && menu.items.is_empty());
        menu.open_at(0.0, 0.0, Vec::new());
        assert!(!menu.open, "an empty menu does not open");
    }

    #[test]
    fn source_viewer_scrolling_stays_in_range() {
        let mut src = SourceModalState::new();
        src.max_scroll = 100.0;
        src.scroll_by(-20.0);
        assert_eq!(src.scroll, 0.0);
        src.scroll_by(70.0);
        src.scroll_by(70.0);
        assert_eq!(src.scroll, 100.0);
    }
}
