//! A window frame of the app's own, for compositors that draw none.
//!
//! VEXEL Mail asks the compositor for server-side decorations (xdg-decoration). GNOME's
//! Mutter does not offer them, and the window then had no title bar: it could not be moved,
//! resized or closed with the mouse. Where the compositor leaves the decoration to the
//! client, the window gets a plain title strip above its content (drag to move, double click
//! to maximize, right click for the window menu, buttons to minimize, maximize and close)
//! and can be resized at its edges. With server-side decorations nothing of this is active.
//!
//! The strip is part of the window's one surface: the content is drawn below it, and the
//! pointer positions the views see are counted from the strip's lower edge.

use smithay_client_toolkit::reexports::csd_frame::WindowManagerCapabilities;
use smithay_client_toolkit::reexports::protocols::xdg::shell::client::xdg_toplevel::ResizeEdge;
use smithay_client_toolkit::seat::pointer::CursorIcon;
use smithay_client_toolkit::shell::xdg::window::{DecorationMode, WindowConfigure};
use vexel_protocol::Theme;
use vexel_ui::{ui_layout_scale, Canvas, Color, TextEngine, TextStyle, UiRect};

use crate::ui::clip_label;

/// Height of the title strip in logical pixels.
const TITLE_H: u32 = 32;
/// Width of the resize zone along the window's edges, and how far a corner reaches along
/// them (logical pixels).
const EDGE: f64 = 5.0;
const CORNER: f64 = 16.0;
/// Window buttons: size, gap between them and distance from the right edge (logical pixels).
const BUTTON_W: f32 = 30.0;
const BUTTON_H: f32 = 22.0;
const BUTTON_GAP: f32 = 2.0;
const BUTTON_PAD: f32 = 8.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FrameButton {
    Minimize,
    Maximize,
    Close,
}

/// What of the frame lies at a point of the window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FrameZone {
    Resize(ResizeEdge),
    Button(FrameButton),
    /// The title strip outside its buttons.
    Title,
}

impl FrameZone {
    /// The pointer shape that says what a press here does.
    pub(crate) fn cursor(self) -> CursorIcon {
        match self {
            Self::Resize(ResizeEdge::Top) => CursorIcon::NResize,
            Self::Resize(ResizeEdge::Bottom) => CursorIcon::SResize,
            Self::Resize(ResizeEdge::Left) => CursorIcon::WResize,
            Self::Resize(ResizeEdge::Right) => CursorIcon::EResize,
            Self::Resize(ResizeEdge::TopLeft) => CursorIcon::NwResize,
            Self::Resize(ResizeEdge::TopRight) => CursorIcon::NeResize,
            Self::Resize(ResizeEdge::BottomLeft) => CursorIcon::SwResize,
            Self::Resize(ResizeEdge::BottomRight) => CursorIcon::SeResize,
            _ => CursorIcon::Default,
        }
    }
}

/// The frame's state, from the compositor's configure events and the pointer.
pub(crate) struct WindowFrame {
    /// The compositor leaves the decoration to the client.
    client_side: bool,
    maximized: bool,
    fullscreen: bool,
    tiled: bool,
    /// The window has the keyboard focus (decides the strip's colours).
    activated: bool,
    can_minimize: bool,
    can_maximize: bool,
    /// Zone under the pointer.
    pub(crate) hover: Option<FrameZone>,
    /// Button the left mouse button went down on; it acts when released there.
    pub(crate) pressed: Option<FrameButton>,
    /// Pointer shape set last (`None`: not since the pointer came in).
    pub(crate) cursor: Option<CursorIcon>,
    canvas: Option<Canvas>,
}

impl WindowFrame {
    pub(crate) fn new() -> Self {
        Self {
            client_side: false,
            maximized: false,
            fullscreen: false,
            tiled: false,
            activated: true,
            can_minimize: true,
            can_maximize: true,
            hover: None,
            pressed: None,
            cursor: None,
            canvas: None,
        }
    }

    /// Takes over what a configure event says.
    pub(crate) fn configure(&mut self, configure: &WindowConfigure) {
        self.client_side = configure.decoration_mode == DecorationMode::Client;
        self.maximized = configure.is_maximized();
        self.fullscreen = configure.is_fullscreen();
        self.tiled = configure.is_tiled();
        self.activated = configure.is_activated();
        // Compositors that do not say what they can do (xdg-shell before version 5) can do
        // everything.
        let caps = configure.capabilities;
        self.can_minimize = caps.is_empty() || caps.contains(WindowManagerCapabilities::MINIMIZE);
        self.can_maximize = caps.is_empty() || caps.contains(WindowManagerCapabilities::MAXIMIZE);
    }

    /// The window draws its own frame (and is not full screen, where there is none).
    pub(crate) fn shown(&self) -> bool {
        self.client_side && !self.fullscreen
    }

    pub(crate) fn is_maximized(&self) -> bool {
        self.maximized
    }

    /// The compositor can maximize the window (a double click on the title strip asks it to).
    pub(crate) fn can_maximize(&self) -> bool {
        self.can_maximize
    }

    /// Height of the title strip in logical pixels; 0 without a frame of our own.
    pub(crate) fn title_height(&self) -> u32 {
        if self.shown() {
            TITLE_H
        } else {
            0
        }
    }

    /// The window buttons the compositor can act on, right to left: `(button, x, y, w, h)` in
    /// logical pixels for a window `width` wide.
    fn buttons(&self, width: f32) -> Vec<(FrameButton, UiRect)> {
        let mut out = Vec::with_capacity(3);
        let mut x = width - BUTTON_PAD - BUTTON_W;
        let y = (TITLE_H as f32 - BUTTON_H) * 0.5;
        for (button, offered) in [
            (FrameButton::Close, true),
            (FrameButton::Maximize, self.can_maximize),
            (FrameButton::Minimize, self.can_minimize),
        ] {
            if offered {
                out.push((button, UiRect::new(x, y, BUTTON_W, BUTTON_H)));
                x -= BUTTON_W + BUTTON_GAP;
            }
        }
        out
    }

    /// What of the frame lies at `(x, y)` (logical pixels) of a window `width`×`height`
    /// large, title strip included. `None`: the content, or no frame of our own.
    pub(crate) fn zone_at(&self, x: f64, y: f64, width: u32, height: u32) -> Option<FrameZone> {
        if !self.shown() {
            return None;
        }
        let (w, h) = (f64::from(width), f64::from(height));
        if x < 0.0 || y < 0.0 || x >= w || y >= h {
            return None;
        }
        // A maximized or tiled window has its edges at the screen's.
        if !self.maximized && !self.tiled {
            let near_left = x < EDGE || (x < CORNER && (y < EDGE || y >= h - EDGE));
            let near_right = x >= w - EDGE || (x >= w - CORNER && (y < EDGE || y >= h - EDGE));
            let near_top = y < EDGE || (y < CORNER && (x < EDGE || x >= w - EDGE));
            let near_bottom = y >= h - EDGE || (y >= h - CORNER && (x < EDGE || x >= w - EDGE));
            let edge = match (near_left, near_right, near_top, near_bottom) {
                (true, _, true, _) => Some(ResizeEdge::TopLeft),
                (_, true, true, _) => Some(ResizeEdge::TopRight),
                (true, _, _, true) => Some(ResizeEdge::BottomLeft),
                (_, true, _, true) => Some(ResizeEdge::BottomRight),
                (true, ..) => Some(ResizeEdge::Left),
                (_, true, ..) => Some(ResizeEdge::Right),
                (_, _, true, _) => Some(ResizeEdge::Top),
                (_, _, _, true) => Some(ResizeEdge::Bottom),
                _ => None,
            };
            if let Some(edge) = edge {
                return Some(FrameZone::Resize(edge));
            }
        }
        if y >= f64::from(TITLE_H) {
            return None;
        }
        let button = self
            .buttons(width as f32)
            .into_iter()
            // The buttons take the strip's whole height, and "close" what is left to its
            // right: no dead rows, and the corner of a maximized window closes it.
            .find(|(b, r)| {
                (x as f32) >= r.x && ((x as f32) < r.x + r.w || *b == FrameButton::Close)
            })
            .map(|(b, _)| b);
        Some(button.map_or(FrameZone::Title, FrameZone::Button))
    }

    /// Draws the title strip for a window `width` logical pixels wide at `buf_scale` buffer
    /// pixels per logical one, `height_px` buffer rows high. Returns the pixels, which stay
    /// valid until the next call.
    pub(crate) fn render(
        &mut self,
        text: &mut TextEngine,
        theme: &Theme,
        title: &str,
        width_px: u32,
        height_px: u32,
        buf_scale: f32,
    ) -> Option<&Canvas> {
        if self
            .canvas
            .as_ref()
            .is_none_or(|c| c.width() != width_px || c.height() != height_px)
        {
            self.canvas = Canvas::new(width_px.max(1), height_px.max(1));
        }
        let hover = self.hover;
        let pressed = self.pressed;
        let buttons = self.buttons(width_px as f32 / buf_scale);
        let (activated, maximized) = (self.activated, self.maximized);
        let canvas = self.canvas.as_mut()?;

        let c_bar = Color::from_hex_or(
            if activated {
                &theme.colors.titlebar
            } else {
                &theme.colors.titlebar_inactive
            },
            Color::rgba(41, 44, 60, 255),
        );
        let c_border = Color::from_hex_or(&theme.colors.border, Color::rgba(81, 87, 109, 255));
        let c_text =
            Color::from_hex_or(&theme.colors.text_primary, Color::rgba(198, 208, 245, 255));
        let c_text_sec = Color::from_hex_or(
            &theme.colors.text_secondary,
            Color::rgba(181, 189, 227, 255),
        );
        let c_text_muted =
            Color::from_hex_or(&theme.colors.text_muted, Color::rgba(140, 148, 181, 255));
        let c_err = Color::from_hex_or(&theme.colors.err, Color::rgba(242, 143, 145, 255));
        let c_on_err = Color::from_hex_or(&theme.colors.accent_text, Color::rgba(35, 38, 52, 255));

        let (w, h) = (width_px as f32, height_px as f32);
        let bs = buf_scale;
        let s = ui_layout_scale(bs);
        canvas.clear(c_bar);
        canvas.fill_rect(0.0, h - 1.0, w, 1.0, c_border.with_alpha(120));

        let buttons_left = buttons.iter().map(|(_, r)| r.x).fold(w / bs, f32::min);
        let title_x = (12.0 * bs).round();
        text.draw_text_ellipsized(
            canvas,
            &clip_label(title),
            title_x as i32,
            0,
            (buttons_left * bs - title_x - 8.0 * bs).max(1.0) as i32,
            h as i32,
            TextStyle {
                font_family: Some(theme.typography.ui_font.as_str()),
                size: 10.6 * s,
                bold: activated,
                color: if activated { c_text_sec } else { c_text_muted },
                ..TextStyle::default()
            },
        );

        for (button, r) in buttons {
            let r = UiRect::new(
                (r.x * bs).round(),
                (r.y * bs).round(),
                (r.w * bs).round(),
                (r.h * bs).round(),
            );
            let hovered = hover == Some(FrameZone::Button(button));
            let down = hovered && pressed == Some(button);
            let close = button == FrameButton::Close;
            if hovered {
                let bg = match (close, down) {
                    (true, true) => c_err.with_alpha(200),
                    (true, false) => c_err,
                    (false, true) => c_text.with_alpha(40),
                    (false, false) => c_text.with_alpha(22),
                };
                canvas.fill_rounded_rect(r.x, r.y, r.w, r.h, 5.0 * bs, bg);
            }
            let ink = match (hovered, close, activated) {
                (true, true, _) => c_on_err,
                (true, false, _) => c_text,
                (false, _, true) => c_text_sec,
                (false, _, false) => c_text_muted,
            };
            let (cx, cy) = ((r.x + r.w * 0.5).round(), (r.y + r.h * 0.5).round());
            let half = (4.5 * bs).round();
            let stroke = (1.3 * bs).max(1.0);
            match button {
                FrameButton::Minimize => {
                    canvas.fill_rect(cx - half, cy + half - stroke, half * 2.0, stroke, ink);
                }
                FrameButton::Maximize if maximized => {
                    // Two windows, one behind the other: back to the size before.
                    let d = (2.0 * bs).round();
                    let side = half * 2.0 - d;
                    canvas.stroke_rounded_rect(
                        cx - half + d,
                        cy - half,
                        side,
                        side,
                        1.5 * bs,
                        stroke,
                        ink,
                    );
                    canvas.fill_rect(cx - half, cy - half + d, side, side, c_bar);
                    if hovered {
                        canvas.fill_rect(
                            cx - half,
                            cy - half + d,
                            side,
                            side,
                            c_text.with_alpha(22),
                        );
                    }
                    canvas.stroke_rounded_rect(
                        cx - half,
                        cy - half + d,
                        side,
                        side,
                        1.5 * bs,
                        stroke,
                        ink,
                    );
                }
                FrameButton::Maximize => {
                    canvas.stroke_rounded_rect(
                        cx - half,
                        cy - half,
                        half * 2.0,
                        half * 2.0,
                        1.5 * bs,
                        stroke,
                        ink,
                    );
                }
                FrameButton::Close => {
                    canvas.draw_line_aa(cx - half, cy - half, cx + half, cy + half, stroke, ink);
                    canvas.draw_line_aa(cx - half, cy + half, cx + half, cy - half, stroke, ink);
                }
            }
        }
        self.canvas.as_ref()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn client_side() -> WindowFrame {
        let mut frame = WindowFrame::new();
        frame.client_side = true;
        frame
    }

    #[test]
    fn no_frame_with_server_side_decorations_or_full_screen() {
        let mut frame = WindowFrame::new();
        assert_eq!(frame.title_height(), 0);
        assert_eq!(frame.zone_at(2.0, 2.0, 900, 600), None);
        assert_eq!(frame.zone_at(880.0, 10.0, 900, 600), None);

        frame.client_side = true;
        assert_eq!(frame.title_height(), TITLE_H);
        frame.fullscreen = true;
        assert_eq!(frame.title_height(), 0);
        assert_eq!(frame.zone_at(880.0, 10.0, 900, 600), None);
    }

    #[test]
    fn title_strip_buttons_and_content() {
        let frame = client_side();
        let at = |x, y| frame.zone_at(x, y, 900, 600);
        assert_eq!(at(300.0, 16.0), Some(FrameZone::Title));
        assert_eq!(at(876.0, 16.0), Some(FrameZone::Button(FrameButton::Close)));
        assert_eq!(
            at(845.0, 16.0),
            Some(FrameZone::Button(FrameButton::Maximize))
        );
        assert_eq!(
            at(813.0, 16.0),
            Some(FrameZone::Button(FrameButton::Minimize))
        );
        // Below the strip the content has the pointer, outside the window nobody.
        assert_eq!(at(300.0, 32.0), None);
        assert_eq!(at(300.0, 300.0), None);
        assert_eq!(at(900.0, 16.0), None);
        assert_eq!(at(-1.0, 16.0), None);
    }

    #[test]
    fn buttons_the_compositor_cannot_act_on_are_left_out() {
        let mut frame = client_side();
        frame.can_maximize = false;
        frame.can_minimize = false;
        assert_eq!(
            frame.zone_at(876.0, 16.0, 900, 600),
            Some(FrameZone::Button(FrameButton::Close))
        );
        assert_eq!(frame.zone_at(845.0, 16.0, 900, 600), Some(FrameZone::Title));
    }

    #[test]
    fn edges_and_corners_resize_unless_maximized_or_tiled() {
        let mut frame = client_side();
        let edge = |frame: &WindowFrame, x, y| match frame.zone_at(x, y, 900, 600) {
            Some(FrameZone::Resize(edge)) => Some(edge),
            _ => None,
        };
        assert_eq!(edge(&frame, 450.0, 1.0), Some(ResizeEdge::Top));
        assert_eq!(edge(&frame, 450.0, 598.0), Some(ResizeEdge::Bottom));
        assert_eq!(edge(&frame, 1.0, 300.0), Some(ResizeEdge::Left));
        assert_eq!(edge(&frame, 898.0, 300.0), Some(ResizeEdge::Right));
        assert_eq!(edge(&frame, 2.0, 2.0), Some(ResizeEdge::TopLeft));
        assert_eq!(edge(&frame, 890.0, 2.0), Some(ResizeEdge::TopRight));
        assert_eq!(edge(&frame, 898.0, 12.0), Some(ResizeEdge::TopRight));
        assert_eq!(edge(&frame, 10.0, 598.0), Some(ResizeEdge::BottomLeft));
        assert_eq!(edge(&frame, 898.0, 590.0), Some(ResizeEdge::BottomRight));
        // Just inside the edge zone the close button is a button again.
        assert_eq!(edge(&frame, 876.0, 6.0), None);
        assert_eq!(edge(&frame, 450.0, 300.0), None);

        frame.maximized = true;
        assert_eq!(edge(&frame, 450.0, 1.0), None);
        // The top right corner of a maximized window closes it.
        assert_eq!(
            frame.zone_at(899.0, 0.0, 900, 600),
            Some(FrameZone::Button(FrameButton::Close))
        );
        frame.maximized = false;
        frame.tiled = true;
        assert_eq!(edge(&frame, 1.0, 300.0), None);
    }

    #[test]
    fn draws_the_strip_at_buffer_size() {
        let mut frame = client_side();
        frame.hover = Some(FrameZone::Button(FrameButton::Close));
        let mut text = TextEngine::new();
        let theme = crate::theme::default_fallback_theme();
        let strip = frame
            .render(&mut text, &theme, "VEXEL Mail — Posteingang", 1350, 48, 1.5)
            .unwrap();
        assert_eq!((strip.width(), strip.height()), (1350, 48));
        // The hovered close button is filled in the error colour, right at the end.
        let px = |x: usize, y: usize| {
            let i = (y * 1350 + x) * 4;
            let b = strip.as_rgba_bytes();
            (b[i], b[i + 1], b[i + 2])
        };
        assert_ne!(px(1350 - 20, 14), px(400, 44));
        frame.hover = None;
        let strip = frame
            .render(&mut text, &theme, "VEXEL Mail", 1350, 48, 1.5)
            .unwrap();
        let b = strip.as_rgba_bytes();
        let at = |x: usize, y: usize| {
            let i = (y * 1350 + x) * 4;
            (b[i], b[i + 1], b[i + 2])
        };
        assert_eq!(at(1350 - 20, 14), at(700, 14));
    }
}
