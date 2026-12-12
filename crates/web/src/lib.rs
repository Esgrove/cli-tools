//! Shared web theme stylesheet, dark-mode bootstrap script, and inline SVG chart primitives.
//!
//! Used by `cli-tools` tools that render HTML reports or local web interfaces
//! so they share one cohesive light and dark design system without duplicating CSS or SVG helpers.

pub mod charts;
pub mod palette;

pub use palette::{DARK_PALETTE, LIGHT_PALETTE, Palette, RgbColor};

/// Shared light and dark CSS tokens and base component styles built from `crates/web/theme/`.
pub const THEME_CSS: &str = include_str!("../assets/theme.css");

/// Return an inline script body that applies the saved or preferred dark theme before first paint.
///
/// The `storage_key` is escaped as a JavaScript string literal so arbitrary keys stay safe inside `<script>`.
#[must_use]
pub fn theme_bootstrap_script(storage_key: &str) -> String {
    let escaped_key = escape_js_string(storage_key);
    format!(
        r#"(function () {{
  var saved = null;
  try {{ saved = localStorage.getItem("{escaped_key}"); }} catch (error) {{}}
  var prefersDark = window.matchMedia && window.matchMedia("(prefers-color-scheme: dark)").matches;
  if (saved === "dark" || (!saved && prefersDark)) {{
    document.documentElement.classList.add("dark");
  }}
}})();"#
    )
}

/// Escape characters that could terminate or alter a double-quoted JavaScript string literal.
fn escape_js_string(value: &str) -> String {
    let mut escaped = String::with_capacity(value.len());
    for character in value.chars() {
        match character {
            '\\' => escaped.push_str("\\\\"),
            '"' => escaped.push_str("\\\""),
            '\n' => escaped.push_str("\\n"),
            '\r' => escaped.push_str("\\r"),
            '<' => escaped.push_str("\\u003c"),
            '>' => escaped.push_str("\\u003e"),
            '&' => escaped.push_str("\\u0026"),
            _ => escaped.push(character),
        }
    }
    escaped
}

#[cfg(test)]
mod test_theme_exports {
    use super::*;

    #[test]
    fn theme_css_contains_light_and_dark_tokens() {
        assert!(THEME_CSS.contains(":root"));
        assert!(THEME_CSS.contains(".dark"));
        assert!(THEME_CSS.contains("--background:"));
        assert!(THEME_CSS.contains("--tone-accent-fg:"));
        assert!(THEME_CSS.contains(".kpi-grid"));
    }

    #[test]
    fn bootstrap_script_embeds_storage_key_safely() {
        let script = theme_bootstrap_script("filefind-theme");
        assert!(script.contains(r#"localStorage.getItem("filefind-theme")"#));
        assert!(script.contains("prefers-color-scheme: dark"));
        assert!(script.contains(r#"document.documentElement.classList.add("dark")"#));
    }

    #[test]
    fn bootstrap_script_escapes_quotes_and_script_closing_tags() {
        let script = theme_bootstrap_script(r#"bad"</script>"#);
        assert!(!script.contains("</script>"));
        assert!(script.contains(r#"\"\u003c/script\u003e"#));
    }
}
