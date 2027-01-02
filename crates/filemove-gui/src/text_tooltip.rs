//! A tooltip with the whole text of something that is cut off on the screen.

use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::{
    AnyView, App, InteractiveElement as _, ParentElement as _, Pixels, SharedString, StatefulInteractiveElement as _,
    Styled as _, TestSupportExt as _, Window, div, px,
};

use crate::control_ids::WHOLE_TEXT;

/// Width at which the text continues on the next line, which fits the smallest window.
const MAXIMUM_WIDTH: Pixels = px(480.0);

/// Show `text` in a tooltip, on as many lines as it needs.
pub fn whole_text(text: SharedString) -> impl Fn(&mut Window, &mut App) -> AnyView + 'static {
    move |window, cx| {
        let text = text.clone();
        Tooltip::element(move |_, _| {
            div()
                .id(WHOLE_TEXT)
                .aria_label(text.clone())
                .test_support()
                .max_w(MAXIMUM_WIDTH)
                .child(text.clone())
        })
        .build(window, cx)
    }
}
