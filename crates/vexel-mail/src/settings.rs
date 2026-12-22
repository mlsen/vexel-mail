//! Settings window (Strg+,): general preferences, accounts and the keyboard shortcuts.
//!
//! Laid out like the VEXEL settings apps: a page list on the left, a page title, accent
//! section headers and rows with label and description on the left, the control on the right.
//! Every change applies at once and is written to `config.toml` by the caller.

use std::collections::HashMap;
use std::hash::{Hash, Hasher};

use vexel_mail_core::i18n::{t, tf, tn};
use vexel_mail_core::{Account, AccountConfig, ProtocolKind};
use vexel_protocol::Theme;
use vexel_ui::{Canvas, Color, TextAlign, TextEngine, TextInput, TextStyle, UiRect};

use crate::textarea::TextArea;
use crate::theme::{load_builtin_theme, short_theme_id, short_theme_name, BUILTIN_THEME_IDS};
use crate::ui::{account_color, CachedText, FocusTarget, UiHit};
use crate::views::ViewPalette;

/// Account colours as written to `config.toml`, in palette order (accent, info, warn, ok, err).
pub const ACCOUNT_COLOR_KEYS: [&str; 5] = ["mauve", "blue", "yellow", "green", "red"];

/// Palette slot of a configured account colour.
pub fn account_color_slot(key: Option<&str>) -> Option<usize> {
    let key = key?.trim().to_ascii_lowercase();
    ACCOUNT_COLOR_KEYS.iter().position(|k| *k == key)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum CryptoChoice {
    #[default]
    Off,
    Pgp,
    Smime,
}

/// The account being edited on Einstellungen › Konten.
#[derive(Default)]
pub struct AccountForm {
    pub account_id: Option<String>,
    pub protocol: Option<ProtocolKind>,
    pub email: String,
    pub name: TextInput,
    pub sender: TextInput,
    pub reply_to: TextInput,
    /// Chosen colour (palette slot); `None`: by position.
    pub color: Option<usize>,
    pub signature: TextArea,
    pub sig_html: TextInput,
    pub crypto: CryptoChoice,
    pub crypto_key: TextInput,
    pub caldav: TextInput,
    pub carddav: TextInput,
    pub error: Option<String>,
    /// Fingerprint of the values as loaded or last saved.
    saved: u64,
    /// "Konto entfernen?" is asked.
    pub confirm_remove: bool,
    /// Cached, but not in `config.toml`: shown, but nothing is saved.
    pub read_only: bool,
}

impl AccountForm {
    pub fn load(&mut self, cfg: &AccountConfig) {
        self.account_id = Some(cfg.id.clone());
        self.protocol = Some(cfg.protocol);
        self.email = cfg.email.clone();
        self.name.set_text(&cfg.name);
        self.sender.set_text(cfg.sender_display_name());
        self.reply_to
            .set_text(cfg.reply_to.as_deref().unwrap_or(""));
        self.color = account_color_slot(cfg.color.as_deref());
        // Older configs wrote line breaks as a literal "\n" (single-line field).
        self.signature
            .set_text(&cfg.signature.as_deref().unwrap_or("").replace("\\n", "\n"));
        self.sig_html
            .set_text(cfg.signature_html_file.as_deref().unwrap_or(""));
        let raw = cfg.crypto.as_deref().unwrap_or("").trim();
        let (kind, key) = raw.split_once(':').unwrap_or((raw, ""));
        self.crypto = match kind.trim().to_ascii_lowercase().as_str() {
            "pgp" | "openpgp" | "gpg" => CryptoChoice::Pgp,
            "smime" | "s/mime" | "x509" => CryptoChoice::Smime,
            _ => CryptoChoice::Off,
        };
        self.crypto_key.set_text(key.trim());
        self.caldav
            .set_text(cfg.caldav_url.as_deref().unwrap_or(""));
        self.carddav
            .set_text(cfg.carddav_url.as_deref().unwrap_or(""));
        self.error = None;
        self.confirm_remove = false;
        self.read_only = false;
        self.mark_saved();
    }

    pub fn clear(&mut self) {
        *self = Self::default();
    }

    fn fingerprint(&self) -> u64 {
        let mut h = std::collections::hash_map::DefaultHasher::new();
        for t in [
            &self.name,
            &self.sender,
            &self.reply_to,
            &self.sig_html,
            &self.crypto_key,
            &self.caldav,
            &self.carddav,
        ] {
            t.text().hash(&mut h);
        }
        self.signature.text().hash(&mut h);
        self.color.hash(&mut h);
        self.crypto.hash(&mut h);
        h.finish()
    }

    pub fn mark_saved(&mut self) {
        self.saved = self.fingerprint();
    }

    pub fn is_dirty(&self) -> bool {
        self.account_id.is_some() && !self.read_only && self.fingerprint() != self.saved
    }

    /// `crypto` as written to `config.toml` (`pgp`, `smime:<key>`, …).
    pub fn crypto_value(&self) -> Option<String> {
        let kind = match self.crypto {
            CryptoChoice::Off => return None,
            CryptoChoice::Pgp => "pgp",
            CryptoChoice::Smime => "smime",
        };
        let key = self.crypto_key.text().trim();
        Some(if key.is_empty() {
            kind.to_string()
        } else {
            format!("{kind}:{key}")
        })
    }

    /// Fields in Tab order (DAV addresses only for IMAP, the key only with a method).
    pub fn field_order(&self) -> Vec<FocusTarget> {
        let mut order = vec![
            FocusTarget::AccountManageName,
            FocusTarget::AccountManageSender,
            FocusTarget::AccountManageReplyTo,
            FocusTarget::AccountManageSignature,
            FocusTarget::AccountManageSigHtml,
        ];
        if self.crypto != CryptoChoice::Off {
            order.push(FocusTarget::AccountManageCrypto);
        }
        if self.protocol == Some(ProtocolKind::Imap) {
            order.push(FocusTarget::AccountManageCalDav);
            order.push(FocusTarget::AccountManageCardDav);
        }
        order
    }

    /// The single-line field behind a focus target.
    pub fn input_mut(&mut self, focus: FocusTarget) -> Option<&mut TextInput> {
        Some(match focus {
            FocusTarget::AccountManageName => &mut self.name,
            FocusTarget::AccountManageSender => &mut self.sender,
            FocusTarget::AccountManageReplyTo => &mut self.reply_to,
            FocusTarget::AccountManageSigHtml => &mut self.sig_html,
            FocusTarget::AccountManageCrypto => &mut self.crypto_key,
            FocusTarget::AccountManageCalDav => &mut self.caldav,
            FocusTarget::AccountManageCardDav => &mut self.carddav,
            _ => return None,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SettingsPage {
    #[default]
    General,
    Accounts,
    Shortcuts,
}

impl SettingsPage {
    const ALL: [SettingsPage; 3] = [Self::General, Self::Accounts, Self::Shortcuts];

    fn title(self) -> String {
        match self {
            Self::General => t("mail.settings.page.general"),
            Self::Accounts => t("mail.settings.page.accounts"),
            Self::Shortcuts => t("mail.settings.page.shortcuts"),
        }
    }

    fn subtitle(self) -> String {
        match self {
            Self::General => t("mail.settings.page.general_desc"),
            Self::Accounts => t("mail.settings.page.accounts_desc"),
            Self::Shortcuts => t("mail.settings.page.shortcuts_desc"),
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
    /// Einstellungen › Konten: the selected account's values.
    pub form: AccountForm,
}

impl SettingsState {
    /// Opens the window on `page`; `desktop_theme` is the VEXEL DE theme, if running there.
    pub fn open_at(&mut self, page: SettingsPage, desktop_theme: Option<&Theme>) {
        self.open = true;
        self.page = page;
        self.scroll = 0.0;
        self.previews.clear();
        if let Some(theme) = desktop_theme {
            self.previews.push(ThemePreview::of(
                theme,
                None,
                t("mail.settings.general.theme_desktop"),
            ));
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
    /// Chosen account colours (palette slot by account id).
    pub account_colors: &'a HashMap<String, usize>,
    pub focus: FocusTarget,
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

/// The shortcut list: sections of (keys, what they do). Key names follow the language
/// (Strg / Ctrl); single letters stay as they are.
fn shortcuts() -> Vec<(String, Vec<(String, String)>)> {
    let ctrl = |k: &str| format!("{}+{k}", t("mail.settings.keys.ctrl"));
    let row = |keys: &str, what: String| (keys.to_string(), what);
    vec![
        (
            t("mail.settings.shortcuts.general"),
            vec![
                (ctrl(","), t("mail.settings.shortcuts.settings")),
                row("?", t("mail.settings.shortcuts.overview")),
                row("Alt+1 / 2 / 3", t("mail.settings.shortcuts.views")),
                (
                    format!("/  ·  {}", ctrl("K")),
                    t("mail.settings.shortcuts.search"),
                ),
                row("F5", t("mail.settings.shortcuts.fetch")),
                row("c", t("mail.settings.shortcuts.new_mail")),
                (ctrl("Q"), t("mail.settings.shortcuts.quit")),
            ],
        ),
        (
            t("mail.settings.shortcuts.mail"),
            vec![
                row("j / k  ·  ↓ / ↑", t("mail.settings.shortcuts.next_prev")),
                (
                    format!("{}+j / k", t("mail.settings.keys.shift")),
                    t("mail.settings.shortcuts.extend"),
                ),
                row("r", t("mail.settings.shortcuts.reply")),
                row("a", t("mail.settings.shortcuts.reply_all")),
                row("f", t("mail.settings.shortcuts.forward")),
                row("e", t("mail.settings.shortcuts.archive")),
                row("m", t("mail.settings.shortcuts.move")),
                (
                    format!("d  ·  {}", t("mail.settings.keys.delete")),
                    t("mail.settings.shortcuts.delete"),
                ),
                row("s", t("mail.settings.shortcuts.flag")),
                row("u", t("mail.settings.shortcuts.read_unread")),
                row("!", t("mail.settings.shortcuts.spam")),
                (ctrl("F"), t("mail.settings.shortcuts.find_in_mail")),
                (ctrl("C"), t("mail.settings.shortcuts.copy")),
                row("Alt+U", t("mail.settings.shortcuts.view_source")),
                (ctrl("A"), t("mail.settings.shortcuts.select_all")),
                (ctrl("Z"), t("mail.settings.shortcuts.undo")),
                (ctrl("P"), t("mail.settings.shortcuts.print")),
            ],
        ),
        (
            t("mail.settings.shortcuts.compose"),
            vec![
                (ctrl("Enter"), t("mail.settings.shortcuts.send")),
                row("Esc", t("mail.settings.shortcuts.close_draft")),
                (ctrl("B / I / E"), t("mail.settings.shortcuts.format")),
                (
                    format!("{}  ·  {}", ctrl("Z"), ctrl("Y")),
                    t("mail.settings.shortcuts.undo_typing"),
                ),
            ],
        ),
    ]
}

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
        &t("mail.settings.title"),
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
            &page.title(),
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
        &state.page.title(),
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
    text.draw_ellipsized(
        canvas,
        &state.page.subtitle(),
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
    let has_footer = state.page == SettingsPage::Accounts && state.form.account_id.is_some();
    let foot_h = 58.0 * s;
    let bottom = cy + ch
        - if has_footer {
            foot_h + 8.0 * s
        } else {
            16.0 * s
        };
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
        SettingsPage::Accounts => accounts_page(&mut ctx, &mut flow, view, &mut state.form),
        SettingsPage::Shortcuts => shortcuts_page(&mut ctx, &mut flow),
    }
    if has_footer {
        account_footer(&mut ctx, &state.form, cy + ch - foot_h, foot_h);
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

    if state.page == SettingsPage::Accounts && state.form.confirm_remove {
        let name = view
            .accounts
            .iter()
            .find(|a| Some(a.id.as_str()) == state.form.account_id.as_deref())
            .map(|a| a.display_name().to_string())
            .unwrap_or_default();
        render_remove_confirm(canvas, text, pal, &name, pointer, w, h, s, hits);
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
        self.text.draw_ellipsized(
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
            self.text.draw_ellipsized(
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
        self.seg_widths_of(options.iter().map(|(l, _, on)| (l.as_str(), *on)))
    }

    fn seg_widths_of<'a>(&mut self, options: impl Iterator<Item = (&'a str, bool)>) -> Vec<f32> {
        let pad = 12.0 * self.s;
        options
            .map(|(lbl, on)| {
                let st = self.style(11.6, self.pal.text, on);
                (self.text.measure_width(lbl, st) + pad * 2.0).round()
            })
            .collect()
    }

    /// Segmented control for a setting, right-aligned at `y`.
    fn segmented(&mut self, y: f32, options: &[(String, SettingsChange, bool)], widths: &[f32]) {
        let opts: Vec<(String, UiHit, bool)> = options
            .iter()
            .map(|(l, c, on)| (l.clone(), UiHit::SettingsSet(c.clone()), *on))
            .collect();
        self.segmented_hits(y, &opts, widths);
    }

    /// Segmented control, right-aligned at `y`.
    fn segmented_hits(&mut self, y: f32, options: &[(String, UiHit, bool)], widths: &[f32]) {
        let s = self.s;
        let h = 28.0 * s;
        let total: f32 = widths.iter().sum::<f32>() + 6.0 * s;
        let mut x = self.x + self.w - total;
        self.canvas
            .fill_rounded_rect(x, y, total, h, 7.0 * s, self.pal.titlebar);
        x += 3.0 * s;
        for ((lbl, hit, on), &ow) in options.iter().zip(widths) {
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
            self.hits.push((r, hit.clone()));
            x += ow;
        }
    }

    fn palette(&self) -> [Color; 5] {
        [
            self.pal.accent,
            self.pal.info,
            self.pal.warn,
            self.pal.ok,
            self.pal.err,
        ]
    }

    /// Outlined button.
    fn button(&mut self, r: UiRect, label: &str, primary: bool, hit: UiHit) {
        let s = self.s;
        if primary {
            self.canvas
                .fill_rounded_rect(r.x, r.y, r.w, r.h, 7.0 * s, self.pal.accent);
        } else {
            if r.contains(self.mx, self.my) {
                self.canvas
                    .fill_rounded_rect(r.x, r.y, r.w, r.h, 7.0 * s, self.pal.hover);
            }
            self.canvas
                .stroke_rounded_rect(r.x, r.y, r.w, r.h, 7.0 * s, 1.0, self.pal.border_soft);
        }
        let st = TextStyle {
            align: TextAlign::Center,
            ..self.style(
                11.8,
                if primary {
                    self.pal.accent_text
                } else {
                    self.pal.text
                },
                primary,
            )
        };
        self.text.draw_text(
            self.canvas,
            label,
            r.x as i32,
            r.y as i32,
            r.w as i32,
            r.h as i32,
            st,
        );
        self.hits.push((r, hit));
    }

    /// A row with a text field on the right.
    #[allow(clippy::too_many_arguments)]
    fn input_row(
        &mut self,
        flow: &mut Flow,
        label: &str,
        desc: &str,
        input: &mut TextInput,
        target: FocusTarget,
        focus: FocusTarget,
        placeholder: &str,
    ) {
        let s = self.s;
        let iw = (self.w * 0.52).min(330.0 * s).round();
        let Some(y) = self.row(flow, label, desc, true, iw) else {
            return;
        };
        input.focused = focus == target;
        let res = input.render(
            self.canvas,
            self.text,
            self.x + self.w - iw,
            y - 1.0 * s,
            iw,
            30.0 * s,
            s,
            self.pal.theme,
            placeholder,
            12.0 * s,
            None,
        );
        let hit = match target {
            FocusTarget::AccountManageName => UiHit::AccountManageFieldName,
            FocusTarget::AccountManageSender => UiHit::AccountManageFieldSender,
            FocusTarget::AccountManageReplyTo => UiHit::AccountManageFieldReplyTo,
            FocusTarget::AccountManageSigHtml => UiHit::AccountManageFieldSigHtml,
            FocusTarget::AccountManageCrypto => UiHit::AccountManageFieldCrypto,
            FocusTarget::AccountManageCalDav => UiHit::AccountManageFieldCalDav,
            _ => UiHit::AccountManageFieldCardDav,
        };
        self.hits.push((res.box_rect, hit));
        self.hits
            .extend(crate::ui::clear_button_hit(&res, input, target));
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
    ctx.section(flow, &t("mail.settings.general.appearance"), true);

    // Colour scheme cards
    if let Some(y) = flow.take(24.0 * s) {
        let st = ctx.style(12.4, ctx.pal.text, false);
        ctx.text.draw_text(
            ctx.canvas,
            &t("mail.settings.general.color_scheme"),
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
            ctx.text.draw_ellipsized(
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
        &t("mail.settings.general.density"),
        &t("mail.settings.general.density_desc"),
        &[
            (
                t("mail.settings.general.comfortable"),
                SettingsChange::Compact(false),
                !view.compact,
            ),
            (
                t("mail.settings.general.compact"),
                SettingsChange::Compact(true),
                view.compact,
            ),
        ],
    );

    ctx.section(flow, &t("mail.settings.general.compose"), false);
    let mut spell: Vec<(String, SettingsChange, bool)> = [
        (t("mail.settings.general.spell_german"), "de_DE"),
        (t("mail.settings.general.spell_english"), "en_US"),
        (t("mail.settings.general.spell_off"), "off"),
    ]
    .into_iter()
    .map(|(lbl, id)| {
        (
            lbl,
            SettingsChange::SpellLang(id.to_string()),
            view.spell_lang == id,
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
        &t("mail.settings.general.spell_check"),
        &t("mail.settings.general.spell_check_desc"),
        &spell,
    );

    ctx.section(flow, &t("mail.settings.general.calendar"), false);
    let reminders: Vec<(String, SettingsChange, bool)> = [
        (t("mail.settings.general.reminder_none"), -1i64),
        (tn("mail.settings.general.reminder_minutes", 5), 5),
        (tn("mail.settings.general.reminder_minutes", 15), 15),
        (tn("mail.settings.general.reminder_minutes", 30), 30),
        (tn("mail.settings.general.reminder_hours", 1), 60),
    ]
    .into_iter()
    .map(|(lbl, m)| {
        let on = if m < 0 {
            view.reminder_minutes < 0
        } else {
            view.reminder_minutes == m
        };
        (lbl, SettingsChange::ReminderMinutes(m), on)
    })
    .collect();
    ctx.seg_row(
        flow,
        &t("mail.settings.general.reminder"),
        &t("mail.settings.general.reminder_desc"),
        &reminders,
    );

    ctx.section(flow, &t("mail.settings.general.notifications"), false);
    ctx.switch_row(
        flow,
        &t("mail.settings.general.notify_new_mail"),
        &t("mail.settings.general.notify_new_mail_desc"),
        view.notify_new_mail,
        SettingsChange::NotifyNewMail(!view.notify_new_mail),
    );

    ctx.section(flow, &t("mail.settings.general.sync"), false);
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
        &t("mail.settings.general.sync_limit"),
        &t("mail.settings.general.sync_limit_desc"),
        &limits,
    );
}

fn accounts_page(
    ctx: &mut Ctx<'_, '_>,
    flow: &mut Flow,
    view: &SettingsView<'_>,
    form: &mut AccountForm,
) {
    let s = ctx.s;
    let palette = ctx.palette();

    // Account chips (wrapping), "+ Konto hinzufügen" last.
    let chip_h = 34.0 * s;
    let gap = 8.0 * s;
    let mut chips: Vec<(String, Option<Color>, UiHit, bool)> = view
        .accounts
        .iter()
        .map(|acc| {
            (
                acc.display_name().to_string(),
                Some(account_color(
                    view.accounts,
                    view.account_colors,
                    &acc.id,
                    &palette,
                )),
                UiHit::AccountManageSelect(acc.id.clone()),
                form.account_id.as_deref() == Some(acc.id.as_str()),
            )
        })
        .collect();
    chips.push((
        t("mail.settings.accounts.add"),
        None,
        UiHit::SettingsAddAccount,
        false,
    ));
    let widths: Vec<f32> = chips
        .iter()
        .map(|(lbl, dot, _, on)| {
            let st = ctx.style(12.0, ctx.pal.text, *on);
            ctx.text.measure_width(lbl, st) + if dot.is_some() { 40.0 } else { 26.0 } * s
        })
        .collect();
    let mut rows: Vec<Vec<usize>> = vec![Vec::new()];
    let mut used = 0.0;
    for (i, cw) in widths.iter().enumerate() {
        if used + cw > ctx.w && !rows.last().unwrap().is_empty() {
            rows.push(Vec::new());
            used = 0.0;
        }
        rows.last_mut().unwrap().push(i);
        used += cw + gap;
    }
    for row in rows {
        let Some(y) = flow.take(chip_h + gap) else {
            continue;
        };
        let mut x = ctx.x;
        for i in row {
            let (lbl, dot, hit, on) = &chips[i];
            let r = UiRect::new(x, y, widths[i], chip_h);
            let hovered = r.contains(ctx.mx, ctx.my);
            if dot.is_none() {
                ctx.canvas.stroke_rounded_rect(
                    r.x,
                    r.y,
                    r.w,
                    r.h,
                    8.0 * s,
                    1.0,
                    ctx.pal.accent_border,
                );
                if hovered {
                    ctx.canvas
                        .fill_rounded_rect(r.x, r.y, r.w, r.h, 8.0 * s, ctx.pal.accent_soft);
                }
            } else {
                ctx.canvas.fill_rounded_rect(
                    r.x,
                    r.y,
                    r.w,
                    r.h,
                    8.0 * s,
                    if *on {
                        ctx.pal.accent_soft
                    } else if hovered {
                        ctx.pal.hover
                    } else {
                        ctx.pal.titlebar
                    },
                );
                if *on {
                    ctx.canvas.stroke_rounded_rect(
                        r.x,
                        r.y,
                        r.w,
                        r.h,
                        8.0 * s,
                        1.0,
                        ctx.pal.accent_border,
                    );
                }
            }
            let mut tx = r.x + 13.0 * s;
            if let Some(c) = dot {
                let d = 8.0 * s;
                ctx.canvas
                    .fill_rounded_rect(tx, r.y + (chip_h - d) * 0.5, d, d, d * 0.5, *c);
                tx += d + 9.0 * s;
            }
            let st = ctx.style(
                12.0,
                if dot.is_none() || *on {
                    ctx.pal.accent
                } else {
                    ctx.pal.text
                },
                *on,
            );
            ctx.text.draw_text(
                ctx.canvas,
                lbl,
                tx as i32,
                r.y as i32,
                (r.x + r.w - tx) as i32,
                r.h as i32,
                st,
            );
            ctx.hits.push((r, hit.clone()));
            x += widths[i] + gap;
        }
    }

    if form.account_id.is_none() {
        if let Some(y) = flow.take(40.0 * s) {
            let st = ctx.style(12.0, ctx.pal.text_muted, false);
            let msg = if view.accounts.is_empty() {
                t("mail.settings.accounts.none_yet")
            } else {
                t("mail.settings.accounts.choose")
            };
            ctx.text.draw_text(
                ctx.canvas,
                &msg,
                ctx.x as i32,
                (y + 12.0 * s) as i32,
                ctx.w as i32,
                (20.0 * s) as i32,
                st,
            );
        }
        return;
    }
    let focus = view.focus;
    let email = form.email.clone();

    ctx.section(flow, &t("mail.settings.accounts.account_sender"), false);
    ctx.input_row(
        flow,
        &t("mail.settings.accounts.name"),
        &t("mail.settings.accounts.name_desc"),
        &mut form.name,
        FocusTarget::AccountManageName,
        focus,
        "",
    );
    ctx.input_row(
        flow,
        &t("mail.settings.accounts.sender"),
        &t("mail.settings.accounts.sender_desc"),
        &mut form.sender,
        FocusTarget::AccountManageSender,
        focus,
        "",
    );
    ctx.input_row(
        flow,
        &t("mail.settings.accounts.reply_to"),
        &t("mail.settings.accounts.reply_to_desc"),
        &mut form.reply_to,
        FocusTarget::AccountManageReplyTo,
        focus,
        "",
    );
    // Colour swatches
    let sw = 22.0 * s;
    let sw_gap = 9.0 * s;
    let reserve = 5.0 * sw + 4.0 * sw_gap + 4.0 * s;
    if let Some(y) = ctx.row(
        flow,
        &t("mail.settings.accounts.color"),
        &t("mail.settings.accounts.color_desc"),
        true,
        reserve,
    ) {
        // Unset: the colour the account has by its position.
        let current = form.color.or_else(|| {
            let id = form.account_id.as_deref()?;
            view.accounts
                .iter()
                .position(|a| a.id == id)
                .map(|i| i % palette.len())
        });
        for (i, c) in palette.iter().enumerate() {
            let x = ctx.x + ctx.w - reserve + 2.0 * s + i as f32 * (sw + sw_gap);
            let r = UiRect::new(x, y + 3.0 * s, sw, sw);
            if current == Some(i) {
                ctx.canvas.fill_rounded_rect(
                    r.x - 3.0 * s,
                    r.y - 3.0 * s,
                    r.w + 6.0 * s,
                    r.h + 6.0 * s,
                    (sw + 6.0 * s) * 0.5,
                    *c,
                );
                ctx.canvas.fill_rounded_rect(
                    r.x - 1.5 * s,
                    r.y - 1.5 * s,
                    r.w + 3.0 * s,
                    r.h + 3.0 * s,
                    (sw + 3.0 * s) * 0.5,
                    ctx.pal.bg,
                );
            }
            ctx.canvas
                .fill_rounded_rect(r.x, r.y, r.w, r.h, sw * 0.5, *c);
            ctx.hits.push((r, UiHit::SettingsAccountColor(i)));
        }
    }

    ctx.section(flow, &t("mail.settings.accounts.signature"), false);
    let area_h = 108.0 * s;
    if let Some(y) = flow.take(area_h + 10.0 * s) {
        form.signature.focused = focus == FocusTarget::AccountManageSignature;
        let st = ctx.style(12.4, ctx.pal.text, false);
        let r = form.signature.render(
            ctx.canvas,
            ctx.text,
            UiRect::new(ctx.x, y, ctx.w, area_h),
            s,
            st,
            ctx.pal.titlebar,
            ctx.pal.border_soft,
            ctx.pal.accent,
            &t("mail.settings.accounts.signature_placeholder"),
            ctx.pal.text_muted,
        );
        ctx.hits.push((r, UiHit::AccountManageFieldSignature));
    }
    let html = form.sig_html.text().trim().to_string();
    let has_html = !html.is_empty();
    let btn_lbl = if has_html {
        t("mail.settings.accounts.html_change")
    } else {
        t("mail.settings.accounts.html_choose")
    };
    let btn_st = ctx.style(11.8, ctx.pal.text, false);
    let btn_w = ctx.text.measure_width(&btn_lbl, btn_st) + 26.0 * s;
    let clear_w = if has_html { 30.0 * s } else { 0.0 };
    let desc = if has_html {
        std::path::Path::new(&html)
            .file_name()
            .map(|f| f.to_string_lossy().to_string())
            .unwrap_or(html.clone())
    } else {
        t("mail.settings.accounts.html_signature_desc")
    };
    if let Some(y) = ctx.row(
        flow,
        &t("mail.settings.accounts.html_signature"),
        &desc,
        true,
        btn_w + clear_w + 6.0 * s,
    ) {
        let r = UiRect::new(ctx.x + ctx.w - btn_w - clear_w, y, btn_w, 28.0 * s);
        ctx.button(r, &btn_lbl, false, UiHit::SettingsPickSigHtml);
        if has_html {
            let cr = UiRect::new(
                ctx.x + ctx.w - clear_w + 4.0 * s,
                y,
                clear_w - 4.0 * s,
                28.0 * s,
            );
            ctx.button(cr, "✕", false, UiHit::SettingsClearSigHtml);
        }
    }

    ctx.section(flow, &t("mail.settings.accounts.crypto"), false);
    let methods: Vec<(String, UiHit, bool)> = [
        (t("mail.settings.accounts.crypto_off"), CryptoChoice::Off),
        ("OpenPGP".to_string(), CryptoChoice::Pgp),
        ("S/MIME".to_string(), CryptoChoice::Smime),
    ]
    .into_iter()
    .map(|(l, c)| (l, UiHit::SettingsCrypto(c), form.crypto == c))
    .collect();
    let widths = ctx.seg_widths_of(methods.iter().map(|(l, _, on)| (l.as_str(), *on)));
    let total = widths.iter().sum::<f32>() + 6.0 * s;
    if let Some(y) = ctx.row(
        flow,
        &t("mail.settings.accounts.crypto_method"),
        &t("mail.settings.accounts.crypto_method_desc"),
        form.crypto == CryptoChoice::Off,
        total,
    ) {
        ctx.segmented_hits(y, &methods, &widths);
    }
    if form.crypto != CryptoChoice::Off {
        let ph = tf(
            "mail.settings.accounts.crypto_key_placeholder",
            &[("email", &email)],
        );
        ctx.input_row(
            flow,
            &t("mail.settings.accounts.crypto_key"),
            &t("mail.settings.accounts.crypto_key_desc"),
            &mut form.crypto_key,
            FocusTarget::AccountManageCrypto,
            focus,
            &ph,
        );
    }

    match form.protocol {
        Some(ProtocolKind::Imap) => {
            ctx.section(flow, &t("mail.settings.accounts.calendar_contacts"), false);
            ctx.input_row(
                flow,
                &t("mail.settings.accounts.caldav"),
                &t("mail.settings.accounts.caldav_desc"),
                &mut form.caldav,
                FocusTarget::AccountManageCalDav,
                focus,
                "https://…",
            );
            ctx.input_row(
                flow,
                &t("mail.settings.accounts.carddav"),
                &t("mail.settings.accounts.carddav_desc"),
                &mut form.carddav,
                FocusTarget::AccountManageCardDav,
                focus,
                "https://…",
            );
        }
        // An account that is not in config.toml has no Microsoft login to ask.
        Some(ProtocolKind::Exchange365) if !form.read_only => {
            ctx.section(flow, &t("mail.settings.accounts.out_of_office"), false);
            let lbl = t("mail.settings.accounts.auto_reply_setup");
            let st = ctx.style(11.8, ctx.pal.text, false);
            let bw = ctx.text.measure_width(&lbl, st) + 26.0 * s;
            if let Some(y) = ctx.row(
                flow,
                &t("mail.settings.accounts.auto_reply"),
                &t("mail.settings.accounts.auto_reply_desc"),
                true,
                bw,
            ) {
                let r = UiRect::new(ctx.x + ctx.w - bw, y, bw, 28.0 * s);
                ctx.button(r, &lbl, false, UiHit::AutoReplyOpen);
            }
        }
        _ => {}
    }
}

/// "Konto entfernen …", state and "Speichern" below the page.
fn account_footer(ctx: &mut Ctx<'_, '_>, form: &AccountForm, y0: f32, h: f32) {
    let s = ctx.s;
    ctx.canvas
        .fill_rect(ctx.x, y0, ctx.w, 1.0, ctx.pal.border_soft.with_alpha(90));
    let by = y0 + (h - 30.0 * s) * 0.5;

    let rm = t("mail.settings.accounts.remove");
    let st = ctx.style(11.8, ctx.pal.err, false);
    let rw = ctx.text.measure_width(&rm, st) + 26.0 * s;
    let rr = UiRect::new(ctx.x, by, rw, 30.0 * s);
    if rr.contains(ctx.mx, ctx.my) {
        ctx.canvas
            .fill_rounded_rect(rr.x, rr.y, rr.w, rr.h, 7.0 * s, ctx.pal.err.with_alpha(30));
    }
    ctx.canvas.stroke_rounded_rect(
        rr.x,
        rr.y,
        rr.w,
        rr.h,
        7.0 * s,
        1.0,
        ctx.pal.err.with_alpha(130),
    );
    let st = TextStyle {
        align: TextAlign::Center,
        ..st
    };
    ctx.text.draw_text(
        ctx.canvas,
        &rm,
        rr.x as i32,
        rr.y as i32,
        rr.w as i32,
        rr.h as i32,
        st,
    );
    ctx.hits.push((rr, UiHit::SettingsRemoveAccount));

    let dirty = form.is_dirty();
    let save = t("mail.settings.accounts.save");
    let st = ctx.style(12.0, ctx.pal.accent_text, true);
    let sw = ctx.text.measure_width(&save, st) + 34.0 * s;
    let sr = UiRect::new(ctx.x + ctx.w - sw, by, sw, 30.0 * s);
    ctx.canvas.fill_rounded_rect(
        sr.x,
        sr.y,
        sr.w,
        sr.h,
        7.0 * s,
        if dirty {
            ctx.pal.accent
        } else {
            ctx.pal.accent.with_alpha(90)
        },
    );
    let st = TextStyle {
        align: TextAlign::Center,
        ..st
    };
    ctx.text.draw_text(
        ctx.canvas,
        &save,
        sr.x as i32,
        sr.y as i32,
        sr.w as i32,
        sr.h as i32,
        st,
    );
    ctx.hits.push((sr, UiHit::AccountManageSave));

    let (msg, col) = if form.read_only {
        (
            t("mail.settings.accounts.not_in_config"),
            ctx.pal.text_muted,
        )
    } else if let Some(err) = &form.error {
        (err.clone(), ctx.pal.err)
    } else if dirty {
        (t("mail.settings.accounts.unsaved"), ctx.pal.warn)
    } else {
        (t("mail.settings.accounts.saved"), ctx.pal.text_muted)
    };
    let mx0 = rr.x + rr.w + 14.0 * s;
    let st = TextStyle {
        align: TextAlign::Right,
        ..ctx.style(11.4, col, false)
    };
    ctx.text.draw_ellipsized(
        ctx.canvas,
        &msg,
        mx0 as i32,
        by as i32,
        (sr.x - 14.0 * s - mx0) as i32,
        (30.0 * s) as i32,
        st,
    );
}

/// "„Privat“ entfernen?" over the settings card.
#[allow(clippy::too_many_arguments)]
pub fn render_remove_confirm(
    canvas: &mut Canvas,
    text: &mut TextEngine,
    pal: &ViewPalette<'_>,
    account_name: &str,
    pointer: (f32, f32),
    w: f32,
    h: f32,
    s: f32,
    hits: &mut Vec<(UiRect, UiHit)>,
) {
    let (mx, my) = pointer;
    hits.push((UiRect::new(0.0, 0.0, w, h), UiHit::ModalBackdrop));
    canvas.fill_rect(0.0, 0.0, w, h, Color::rgba(10, 12, 20, 110));
    let dw = (440.0 * s).min(w - 40.0 * s);
    let dh = 150.0 * s;
    let dx = ((w - dw) * 0.5).round();
    let dy = ((h - dh) * 0.5).round();
    canvas.fill_rounded_rect(dx, dy + 5.0 * s, dw, dh, 10.0 * s, Color::rgba(0, 0, 0, 90));
    canvas.fill_rounded_rect(dx, dy, dw, dh, 10.0 * s, pal.bg);
    canvas.stroke_rounded_rect(dx, dy, dw, dh, 10.0 * s, 1.0, pal.err.with_alpha(110));
    let style = |size: f32, color: Color, bold: bool| TextStyle {
        font_family: pal.ui_font,
        size: size * s,
        bold,
        color,
        ..TextStyle::default()
    };
    text.draw_ellipsized(
        canvas,
        &tf("mail.settings.remove.title", &[("name", account_name)]),
        (dx + 22.0 * s) as i32,
        (dy + 18.0 * s) as i32,
        (dw - 44.0 * s) as i32,
        (24.0 * s) as i32,
        style(14.0, pal.text, true),
    );
    text.draw_text_wrapped(
        canvas,
        &t("mail.settings.remove.body"),
        (dx + 22.0 * s) as i32,
        (dy + 50.0 * s) as i32,
        (dw - 44.0 * s) as i32,
        (60.0 * s) as i32,
        1.4,
        style(12.0, pal.text_sec, false),
    );
    let by = dy + dh - 48.0 * s;
    let bh = 32.0 * s;
    let rm_w = 110.0 * s;
    let rm = UiRect::new(dx + dw - 22.0 * s - rm_w, by, rm_w, bh);
    let cancel_w = 104.0 * s;
    let cancel = UiRect::new(rm.x - 10.0 * s - cancel_w, by, cancel_w, bh);
    canvas.fill_rounded_rect(
        rm.x,
        rm.y,
        rm.w,
        rm.h,
        7.0 * s,
        if rm.contains(mx, my) {
            pal.err.with_alpha(220)
        } else {
            pal.err
        },
    );
    text.draw_text(
        canvas,
        &t("mail.settings.remove.confirm"),
        rm.x as i32,
        rm.y as i32,
        rm.w as i32,
        rm.h as i32,
        TextStyle {
            align: TextAlign::Center,
            ..style(12.0, pal.accent_text, true)
        },
    );
    if cancel.contains(mx, my) {
        canvas.fill_rounded_rect(cancel.x, cancel.y, cancel.w, cancel.h, 7.0 * s, pal.hover);
    }
    canvas.stroke_rounded_rect(
        cancel.x,
        cancel.y,
        cancel.w,
        cancel.h,
        7.0 * s,
        1.0,
        pal.border_soft,
    );
    text.draw_text(
        canvas,
        &t("mail.settings.remove.cancel"),
        cancel.x as i32,
        cancel.y as i32,
        cancel.w as i32,
        cancel.h as i32,
        TextStyle {
            align: TextAlign::Center,
            ..style(12.0, pal.text, false)
        },
    );
    hits.push((cancel, UiHit::SettingsRemoveCancel));
    hits.push((rm, UiHit::SettingsRemoveConfirm));
}

fn shortcuts_page(ctx: &mut Ctx<'_, '_>, flow: &mut Flow) {
    let s = ctx.s;
    for (si, (section, rows)) in shortcuts().iter().enumerate() {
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
            ctx.text.draw_ellipsized(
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
