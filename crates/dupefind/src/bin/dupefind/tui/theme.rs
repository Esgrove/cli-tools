//! Colors of the interactive view, taken from the web dashboards' theme tokens.
//!
//! The dark and light palettes of `cli-tools-web` are used as true color
//! when the terminal says it supports it, through `COLORTERM` or Windows Terminal's `WT_SESSION`.
//! Other terminals get the closest named ANSI colors,
//! and `NO_COLOR` keeps only bold, dim, reversed, and underlined text.

use ratatui::style::{Color, Modifier, Style};
use serde::Deserialize;

use cli_tools_web::{DARK_PALETTE, LIGHT_PALETTE, Palette, RgbColor};

/// Semantic styles of the interactive view.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct TuiTheme {
    /// Plain text.
    pub(super) text: Style,
    /// Labels, separators, and secondary text.
    pub(super) muted: Style,
    /// Titles, key names, and the values of the header figures.
    pub(super) accent: Style,
    /// Panel borders.
    pub(super) border: Style,
    /// Panel border of the focused panel.
    pub(super) border_focused: Style,
    /// The selected table row and sidebar entry, which keeps the colors of the text it covers.
    pub(super) selected: Style,
    /// The best value of a table column.
    pub(super) best: Style,
    /// The marker of the suggested file to keep.
    pub(super) keeper: Style,
    /// Prompts and pending decisions.
    pub(super) warning: Style,
    /// Files that would be removed.
    pub(super) danger: Style,
    /// Decided groups and files that stay.
    pub(super) positive: Style,
    /// The "identical" badge of files with the same content.
    pub(super) identical: Style,
    /// The badges of the run modes in the header.
    pub(super) mode_badge: Style,
}

/// Color scheme chosen with `tui_theme` in the `[dupefind]` config section.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ThemeMode {
    /// The dark web palette, for terminals with a dark background.
    #[default]
    Dark,
    /// The light web palette, for terminals with a light background.
    Light,
    /// Named ANSI colors that follow the terminal's own color scheme.
    Ansi,
}

/// How many colors the terminal can show.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ColorDepth {
    TrueColor,
    Named,
    Monochrome,
}

impl TuiTheme {
    /// Theme for `mode` at the color depth the environment variables describe.
    pub(super) fn from_environment(mode: ThemeMode) -> Self {
        let depth = ColorDepth::detect(
            std::env::var_os("NO_COLOR").is_some_and(|value| !value.is_empty()),
            std::env::var("COLORTERM").ok().as_deref(),
            std::env::var_os("WT_SESSION").is_some(),
        );
        Self::new(mode, depth)
    }

    /// Theme for `mode` at the given color depth.
    ///
    /// The ANSI mode never uses true color, and monochrome ignores the mode.
    pub(super) fn new(mode: ThemeMode, depth: ColorDepth) -> Self {
        match (mode, depth) {
            (_, ColorDepth::Monochrome) => Self::monochrome(),
            (ThemeMode::Ansi, _) | (_, ColorDepth::Named) => Self::named(),
            (ThemeMode::Dark, ColorDepth::TrueColor) => Self::from_palette(&DARK_PALETTE),
            (ThemeMode::Light, ColorDepth::TrueColor) => Self::from_palette(&LIGHT_PALETTE),
        }
    }

    /// True color styles from a web palette.
    fn from_palette(palette: &Palette) -> Self {
        let color = |value: RgbColor| Color::Rgb(value.red, value.green, value.blue);
        let foreground = |value: RgbColor| Style::new().fg(color(value));
        Self {
            text: foreground(palette.foreground),
            muted: foreground(palette.muted_foreground),
            accent: foreground(palette.accent).add_modifier(Modifier::BOLD),
            border: foreground(palette.border),
            border_focused: foreground(palette.accent),
            selected: Style::new().bg(color(palette.border)).add_modifier(Modifier::BOLD),
            best: foreground(palette.positive),
            keeper: foreground(palette.highlight).add_modifier(Modifier::BOLD),
            warning: foreground(palette.warning),
            danger: foreground(palette.danger),
            positive: foreground(palette.positive),
            identical: foreground(palette.teal).add_modifier(Modifier::BOLD),
            mode_badge: foreground(palette.purple).add_modifier(Modifier::BOLD),
        }
    }

    /// Named ANSI colors, which the terminal maps to its own color scheme.
    fn named() -> Self {
        Self {
            text: Style::new(),
            muted: Style::new().fg(Color::DarkGray),
            accent: Style::new().fg(Color::Cyan).add_modifier(Modifier::BOLD),
            border: Style::new().fg(Color::DarkGray),
            border_focused: Style::new().fg(Color::Cyan),
            selected: Style::new().add_modifier(Modifier::REVERSED | Modifier::BOLD),
            best: Style::new().fg(Color::Green),
            keeper: Style::new().fg(Color::Yellow).add_modifier(Modifier::BOLD),
            warning: Style::new().fg(Color::Yellow),
            danger: Style::new().fg(Color::Red),
            positive: Style::new().fg(Color::Green),
            identical: Style::new().fg(Color::Cyan).add_modifier(Modifier::BOLD),
            mode_badge: Style::new().fg(Color::Magenta).add_modifier(Modifier::BOLD),
        }
    }

    /// Text modifiers only, for `NO_COLOR`.
    const fn monochrome() -> Self {
        Self {
            text: Style::new(),
            muted: Style::new().add_modifier(Modifier::DIM),
            accent: Style::new().add_modifier(Modifier::BOLD),
            border: Style::new().add_modifier(Modifier::DIM),
            border_focused: Style::new(),
            selected: Style::new().add_modifier(Modifier::REVERSED),
            best: Style::new().add_modifier(Modifier::UNDERLINED),
            keeper: Style::new().add_modifier(Modifier::BOLD),
            warning: Style::new().add_modifier(Modifier::BOLD),
            danger: Style::new().add_modifier(Modifier::BOLD),
            positive: Style::new(),
            identical: Style::new().add_modifier(Modifier::BOLD),
            mode_badge: Style::new().add_modifier(Modifier::BOLD),
        }
    }
}

impl ColorDepth {
    /// Color depth from the `NO_COLOR`, `COLORTERM`, and `WT_SESSION` environment variables.
    pub(super) fn detect(no_color: bool, color_term: Option<&str>, windows_terminal: bool) -> Self {
        if no_color {
            Self::Monochrome
        } else if windows_terminal
            || color_term
                .is_some_and(|value| value.eq_ignore_ascii_case("truecolor") || value.eq_ignore_ascii_case("24bit"))
        {
            Self::TrueColor
        } else {
            Self::Named
        }
    }
}

#[cfg(test)]
mod test_color_depth {
    use super::*;

    #[test]
    fn no_color_wins_over_everything() {
        assert_eq!(
            ColorDepth::detect(true, Some("truecolor"), true),
            ColorDepth::Monochrome
        );
    }

    #[test]
    fn colorterm_or_windows_terminal_enable_true_color() {
        assert_eq!(
            ColorDepth::detect(false, Some("truecolor"), false),
            ColorDepth::TrueColor
        );
        assert_eq!(ColorDepth::detect(false, Some("24bit"), false), ColorDepth::TrueColor);
        assert_eq!(ColorDepth::detect(false, None, true), ColorDepth::TrueColor);
    }

    #[test]
    fn other_terminals_get_named_colors() {
        assert_eq!(ColorDepth::detect(false, None, false), ColorDepth::Named);
        assert_eq!(ColorDepth::detect(false, Some("yes"), false), ColorDepth::Named);
    }
}

#[cfg(test)]
mod test_tui_theme {
    use super::*;

    #[test]
    fn true_color_uses_the_web_palette() {
        let dark = TuiTheme::new(ThemeMode::Dark, ColorDepth::TrueColor);
        let light = TuiTheme::new(ThemeMode::Light, ColorDepth::TrueColor);
        let accent = DARK_PALETTE.accent;
        assert_eq!(dark.accent.fg, Some(Color::Rgb(accent.red, accent.green, accent.blue)));
        assert_ne!(dark.accent.fg, light.accent.fg);
    }

    #[test]
    fn ansi_mode_and_named_depth_use_named_colors() {
        assert_eq!(TuiTheme::new(ThemeMode::Ansi, ColorDepth::TrueColor), TuiTheme::named());
        assert_eq!(TuiTheme::new(ThemeMode::Dark, ColorDepth::Named), TuiTheme::named());
    }

    #[test]
    fn monochrome_sets_no_colors() {
        let theme = TuiTheme::new(ThemeMode::Light, ColorDepth::Monochrome);
        for style in [theme.accent, theme.selected, theme.best, theme.danger, theme.identical] {
            assert_eq!(style.fg, None);
            assert_eq!(style.bg, None);
        }
    }

    #[test]
    fn theme_modes_parse_from_lowercase_names() {
        #[derive(Deserialize)]
        struct Wrapper {
            theme: ThemeMode,
        }
        for (text, mode) in [
            ("dark", ThemeMode::Dark),
            ("light", ThemeMode::Light),
            ("ansi", ThemeMode::Ansi),
        ] {
            let wrapper: Wrapper = toml::from_str(&format!("theme = \"{text}\"")).unwrap();
            assert_eq!(wrapper.theme, mode);
        }
    }
}
