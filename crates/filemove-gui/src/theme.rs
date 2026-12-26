//! The look of the app, made from the palette that the web pages of this workspace share.
//!
//! Each palette becomes a gpui-kit theme configuration, so the components pick it up through their theme colors,
//! while the custom views read the palette of the active theme through [`palette`].
//! The theme follows the system appearance.

use std::rc::Rc;

use cli_tools_web::palette::{DARK_PALETTE, LIGHT_PALETTE, Palette, RgbColor};
use gpui_kit::component::{Theme, ThemeConfig, ThemeConfigColors, ThemeMode};
use gpui_kit::{App, Context, Hsla, Rgba, SharedString, Subscription, Window};

/// Base font size.
const FONT_SIZE: f32 = 14.0;

/// General corner radius.
const RADIUS: usize = 4;

/// Corner radius of large surfaces.
const RADIUS_LARGE: usize = 6;

/// How far a hovered control moves toward the text color.
const HOVER_SHARE: f32 = 0.12;

/// How far a pressed control moves toward the text color.
const ACTIVE_SHARE: f32 = 0.2;

/// Opacity of selected rows and text.
const SELECTION_ALPHA: u8 = 0x3D;

/// Opacity of the place where a dragged row lands.
const DROP_ALPHA: u8 = 0x26;

/// Opacity of a hovered row.
const HOVER_ALPHA: u8 = 0x0A;

/// Opacity of the scrollbar.
const SCROLLBAR_ALPHA: u8 = 0x99;

/// A color that shows nothing.
const TRANSPARENT: &str = "#00000000";

/// The palette of the active theme.
#[must_use]
pub fn palette(cx: &App) -> &'static Palette {
    palette_of(Theme::global(cx).mode)
}

/// A palette color for a custom view.
#[must_use]
pub fn color(value: RgbColor) -> Hsla {
    Rgba {
        r: f32::from(value.red) / 255.0,
        g: f32::from(value.green) / 255.0,
        b: f32::from(value.blue) / 255.0,
        a: 1.0,
    }
    .into()
}

/// Register the light and the dark palette, and select the one of the system.
pub fn install(cx: &mut App) {
    let theme = Theme::global_mut(cx);
    theme.apply_config(&Rc::new(theme_config(ThemeMode::Light)));
    theme.apply_config(&Rc::new(theme_config(ThemeMode::Dark)));
    Theme::change(ThemeMode::from(cx.window_appearance()), None, cx);
}

/// Follow the appearance of the system for as long as the returned subscription lives.
pub fn follow_system<T: 'static>(window: &mut Window, cx: &Context<T>) -> Subscription {
    cx.observe_window_appearance(window, |_, window, cx| {
        let mode = ThemeMode::from(window.appearance());
        if Theme::global(cx).mode != mode {
            Theme::change(mode, None, cx);
        }
    })
}

/// The palette of a theme mode.
fn palette_of(mode: ThemeMode) -> &'static Palette {
    if mode.is_dark() { &DARK_PALETTE } else { &LIGHT_PALETTE }
}

/// The color between two others, `share` of the way from the first to the second.
fn mix(from: RgbColor, to: RgbColor, share: f32) -> RgbColor {
    let channel = |from: u8, to: u8| {
        (f32::from(to) - f32::from(from))
            .mul_add(share, f32::from(from))
            .round() as u8
    };
    RgbColor::new(
        channel(from.red, to.red),
        channel(from.green, to.green),
        channel(from.blue, to.blue),
    )
}

/// A color as the theme configuration takes it.
fn opaque(value: RgbColor) -> SharedString {
    value.to_string().into()
}

/// A translucent color as the theme configuration takes it.
fn translucent(value: RgbColor, alpha: u8) -> SharedString {
    format!("{value}{alpha:02x}").into()
}

/// Build the gpui-kit theme of a mode.
fn theme_config(mode: ThemeMode) -> ThemeConfig {
    let palette = palette_of(mode);
    let hover = |value| opaque(mix(value, palette.foreground, HOVER_SHARE));
    let active = |value| opaque(mix(value, palette.foreground, ACTIVE_SHARE));
    let on_fill = opaque(palette.background);

    let mut colors = ThemeConfigColors::default();
    colors.background = Some(opaque(palette.background));
    colors.foreground = Some(opaque(palette.foreground));
    colors.border = Some(opaque(palette.border));
    colors.input = Some(opaque(palette.border));
    colors.ring = Some(opaque(palette.accent));
    colors.caret = Some(opaque(palette.accent));
    colors.selection = Some(translucent(palette.accent, SELECTION_ALPHA));
    colors.muted = Some(opaque(palette.subtle));
    colors.muted_foreground = Some(opaque(palette.muted_foreground));
    colors.accent = Some(opaque(palette.border));
    colors.accent_foreground = Some(opaque(palette.foreground));
    colors.primary = Some(opaque(palette.accent));
    colors.primary_foreground = Some(on_fill.clone());
    colors.primary_hover = Some(hover(palette.accent));
    colors.primary_active = Some(active(palette.accent));
    colors.secondary = Some(opaque(palette.border));
    colors.secondary_foreground = Some(opaque(palette.foreground));
    colors.secondary_hover = Some(hover(palette.border));
    colors.secondary_active = Some(active(palette.border));
    colors.button = Some(opaque(palette.border));
    colors.button_foreground = Some(opaque(palette.foreground));
    colors.button_hover = Some(hover(palette.border));
    colors.button_active = Some(active(palette.border));
    colors.button_primary = Some(opaque(palette.accent));
    colors.button_primary_foreground = Some(on_fill.clone());
    colors.button_primary_hover = Some(hover(palette.accent));
    colors.button_primary_active = Some(active(palette.accent));
    colors.button_danger = Some(opaque(palette.danger));
    colors.button_danger_foreground = Some(on_fill.clone());
    colors.button_danger_hover = Some(hover(palette.danger));
    colors.button_danger_active = Some(active(palette.danger));
    colors.success = Some(opaque(palette.positive));
    colors.success_foreground = Some(on_fill.clone());
    colors.danger = Some(opaque(palette.danger));
    colors.danger_foreground = Some(on_fill.clone());
    colors.warning = Some(opaque(palette.warning));
    colors.warning_foreground = Some(on_fill.clone());
    colors.info = Some(opaque(palette.accent));
    colors.info_foreground = Some(on_fill);
    colors.popover = Some(opaque(palette.card));
    colors.popover_foreground = Some(opaque(palette.foreground));
    colors.drop_target = Some(translucent(palette.accent, DROP_ALPHA));
    colors.list = Some(opaque(palette.card));
    colors.list_even = Some(opaque(palette.subtle));
    colors.list_active = Some(translucent(palette.accent, SELECTION_ALPHA));
    colors.list_active_border = Some(opaque(palette.accent));
    colors.list_hover = Some(translucent(palette.foreground, HOVER_ALPHA));
    colors.table = Some(opaque(palette.card));
    colors.table_even = Some(opaque(palette.subtle));
    colors.table_active = Some(translucent(palette.accent, SELECTION_ALPHA));
    colors.table_active_border = Some(opaque(palette.accent));
    colors.table_head = Some(opaque(palette.card));
    colors.table_head_foreground = Some(opaque(palette.muted_foreground));
    colors.table_hover = Some(translucent(palette.foreground, HOVER_ALPHA));
    colors.table_row_border = Some(TRANSPARENT.into());
    colors.scrollbar = Some(TRANSPARENT.into());
    colors.scrollbar_thumb = Some(translucent(palette.muted_foreground, SCROLLBAR_ALPHA));
    colors.scrollbar_thumb_hover = Some(opaque(palette.muted_foreground));
    colors.progress_bar = Some(opaque(palette.accent));
    colors.link = Some(opaque(palette.accent));
    colors.title_bar = Some(opaque(palette.background));
    colors.title_bar_border = Some(opaque(palette.border));
    colors.window_border = Some(opaque(palette.border));

    let mut config = ThemeConfig::default();
    config.name = "Filemove".into();
    config.mode = mode;
    config.font_size = Some(FONT_SIZE);
    config.radius = Some(RADIUS);
    config.radius_lg = Some(RADIUS_LARGE);
    config.shadow = Some(false);
    config.colors = colors;
    config
}

#[cfg(test)]
mod test_theme {
    use gpui_kit::{TestAppContext, rgb};

    use super::*;

    #[test]
    fn the_configuration_carries_the_shared_palette() {
        let config = theme_config(ThemeMode::Dark);
        assert_eq!(config.mode, ThemeMode::Dark);
        assert_eq!(config.font_size, Some(FONT_SIZE));
        assert_eq!(config.radius, Some(RADIUS));
        assert_eq!(config.shadow, Some(false));
        assert_eq!(config.colors.background.as_deref(), Some("#080809"));
        assert_eq!(config.colors.primary.as_deref(), Some("#62a1df"));
        assert_eq!(config.colors.selection.as_deref(), Some("#62a1df3d"));
        assert_eq!(config.colors.table_row_border.as_deref(), Some("#00000000"));
        let colors = theme_config(ThemeMode::Light).colors;
        assert_eq!(colors.background.as_deref(), Some("#f6f5f4"));
    }

    #[test]
    fn mixing_moves_every_channel_toward_the_other_color() {
        let (from, to) = (RgbColor::new(0, 100, 200), RgbColor::new(100, 0, 200));
        assert_eq!(mix(from, to, 0.0), from);
        assert_eq!(mix(from, to, 0.25), RgbColor::new(25, 75, 200));
        assert_eq!(mix(from, to, 1.0), to);
    }

    #[test]
    fn view_colors_are_opaque_palette_colors() {
        assert_eq!(color(DARK_PALETTE.accent), Hsla::from(rgb(0x0062_a1df)));
    }

    /// The components and the custom views change theme together.
    #[gpui_kit::test]
    #[expect(clippy::needless_pass_by_ref_mut, reason = "the test macro passes a mutable context")]
    fn a_theme_change_reaches_components_and_views(cx: &mut TestAppContext) {
        cx.update(|cx| {
            gpui_kit::init(cx);
            install(cx);
            for (mode, expected) in [
                (ThemeMode::Light, &LIGHT_PALETTE),
                (ThemeMode::Dark, &DARK_PALETTE),
                (ThemeMode::Light, &LIGHT_PALETTE),
            ] {
                Theme::change(mode, None, cx);
                assert_eq!(palette(cx), expected);
                let theme = Theme::global(cx);
                assert_eq!(theme.colors.background, color(expected.background));
                assert_eq!(theme.colors.foreground, color(expected.foreground));
            }
        });
    }
}
