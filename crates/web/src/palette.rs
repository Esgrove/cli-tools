//! RGB values of the shared light and dark theme color tokens for non-browser user interfaces.
//!
//! Terminal user interfaces cannot resolve CSS custom properties,
//! so this module carries the base tokens of `theme/src/tokens.css` as precomputed RGB colors.
//! `LIGHT_PALETTE` holds the `:root` values and `DARK_PALETTE` holds the `.dark` values.
//! The tests parse the token file and fail when a palette drifts from it.

use std::fmt;

/// Dark theme colors, matching the `.dark` tokens of `theme/src/tokens.css`.
pub const DARK_PALETTE: Palette = Palette {
    background: RgbColor::new(8, 8, 9),
    subtle: RgbColor::new(12, 12, 14),
    card: RgbColor::new(16, 16, 18),
    border: RgbColor::new(35, 35, 39),
    foreground: RgbColor::new(238, 238, 236),
    muted_foreground: RgbColor::new(138, 138, 147),
    accent: RgbColor::new(98, 161, 223),
    positive: RgbColor::new(49, 216, 138),
    warning: RgbColor::new(239, 169, 46),
    danger: RgbColor::new(241, 91, 116),
    highlight: RgbColor::new(209, 174, 92),
    teal: RgbColor::new(56, 199, 189),
    purple: RgbColor::new(167, 130, 222),
};

/// Light theme colors, matching the `:root` tokens of `theme/src/tokens.css`.
pub const LIGHT_PALETTE: Palette = Palette {
    background: RgbColor::new(246, 245, 244),
    subtle: RgbColor::new(241, 240, 238),
    card: RgbColor::new(255, 255, 255),
    border: RgbColor::new(217, 215, 211),
    foreground: RgbColor::new(16, 16, 19),
    muted_foreground: RgbColor::new(92, 92, 102),
    accent: RgbColor::new(26, 87, 158),
    positive: RgbColor::new(19, 114, 73),
    warning: RgbColor::new(144, 81, 9),
    danger: RgbColor::new(172, 21, 47),
    highlight: RgbColor::new(123, 87, 20),
    teal: RgbColor::new(20, 107, 104),
    purple: RgbColor::new(99, 45, 180),
};

/// One opaque color with 8 bits per channel.
///
/// Displays as a lowercase CSS hex color such as "#1a579e".
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct RgbColor {
    /// Red channel.
    pub red: u8,
    /// Green channel.
    pub green: u8,
    /// Blue channel.
    pub blue: u8,
}

/// The base colors of one theme, one field per color token of `theme/src/tokens.css`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Palette {
    /// Page background, the `--background` token.
    pub background: RgbColor,
    /// Slightly raised background for strips and sections, the `--subtle` token.
    pub subtle: RgbColor,
    /// Card and panel surface, the `--card` token.
    pub card: RgbColor,
    /// Borders and separators, the `--border` token.
    pub border: RgbColor,
    /// Primary text, the `--foreground` token.
    pub foreground: RgbColor,
    /// Secondary and dimmed text, the `--muted-foreground` token.
    pub muted_foreground: RgbColor,
    /// Primary accent for selection and focus, the `--accent` token.
    pub accent: RgbColor,
    /// Success and healthy states, the `--positive` token.
    pub positive: RgbColor,
    /// Caution states, the `--warning` token.
    pub warning: RgbColor,
    /// Errors and destructive actions, the `--danger` token.
    pub danger: RgbColor,
    /// Emphasis such as matched text, the `--highlight` token.
    pub highlight: RgbColor,
    /// Secondary chart series and informational tags, the `--teal` token.
    pub teal: RgbColor,
    /// Tertiary chart series and tags, the `--purple` token.
    pub purple: RgbColor,
}

impl RgbColor {
    /// Create a color from its red, green, and blue channels.
    #[must_use]
    pub const fn new(red: u8, green: u8, blue: u8) -> Self {
        Self { red, green, blue }
    }
}

impl fmt::Display for RgbColor {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "#{:02x}{:02x}{:02x}", self.red, self.green, self.blue)
    }
}

#[cfg(test)]
mod test_palette_tokens {
    use super::*;

    /// The token file the palettes are derived from.
    const TOKENS_CSS: &str = include_str!("../theme/src/tokens.css");

    /// Every palette field paired with the name of its CSS token.
    fn palette_fields(palette: &Palette) -> [(&'static str, RgbColor); 13] {
        [
            ("background", palette.background),
            ("subtle", palette.subtle),
            ("card", palette.card),
            ("border", palette.border),
            ("foreground", palette.foreground),
            ("muted-foreground", palette.muted_foreground),
            ("accent", palette.accent),
            ("positive", palette.positive),
            ("warning", palette.warning),
            ("danger", palette.danger),
            ("highlight", palette.highlight),
            ("teal", palette.teal),
            ("purple", palette.purple),
        ]
    }

    /// Return the declarations between the braces of the rule that starts with `selector`.
    fn token_block(selector: &str) -> &'static str {
        let opening = format!("{selector} {{");
        let (_, after_opening) = TOKENS_CSS.split_once(&opening).unwrap();
        let (declarations, _) = after_opening.split_once('}').unwrap();
        declarations
    }

    /// Parse the bare HSL triplet of token `name` in `block` and convert it to RGB.
    fn token_color(block: &str, name: &str) -> RgbColor {
        let prefix = format!("--{name}:");
        let value = block
            .lines()
            .map(str::trim)
            .find_map(|line| line.strip_prefix(&prefix))
            .unwrap_or_else(|| panic!("missing token --{name}"))
            .trim()
            .trim_end_matches(';');
        let components: Vec<f64> = value
            .split_whitespace()
            .map(|component| component.trim_end_matches('%').parse().unwrap())
            .collect();
        assert_eq!(components.len(), 3, "token --{name} is not an HSL triplet: {value}");
        hsl_to_rgb(components[0], components[1] / 100.0, components[2] / 100.0)
    }

    /// Convert hue in degrees, and saturation and lightness as fractions, to RGB rounded to nearest.
    fn hsl_to_rgb(hue: f64, saturation: f64, lightness: f64) -> RgbColor {
        let chroma = (1.0 - (2.0f64.mul_add(lightness, -1.0)).abs()) * saturation;
        let hue_sector = hue.rem_euclid(360.0) / 60.0;
        let second = chroma * (1.0 - (hue_sector % 2.0 - 1.0).abs());
        let offset = lightness - chroma / 2.0;
        let (red, green, blue) = if hue_sector < 1.0 {
            (chroma, second, 0.0)
        } else if hue_sector < 2.0 {
            (second, chroma, 0.0)
        } else if hue_sector < 3.0 {
            (0.0, chroma, second)
        } else if hue_sector < 4.0 {
            (0.0, second, chroma)
        } else if hue_sector < 5.0 {
            (second, 0.0, chroma)
        } else {
            (chroma, 0.0, second)
        };
        RgbColor::new(
            to_channel(red + offset),
            to_channel(green + offset),
            to_channel(blue + offset),
        )
    }

    /// Scale a channel fraction to 0 through 255 and round to nearest.
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "the value is clamped to the u8 range first"
    )]
    fn to_channel(fraction: f64) -> u8 {
        (fraction * 255.0).round().clamp(0.0, 255.0) as u8
    }

    /// Assert that every field of `palette` equals its token in the rule of `selector`.
    fn assert_palette_matches(palette: &Palette, selector: &str) {
        let block = token_block(selector);
        for (name, color) in palette_fields(palette) {
            assert_eq!(color, token_color(block, name), "{selector} token --{name}");
        }
    }

    #[test]
    fn light_palette_matches_root_tokens() {
        assert_palette_matches(&LIGHT_PALETTE, ":root");
    }

    #[test]
    fn dark_palette_matches_dark_tokens() {
        assert_palette_matches(&DARK_PALETTE, ".dark");
    }

    #[test]
    fn converts_primary_colors() {
        assert_eq!(hsl_to_rgb(0.0, 1.0, 0.5), RgbColor::new(255, 0, 0));
        assert_eq!(hsl_to_rgb(120.0, 1.0, 0.5), RgbColor::new(0, 255, 0));
        assert_eq!(hsl_to_rgb(240.0, 1.0, 0.5), RgbColor::new(0, 0, 255));
    }

    #[test]
    fn converts_secondary_colors() {
        assert_eq!(hsl_to_rgb(60.0, 1.0, 0.5), RgbColor::new(255, 255, 0));
        assert_eq!(hsl_to_rgb(180.0, 1.0, 0.5), RgbColor::new(0, 255, 255));
        assert_eq!(hsl_to_rgb(300.0, 1.0, 0.5), RgbColor::new(255, 0, 255));
    }

    #[test]
    fn converts_grays_without_saturation() {
        assert_eq!(hsl_to_rgb(0.0, 0.0, 0.0), RgbColor::new(0, 0, 0));
        assert_eq!(hsl_to_rgb(0.0, 0.0, 1.0), RgbColor::new(255, 255, 255));
        assert_eq!(hsl_to_rgb(200.0, 0.0, 0.5), RgbColor::new(128, 128, 128));
    }

    #[test]
    fn converts_dark_olive_rounding_half_up() {
        assert_eq!(hsl_to_rgb(60.0, 1.0, 0.25), RgbColor::new(128, 128, 0));
    }

    #[test]
    fn converts_dark_accent() {
        assert_eq!(hsl_to_rgb(210.0, 0.66, 0.63), RgbColor::new(98, 161, 223));
    }

    #[test]
    fn displays_as_lowercase_hex() {
        assert_eq!(RgbColor::new(26, 87, 158).to_string(), "#1a579e");
        assert_eq!(RgbColor::new(0, 0, 0).to_string(), "#000000");
        assert_eq!(LIGHT_PALETTE.card.to_string(), "#ffffff");
    }

    #[test]
    fn palettes_differ_between_themes() {
        assert_ne!(LIGHT_PALETTE, DARK_PALETTE);
        assert_ne!(LIGHT_PALETTE.background, DARK_PALETTE.background);
    }
}
