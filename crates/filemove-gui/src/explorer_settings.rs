//! The settings about Explorer, which are stored in the registry instead of the config file.

use cli_tools_filemove::config::BypassKey;
use cli_tools_filemove::explorer::ExplorerScope;
use gpui_kit::component::Sizable as _;
use gpui_kit::component::button::Button;
use gpui_kit::{Context, Div, ParentElement as _};

use crate::choices::dropdown;
use crate::control_ids::{BYPASS_KEY, EXPLORER};
use crate::settings_window::{SettingsView, row, section};

/// How much of Explorer goes through filemove, with the names.
const SCOPES: [(ExplorerScope, &str); 3] = [
    (ExplorerScope::Off, "Off"),
    (ExplorerScope::Menu, "Add to the context menu"),
    (ExplorerScope::Full, "Copy and move with Filemove"),
];

/// The bypass keys with their names.
const BYPASS_KEYS: [(BypassKey, &str); 4] = [
    (BypassKey::ScrollLock, "Scroll Lock"),
    (BypassKey::CapsLock, "Caps Lock"),
    (BypassKey::NumLock, "Num Lock"),
    (BypassKey::Off, "None"),
];

impl SettingsView {
    /// What Explorer leaves to filemove, unless the installation is unknown.
    pub(crate) fn render_explorer(&self, bypass_key: BypassKey, cx: &Context<Self>) -> Option<Div> {
        let integration = self.store.explorer.clone()?;
        let scope = integration.scope();
        let registered = integration.clone();
        let section = section("Explorer", cx)
            .child(row(
                "Paste, drag, and drop",
                dropdown(
                    Button::new(EXPLORER).small(),
                    &SCOPES,
                    scope,
                    cx,
                    move |view, scope, cx| {
                        let result = integration.set(scope, view.store.config().bypass_key);
                        view.show_result(result, cx);
                    },
                ),
                cx,
            ))
            .child(row(
                "Leave to Explorer while held",
                dropdown(
                    Button::new(BYPASS_KEY).small(),
                    &BYPASS_KEYS,
                    bypass_key,
                    cx,
                    move |view, key, cx| {
                        view.change(|config| config.bypass_key = key, cx);
                        // The shell extension reads the key from the registry.
                        if registered.scope() == ExplorerScope::Full {
                            view.show_result(registered.set(ExplorerScope::Full, key), cx);
                        }
                    },
                ),
                cx,
            ));
        Some(section)
    }
}
