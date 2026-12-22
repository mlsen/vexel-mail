//! "Konto hinzufügen": Adresse → Anmelden → Benennen. The address decides the account type
//! and servers ([`vexel_mail_core::discover`]); server fields and the Microsoft app
//! registration only show up when needed.

use vexel_mail_core::discover::{DiscoveredKind, Discovery};
use vexel_mail_core::i18n::{t, tf};
use vexel_mail_core::{Account, AccountConfig};
use vexel_ui::{Canvas, Color, TextAlign, TextEngine, TextInput, TextStyle, UiRect};

use crate::ui::{AccountModalState, AccountModalTab, CachedText, FocusTarget, UiHit};
use crate::views::ViewPalette;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WizardStep {
    Address,
    SignIn,
    Name,
}

/// Name for the sidebar when the address is all there is: the provider ("Gmail"), else the
/// domain ("firma.example" → "Firma").
pub fn default_label(email: &str, discovery: Option<&Discovery>) -> String {
    if let Some(p) = discovery.and_then(|d| d.provider.as_deref()) {
        if p != "Microsoft 365" && p != "Google Workspace" {
            return p.to_string();
        }
    }
    let domain = email.rsplit_once('@').map(|(_, d)| d).unwrap_or(email);
    let first = domain.split('.').next().unwrap_or(domain);
    let mut chars = first.chars();
    match chars.next() {
        Some(c) => c.to_uppercase().chain(chars).collect(),
        None => t("mail.wizard.default_label"),
    }
}

/// `host:port` as shown in the server fields.
pub fn host_port(host: &str, port: u16) -> String {
    format!("{host}:{port}")
}

struct W<'a, 'c, 'p> {
    canvas: &'c mut Canvas,
    text: &'c mut TextEngine,
    pal: &'a ViewPalette<'p>,
    hits: &'c mut Vec<(UiRect, UiHit)>,
    s: f32,
    mx: f32,
    my: f32,
    x: f32,
    w: f32,
    focus: FocusTarget,
}

impl<'p> W<'_, '_, 'p> {
    fn style(&self, size: f32, color: Color, bold: bool) -> TextStyle<'p> {
        TextStyle {
            font_family: self.pal.ui_font,
            size: size * self.s,
            bold,
            color,
            ..TextStyle::default()
        }
    }

    fn label(&mut self, y: f32, text: &str, size: f32, color: Color, bold: bool) {
        let st = self.style(size, color, bold);
        self.text.draw_ellipsized(
            self.canvas,
            text,
            self.x as i32,
            y as i32,
            self.w as i32,
            (size * 1.6 * self.s) as i32,
            st,
        );
    }

    /// Label above a text field; returns the y below it.
    #[allow(clippy::too_many_arguments)]
    fn field(
        &mut self,
        y: f32,
        label: &str,
        input: &mut TextInput,
        target: FocusTarget,
        hit: UiHit,
        placeholder: &str,
    ) -> f32 {
        let s = self.s;
        self.label(y, label, 11.6, self.pal.text_sec, false);
        input.focused = self.focus == target;
        let res = input.render(
            self.canvas,
            self.text,
            self.x,
            y + 20.0 * s,
            self.w,
            34.0 * s,
            s,
            self.pal.theme,
            placeholder,
            12.6 * s,
            None,
        );
        self.hits.push((res.box_rect, hit));
        if let Some(act) = res.action_rect {
            let action = if target == FocusTarget::AccountPassword {
                UiHit::AccountTogglePasswordReveal
            } else {
                UiHit::AccountClearField(target)
            };
            self.hits.push((act, action));
        }
        y + 66.0 * s
    }

    fn button(&mut self, r: UiRect, label: &str, primary: bool, enabled: bool, hit: UiHit) {
        let s = self.s;
        let hovered = enabled && r.contains(self.mx, self.my);
        if primary {
            let bg = if !enabled {
                self.pal.accent.with_alpha(110)
            } else if hovered {
                self.pal.accent.with_alpha(225)
            } else {
                self.pal.accent
            };
            self.canvas
                .fill_rounded_rect(r.x, r.y, r.w, r.h, 8.0 * s, bg);
        } else {
            if hovered {
                self.canvas
                    .fill_rounded_rect(r.x, r.y, r.w, r.h, 8.0 * s, self.pal.hover);
            }
            self.canvas
                .stroke_rounded_rect(r.x, r.y, r.w, r.h, 8.0 * s, 1.0, self.pal.border_soft);
        }
        let st = TextStyle {
            align: TextAlign::Center,
            ..self.style(
                12.4,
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
        if enabled {
            self.hits.push((r, hit));
        }
    }

    /// Text link at `x`; returns its width.
    fn link(&mut self, x: f32, y: f32, label: &str, hit: UiHit) -> f32 {
        let s = self.s;
        let st = self.style(12.0, self.pal.accent, false);
        let tw = self.text.measure_width(label, st);
        let r = UiRect::new(x - 4.0 * s, y, tw + 8.0 * s, 26.0 * s);
        if r.contains(self.mx, self.my) {
            self.canvas
                .fill_rounded_rect(r.x, r.y, r.w, r.h, 5.0 * s, self.pal.accent_soft);
        }
        self.text.draw_text(
            self.canvas,
            label,
            x as i32,
            y as i32,
            (tw + 2.0) as i32,
            r.h as i32,
            st,
        );
        self.hits.push((r, hit));
        tw
    }

    fn button_width(&mut self, label: &str) -> f32 {
        let st = self.style(12.4, self.pal.text, true);
        self.text.measure_width(label, st) + 40.0 * self.s
    }
}

/// Height of the card for the current step.
fn card_height(st: &AccountModalState, s: f32) -> f32 {
    let base = 132.0 + 72.0; // stepper + title, footer
    let body = match st.step {
        WizardStep::Address => 66.0 * 2.0 + 8.0,
        WizardStep::SignIn => match st.tab {
            AccountModalTab::Exchange365 => {
                let mut b = 44.0 + 30.0 + 30.0 + 38.0;
                if st.m365_prompt.is_some() {
                    b += 92.0;
                }
                if st.advanced {
                    b += 66.0 * 2.0 + if st.has_default_client_id { 0.0 } else { 44.0 };
                }
                b
            }
            AccountModalTab::Imap => {
                let mut b = 66.0 + 38.0;
                if st
                    .discovery
                    .as_ref()
                    .is_some_and(|d| d.app_password_hint.is_some())
                {
                    b += 34.0;
                }
                if st.advanced {
                    b += 66.0 * 2.0;
                }
                b
            }
        },
        WizardStep::Name => 40.0 + 66.0 + 64.0,
    };
    let err = if st.error_msg.is_some() { 44.0 } else { 0.0 };
    (base + body + err) * s
}

#[allow(clippy::too_many_arguments)]
pub fn render_account_wizard(
    canvas: &mut Canvas,
    text: &mut TextEngine,
    pal: &ViewPalette<'_>,
    st: &mut AccountModalState,
    focus: FocusTarget,
    accounts: &[Account],
    pointer: (f32, f32),
    w: f32,
    h: f32,
    s: f32,
    hits: &mut Vec<(UiRect, UiHit)>,
) {
    hits.push((UiRect::new(0.0, 0.0, w, h), UiHit::ModalBackdrop));
    canvas.fill_rect(0.0, 0.0, w, h, Color::rgba(10, 12, 20, 140));
    let cw = (520.0 * s).min(w - 32.0 * s);
    let ch = card_height(st, s).min(h - 32.0 * s);
    let cx = ((w - cw) * 0.5).round();
    let cy = ((h - ch) * 0.5).round();
    canvas.fill_rounded_rect(cx, cy + 6.0 * s, cw, ch, 12.0 * s, Color::rgba(0, 0, 0, 80));
    canvas.fill_rounded_rect(cx, cy, cw, ch, 12.0 * s, pal.bg);
    canvas.stroke_rounded_rect(cx, cy, cw, ch, 12.0 * s, 1.0, pal.border_soft);
    // Clicks inside the card don't close it.
    hits.push((UiRect::new(cx, cy, cw, ch), UiHit::ModalBackdrop));

    let pad = 30.0 * s;
    let mut c = W {
        canvas,
        text,
        pal,
        hits,
        s,
        mx: pointer.0,
        my: pointer.1,
        x: cx + pad,
        w: cw - pad * 2.0,
        focus,
    };

    // Close
    let close = UiRect::new(cx + cw - 40.0 * s, cy + 14.0 * s, 26.0 * s, 26.0 * s);
    if close.contains(c.mx, c.my) {
        c.canvas
            .fill_rounded_rect(close.x, close.y, close.w, close.h, 6.0 * s, pal.hover);
    }
    let xs = TextStyle {
        align: TextAlign::Center,
        ..c.style(13.0, pal.text_muted, false)
    };
    c.text.draw_text(
        c.canvas,
        "✕",
        close.x as i32,
        close.y as i32,
        close.w as i32,
        close.h as i32,
        xs,
    );
    c.hits.push((close, UiHit::AccountClose));

    // Stepper
    let steps = [
        (WizardStep::Address, t("mail.wizard.step.address")),
        (WizardStep::SignIn, t("mail.wizard.step.sign_in")),
        (WizardStep::Name, t("mail.wizard.step.name")),
    ];
    let cur = steps
        .iter()
        .position(|(st_, _)| *st_ == st.step)
        .unwrap_or(0);
    let mut sx = c.x;
    let sy = cy + 22.0 * s;
    let d = 20.0 * s;
    for (i, (_, name)) in steps.iter().enumerate() {
        let done = i < cur;
        let active = i == cur;
        let (fill, fg) = if done {
            (pal.ok.with_alpha(60), pal.ok)
        } else if active {
            (pal.accent, pal.accent_text)
        } else {
            (pal.surface, pal.text_muted)
        };
        c.canvas.fill_rounded_rect(sx, sy, d, d, d * 0.5, fill);
        let num = if done {
            "✓".to_string()
        } else {
            (i + 1).to_string()
        };
        let ns = TextStyle {
            align: TextAlign::Center,
            ..c.style(10.6, fg, true)
        };
        c.text
            .draw_text(c.canvas, &num, sx as i32, sy as i32, d as i32, d as i32, ns);
        let ls = c.style(11.6, if active { pal.text } else { pal.text_muted }, active);
        let lw = c.text.measure_width(name, ls);
        c.text.draw_text(
            c.canvas,
            name,
            (sx + d + 7.0 * s) as i32,
            sy as i32,
            (lw + 2.0) as i32,
            d as i32,
            ls,
        );
        sx += d + 7.0 * s + lw + 12.0 * s;
        if i + 1 < steps.len() {
            c.canvas.fill_rect(
                sx,
                sy + d * 0.5,
                22.0 * s,
                1.0,
                if done {
                    pal.ok.with_alpha(140)
                } else {
                    pal.border_soft
                },
            );
            sx += 34.0 * s;
        }
    }

    // Title + subtitle
    let (title, subtitle) = match st.step {
        WizardStep::Address => (
            t("mail.wizard.address.title"),
            t("mail.wizard.address.subtitle"),
        ),
        WizardStep::SignIn => (st.email.text().trim().to_string(), sign_in_subtitle(st)),
        WizardStep::Name => (t("mail.wizard.name.title"), t("mail.wizard.name.subtitle")),
    };
    c.label(cy + 60.0 * s, &title, 17.0, pal.text, true);
    c.label(cy + 90.0 * s, &subtitle, 12.2, pal.text_sec, false);

    let mut y = cy + 132.0 * s;
    let foot_y = cy + ch - 62.0 * s;
    match st.step {
        WizardStep::Address => {
            y = c.field(
                y,
                &t("mail.wizard.address.your_name"),
                &mut st.name,
                FocusTarget::AccountName,
                UiHit::AccountFieldName,
                &t("mail.wizard.address.your_name_placeholder"),
            );
            c.field(
                y,
                &t("mail.wizard.address.email"),
                &mut st.email,
                FocusTarget::AccountEmail,
                UiHit::AccountFieldEmail,
                &t("mail.wizard.address.email_placeholder"),
            );
        }
        WizardStep::SignIn => match st.tab {
            AccountModalTab::Exchange365 => sign_in_microsoft(&mut c, st, y),
            AccountModalTab::Imap => sign_in_imap(&mut c, st, y),
        },
        WizardStep::Name => {
            let added = st.added.clone();
            let m365 = added
                .as_ref()
                .is_some_and(|a| a.protocol == vexel_mail_core::ProtocolKind::Exchange365);
            let mut x = c.x;
            let items = if m365 {
                vec![
                    t("mail.wizard.name.mail"),
                    t("mail.wizard.name.calendar"),
                    t("mail.wizard.name.contacts"),
                ]
            } else {
                vec![t("mail.wizard.name.mail")]
            };
            for item in &items {
                let cs = c.style(12.2, pal.ok, true);
                c.text
                    .draw_text(c.canvas, "✓", x as i32, y as i32, 16, (22.0 * s) as i32, cs);
                let ts = c.style(12.2, pal.text, false);
                let tw = c.text.measure_width(item, ts);
                c.text.draw_text(
                    c.canvas,
                    item,
                    (x + 18.0 * s) as i32,
                    y as i32,
                    (tw + 2.0) as i32,
                    (22.0 * s) as i32,
                    ts,
                );
                x += 18.0 * s + tw + 20.0 * s;
            }
            if !m365 {
                let ms = c.style(11.6, pal.text_muted, false);
                c.text.draw_ellipsized(
                    c.canvas,
                    &t("mail.wizard.name.dav_later"),
                    x as i32,
                    y as i32,
                    (c.x + c.w - x) as i32,
                    (22.0 * s) as i32,
                    ms,
                );
            }
            y += 40.0 * s;
            y = c.field(
                y,
                &t("mail.wizard.name.label"),
                &mut st.label,
                FocusTarget::AccountLabel,
                UiHit::AccountFieldLabel,
                &t("mail.wizard.name.label_placeholder"),
            );
            c.label(y, &t("mail.wizard.name.color"), 11.6, pal.text_sec, false);
            let palette = [pal.accent, pal.info, pal.warn, pal.ok, pal.err];
            let current = st.color.or_else(|| {
                let id = added.as_ref()?.id.as_str();
                accounts
                    .iter()
                    .position(|a| a.id == id)
                    .map(|i| i % palette.len())
            });
            let sw = 24.0 * s;
            for (i, col) in palette.iter().enumerate() {
                let r = UiRect::new(
                    c.x + 3.0 * s + i as f32 * (sw + 12.0 * s),
                    y + 24.0 * s,
                    sw,
                    sw,
                );
                if current == Some(i) {
                    c.canvas.fill_rounded_rect(
                        r.x - 3.5 * s,
                        r.y - 3.5 * s,
                        r.w + 7.0 * s,
                        r.h + 7.0 * s,
                        (sw + 7.0 * s) * 0.5,
                        *col,
                    );
                    c.canvas.fill_rounded_rect(
                        r.x - 1.5 * s,
                        r.y - 1.5 * s,
                        r.w + 3.0 * s,
                        r.h + 3.0 * s,
                        (sw + 3.0 * s) * 0.5,
                        pal.bg,
                    );
                }
                c.canvas
                    .fill_rounded_rect(r.x, r.y, r.w, r.h, sw * 0.5, *col);
                c.hits.push((r, UiHit::AccountColor(i)));
            }
        }
    }

    // Error, right above the footer
    if let Some(err) = st.error_msg.clone() {
        let ey = foot_y - 44.0 * s;
        c.canvas
            .fill_rounded_rect(c.x, ey, c.w, 36.0 * s, 7.0 * s, pal.err.with_alpha(30));
        // Two lines: these messages say what to check, and one line cut most of them off.
        let es = c.style(11.6, pal.err, false);
        let err = crate::ui::clip_label(&err);
        let (tw, two_lines) = ((c.w - 24.0 * s) as i32, (32.0 * s) as i32);
        let th = c
            .text
            .measure_wrapped_height(&err, tw, 1.3, es)
            .min(two_lines);
        c.text.draw_text_wrapped(
            c.canvas,
            &err,
            (c.x + 12.0 * s) as i32,
            (ey + (36.0 * s - th as f32) * 0.5) as i32,
            tw,
            two_lines,
            1.3,
            es,
        );
    }

    // Footer
    c.canvas
        .fill_rect(cx, foot_y, cw, 1.0, pal.border_soft.with_alpha(90));
    let by = foot_y + 14.0 * s;
    let bh = 34.0 * s;
    match st.step {
        WizardStep::Address => {
            let cancel = t("mail.wizard.address.cancel");
            let bw = c.button_width(&cancel);
            c.button(
                UiRect::new(c.x, by, bw, bh),
                &cancel,
                false,
                true,
                UiHit::AccountCancel,
            );
            let lbl = if st.detecting {
                t("mail.wizard.address.detecting")
            } else {
                t("mail.wizard.address.next")
            };
            let pw = c.button_width(&lbl).max(110.0 * s);
            c.button(
                UiRect::new(c.x + c.w - pw, by, pw, bh),
                &lbl,
                true,
                !st.detecting,
                UiHit::AccountWizardNext,
            );
        }
        WizardStep::SignIn => {
            let back = t("mail.wizard.sign_in.back");
            let bw = c.button_width(&back);
            c.button(
                UiRect::new(c.x, by, bw, bh),
                &back,
                false,
                true,
                UiHit::AccountWizardBack,
            );
            let switch = match st.tab {
                AccountModalTab::Exchange365 => t("mail.wizard.sign_in.use_imap"),
                AccountModalTab::Imap => t("mail.wizard.sign_in.use_m365"),
            };
            c.link(
                c.x + bw + 18.0 * s,
                by + 4.0 * s,
                &switch,
                UiHit::AccountSwitchKind,
            );
            if st.tab == AccountModalTab::Imap {
                let lbl = if st.busy {
                    t("mail.wizard.sign_in.connecting")
                } else {
                    t("mail.wizard.sign_in.connect")
                };
                let pw = c.button_width(&lbl).max(120.0 * s);
                c.button(
                    UiRect::new(c.x + c.w - pw, by, pw, bh),
                    &lbl,
                    true,
                    !st.busy,
                    UiHit::AccountSave,
                );
            }
        }
        WizardStep::Name => {
            let done = t("mail.wizard.name.done");
            let pw = c.button_width(&done).max(120.0 * s);
            c.button(
                UiRect::new(c.x + c.w - pw, by, pw, bh),
                &done,
                true,
                true,
                UiHit::AccountFinish,
            );
        }
    }
}

fn sign_in_subtitle(st: &AccountModalState) -> String {
    let d = st.discovery.as_ref();
    match st.tab {
        AccountModalTab::Exchange365 => {
            let p = d
                .filter(|d| d.kind == DiscoveredKind::Microsoft365)
                .and_then(|d| d.provider.clone())
                .unwrap_or_else(|| "Microsoft 365".into());
            tf("mail.wizard.sign_in.hosted_by", &[("provider", &p)])
        }
        AccountModalTab::Imap => match d {
            Some(d) if d.kind == DiscoveredKind::Imap && d.confident => match &d.provider {
                Some(p) => tf("mail.wizard.sign_in.hosted_by", &[("provider", p)]),
                None => tf(
                    "mail.wizard.sign_in.server_found",
                    &[("host", &d.imap_host)],
                ),
            },
            Some(_) | None => t("mail.wizard.sign_in.server_unsure"),
        },
    }
}

fn sign_in_microsoft(c: &mut W<'_, '_, '_>, st: &mut AccountModalState, mut y: f32) {
    let s = c.s;
    let waiting = st.busy && st.m365_prompt.is_none();
    let lbl = if waiting {
        t("mail.wizard.sign_in.ms_waiting")
    } else {
        t("mail.wizard.sign_in.ms_sign_in")
    };
    c.button(
        UiRect::new(c.x, y, c.w, 40.0 * s),
        &lbl,
        true,
        !st.busy,
        UiHit::AccountM365PkceLogin,
    );
    y += 50.0 * s;
    c.label(
        y,
        &t("mail.wizard.sign_in.ms_browser_note"),
        11.6,
        c.pal.text_muted,
        false,
    );
    y += 26.0 * s;
    c.link(
        c.x + 4.0 * s,
        y,
        &t("mail.wizard.sign_in.ms_device_code"),
        UiHit::AccountM365DeviceCodeLogin,
    );
    y += 34.0 * s;

    if let Some(prompt) = st.m365_prompt.clone() {
        let bh = 80.0 * s;
        c.canvas
            .fill_rounded_rect(c.x, y, c.w, bh, 8.0 * s, c.pal.surface);
        match &prompt.code {
            Some(code) => {
                c.label(
                    y + 10.0 * s,
                    &t("mail.wizard.sign_in.ms_enter_code"),
                    11.6,
                    c.pal.text_sec,
                    false,
                );
                let cs = TextStyle {
                    font_family: c.pal.mono_font,
                    monospace: true,
                    ..c.style(18.0, c.pal.text, true)
                };
                c.text.draw_text(
                    c.canvas,
                    code,
                    (c.x + 14.0 * s) as i32,
                    (y + 34.0 * s) as i32,
                    (c.w * 0.5) as i32,
                    (34.0 * s) as i32,
                    cs,
                );
                let copy = t("mail.wizard.sign_in.ms_copy");
                let open = t("mail.wizard.sign_in.ms_open_page");
                let bw = c.button_width(&copy);
                let ow = c.button_width(&open);
                let ry = y + 36.0 * s;
                c.button(
                    UiRect::new(c.x + c.w - 14.0 * s - ow, ry, ow, 30.0 * s),
                    &open,
                    false,
                    true,
                    UiHit::AccountM365OpenUrl,
                );
                c.button(
                    UiRect::new(c.x + c.w - 22.0 * s - ow - bw, ry, bw, 30.0 * s),
                    &copy,
                    false,
                    true,
                    UiHit::AccountM365CopyCode,
                );
            }
            None => {
                let ts = c.style(12.0, c.pal.text, false);
                c.text.draw_ellipsized(
                    c.canvas,
                    &t("mail.wizard.sign_in.ms_browser_open"),
                    (c.x + 14.0 * s) as i32,
                    (y + 8.0 * s) as i32,
                    (c.w - 28.0 * s) as i32,
                    (30.0 * s) as i32,
                    ts,
                );
                let again = t("mail.wizard.sign_in.ms_open_again");
                let ow = c.button_width(&again);
                c.button(
                    UiRect::new(c.x + 14.0 * s, y + 40.0 * s, ow, 30.0 * s),
                    &again,
                    false,
                    true,
                    UiHit::AccountM365OpenUrl,
                );
            }
        }
        y += bh + 12.0 * s;
    }

    let arrow = if st.advanced { "▾" } else { "▸" };
    c.link(
        c.x + 4.0 * s,
        y,
        &tf("mail.wizard.sign_in.ms_advanced", &[("arrow", arrow)]),
        UiHit::AccountToggleAdvanced,
    );
    y += 38.0 * s;
    if st.advanced {
        if !st.has_default_client_id {
            let ns = c.style(11.6, c.pal.warn, false);
            c.text.draw_text_wrapped(
                c.canvas,
                &t("mail.wizard.sign_in.ms_no_client_id"),
                c.x as i32,
                y as i32,
                c.w as i32,
                (40.0 * s) as i32,
                1.35,
                ns,
            );
            y += 44.0 * s;
        }
        y = c.field(
            y,
            &t("mail.wizard.sign_in.client_id"),
            &mut st.m365_client_id,
            FocusTarget::AccountM365ClientId,
            UiHit::AccountFieldM365ClientId,
            &if st.has_default_client_id {
                t("mail.wizard.sign_in.client_id_default")
            } else {
                "00000000-0000-0000-0000-000000000000".to_string()
            },
        );
        c.field(
            y,
            &t("mail.wizard.sign_in.tenant"),
            &mut st.m365_tenant_id,
            FocusTarget::AccountM365TenantId,
            UiHit::AccountFieldM365TenantId,
            &t("mail.wizard.sign_in.tenant_placeholder"),
        );
    }
}

fn sign_in_imap(c: &mut W<'_, '_, '_>, st: &mut AccountModalState, mut y: f32) {
    let s = c.s;
    y = c.field(
        y,
        &t("mail.wizard.sign_in.password"),
        &mut st.password,
        FocusTarget::AccountPassword,
        UiHit::AccountFieldPassword,
        &t("mail.wizard.sign_in.password_placeholder"),
    );
    if let Some(hint) = st.discovery.as_ref().and_then(|d| d.app_password_hint) {
        let hs = c.style(11.4, c.pal.warn, false);
        c.text.draw_ellipsized(
            c.canvas,
            hint,
            c.x as i32,
            (y - 6.0 * s) as i32,
            c.w as i32,
            (24.0 * s) as i32,
            hs,
        );
        y += 34.0 * s;
    }
    let arrow = if st.advanced { "▾" } else { "▸" };
    let servers = tf(
        "mail.wizard.sign_in.servers",
        &[
            ("arrow", arrow),
            ("imap", display_or(st.imap_host.text(), "IMAP")),
            ("smtp", display_or(st.smtp_host.text(), "SMTP")),
        ],
    );
    c.link(c.x + 4.0 * s, y, &servers, UiHit::AccountToggleAdvanced);
    y += 38.0 * s;
    if st.advanced {
        y = c.field(
            y,
            &t("mail.wizard.sign_in.imap_server"),
            &mut st.imap_host,
            FocusTarget::AccountImapHost,
            UiHit::AccountFieldImap,
            &t("mail.wizard.sign_in.imap_placeholder"),
        );
        c.field(
            y,
            &t("mail.wizard.sign_in.smtp_server"),
            &mut st.smtp_host,
            FocusTarget::AccountSmtpHost,
            UiHit::AccountFieldSmtp,
            &t("mail.wizard.sign_in.smtp_placeholder"),
        );
    }
}

fn display_or<'a>(v: &'a str, fallback: &'a str) -> &'a str {
    let v = v.trim();
    if v.is_empty() {
        fallback
    } else {
        v
    }
}

/// The name, colour and sender chosen at the end, applied to the new account.
pub fn finished_config(st: &AccountModalState, cfg: &AccountConfig) -> AccountConfig {
    let mut out = cfg.clone();
    let label = st.label.text().trim();
    if !label.is_empty() {
        out.name = label.to_string();
    }
    let me = st.name.text().trim();
    // The From name: what the user typed, else what Microsoft knows (the old `name`).
    let sender = if me.is_empty() { cfg.name.trim() } else { me };
    out.sender_name = (!sender.is_empty() && sender != out.name).then(|| sender.to_string());
    out.color = st
        .color
        .map(|i| crate::settings::ACCOUNT_COLOR_KEYS[i].to_string());
    out
}

/// A connection error in words the user can act on.
pub fn explain_error(err: &str, st: &AccountModalState) -> String {
    let lower = err.to_ascii_lowercase();
    let hint = st
        .discovery
        .as_ref()
        .and_then(|d| d.app_password_hint)
        .map(|h| format!(" {h}"))
        .unwrap_or_default();
    if lower.contains("authenticationfailed")
        || lower.contains("invalid credentials")
        || lower.contains("login failed")
        || lower.contains("authentication failed")
    {
        tf("mail.wizard.error.auth_failed", &[("hint", &hint)])
    } else if lower.contains("timed out") || lower.contains("timeout") {
        t("mail.wizard.error.timeout")
    } else if lower.contains("lookup")
        || lower.contains("resolve")
        || lower.contains("name or service not known")
    {
        t("mail.wizard.error.not_found")
    } else if lower.contains("certificate") || lower.contains("tls") {
        t("mail.wizard.error.tls")
    } else if lower.contains("connection refused") {
        t("mail.wizard.error.refused")
    } else {
        err.replace("backend error: ", "")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn labels_come_from_provider_or_domain() {
        let gmail = vexel_mail_core::discover::discover_known("a@gmail.com");
        assert_eq!(default_label("a@gmail.com", gmail.as_ref()), "Gmail");
        assert_eq!(default_label("jb@firma.example", None), "Firma");
        let m365 =
            vexel_mail_core::discover::classify_mx(
                &["firma-de.mail.protection.outlook.com".into()],
            );
        assert_eq!(default_label("jb@firma.example", m365.as_ref()), "Firma");
    }

    #[test]
    fn connection_errors_are_explained() {
        vexel_mail_core::i18n::set_locale("de");
        let mut st = AccountModalState::new();
        st.discovery = vexel_mail_core::discover::discover_known("a@gmail.com");
        let msg = explain_error(
            "Verbindung fehlgeschlagen: backend error: IMAP login failed: No Response: \
             [AUTHENTICATIONFAILED] Invalid credentials (Failure)",
            &st,
        );
        assert!(msg.starts_with("Anmeldung abgelehnt"));
        assert!(msg.contains("App-Passwort"));
        assert_eq!(explain_error("backend error: foo", &st), "foo");
    }
}
