use vexel_protocol::Theme;

const THEME_FRAPPE: &str = include_str!("../../../themes/catppuccin-frappe.toml");
const THEME_MACCHIATO: &str = include_str!("../../../themes/catppuccin-macchiato.toml");
const THEME_MOCHA: &str = include_str!("../../../themes/catppuccin-mocha.toml");
const THEME_LATTE: &str = include_str!("../../../themes/catppuccin-latte.toml");

pub const BUILTIN_THEME_IDS: &[&str] = &["frappe", "macchiato", "mocha", "latte"];

pub fn load_builtin_theme(id: &str) -> Option<Theme> {
    let raw = match id.trim().to_ascii_lowercase().as_str() {
        "frappe" | "catppuccin-frappe" => THEME_FRAPPE,
        "macchiato" | "catppuccin-macchiato" => THEME_MACCHIATO,
        "mocha" | "catppuccin-mocha" => THEME_MOCHA,
        "latte" | "catppuccin-latte" => THEME_LATTE,
        _ => return None,
    };
    Theme::from_toml_str(raw).ok()
}

/// Takes over the language set in the VEXEL settings; true if it is another one than before.
/// Without VEXEL's window manager nothing changes.
pub fn follow_desktop_language() -> bool {
    use vexel_mail_core::i18n::{current_locale, set_locale};
    let before = current_locale();
    match vexel_ui::query_wm_locale() {
        Some(wm) if wm.active != before => set_locale(&wm.active) != before,
        _ => false,
    }
}

pub fn default_fallback_theme() -> Theme {
    load_builtin_theme("frappe").expect("embedded catppuccin-frappe theme must parse")
}

/// Resolves the initial theme:
/// 1. Explicit CLI `--theme` override
/// 2. Colour scheme chosen in the settings (config `theme`)
/// 3. Live VEXEL DE compositor theme via IPC (when running under `vexel-wm`)
/// 4. Embedded Catppuccin Frappé fallback (standalone on any Wayland compositor)
///
/// The second value says whether the theme follows VEXEL DE.
pub fn resolve_initial_theme(
    cli_override: Option<&str>,
    cfg_override: Option<&str>,
) -> (Theme, bool) {
    for id in [cli_override, cfg_override].into_iter().flatten() {
        if let Some(t) = load_builtin_theme(id) {
            return (t, false);
        }
    }
    if let Some(wm_theme) = vexel_ui::query_wm_theme() {
        return (wm_theme, true);
    }
    (default_fallback_theme(), false)
}

/// Short id of a built-in theme (`catppuccin-latte` → `latte`).
pub fn short_theme_id(id: &str) -> &str {
    id.strip_prefix("catppuccin-").unwrap_or(id)
}

/// Display name of a built-in theme (`Catppuccin Frappé` → `Frappé`).
pub fn short_theme_name(name: &str) -> &str {
    name.strip_prefix("Catppuccin ").unwrap_or(name)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn all_embedded_catppuccin_themes_parse() {
        for &id in BUILTIN_THEME_IDS {
            let t = load_builtin_theme(id).expect("embedded theme must parse");
            assert!(t.meta.id.contains(id));
            assert_eq!(short_theme_id(&t.meta.id), id);
        }
        assert_eq!(
            short_theme_name(&load_builtin_theme("latte").unwrap().meta.name),
            "Latte"
        );
    }
}
