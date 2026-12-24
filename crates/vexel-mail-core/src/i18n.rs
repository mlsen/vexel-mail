//! Translations: VEXEL Mail's own catalogs (`locales/<code>/<area>.toml`, every key under
//! `[mail.<area>]`) laid over the desktop's via `vexel-i18n`, so the app follows the desktop's
//! language (`VEXEL_LOCALE` → `vexel.kdl` → `LC_ALL`/`LC_MESSAGES`/`LANG`) and its date formats.
//!
//! Use `t("mail.area.key")`, `tf` for `{placeholders}` and `tn`/`tnf` for counts (`.one` /
//! `.other`, optional `.zero`). Keys are written out literally so the tests below can check that
//! every key the code uses exists in every language.

use std::sync::Once;

macro_rules! catalogs {
    ($($code:literal => [$($area:literal),* $(,)?]),* $(,)?) => {
        &[$($(($code, include_str!(concat!("../../../locales/", $code, "/", $area, ".toml"))),)*)*]
    };
}

/// Every catalog fragment, per language. A new area needs an entry for each language.
const CATALOGS: &[(&str, &str)] = catalogs! {
    "en" => ["common", "core", "app", "ui", "views", "settings", "wizard", "worker"],
    "de" => ["common", "core", "app", "ui", "views", "settings", "wizard", "worker"],
};

static INIT: Once = Once::new();

fn ensure() {
    INIT.call_once(|| {
        vexel_i18n::add_app_catalogs(CATALOGS);
        // Unit tests of this crate check German texts: don't depend on the machine's locale.
        if cfg!(test) {
            vexel_i18n::set_locale("de");
        }
    });
}

/// Switches the language at runtime (`"de"`, `"en"`, `"auto"`, …) and returns the code in use.
/// Tests of other crates that check texts call `set_locale("de")` first.
pub fn set_locale(spec: &str) -> String {
    ensure();
    vexel_i18n::set_locale(spec)
}

/// The language in use, e.g. `"de"` or `"en"`.
pub fn current_locale() -> String {
    ensure();
    vexel_i18n::current_locale()
}

/// Whether there are translations for a language (`"de"`); without, the texts are English.
pub fn is_translated(language: &str) -> bool {
    CATALOGS.iter().any(|(code, _)| *code == language)
}

/// The translated text for `key`; the English one if the language lacks it, else the key.
pub fn t(key: &str) -> String {
    ensure();
    vexel_i18n::t(key)
}

/// `t` with `{name}` placeholders filled in.
pub fn tf(key: &str, args: &[(&str, &str)]) -> String {
    ensure();
    vexel_i18n::tf(key, args)
}

/// Text for a count: `key.zero` (if there is one and `count` is 0), `key.one` or `key.other`,
/// with `{count}` filled in.
pub fn tn(key: &str, count: usize) -> String {
    ensure();
    vexel_i18n::tn(key, count)
}

/// `tn` with further `{name}` placeholders.
pub fn tnf(key: &str, count: usize, args: &[(&str, &str)]) -> String {
    ensure();
    vexel_i18n::tnf(key, count, args)
}

/// Date as the language writes it, e.g. `19.12.2026` or `2026-12-19`.
pub fn format_date(year: i32, month: u32, day: u32) -> String {
    ensure();
    vexel_i18n::format_date(year, month, day)
}

/// Long date, e.g. `Samstag, 19. Dezember 2026` (`weekday_mon0`: 0 = Monday).
pub fn format_long_date(year: i32, month: u32, day: u32, weekday_mon0: u32) -> String {
    ensure();
    vexel_i18n::format_long_date(year, month, day, weekday_mon0)
}

/// Time of day in the language's clock (24 h or AM/PM).
pub fn format_time(hour: u32, minute: u32) -> String {
    ensure();
    vexel_i18n::format_time(hour, minute)
}

/// Full weekday name (`weekday_mon0`: 0 = Monday).
pub fn weekday_name(weekday_mon0: u32) -> String {
    ensure();
    vexel_i18n::weekday_name(weekday_mon0)
}

/// Short weekday name, e.g. `Mo` / `Mo` (`weekday_mon0`: 0 = Monday).
pub fn weekday_short(weekday_mon0: u32) -> String {
    ensure();
    vexel_i18n::weekday_short(weekday_mon0)
}

/// Full month name (`month` in `1..=12`).
pub fn month_name(month: u32) -> String {
    ensure();
    vexel_i18n::month_name(month)
}

/// Short month name (`month` in `1..=12`).
pub fn month_short(month: u32) -> String {
    ensure();
    vexel_i18n::month_short(month)
}

/// First day of the week in the language's calendars (0 = Monday, 6 = Sunday).
pub fn first_day_of_week() -> u8 {
    ensure();
    vexel_i18n::first_day_of_week()
}

/// Decimal number with the language's separator, e.g. `1,5`.
pub fn format_decimal(value: f64, decimals: usize) -> String {
    ensure();
    vexel_i18n::format_decimal(value, decimals)
}

/// Size in bytes as the language writes it, e.g. `1,5 MB`.
pub fn format_bytes(bytes: u64) -> String {
    ensure();
    vexel_i18n::format_bytes(bytes)
}

#[cfg(test)]
mod tests {
    use super::CATALOGS;
    use std::collections::{BTreeMap, BTreeSet};
    use std::path::Path;

    /// All keys with their text, per language.
    fn catalogs() -> BTreeMap<&'static str, BTreeMap<String, String>> {
        let mut out: BTreeMap<&str, BTreeMap<String, String>> = BTreeMap::new();
        for &(code, raw) in CATALOGS {
            // A whole document: toml 1 parses `str` into `Value` as a single value only.
            let table: toml::Table = toml::from_str(raw)
                .unwrap_or_else(|e| panic!("a {code} catalog does not parse: {e}"));
            assert!(!table.contains_key("meta"), "app catalogs bring no [meta]");
            for (k, v) in &table {
                assert_eq!(k, "mail", "every key lives under [mail.…] ({code}: {k})");
                flatten(k, v, out.entry(code).or_default());
            }
        }
        out
    }

    fn flatten(prefix: &str, value: &toml::Value, out: &mut BTreeMap<String, String>) {
        match value {
            toml::Value::String(s) => {
                assert!(
                    out.insert(prefix.to_string(), s.clone()).is_none(),
                    "{prefix} is defined twice"
                );
            }
            toml::Value::Table(tbl) => {
                for (k, v) in tbl {
                    flatten(&format!("{prefix}.{k}"), v, out);
                }
            }
            other => panic!("{prefix}: only strings and tables, not {other:?}"),
        }
    }

    fn placeholders(s: &str) -> BTreeSet<String> {
        let mut set = BTreeSet::new();
        let mut rest = s;
        while let Some(start) = rest.find('{') {
            let after = &rest[start + 1..];
            let Some(end) = after.find('}') else { break };
            set.insert(after[..end].to_string());
            rest = &after[end + 1..];
        }
        set
    }

    #[test]
    fn languages_have_the_same_keys_and_placeholders() {
        let cats = catalogs();
        let en = &cats["en"];
        for (code, cat) in &cats {
            let missing: Vec<_> = en.keys().filter(|k| !cat.contains_key(*k)).collect();
            let extra: Vec<_> = cat.keys().filter(|k| !en.contains_key(*k)).collect();
            assert!(missing.is_empty(), "{code} lacks {missing:?}");
            assert!(extra.is_empty(), "{code} has keys English lacks: {extra:?}");
            for (key, text) in cat {
                if key.contains(".date.pattern.") {
                    continue; // a date pattern picks the parts its language writes
                }
                assert_eq!(
                    placeholders(text),
                    placeholders(&en[key]),
                    "{code}: placeholders of {key} differ from English"
                );
            }
        }
    }

    fn collect_rs_files(dir: &Path, out: &mut Vec<std::path::PathBuf>) {
        for entry in std::fs::read_dir(dir).expect("src dir") {
            let path = entry.expect("entry").path();
            if path.is_dir() {
                collect_rs_files(&path, out);
            } else if path.extension().and_then(|e| e.to_str()) == Some("rs") {
                out.push(path);
            }
        }
    }

    /// Every `t("mail.…")`, `tf`, `tn` and `tnf` in the sources names a key that exists.
    #[test]
    fn every_key_the_code_uses_exists() {
        let cats = catalogs();
        let en = &cats["en"];
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
        let mut missing = Vec::new();
        let mut used = 0usize;
        let mut files = Vec::new();
        for krate in ["vexel-mail-core", "vexel-mail"] {
            collect_rs_files(&root.join(krate).join("src"), &mut files);
        }
        for path in files {
            if path.ends_with("vexel-mail-core/src/i18n.rs") {
                continue; // this file only names example keys
            }
            let src = std::fs::read_to_string(&path).expect("source");
            for (func, key) in used_keys(&src) {
                used += 1;
                let ok = if func.starts_with("tn") {
                    en.contains_key(&format!("{key}.other"))
                        && en.contains_key(&format!("{key}.one"))
                } else {
                    en.contains_key(&key)
                };
                if !ok {
                    missing.push(format!("{}: {func}(\"{key}\")", path.display()));
                }
            }
        }
        assert!(used > 0, "found no key in the sources");
        assert!(
            missing.is_empty(),
            "keys missing in the catalogs:\n{}",
            missing.join("\n")
        );
    }

    /// `(function, key)` for each `t("mail.…"`, `tf(`, `tn(`, `tnf(` call in `src`.
    fn used_keys(src: &str) -> Vec<(String, String)> {
        let mut out = Vec::new();
        for func in ["tnf", "tn", "tf", "t"] {
            let needle = format!("{func}(\"mail.");
            let mut from = 0;
            while let Some(pos) = src[from..].find(&needle) {
                let at = from + pos;
                from = at + needle.len();
                let before = src[..at].chars().next_back();
                if before.is_some_and(|c| c.is_alphanumeric() || c == '_') {
                    continue; // e.g. `post(` or `format(`: not one of ours
                }
                let key_start = at + func.len() + 2;
                let Some(len) = src[key_start..].find('"') else {
                    continue;
                };
                out.push((
                    func.to_string(),
                    src[key_start..key_start + len].to_string(),
                ));
            }
        }
        out
    }
}
