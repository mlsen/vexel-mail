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

pub fn default_fallback_theme() -> Theme {
    load_builtin_theme("frappe").expect("embedded catppuccin-frappe theme must parse")
}

/// Resolves the initial theme:
/// 1. Explicit CLI `--theme` override
/// 2. Live VEXEL DE compositor theme via IPC (when running under `vexel-wm`)
/// 3. User config `~/.config/vexel-mail/config.toml` theme override
/// 4. Embedded Catppuccin Frappé fallback (standalone on any Wayland compositor)
pub fn resolve_initial_theme(
    cli_override: Option<&str>,
    cfg_override: Option<&str>,
) -> (Theme, bool) {
    if let Some(id) = cli_override {
        if let Some(t) = load_builtin_theme(id) {
            return (t, false);
        }
    }
    if let Some(wm_theme) = vexel_ui::query_wm_theme() {
        return (wm_theme, true);
    }
    if let Some(id) = cfg_override {
        if let Some(t) = load_builtin_theme(id) {
            return (t, false);
        }
    }
    (default_fallback_theme(), false)
}

/// Whether cycling on from this theme wraps around to the first one.
pub fn is_last_builtin_theme(current_id: &str) -> bool {
    let short = current_id.strip_prefix("catppuccin-").unwrap_or(current_id);
    BUILTIN_THEME_IDS.last() == Some(&short)
}

pub fn next_builtin_theme(current_id: &str) -> Theme {
    let short = current_id.strip_prefix("catppuccin-").unwrap_or(current_id);
    let idx = BUILTIN_THEME_IDS
        .iter()
        .position(|&t| t == short)
        .map(|i| (i + 1) % BUILTIN_THEME_IDS.len())
        .unwrap_or(0);
    load_builtin_theme(BUILTIN_THEME_IDS[idx]).unwrap_or_else(default_fallback_theme)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn all_embedded_catppuccin_themes_parse_and_cycle() {
        for &id in BUILTIN_THEME_IDS {
            let t = load_builtin_theme(id).expect("embedded theme must parse");
            assert!(t.meta.id.contains(id));
        }
        let next = next_builtin_theme("catppuccin-frappe");
        assert_eq!(next.meta.id, "catppuccin-macchiato");
        assert!(is_last_builtin_theme("catppuccin-latte"));
        assert!(!is_last_builtin_theme("catppuccin-frappe"));
        let wrapped = next_builtin_theme("catppuccin-latte");
        assert_eq!(wrapped.meta.id, "catppuccin-frappe");
    }
}
