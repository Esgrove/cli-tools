//! Values that are chosen from a menu, and the names that the settings and the jobs share for them.

use cli_tools_filemove::{ConflictPolicy, VerifyMode};
use gpui_kit::component::button::Button;
use gpui_kit::component::menu::{DropdownMenu as _, PopupMenuItem};
use gpui_kit::{Context, IntoElement, SharedString};

/// What an unattended job does, for its checkbox.
pub const UNATTENDED_LABEL: &str = "Unattended, which skips a file instead of asking";

/// The ways to verify with their names.
pub const VERIFY_MODES: [(VerifyMode, &str); 3] = [
    (VerifyMode::Hash, "Compare the contents"),
    (VerifyMode::Size, "Compare the size"),
    (VerifyMode::None, "Do not verify"),
];

/// The conflict policies with their names.
pub const CONFLICT_POLICIES: [(ConflictPolicy, &str); 5] = [
    (ConflictPolicy::Ask, "Ask"),
    (ConflictPolicy::Skip, "Skip"),
    (ConflictPolicy::Rename, "Keep both"),
    (ConflictPolicy::Older, "Replace if older"),
    (ConflictPolicy::Overwrite, "Replace"),
];

/// Let a button show the current value and open a menu with all of them.
pub fn dropdown<V: 'static, T: Copy + PartialEq + 'static, L: Clone + Into<SharedString>>(
    button: Button,
    choices: &[(T, L)],
    current: T,
    cx: &Context<V>,
    choose: impl Fn(&mut V, T, &mut Context<V>) + Clone + 'static,
) -> impl IntoElement {
    let choices: Vec<(T, SharedString)> = choices
        .iter()
        .map(|(value, label)| (*value, label.clone().into()))
        .collect();
    let label = choices
        .iter()
        .find(|(value, _)| *value == current)
        .map_or_default(|(_, label)| label.clone());
    let view = cx.weak_entity();
    button
        .label(label)
        .dropdown_caret(true)
        .dropdown_menu(move |menu, _, _| {
            choices.iter().fold(menu, |menu, (value, label)| {
                let (value, choose, view) = (*value, choose.clone(), view.clone());
                menu.item(
                    PopupMenuItem::new(label.clone())
                        .checked(value == current)
                        .on_click(move |_, _, cx| {
                            // The view is gone only when the window closes.
                            let _ = view.update(cx, |view, cx| choose(view, value, cx));
                        }),
                )
            })
        })
}
