use vexel_mail_core::i18n::{t, tf};
use vexel_mail_core::{Contact, ContactSource};
use vexel_ui::{
    Canvas, Color, ScrollbarMetrics, TextAlign, TextEngine, TextInput, TextStyle, UiRect,
};

use crate::ui::{
    clip_hits_to, draw_section_label, draw_subtle_button, CachedText, FocusTarget, UiHit,
};

use super::{source_badge, ContactFilter, ViewPalette};

pub struct NewContactModalState {
    pub open: bool,
    /// When `Some`, saving updates this contact (preserving id, account_id, remote_id, source).
    pub editing: Option<Contact>,
    pub display_name: TextInput,
    pub email: TextInput,
    pub phone: TextInput,
    pub company: TextInput,
    pub job_title: TextInput,
    pub notes: TextInput,
    pub error_msg: Option<String>,
}

impl NewContactModalState {
    pub fn new() -> Self {
        let mut display_name = TextInput::new();
        display_name.focused = false;
        let mut email = TextInput::new();
        email.focused = false;
        let mut phone = TextInput::new();
        phone.focused = false;
        let mut company = TextInput::new();
        company.focused = false;
        let mut job_title = TextInput::new();
        job_title.focused = false;
        let mut notes = TextInput::new();
        notes.focused = false;
        Self {
            open: false,
            editing: None,
            display_name,
            email,
            phone,
            company,
            job_title,
            notes,
            error_msg: None,
        }
    }

    pub fn open_fresh(&mut self) {
        self.editing = None;
        self.display_name.clear();
        self.email.clear();
        self.phone.clear();
        self.company.clear();
        self.job_title.clear();
        self.notes.clear();
        self.error_msg = None;
        self.open = true;
    }

    pub fn open_edit(&mut self, ct: &Contact) {
        self.editing = Some(ct.clone());
        self.display_name.set_text(&ct.display_name);
        self.email.set_text(&ct.email);
        self.phone.set_text(&ct.phone);
        self.company.set_text(&ct.company);
        self.job_title.set_text(&ct.job_title);
        self.notes.set_text(&ct.notes);
        self.error_msg = None;
        self.open = true;
    }
}

#[allow(clippy::too_many_arguments)]
pub fn render_contacts_view(
    canvas: &mut Canvas,
    text: &mut TextEngine,
    pal: &ViewPalette<'_>,
    all_contacts: &[Contact],
    filter: ContactFilter,
    selected_contact_id: Option<&str>,
    armed_delete: Option<&UiHit>,
    scroll: f32,
    pointer: (f32, f32),
    body_y: f32,
    w: f32,
    body_h: f32,
    s: f32,
    hits: &mut Vec<(UiRect, UiHit)>,
) -> (UiRect, f32) {
    let (mx, my) = pointer;
    let left_w = (220.0 * s).round();
    let list_w = (350.0 * s).min((w - left_w) * 0.44).round();
    let detail_x = left_w + list_w;
    let detail_w = (w - detail_x).max(160.0);

    // 1. Left Filter Sidebar
    canvas.fill_rect(0.0, body_y, left_w, body_h, pal.surface);
    canvas.fill_rect(left_w - 1.0, body_y, 1.0, body_h, pal.border_soft);

    let pad = 10.0 * s;
    let sw = left_w - pad * 2.0;
    let row_h = (28.0 * s).round();
    let mut sy = body_y + 12.0 * s;
    sy = draw_section_label(
        canvas,
        text,
        &t("mail.views.contacts.address_book"),
        pad,
        sy,
        sw,
        pal.text_muted,
        pal.ui_font,
        s,
    );

    let c_graph = all_contacts
        .iter()
        .filter(|c| matches!(c.source, ContactSource::Graph | ContactSource::CardDav))
        .count();
    let c_local = all_contacts
        .iter()
        .filter(|c| c.source == ContactSource::Local)
        .count();
    let c_harv = all_contacts
        .iter()
        .filter(|c| c.source == ContactSource::Harvested)
        .count();

    for (lbl, flt, cnt) in [
        (
            t("mail.views.contacts.filter_all"),
            ContactFilter::All,
            all_contacts.len(),
        ),
        (
            t("mail.views.contacts.filter_server"),
            ContactFilter::Graph,
            c_graph,
        ),
        (
            t("mail.views.contacts.filter_local"),
            ContactFilter::Local,
            c_local,
        ),
        (
            t("mail.views.contacts.filter_harvested"),
            ContactFilter::Harvested,
            c_harv,
        ),
    ] {
        let rect = UiRect::new(pad, sy, sw, row_h);
        let active = filter == flt;
        if active {
            canvas.fill_rounded_rect(rect.x, rect.y, rect.w, rect.h, 6.0 * s, pal.accent_soft);
        } else if rect.contains(mx, my) {
            canvas.fill_rounded_rect(rect.x, rect.y, rect.w, rect.h, 6.0 * s, pal.hover);
        }
        text.draw_ellipsized(
            canvas,
            &lbl,
            (rect.x + 10.0 * s) as i32,
            rect.y as i32,
            (rect.w - 46.0 * s) as i32,
            rect.h as i32,
            TextStyle {
                font_family: pal.ui_font,
                size: 12.0 * s,
                bold: active,
                color: if active { pal.accent } else { pal.text_sec },
                ..TextStyle::default()
            },
        );
        text.draw_text(
            canvas,
            &cnt.to_string(),
            (rect.x + rect.w - 36.0 * s) as i32,
            rect.y as i32,
            (28.0 * s) as i32,
            rect.h as i32,
            TextStyle {
                font_family: pal.ui_font,
                size: 10.4 * s,
                color: if active { pal.accent } else { pal.text_muted },
                align: TextAlign::Right,
                ..TextStyle::default()
            },
        );
        hits.push((rect, UiHit::SetContactFilter(flt)));
        sy += row_h + 2.0 * s;
    }

    // vCard Import / Export buttons at the bottom of the contacts sidebar
    let vc_h = (26.0 * s).round();
    let exp_y = body_y + body_h - pad - vc_h;
    let imp_y = exp_y - 6.0 * s - vc_h;
    if imp_y > sy + 12.0 * s {
        let imp_r = UiRect::new(pad, imp_y, sw, vc_h);
        draw_subtle_button(
            canvas,
            text,
            imp_r,
            &t("mail.views.contacts.import_vcard"),
            imp_r.contains(mx, my),
            pal.bg,
            pal.hover,
            pal.border_soft,
            pal.text_sec,
            pal.ui_font,
            11.0 * s,
            s,
        );
        hits.push((imp_r, UiHit::ImportVCard));

        let exp_r = UiRect::new(pad, exp_y, sw, vc_h);
        draw_subtle_button(
            canvas,
            text,
            exp_r,
            &t("mail.views.contacts.export_vcard"),
            exp_r.contains(mx, my),
            pal.bg,
            pal.hover,
            pal.border_soft,
            pal.text_sec,
            pal.ui_font,
            11.0 * s,
            s,
        );
        hits.push((exp_r, UiHit::ExportVCard));
    }

    // Filtered list
    let filtered: Vec<&Contact> = all_contacts
        .iter()
        .filter(|c| match filter {
            ContactFilter::All => true,
            ContactFilter::Graph => {
                matches!(c.source, ContactSource::Graph | ContactSource::CardDav)
            }
            ContactFilter::Local => c.source == ContactSource::Local,
            ContactFilter::Harvested => c.source == ContactSource::Harvested,
        })
        .collect();

    // 2. Middle Column: Contacts List
    let list_x = left_w;
    canvas.fill_rect(list_x + list_w - 1.0, body_y, 1.0, body_h, pal.border_soft);
    let head_h = (32.0 * s).round();
    let list_viewport = UiRect::new(list_x, body_y + head_h, list_w, (body_h - head_h).max(1.0));
    let card_h = (56.0 * s).round();
    let stride = card_h + 4.0 * s;
    let total_h = (filtered.len() as f32) * stride + 12.0 * s;
    let max_scroll = (total_h - list_viewport.h).max(0.0);
    let eff_scroll = scroll.clamp(0.0, max_scroll);

    let cards_start = hits.len();
    for (idx, ct) in filtered.iter().enumerate() {
        let cy = list_viewport.y + 6.0 * s + (idx as f32) * stride - eff_scroll;
        if cy + card_h <= list_viewport.y {
            continue;
        }
        if cy >= list_viewport.y + list_viewport.h {
            break;
        }
        let rect = UiRect::new(list_x + 8.0 * s, cy, list_w - 18.0 * s, card_h);
        let selected = selected_contact_id == Some(ct.id.as_str());
        let hovered = rect.contains(mx, my);
        canvas.fill_rounded_rect(
            rect.x,
            rect.y,
            rect.w,
            rect.h,
            6.0 * s,
            if selected {
                pal.accent_soft
            } else if hovered {
                pal.hover
            } else {
                pal.surface.with_alpha(140)
            },
        );
        if selected {
            canvas.stroke_rounded_rect(
                rect.x,
                rect.y,
                rect.w,
                rect.h,
                6.0 * s,
                1.0,
                pal.accent_border,
            );
        }

        let av_sz = 32.0 * s;
        let av_col = match ct.source {
            ContactSource::Graph | ContactSource::CardDav => pal.accent,
            ContactSource::Local => pal.ok,
            ContactSource::Harvested => pal.info,
        };
        canvas.fill_rounded_rect(
            rect.x + 10.0 * s,
            rect.y + (rect.h - av_sz) * 0.5,
            av_sz,
            av_sz,
            8.0 * s,
            av_col.with_alpha(40),
        );
        text.draw_text(
            canvas,
            &ct.initials(),
            (rect.x + 10.0 * s) as i32,
            (rect.y + (rect.h - av_sz) * 0.5) as i32,
            av_sz as i32,
            av_sz as i32,
            TextStyle {
                font_family: pal.ui_font,
                size: 11.4 * s,
                bold: true,
                color: av_col,
                align: TextAlign::Center,
                ..TextStyle::default()
            },
        );

        let tx = rect.x + 18.0 * s + av_sz;
        text.draw_ellipsized(
            canvas,
            &ct.display_name,
            tx as i32,
            (rect.y + 9.0 * s) as i32,
            (rect.w - (tx - rect.x) - 52.0 * s) as i32,
            (18.0 * s) as i32,
            TextStyle {
                font_family: pal.ui_font,
                size: 12.2 * s,
                bold: true,
                color: pal.text,
                ..TextStyle::default()
            },
        );
        text.draw_ellipsized(
            canvas,
            &ct.email,
            tx as i32,
            (rect.y + 29.0 * s) as i32,
            (rect.w - (tx - rect.x) - 12.0 * s) as i32,
            (16.0 * s) as i32,
            TextStyle {
                font_family: pal.ui_font,
                size: 10.5 * s,
                color: pal.text_muted,
                ..TextStyle::default()
            },
        );
        text.draw_text(
            canvas,
            &source_badge(ct.source),
            (rect.x + rect.w - 48.0 * s) as i32,
            (rect.y + 9.0 * s) as i32,
            (40.0 * s) as i32,
            (16.0 * s) as i32,
            TextStyle {
                font_family: pal.ui_font,
                monospace: false,
                size: 9.4 * s,
                bold: true,
                color: av_col,
                align: TextAlign::Right,
            },
        );
        hits.push((rect, UiHit::SelectContact(ct.id.clone())));
    }

    if let Some(sb) = ScrollbarMetrics::compute(
        list_x + list_w - 7.0 * s,
        list_viewport.y + 4.0 * s,
        4.5 * s,
        list_viewport.h - 8.0 * s,
        total_h as usize,
        list_viewport.h as usize,
        eff_scroll as usize,
        24.0 * s,
    ) {
        sb.render(canvas, false, false, pal.theme);
    }

    // A card scrolled half under the header is not clickable through it.
    clip_hits_to(hits, cards_start, list_viewport);

    canvas.fill_rect(list_x, body_y, list_w - 1.0, head_h, pal.bg);
    canvas.fill_rect(
        list_x,
        body_y + head_h - 1.0,
        list_w - 1.0,
        1.0,
        pal.border_soft,
    );
    text.draw_text(
        canvas,
        &tf(
            "mail.views.contacts.list_title",
            &[("count", &filtered.len().to_string())],
        ),
        (list_x + 12.0 * s) as i32,
        body_y as i32,
        (list_w - 24.0 * s) as i32,
        head_h as i32,
        TextStyle {
            font_family: pal.ui_font,
            size: 11.8 * s,
            bold: true,
            color: pal.text_sec,
            ..TextStyle::default()
        },
    );

    // 3. Right Column: Contact Detail Card
    let dpad = 24.0 * s;
    if let Some(ct) = selected_contact_id
        .and_then(|id| filtered.iter().copied().find(|c| c.id == id))
        .or_else(|| filtered.first().copied())
    {
        let mut dy = body_y + 24.0 * s;
        let av_sz = 52.0 * s;
        canvas.fill_rounded_rect(detail_x + dpad, dy, av_sz, av_sz, 12.0 * s, pal.accent_soft);
        text.draw_text(
            canvas,
            &ct.initials(),
            (detail_x + dpad) as i32,
            dy as i32,
            av_sz as i32,
            av_sz as i32,
            TextStyle {
                font_family: pal.ui_font,
                size: 18.0 * s,
                bold: true,
                color: pal.accent,
                align: TextAlign::Center,
                ..TextStyle::default()
            },
        );
        let nx = detail_x + dpad + av_sz + 14.0 * s;
        text.draw_ellipsized(
            canvas,
            &ct.display_name,
            nx as i32,
            (dy + 4.0 * s) as i32,
            (detail_w - dpad * 2.0 - av_sz - 16.0 * s) as i32,
            (24.0 * s) as i32,
            TextStyle {
                font_family: pal.ui_font,
                size: 17.0 * s,
                bold: true,
                color: pal.text,
                ..TextStyle::default()
            },
        );
        let sub = match (ct.job_title.is_empty(), ct.company.is_empty()) {
            (false, false) => format!("{} · {}", ct.job_title, ct.company),
            (false, true) => ct.job_title.clone(),
            (true, false) => ct.company.clone(),
            (true, true) => tf(
                "mail.views.contacts.source",
                &[("source", &source_badge(ct.source))],
            ),
        };
        text.draw_ellipsized(
            canvas,
            &sub,
            nx as i32,
            (dy + 30.0 * s) as i32,
            (detail_w - dpad * 2.0 - av_sz - 16.0 * s) as i32,
            (18.0 * s) as i32,
            TextStyle {
                font_family: pal.ui_font,
                size: 12.0 * s,
                color: pal.text_sec,
                ..TextStyle::default()
            },
        );
        dy += av_sz + 18.0 * s;

        // Action buttons: Write Email + Delete
        let write_r = UiRect::new(detail_x + dpad, dy, 138.0 * s, 28.0 * s);
        canvas.fill_rounded_rect(
            write_r.x,
            write_r.y,
            write_r.w,
            write_r.h,
            5.0 * s,
            pal.accent,
        );
        text.draw_text(
            canvas,
            &t("mail.views.contacts.write_email"),
            write_r.x as i32,
            write_r.y as i32,
            write_r.w as i32,
            write_r.h as i32,
            TextStyle {
                font_family: pal.ui_font,
                size: 12.0 * s,
                bold: true,
                color: pal.accent_text,
                align: TextAlign::Center,
                ..TextStyle::default()
            },
        );
        hits.push((write_r, UiHit::ComposeToContact(ct.email.clone())));

        let edit_w = 88.0 * s;
        let edit_r = if write_r.x + write_r.w + 8.0 * s + edit_w > detail_x + detail_w - dpad {
            dy += 28.0 * s + 8.0 * s;
            UiRect::new(detail_x + dpad, dy, edit_w, 28.0 * s)
        } else {
            UiRect::new(write_r.x + write_r.w + 8.0 * s, dy, edit_w, 28.0 * s)
        };
        draw_subtle_button(
            canvas,
            text,
            edit_r,
            &t("mail.views.contacts.edit"),
            edit_r.contains(mx, my),
            pal.surface,
            pal.hover,
            pal.border_soft,
            pal.text,
            pal.ui_font,
            11.4 * s,
            s,
        );
        hits.push((edit_r, UiHit::EditContact(ct.id.clone())));

        let del_r = if edit_r.x + edit_r.w + 8.0 * s + 84.0 * s > detail_x + detail_w - dpad {
            dy += 28.0 * s + 8.0 * s;
            UiRect::new(detail_x + dpad, dy, 84.0 * s, 28.0 * s)
        } else {
            UiRect::new(edit_r.x + edit_r.w + 8.0 * s, dy, 84.0 * s, 28.0 * s)
        };
        let del_hit = UiHit::DeleteContact(ct.id.clone());
        let armed = armed_delete == Some(&del_hit);
        draw_subtle_button(
            canvas,
            text,
            del_r,
            &if armed {
                t("mail.views.really")
            } else {
                t("mail.views.contacts.remove")
            },
            armed || del_r.contains(mx, my),
            pal.surface,
            pal.err.with_alpha(36),
            pal.border_soft,
            if armed || del_r.contains(mx, my) {
                pal.err
            } else {
                pal.text_sec
            },
            pal.ui_font,
            11.4 * s,
            s,
        );
        hits.push((del_r, del_hit));
        dy += 42.0 * s;

        canvas.fill_rect(
            detail_x + dpad,
            dy,
            detail_w - dpad * 2.0,
            1.0,
            pal.border_soft,
        );
        dy += 14.0 * s;

        for (lbl, val, mono) in [
            (t("mail.views.contacts.email"), ct.email.as_str(), true),
            (t("mail.views.contacts.phone"), ct.phone.as_str(), true),
            (t("mail.views.contacts.company"), ct.company.as_str(), false),
            (
                t("mail.views.contacts.job_title"),
                ct.job_title.as_str(),
                false,
            ),
            (t("mail.views.contacts.notes"), ct.notes.as_str(), false),
        ] {
            if val.is_empty() {
                continue;
            }
            text.draw_text(
                canvas,
                &lbl,
                (detail_x + dpad) as i32,
                dy as i32,
                (90.0 * s) as i32,
                (20.0 * s) as i32,
                TextStyle {
                    font_family: pal.ui_font,
                    size: 11.6 * s,
                    color: pal.text_muted,
                    ..TextStyle::default()
                },
            );
            // Narrow panel: label above the value instead of a value column a few characters
            // wide. Rows advance by the wrapped height (multi-line values overlapped before).
            let stacked = detail_w - dpad * 2.0 - 94.0 * s < 160.0 * s;
            let (vx, vy, vw) = if stacked {
                (detail_x + dpad, dy + 20.0 * s, detail_w - dpad * 2.0)
            } else {
                (
                    detail_x + dpad + 94.0 * s,
                    dy,
                    detail_w - dpad * 2.0 - 94.0 * s,
                )
            };
            let drawn_h = text.draw_text_wrapped(
                canvas,
                val,
                vx as i32,
                vy as i32,
                vw.max(60.0 * s) as i32,
                (96.0 * s) as i32,
                1.4,
                TextStyle {
                    font_family: if mono { pal.mono_font } else { pal.ui_font },
                    monospace: mono,
                    size: 12.2 * s,
                    color: pal.text,
                    ..TextStyle::default()
                },
            ) as f32;
            dy = vy + drawn_h.max(18.0 * s) + 8.0 * s;
        }
    } else {
        text.draw_text(
            canvas,
            &t("mail.views.contacts.empty"),
            detail_x as i32,
            (body_y + body_h * 0.45) as i32,
            detail_w as i32,
            (26.0 * s) as i32,
            TextStyle {
                font_family: pal.ui_font,
                size: 13.0 * s,
                color: pal.text_muted,
                align: TextAlign::Center,
                ..TextStyle::default()
            },
        );
    }

    (list_viewport, max_scroll)
}

#[allow(clippy::too_many_arguments)]
pub fn render_new_contact_modal(
    canvas: &mut Canvas,
    text: &mut TextEngine,
    pal: &ViewPalette<'_>,
    modal: &mut NewContactModalState,
    focus: FocusTarget,
    pointer: (f32, f32),
    w: f32,
    h: f32,
    s: f32,
    hits: &mut Vec<(UiRect, UiHit)>,
) {
    let (mx, my) = pointer;
    let mw = (460.0 * s).min(w - 32.0 * s);
    let mh = (336.0 * s).min(h - 32.0 * s);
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
    text.draw_text(
        canvas,
        &if modal.editing.is_some() {
            t("mail.views.contact_form.edit_title")
        } else {
            t("mail.views.contact_form.title")
        },
        (mx0 + 14.0 * s) as i32,
        my0 as i32,
        (mw - 50.0 * s) as i32,
        head_h as i32,
        TextStyle {
            font_family: pal.ui_font,
            size: 12.5 * s,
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
    hits.push((close_r, UiHit::NewContactClose));

    let mut fy = my0 + head_h + 12.0 * s;
    let lbl_w = 78.0 * s;
    let fx = mx0 + 14.0 * s + lbl_w;
    let fw = mw - 28.0 * s - lbl_w;
    let fh = 26.0 * s;

    let mut row_input = |lbl: &str,
                         input: &mut TextInput,
                         ft: FocusTarget,
                         placeholder: &str,
                         hit: UiHit,
                         fy: &mut f32| {
        text.draw_text(
            canvas,
            lbl,
            (mx0 + 14.0 * s) as i32,
            *fy as i32,
            lbl_w as i32,
            fh as i32,
            TextStyle {
                font_family: pal.ui_font,
                size: 11.4 * s,
                color: pal.text_muted,
                ..TextStyle::default()
            },
        );
        input.focused = focus == ft;
        let res = input.render(
            canvas,
            text,
            fx,
            *fy,
            fw,
            fh,
            s,
            pal.theme,
            placeholder,
            11.8 * s,
            None,
        );
        hits.push((res.box_rect, hit));
        hits.extend(crate::ui::clear_button_hit(&res, input, ft));
        *fy += fh + 7.0 * s;
    };

    row_input(
        &t("mail.views.contact_form.name"),
        &mut modal.display_name,
        FocusTarget::ContactName,
        &t("mail.views.contact_form.name_placeholder"),
        UiHit::ContactFieldName,
        &mut fy,
    );
    row_input(
        &t("mail.views.contact_form.email"),
        &mut modal.email,
        FocusTarget::ContactEmail,
        &t("mail.views.contact_form.email_placeholder"),
        UiHit::ContactFieldEmail,
        &mut fy,
    );
    row_input(
        &t("mail.views.contact_form.phone"),
        &mut modal.phone,
        FocusTarget::ContactPhone,
        &t("mail.views.contact_form.phone_placeholder"),
        UiHit::ContactFieldPhone,
        &mut fy,
    );
    row_input(
        &t("mail.views.contact_form.company"),
        &mut modal.company,
        FocusTarget::ContactCompany,
        &t("mail.views.contact_form.company_placeholder"),
        UiHit::ContactFieldCompany,
        &mut fy,
    );
    row_input(
        &t("mail.views.contact_form.job_title"),
        &mut modal.job_title,
        FocusTarget::ContactJobTitle,
        &t("mail.views.contact_form.job_title_placeholder"),
        UiHit::ContactFieldJobTitle,
        &mut fy,
    );
    row_input(
        &t("mail.views.contact_form.notes"),
        &mut modal.notes,
        FocusTarget::ContactNotes,
        &t("mail.views.contact_form.notes_placeholder"),
        UiHit::ContactFieldNotes,
        &mut fy,
    );

    if let Some(ref err) = modal.error_msg {
        text.draw_ellipsized(
            canvas,
            err,
            (mx0 + 14.0 * s) as i32,
            fy as i32,
            (mw - 28.0 * s) as i32,
            (18.0 * s) as i32,
            TextStyle {
                font_family: pal.ui_font,
                size: 11.0 * s,
                color: pal.err,
                ..TextStyle::default()
            },
        );
    }

    let foot_h = 42.0 * s;
    let foot_y = my0 + mh - foot_h;
    canvas.fill_rounded_rect_corners(
        mx0 + 1.0,
        foot_y,
        mw - 2.0,
        foot_h - 1.0,
        0.0,
        0.0,
        7.0 * s,
        7.0 * s,
        pal.surface,
    );
    let by = foot_y + (foot_h - 26.0 * s) * 0.5;
    let save_r = UiRect::new(mx0 + mw - 14.0 * s - 96.0 * s, by, 96.0 * s, 26.0 * s);
    let cancel_r = UiRect::new(save_r.x - 8.0 * s - 82.0 * s, by, 82.0 * s, 26.0 * s);
    draw_subtle_button(
        canvas,
        text,
        cancel_r,
        &t("mail.views.cancel"),
        cancel_r.contains(mx, my),
        pal.bg,
        pal.hover,
        pal.border_soft,
        pal.text_sec,
        pal.ui_font,
        11.6 * s,
        s,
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
            size: 11.8 * s,
            bold: true,
            color: pal.accent_text,
            align: TextAlign::Center,
            ..TextStyle::default()
        },
    );
    hits.push((cancel_r, UiHit::NewContactClose));
    hits.push((save_r, UiHit::NewContactSave));
}
