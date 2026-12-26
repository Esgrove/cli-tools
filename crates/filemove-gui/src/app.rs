//! The main window.

use gpui_kit::{Context, IntoElement, ParentElement as _, Render, Styled as _, Subscription, Window, div};

use crate::theme::{color, follow_system, palette};

/// Name of the app in its window title.
pub const APP_TITLE: &str = "Filemove";

/// The content of the main window.
pub struct AppView {
    /// Keep the view informed about the system.
    _subscriptions: Vec<Subscription>,
}

impl AppView {
    /// Create the content of the main window.
    pub fn new(window: &mut Window, cx: &Context<Self>) -> Self {
        Self {
            _subscriptions: vec![follow_system(window, cx)],
        }
    }
}

impl Render for AppView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .size_full()
            .flex()
            .items_center()
            .justify_center()
            .bg(color(palette(cx).background))
            .text_color(color(palette(cx).muted_foreground))
            .child("No transfers")
    }
}
