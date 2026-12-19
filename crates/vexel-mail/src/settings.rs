//! Settings window (Strg+,): general preferences, accounts and the keyboard shortcuts.
//!
//! Laid out like the VEXEL settings apps: a page list on the left, a page title, accent
//! section headers and rows with label and description on the left, the control on the right.
//! Every change applies at once and is written to `config.toml` by the caller.

use vexel_mail_core::{Account, ProtocolKind};
use vexel_protocol::Theme;
use vexel_ui::{Canvas, Color, TextAlign, TextEngine, TextStyle, UiRect};

use crate::theme::{load_builtin_theme, short_theme_id, short_theme_name, BUILTIN_THEME_IDS};
use crate::ui::{account_color, UiHit};
use crate::views::ViewPalette;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SettingsPage {
    #[default]
    General,
    Accounts,
    Shortcuts,
}

impl SettingsPage {
    const ALL: [SettingsPage; 3] = [Self::General, Self::Accounts, Self::Shortcuts];

    fn title(self) -> &'static str {
        match self {
            Self::General => "Allgemein",
            Self::Accounts => "Konten",
            Self::Shortcuts => "Tastenkürzel",
        }
    }

    fn subtitle(self) -> &'static str {
        match self {
            Self::General => {
                "Darstellung, Verfassen, Kalender und Abruf. Änderungen gelten sofort."
            }
            Self::Accounts => "E-Mail, Kalender und Kontakte deiner Konten.",
            Self::Shortcuts => "Einzelne Buchstaben wirken nur, wenn kein Textfeld aktiv ist.",
        }
    }
}

/// One setting changed in the window.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SettingsChange {
    /// Built-in colour scheme (`frappe`, …); `None`: follow VEXEL DE.
    Theme(Option<String>),
    Compact(bool),
    /// Spell check language (`de_DE`, …) or `off`.
    SpellLang(String),
    /// Default reminder in minutes before an event; negative: none.
    ReminderMinutes(i64),
    NotifyNewMail(bool),
    SyncLimit(usize),
}

struct ThemePreview {
    /// `None`: the VEXEL DE theme.
    id: Option<String>,
    name: String,
    bg: Color,
    bar: Color,
    accent: Color,
    text: Color,
}

impl ThemePreview {
    fn of(theme: &Theme, id: Option<String>, name: String) -> Self {
        let c = &theme.colors;
        Self {
            id,
            name,
            bg: Color::from_hex_or(&c.bg, Color::rgba(48, 52, 70, 255)),
            bar: Color::from_hex_or(&c.titlebar, Color::rgba(41, 44, 60, 255)),
            accent: Color::from_hex_or(&c.accent, Color::rgba(202, 158, 230, 255)),
            text: Color::from_hex_or(&c.text_primary, Color::rgba(198, 208, 245, 255)),
        }
    }
}

#[derive(Default)]
pub struct SettingsState {
    pub open: bool,
    pub page: SettingsPage,
    pub scroll: f32,
    pub max_scroll: f32,
    /// Scrollable area of the open page (for the mouse wheel).
    pub content_rect: UiRect,
    previews: Vec<ThemePreview>,
}

impl SettingsState {
    /// Opens the window on `page`; `desktop_theme` is the VEXEL DE theme, if running there.
    pub fn open_at(&mut self, page: SettingsPage, desktop_theme: Option<&Theme>) {
        self.open = true;
        self.page = page;
        self.scroll = 0.0;
        self.previews.clear();
        if let Some(t) = desktop_theme {
            self.previews
                .push(ThemePreview::of(t, None, "Desktop".to_string()));
        }
        for &id in BUILTIN_THEME_IDS {
            if let Some(t) = load_builtin_theme(id) {
                let name = short_theme_name(&t.meta.name).to_string();
                self.previews
                    .push(ThemePreview::of(&t, Some(id.to_string()), name));
            }
        }
    }

    pub fn select_page(&mut self, page: SettingsPage) {
        self.page = page;
        self.scroll = 0.0;
    }

    pub fn scroll_by(&mut self, delta: f32) {
        self.scroll = (self.scroll + delta).clamp(0.0, self.max_scroll);
    }
}

/// Current values shown in the window.
pub struct SettingsView<'a> {
    pub accounts: &'a [Account],
    /// Id of the active built-in theme; `None` while following VEXEL DE.
    pub theme_id: Option<&'a str>,
    pub compact: bool,
    /// Spell check language, `off` when disabled.
    pub spell_lang: &'a str,
    pub reminder_minutes: i64,
    pub notify_new_mail: bool,
    pub sync_limit: usize,
}

/// Rows are drawn only while they fit in the page area completely (the canvas has no clip).
struct Flow {
    y: f32,
    top: f32,
    bottom: f32,
}

impl Flow {
    /// Reserves `h` px; the y to draw at if the block is visible.
    fn take(&mut self, h: f32) -> Option<f32> {
        let y = self.y;
        self.y += h;
        (y >= self.top - 0.5 && y + h <= self.bottom + 0.5).then_some(y)
    }
}

const SHORTCUTS: &[(&str, &[(&str, &str)])] = &[
    (
        "ALLGEMEIN",
        &[
            ("Strg+,", "Einstellungen"),
            ("?", "Diese Übersicht"),
            ("Alt+1 / 2 / 3", "Mail, Kalender, Kontakte"),
            ("/  ·  Strg+F", "Suchen"),
            ("F5", "Abrufen"),
            ("c", "Neue Mail"),
            ("Strg+Q", "Beenden"),
        ],
    ),
    (
        "MAIL",
        &[
            ("j / k  ·  ↓ / ↑", "Nächste / vorherige Mail"),
            ("Umschalt+j / k", "Auswahl erweitern"),
            ("r", "Antworten"),
            ("a", "Allen antworten"),
            ("f", "Weiterleiten"),
            ("e", "Archivieren"),
            ("m", "Verschieben"),
            ("d  ·  Entf", "Löschen"),
            ("s", "Markieren"),
            ("u", "Gelesen / ungelesen"),
            ("!", "Spam"),
            ("Strg+A", "Alle auswählen"),
            ("Strg+Z", "Rückgängig"),
            ("Strg+P", "Drucken"),
        ],
    ),
    (
        "VERFASSEN",
        &[
            ("Strg+Enter", "Senden"),
            ("Esc", "Schließen, Entwurf wird gespeichert"),
        ],
    ),
];

#[allow(clippy::too_many_arguments)]
pub fn render_settings(
    canvas: &mut Canvas,
    text: &mut TextEngine,
    pal: &ViewPalette<'_>,
    state: &mut SettingsState,
    view: &SettingsView<'_>,
    pointer: (f32, f32),
    w: f32,
    h: f32,
    s: f32,
    hits: &mut Vec<(UiRect, UiHit)>,
) {
    let (mx, my) = pointer;
    hits.push((UiRect::new(0.0, 0.0, w, h), UiHit::ModalBackdrop));
    canvas.fill_rect(0.0, 0.0, w, h, Color::rgba(10, 12, 20, 140));

    let cw = (820.0 * s).min(w - 32.0 * s).max(320.0 * s);
    let ch = (680.0 * s).min(h - 32.0 * s).max(260.0 * s);
    let cx = ((w - cw) * 0.5).round();
    let cy = ((h - ch) * 0.5).round();
    let radius = 10.0 * s;
    canvas.fill_rounded_rect(cx, cy + 6.0 * s, cw, ch, radius, Color::rgba(0, 0, 0, 90));
    canvas.fill_rounded_rect(cx, cy, cw, ch, radius, pal.bg);
    canvas.stroke_rounded_rect(cx, cy, cw, ch, radius, 1.0, pal.border_soft);

    // Page list
    let nav_w = (196.0 * s).min(cw * 0.32);
    canvas.fill_rounded_rect_corners(
        cx + 1.0,
        cy + 1.0,
        nav_w,
        ch - 2.0,
        radius,
        0.0,
        0.0,
        radius,
        pal.titlebar,
    );
    canvas.fill_rect(cx + nav_w, cy + 1.0, 1.0, ch - 2.0, pal.border_soft);
    text.draw_text(
        canvas,
        "Einstellungen",
        (cx + 20.0 * s) as i32,
        (cy + 14.0 * s) as i32,
        (nav_w - 30.0 * s) as i32,
        (24.0 * s) as i32,
        TextStyle {
            font_family: pal.ui_font,
            size: 14.0 * s,
            bold: true,
            color: pal.text,
            ..TextStyle::default()
        },
    );
    let mut ny = cy + 54.0 * s;
    for page in SettingsPage::ALL {
        let r = UiRect::new(cx + 10.0 * s, ny, nav_w - 20.0 * s, 32.0 * s);
        let active = state.page == page;
        if active {
            canvas.fill_rounded_rect(r.x, r.y, r.w, r.h, 6.0 * s, pal.accent_soft);
            canvas.fill_rounded_rect(
                r.x,
                r.y + 7.0 * s,
                3.0 * s,
                r.h - 14.0 * s,
                1.5 * s,
                pal.accent,
            );
        } else if r.contains(mx, my) {
            canvas.fill_rounded_rect(r.x, r.y, r.w, r.h, 6.0 * s, pal.hover);
        }
        text.draw_text(
            canvas,
            page.title(),
            (r.x + 14.0 * s) as i32,
            r.y as i32,
            (r.w - 20.0 * s) as i32,
            r.h as i32,
            TextStyle {
                font_family: pal.ui_font,
                size: 12.4 * s,
                bold: active,
                color: if active { pal.accent } else { pal.text_sec },
                ..TextStyle::default()
            },
        );
        hits.push((r, UiHit::SettingsPage(page)));
        ny += 36.0 * s;
    }

    // Close button
    let close_r = UiRect::new(cx + cw - 38.0 * s, cy + 12.0 * s, 26.0 * s, 26.0 * s);
    if close_r.contains(mx, my) {
        canvas.fill_rounded_rect(
            close_r.x,
            close_r.y,
            close_r.w,
            close_r.h,
            6.0 * s,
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
            size: 12.5 * s,
            color: pal.text_sec,
            align: TextAlign::Center,
            ..TextStyle::default()
        },
    );
    hits.push((close_r, UiHit::SettingsClose));

    // Page header
    let px = cx + nav_w + 28.0 * s;
    let pw = cw - nav_w - 56.0 * s;
    text.draw_text(
        canvas,
        state.page.title(),
        px as i32,
        (cy + 16.0 * s) as i32,
        (pw - 30.0 * s) as i32,
        (26.0 * s) as i32,
        TextStyle {
            font_family: pal.ui_font,
            size: 17.0 * s,
            bold: true,
            color: pal.text,
            ..TextStyle::default()
        },
    );
    text.draw_text_ellipsized(
        canvas,
        state.page.subtitle(),
        px as i32,
        (cy + 42.0 * s) as i32,
        pw as i32,
        (18.0 * s) as i32,
        TextStyle {
            font_family: pal.ui_font,
            size: 11.4 * s,
            color: pal.text_muted,
            ..TextStyle::default()
        },
    );

    let top = cy + 72.0 * s;
    let bottom = cy + ch - 16.0 * s;
    state.content_rect = UiRect::new(px, top, pw, bottom - top);
    state.scroll = state.scroll.clamp(0.0, state.max_scroll);
    let mut flow = Flow {
        y: top - state.scroll,
        top,
        bottom,
    };
    let mut ctx = Ctx {
        canvas,
        text,
        pal,
        hits,
        mx,
        my,
        s,
        x: px,
        w: pw,
    };
    match state.page {
        SettingsPage::General => general_page(&mut ctx, &mut flow, &state.previews, view),
        SettingsPage::Accounts => accounts_page(&mut ctx, &mut flow, view),
        SettingsPage::Shortcuts => shortcuts_page(&mut ctx, &mut flow),
    }
    let content_h = flow.y + state.scroll - top;
    state.max_scroll = (content_h - (bottom - top)).max(0.0);

    // Scroll indicator
    if state.max_scroll > 0.0 {
        let track_h = bottom - top;
        let thumb_h = (track_h * track_h / content_h).max(24.0 * s);
        let thumb_y = top + (track_h - thumb_h) * (state.scroll / state.max_scroll);
        canvas.fill_rounded_rect(
            cx + cw - 9.0 * s,
            thumb_y,
            4.0 * s,
            thumb_h,
            2.0 * s,
            pal.text_muted.with_alpha(90),
        );
    }
}

struct Ctx<'c, 'p> {
    canvas: &'c mut Canvas,
    text: &'c mut TextEngine,
    pal: &'c ViewPalette<'p>,
    hits: &'c mut Vec<(UiRect, UiHit)>,
    mx: f32,
    my: f32,
    s: f32,
    x: f32,
    w: f32,
}

impl<'p> Ctx<'_, 'p> {
    fn style(&self, size: f32, color: Color, bold: bool) -> TextStyle<'p> {
        TextStyle {
            font_family: self.pal.ui_font,
            size: size * self.s,
            bold,
            color,
            ..TextStyle::default()
        }
    }

    fn section(&mut self, flow: &mut Flow, title: &str, first: bool) {
        let s = self.s;
        let gap = if first { 4.0 } else { 14.0 } * s;
        if let Some(y) = flow.take(gap + 22.0 * s) {
            let st = self.style(10.6, self.pal.accent, true);
            self.text.draw_text(
                self.canvas,
                title,
                self.x as i32,
                (y + gap) as i32,
                self.w as i32,
                (20.0 * s) as i32,
                st,
            );
        }
    }

    /// Label + description on the left; returns the row's y (if visible) for the control.
    /// `reserve`: width the control takes on the right.
    fn row(
        &mut self,
        flow: &mut Flow,
        label: &str,
        desc: &str,
        last: bool,
        reserve: f32,
    ) -> Option<f32> {
        let s = self.s;
        let rh = if desc.is_empty() { 40.0 } else { 48.0 } * s;
        let y = flow.take(rh)?;
        let label_w = (self.w - reserve - 20.0 * s).max(60.0 * s) as i32;
        let st = self.style(12.4, self.pal.text, false);
        let label_y = if desc.is_empty() {
            y + 11.0 * s
        } else {
            y + 6.0 * s
        };
        self.text.draw_text_ellipsized(
            self.canvas,
            label,
            self.x as i32,
            label_y as i32,
            label_w,
            (18.0 * s) as i32,
            st,
        );
        if !desc.is_empty() {
            let st = self.style(11.0, self.pal.text_muted, false);
            self.text.draw_text_ellipsized(
                self.canvas,
                desc,
                self.x as i32,
                (y + 25.0 * s) as i32,
                label_w,
                (16.0 * s) as i32,
                st,
            );
        }
        if !last {
            self.canvas.fill_rect(
                self.x,
                y + rh - 1.0,
                self.w,
                1.0,
                self.pal.border_soft.with_alpha(70),
            );
        }
        Some(y + (rh - 28.0 * s) * 0.5)
    }

    /// A row with a segmented control.
    fn seg_row(
        &mut self,
        flow: &mut Flow,
        label: &str,
        desc: &str,
        options: &[(String, SettingsChange, bool)],
    ) {
        let widths = self.seg_widths(options);
        let total = widths.iter().sum::<f32>() + 6.0 * self.s;
        if let Some(y) = self.row(flow, label, desc, true, total) {
            self.segmented(y, options, &widths);
        }
    }

    /// A row with an on/off switch.
    fn switch_row(
        &mut self,
        flow: &mut Flow,
        label: &str,
        desc: &str,
        on: bool,
        change: SettingsChange,
    ) {
        if let Some(y) = self.row(flow, label, desc, true, 38.0 * self.s) {
            self.switch(y, on, change);
        }
    }

    fn seg_widths(&mut self, options: &[(String, SettingsChange, bool)]) -> Vec<f32> {
        let pad = 12.0 * self.s;
        options
            .iter()
            .map(|(lbl, _, on)| {
                let st = self.style(11.6, self.pal.text, *on);
                (self.text.measure_width(lbl, st) + pad * 2.0).round()
            })
            .collect()
    }

    /// Segmented control, right-aligned at `y`.
    fn segmented(&mut self, y: f32, options: &[(String, SettingsChange, bool)], widths: &[f32]) {
        let s = self.s;
        let h = 28.0 * s;
        let total: f32 = widths.iter().sum::<f32>() + 6.0 * s;
        let mut x = self.x + self.w - total;
        self.canvas
            .fill_rounded_rect(x, y, total, h, 7.0 * s, self.pal.titlebar);
        x += 3.0 * s;
        for ((lbl, change, on), &ow) in options.iter().zip(widths) {
            let r = UiRect::new(x, y + 3.0 * s, ow, h - 6.0 * s);
            if *on {
                self.canvas
                    .fill_rounded_rect(r.x, r.y, r.w, r.h, 5.0 * s, self.pal.accent_soft);
            } else if r.contains(self.mx, self.my) {
                self.canvas
                    .fill_rounded_rect(r.x, r.y, r.w, r.h, 5.0 * s, self.pal.hover);
            }
            let st = TextStyle {
                align: TextAlign::Center,
                ..self.style(
                    11.6,
                    if *on {
                        self.pal.accent
                    } else {
                        self.pal.text_sec
                    },
                    *on,
                )
            };
            self.text.draw_text(
                self.canvas,
                lbl,
                r.x as i32,
                r.y as i32,
                r.w as i32,
                r.h as i32,
                st,
            );
            self.hits.push((r, UiHit::SettingsSet(change.clone())));
            x += ow;
        }
    }

    fn switch(&mut self, y: f32, on: bool, change: SettingsChange) {
        let s = self.s;
        let (sw, sh) = (38.0 * s, 22.0 * s);
        let r = UiRect::new(self.x + self.w - sw, y + 3.0 * s, sw, sh);
        let track = if on {
            self.pal.accent
        } else {
            self.pal.text_muted.with_alpha(110)
        };
        self.canvas
            .fill_rounded_rect(r.x, r.y, r.w, r.h, sh * 0.5, track);
        let knob = sh - 6.0 * s;
        let kx = if on {
            r.x + r.w - knob - 3.0 * s
        } else {
            r.x + 3.0 * s
        };
        self.canvas.fill_rounded_rect(
            kx,
            r.y + 3.0 * s,
            knob,
            knob,
            knob * 0.5,
            if on {
                self.pal.accent_text
            } else {
                self.pal.bg
            },
        );
        self.hits.push((r, UiHit::SettingsSet(change)));
    }
}

fn general_page(
    ctx: &mut Ctx<'_, '_>,
    flow: &mut Flow,
    previews: &[ThemePreview],
    view: &SettingsView<'_>,
) {
    let s = ctx.s;
    ctx.section(flow, "DARSTELLUNG", true);

    // Colour scheme cards
    if let Some(y) = flow.take(24.0 * s) {
        let st = ctx.style(12.4, ctx.pal.text, false);
        ctx.text.draw_text(
            ctx.canvas,
            "Farbschema",
            ctx.x as i32,
            y as i32,
            ctx.w as i32,
            (20.0 * s) as i32,
            st,
        );
    }
    let n = previews.len().max(1) as f32;
    let gap = 10.0 * s;
    let card_w = ((ctx.w - gap * (n - 1.0)) / n).min(124.0 * s);
    let card_h = 76.0 * s;
    if let Some(y) = flow.take(card_h + 6.0 * s) {
        let current = view.theme_id.map(short_theme_id);
        for (i, p) in previews.iter().enumerate() {
            let r = UiRect::new(ctx.x + i as f32 * (card_w + gap), y, card_w, card_h);
            let on = p.id.as_deref() == current;
            let hovered = r.contains(ctx.mx, ctx.my);
            ctx.canvas.fill_rounded_rect(
                r.x,
                r.y,
                r.w,
                r.h,
                8.0 * s,
                if hovered && !on {
                    ctx.pal.hover
                } else {
                    ctx.pal.titlebar
                },
            );
            if on {
                ctx.canvas.stroke_rounded_rect(
                    r.x,
                    r.y,
                    r.w,
                    r.h,
                    8.0 * s,
                    2.0 * s,
                    ctx.pal.accent,
                );
            }
            // Miniature window: title bar, accent line, two text lines.
            let (ix, iy, iw, ih) = (r.x + 7.0 * s, r.y + 7.0 * s, r.w - 14.0 * s, 42.0 * s);
            ctx.canvas.fill_rounded_rect(ix, iy, iw, ih, 5.0 * s, p.bg);
            ctx.canvas.fill_rounded_rect_corners(
                ix,
                iy,
                iw,
                8.0 * s,
                5.0 * s,
                5.0 * s,
                0.0,
                0.0,
                p.bar,
            );
            ctx.canvas.fill_rounded_rect(
                ix + 6.0 * s,
                iy + 14.0 * s,
                iw * 0.55,
                5.0 * s,
                2.5 * s,
                p.accent,
            );
            ctx.canvas.fill_rounded_rect(
                ix + 6.0 * s,
                iy + 24.0 * s,
                iw * 0.7,
                3.5 * s,
                1.75 * s,
                p.text.with_alpha(170),
            );
            ctx.canvas.fill_rounded_rect(
                ix + 6.0 * s,
                iy + 32.0 * s,
                iw * 0.45,
                3.5 * s,
                1.75 * s,
                p.text.with_alpha(110),
            );
            let st = TextStyle {
                align: TextAlign::Center,
                ..ctx.style(11.2, if on { ctx.pal.accent } else { ctx.pal.text_sec }, on)
            };
            ctx.text.draw_text_ellipsized(
                ctx.canvas,
                &p.name,
                r.x as i32,
                (r.y + 52.0 * s) as i32,
                r.w as i32,
                (20.0 * s) as i32,
                st,
            );
            ctx.hits
                .push((r, UiHit::SettingsSet(SettingsChange::Theme(p.id.clone()))));
        }
    }
    ctx.seg_row(
        flow,
        "Listendichte",
        "Kompakt zeigt mehr Mails auf einmal",
        &[
            (
                "Komfortabel".into(),
                SettingsChange::Compact(false),
                !view.compact,
            ),
            (
                "Kompakt".into(),
                SettingsChange::Compact(true),
                view.compact,
            ),
        ],
    );

    ctx.section(flow, "VERFASSEN", false);
    let mut spell: Vec<(String, SettingsChange, bool)> =
        [("Deutsch", "de_DE"), ("Englisch", "en_US"), ("Aus", "off")]
            .iter()
            .map(|(lbl, id)| {
                (
                    lbl.to_string(),
                    SettingsChange::SpellLang(id.to_string()),
                    view.spell_lang == *id,
                )
            })
            .collect();
    if !spell.iter().any(|(_, _, on)| *on) {
        // A language set in config.toml that has no button of its own.
        spell.insert(
            2,
            (
                view.spell_lang.to_string(),
                SettingsChange::SpellLang(view.spell_lang.to_string()),
                true,
            ),
        );
    }
    ctx.seg_row(
        flow,
        "Rechtschreibprüfung",
        "Unterstreicht Tippfehler beim Schreiben",
        &spell,
    );

    ctx.section(flow, "KALENDER", false);
    let reminders: Vec<(String, SettingsChange, bool)> = [
        ("Keine", -1i64),
        ("5 Min.", 5),
        ("15 Min.", 15),
        ("30 Min.", 30),
        ("1 Std.", 60),
    ]
    .iter()
    .map(|(lbl, m)| {
        let on = if *m < 0 {
            view.reminder_minutes < 0
        } else {
            view.reminder_minutes == *m
        };
        (lbl.to_string(), SettingsChange::ReminderMinutes(*m), on)
    })
    .collect();
    ctx.seg_row(
        flow,
        "Erinnerung an Termine",
        "Exchange-Termine bringen ihre eigene mit",
        &reminders,
    );

    ctx.section(flow, "BENACHRICHTIGUNGEN", false);
    ctx.switch_row(
        flow,
        "Neue Mails melden",
        "Desktop-Benachrichtigung, wenn neue Mails eingehen",
        view.notify_new_mail,
        SettingsChange::NotifyNewMail(!view.notify_new_mail),
    );

    ctx.section(flow, "ABRUF", false);
    let mut limits = vec![50usize, 200, 500, 1000];
    if !limits.contains(&view.sync_limit) {
        limits.push(view.sync_limit);
        limits.sort_unstable();
    }
    let limits: Vec<(String, SettingsChange, bool)> = limits
        .into_iter()
        .map(|n| {
            (
                n.to_string(),
                SettingsChange::SyncLimit(n),
                n == view.sync_limit,
            )
        })
        .collect();
    ctx.seg_row(
        flow,
        "Mails pro Ordner",
        "Ältere holt „Ältere Nachrichten laden“",
        &limits,
    );
}

fn protocol_name(p: ProtocolKind) -> &'static str {
    match p {
        ProtocolKind::Imap => "IMAP",
        ProtocolKind::Exchange365 => "Microsoft 365",
        ProtocolKind::ExchangeOnPrem => "Exchange (Firmennetz)",
    }
}

fn accounts_page(ctx: &mut Ctx<'_, '_>, flow: &mut Flow, view: &SettingsView<'_>) {
    let s = ctx.s;
    let palette = [
        ctx.pal.accent,
        ctx.pal.info,
        ctx.pal.warn,
        ctx.pal.ok,
        ctx.pal.err,
    ];
    if view.accounts.is_empty() {
        if let Some(y) = flow.take(30.0 * s) {
            let st = ctx.style(12.0, ctx.pal.text_muted, false);
            ctx.text.draw_text(
                ctx.canvas,
                "Noch kein Konto eingerichtet.",
                ctx.x as i32,
                y as i32,
                ctx.w as i32,
                (20.0 * s) as i32,
                st,
            );
        }
    }
    let n = view.accounts.len();
    for (i, acc) in view.accounts.iter().enumerate() {
        let desc = format!("{}  ·  {}", acc.email, protocol_name(acc.protocol));
        if let Some(y) = ctx.row(flow, acc.display_name(), &desc, i + 1 == n, 20.0 * s) {
            let dot = 9.0 * s;
            ctx.canvas.fill_rounded_rect(
                ctx.x + ctx.w - dot - 4.0 * s,
                y + (28.0 * s - dot) * 0.5,
                dot,
                dot,
                dot * 0.5,
                account_color(view.accounts, &acc.id, &palette),
            );
        }
    }
    if let Some(y) = flow.take(56.0 * s) {
        let lbl = "Konten bearbeiten …";
        let st = ctx.style(12.0, ctx.pal.accent_text, true);
        let bw = ctx.text.measure_width(lbl, st) + 32.0 * s;
        let r = UiRect::new(ctx.x, y + 18.0 * s, bw, 32.0 * s);
        ctx.canvas.fill_rounded_rect(
            r.x,
            r.y,
            r.w,
            r.h,
            7.0 * s,
            if r.contains(ctx.mx, ctx.my) {
                ctx.pal.accent.with_alpha(220)
            } else {
                ctx.pal.accent
            },
        );
        let st = TextStyle {
            align: TextAlign::Center,
            ..st
        };
        ctx.text.draw_text(
            ctx.canvas, lbl, r.x as i32, r.y as i32, r.w as i32, r.h as i32, st,
        );
        ctx.hits.push((r, UiHit::SettingsManageAccounts));
    }
}

fn shortcuts_page(ctx: &mut Ctx<'_, '_>, flow: &mut Flow) {
    let s = ctx.s;
    for (si, (section, rows)) in SHORTCUTS.iter().enumerate() {
        ctx.section(flow, section, si == 0);
        for (keys, what) in rows.iter() {
            let Some(y) = flow.take(30.0 * s) else {
                continue;
            };
            let key_st = ctx.style(11.2, ctx.pal.text, false);
            let kw = ctx.text.measure_width(keys, key_st) + 16.0 * s;
            let kr = UiRect::new(ctx.x, y + 4.0 * s, kw, 22.0 * s);
            ctx.canvas
                .fill_rounded_rect(kr.x, kr.y, kr.w, kr.h, 5.0 * s, ctx.pal.titlebar);
            ctx.canvas.stroke_rounded_rect(
                kr.x,
                kr.y,
                kr.w,
                kr.h,
                5.0 * s,
                1.0,
                ctx.pal.border_soft,
            );
            let key_st = TextStyle {
                align: TextAlign::Center,
                ..key_st
            };
            ctx.text.draw_text(
                ctx.canvas,
                keys,
                kr.x as i32,
                kr.y as i32,
                kr.w as i32,
                kr.h as i32,
                key_st,
            );
            let st = ctx.style(12.2, ctx.pal.text_sec, false);
            let dx = ctx.x + (150.0 * s).max(kw + 14.0 * s);
            ctx.text.draw_text_ellipsized(
                ctx.canvas,
                what,
                dx as i32,
                y as i32,
                (ctx.x + ctx.w - dx) as i32,
                (30.0 * s) as i32,
                st,
            );
        }
    }
}
