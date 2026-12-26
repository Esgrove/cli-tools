//! The settings window: how new transfers behave, what Explorer leaves to filemove, and what the drives allow.
//!
//! Every change counts at once and is saved to the user config file, so there is nothing to confirm.

use std::num::NonZeroUsize;

use cli_tools_common::{PhysicalDrive, normalize_drive_name};
use cli_tools_filemove::config::{CloseButton, FilemoveConfig};
use cli_tools_filemove::drives::{DriveLimits, LimitOverrides};
use cli_tools_filemove::{ConflictPolicy, DriveType, TypeOrigin, VerifyMode};
use gpui_kit::component::button::Button;
use gpui_kit::component::checkbox::Checkbox;
use gpui_kit::component::menu::{DropdownMenu as _, PopupMenuItem};
use gpui_kit::component::{ActiveTheme as _, Disableable as _, IconName, Sizable as _};
use gpui_kit::{
    AnyWindowHandle, App, AppContext as _, Bounds, Context, Div, ElementId, InteractiveElement as _, IntoElement,
    ParentElement as _, Pixels, Render, SharedString, StatefulInteractiveElement as _, Styled as _, Subscription, Task,
    TitlebarOptions, Window, WindowBounds, WindowOptions, div, px, size,
};

use crate::control_ids::{
    CLOSE_BUTTON, DEFAULT_DRIVE_TYPE, DRIVE_TYPE, EXISTING_FILES, MAX_JOBS, NEVER_ASK, STREAMS, VERIFICATION,
    limit_control,
};
use crate::settings_store::SettingsStore;
use crate::theme::{color, follow_system, palette};

/// Title of the window.
const SETTINGS_TITLE: &str = "Filemove settings";

/// Size of the window.
const WINDOW_SIZE: (f32, f32) = (560.0, 640.0);

/// Width of the captions.
const CAPTION_WIDTH: Pixels = px(200.0);

/// Width of a column in the table of limits.
const LIMIT_WIDTH: Pixels = px(110.0);

/// Width of the number between the buttons that change it.
const STEPPER_NUMBER_WIDTH: Pixels = px(24.0);

/// Largest number that a limit can be raised to.
const LARGEST_LIMIT: usize = 64;

/// The ways to verify with their names.
const VERIFY_MODES: [(VerifyMode, &str); 3] = [
    (VerifyMode::Hash, "Compare the contents"),
    (VerifyMode::Size, "Compare the size"),
    (VerifyMode::None, "Do not verify"),
];

/// The conflict policies with their names.
const CONFLICT_POLICIES: [(ConflictPolicy, &str); 5] = [
    (ConflictPolicy::Ask, "Ask"),
    (ConflictPolicy::Skip, "Skip"),
    (ConflictPolicy::Rename, "Keep both"),
    (ConflictPolicy::Older, "Replace if older"),
    (ConflictPolicy::Overwrite, "Replace"),
];

/// What the close button can do, with the names.
const CLOSE_BUTTONS: [(CloseButton, &str); 2] = [
    (CloseButton::Minimize, "Minimize the window"),
    (CloseButton::Quit, "Quit"),
];

/// The drive types with their names.
const DRIVE_TYPES: [(DriveType, &str); 3] = [
    (DriveType::Nvme, "NVMe"),
    (DriveType::Ssd, "SSD"),
    (DriveType::Hdd, "Hard disk"),
];

/// The limits of a drive type with their names.
const LIMITS: [Limit; 3] = [
    Limit {
        name: "Reading jobs",
        value: |limits| limits.read_jobs,
        field: |overrides| &mut overrides.read_jobs,
    },
    Limit {
        name: "Writing jobs",
        value: |limits| limits.write_jobs,
        field: |overrides| &mut overrides.write_jobs,
    },
    Limit {
        name: "Threads",
        value: |limits| limits.threads,
        field: |overrides| &mut overrides.threads,
    },
];

/// The content of the settings window.
pub struct SettingsView {
    /// The settings.
    pub(crate) store: SettingsStore,
    /// The connected drives, once they are found.
    drives: Option<Vec<PhysicalDrive>>,
    /// Why the settings could not be saved.
    error: Option<SharedString>,
    /// Keeps the view informed about the system.
    _subscription: Subscription,
    /// Finds the drives, and waits for errors.
    _tasks: [Task<()>; 2],
}

/// One limit of a drive type.
struct Limit {
    /// Its name.
    name: &'static str,
    /// The number that applies.
    value: fn(&DriveLimits) -> NonZeroUsize,
    /// Where the number of the user is stored.
    field: fn(&mut LimitOverrides) -> &mut Option<NonZeroUsize>,
}

impl SettingsView {
    /// Create the content of the window.
    pub fn new(store: SettingsStore, window: &mut Window, cx: &Context<Self>) -> Self {
        let (drive_config, find_drives) = (store.config().drive_config(), store.find_drives);
        let found = cx.background_spawn(async move { find_drives(&drive_config) });
        let find_drives = cx.spawn(async move |view, cx| {
            let drives = found.await.into_iter().map(|info| info.drive).collect();
            // The view is gone when the window was closed meanwhile.
            let _ = view.update(cx, |view: &mut Self, cx| {
                view.drives = Some(drives);
                cx.notify();
            });
        });
        let errors = store.errors.clone();
        let follow_errors = cx.spawn(async move |view, cx| {
            while let Ok(error) = errors.recv().await {
                let shown = view.update(cx, |view: &mut Self, cx| {
                    view.error = Some(error.into());
                    cx.notify();
                });
                if shown.is_err() {
                    break;
                }
            }
        });
        Self {
            store,
            drives: None,
            error: None,
            _subscription: follow_system(window, cx),
            _tasks: [find_drives, follow_errors],
        }
    }

    /// Change the settings and show them.
    pub(crate) fn change(&mut self, change: impl FnOnce(&mut FilemoveConfig), cx: &mut Context<Self>) {
        self.error = None;
        self.store.change(change);
        cx.notify();
    }

    /// Show what a change did, or why it failed.
    #[cfg(windows)]
    pub(crate) fn show_result(&mut self, result: anyhow::Result<()>, cx: &mut Context<Self>) {
        self.error = result.err().map(|error| format!("{error:#}").into());
        cx.notify();
    }

    /// The types of the drives, and how many jobs run at once.
    fn render_drives(&self, config: &FilemoveConfig, cx: &Context<Self>) -> Div {
        let drive_config = config.drive_config();
        let default_jobs = FilemoveConfig::default().drive_config().max_jobs;
        let drives = self.drives.iter().flatten().enumerate().map(|(place, drive)| {
            let info = drive_config.classify(drive.clone());
            let names = drive.names.clone();
            let is_configured = info.origin == TypeOrigin::Configured;
            let automatic = automatic_label(&FilemoveConfig::default(), config.default_drive_type, drive);
            let choices: Vec<(Option<DriveType>, SharedString)> = std::iter::once((None, automatic))
                .chain(DRIVE_TYPES.map(|(drive_type, name)| (Some(drive_type), name.into())))
                .collect();
            row(
                drive.names.join("  "),
                choice(
                    (DRIVE_TYPE, place),
                    &choices,
                    is_configured.then_some(info.drive_type),
                    cx,
                    move |config, drive_type| set_drive_type(config, &names, drive_type),
                ),
                cx,
            )
        });
        section("Drives", cx)
            .child(row(
                "Jobs at once",
                stepper(&MAX_JOBS.into(), drive_config.max_jobs, cx, move |config, jobs| {
                    config.max_jobs = (jobs != default_jobs).then_some(jobs);
                }),
                cx,
            ))
            .child(row(
                "Network shares and unknown drives",
                choice(
                    DEFAULT_DRIVE_TYPE,
                    &DRIVE_TYPES,
                    config.default_drive_type,
                    cx,
                    |config, drive_type| config.default_drive_type = drive_type,
                ),
                cx,
            ))
            .children(drives)
            .children(self.drives.is_none().then(|| {
                div()
                    .text_color(cx.theme().muted_foreground)
                    .child("Looking for drives")
            }))
    }

    /// How the window behaves.
    fn render_window(config: &FilemoveConfig, cx: &Context<Self>) -> Div {
        section("Window", cx).child(row(
            "Close button",
            choice(
                CLOSE_BUTTON,
                &CLOSE_BUTTONS,
                config.close_button,
                cx,
                |config, action| {
                    config.close_button = action;
                },
            ),
            cx,
        ))
    }

    /// How new transfers behave.
    fn render_transfers(config: &FilemoveConfig, cx: &Context<Self>) -> Div {
        section("New transfers", cx)
            .child(row(
                "After each file",
                choice(VERIFICATION, &VERIFY_MODES, config.verify, cx, |config, mode| {
                    config.verify = mode;
                }),
                cx,
            ))
            .child(row(
                "When a file exists",
                choice(
                    EXISTING_FILES,
                    &CONFLICT_POLICIES,
                    config.conflict,
                    cx,
                    |config, policy| {
                        config.conflict = policy;
                    },
                ),
                cx,
            ))
            .child(option(
                NEVER_ASK,
                "Unattended, which skips a file instead of asking",
                config.unattended,
                cx,
                |config, is_on| config.unattended = is_on,
            ))
            .child(option(
                STREAMS,
                "Copy alternate data streams",
                !config.skip_streams,
                cx,
                |config, is_on| config.skip_streams = !is_on,
            ))
    }

    /// What each drive type allows.
    fn render_limits(config: &FilemoveConfig, cx: &Context<Self>) -> Div {
        let drive_config = config.drive_config();
        let muted = cx.theme().muted_foreground;
        let header = LIMITS
            .iter()
            .map(|limit| div().w(LIMIT_WIDTH).text_color(muted).child(limit.name));
        section("Limits of a drive", cx)
            .child(div().flex().child(div().w(CAPTION_WIDTH)).children(header))
            .children(DRIVE_TYPES.iter().map(|(drive_type, name)| {
                let limits = drive_config.limits(*drive_type);
                let defaults = drive_type.default_limits();
                let steppers = LIMITS.iter().enumerate().map(|(place, limit)| {
                    let default = (limit.value)(&defaults);
                    div().w(LIMIT_WIDTH).child(stepper(
                        &limit_control(*drive_type, place),
                        (limit.value)(&limits),
                        cx,
                        move |config, number| {
                            set_limit(config, *drive_type, limit, (number != default).then_some(number));
                        },
                    ))
                });
                div()
                    .flex()
                    .items_center()
                    .child(div().w(CAPTION_WIDTH).child(*name))
                    .children(steppers)
            }))
    }
}

impl Render for SettingsView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let config = self.store.config();
        let palette = palette(cx);
        #[cfg(windows)]
        let explorer = self.render_explorer(config.bypass_key, cx);
        #[cfg(not(windows))]
        let explorer = None::<Div>;
        div()
            .id("settings")
            .size_full()
            .overflow_y_scroll()
            .flex()
            .flex_col()
            .gap_4()
            .p_4()
            .text_sm()
            .bg(color(palette.background))
            .text_color(color(palette.foreground))
            .children(
                self.error
                    .clone()
                    .map(|error| div().text_color(color(palette.danger)).child(error)),
            )
            .child(Self::render_transfers(&config, cx))
            .child(Self::render_window(&config, cx))
            .children(explorer)
            .child(self.render_drives(&config, cx))
            .child(Self::render_limits(&config, cx))
    }
}

/// Open the settings in a window of their own, and return its handle once it is open.
pub fn open(store: SettingsStore, cx: &mut App) -> Task<gpui_kit::Result<AnyWindowHandle>> {
    let bounds = Bounds::centered(None, size(px(WINDOW_SIZE.0), px(WINDOW_SIZE.1)), cx);
    let options = WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(bounds)),
        titlebar: Some(TitlebarOptions {
            title: Some(SETTINGS_TITLE.into()),
            ..Default::default()
        }),
        ..Default::default()
    };
    let opening = gpui_kit::open_window(options, cx, |window, cx| {
        cx.new(|cx| SettingsView::new(store, window, cx))
    });
    cx.spawn(async move |_| opening.await.map(|(window, _)| window))
}

/// A group of settings under a heading.
pub fn section(title: &'static str, cx: &App) -> Div {
    div().flex().flex_none().flex_col().gap_2().child(
        div()
            .pb_1()
            .border_b_1()
            .border_color(cx.theme().border)
            .text_color(color(palette(cx).accent))
            .child(title),
    )
}

/// One setting with its caption.
pub fn row(caption: impl Into<SharedString>, control: impl IntoElement, cx: &App) -> Div {
    div()
        .flex()
        .items_center()
        .child(
            div()
                .flex_none()
                .w(CAPTION_WIDTH)
                .pr_2()
                .text_color(cx.theme().muted_foreground)
                .child(caption.into()),
        )
        .child(control)
}

/// A button that shows the current value and opens a menu with all of them.
pub fn dropdown<T: Copy + PartialEq + 'static, L: Clone + Into<SharedString>>(
    control: impl Into<ElementId>,
    choices: &[(T, L)],
    current: T,
    cx: &Context<SettingsView>,
    choose: impl Fn(&mut SettingsView, T, &mut Context<SettingsView>) + Clone + 'static,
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
    Button::new(control)
        .label(label)
        .small()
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

/// A setting that is on or off.
fn option(
    control: &'static str,
    label: &'static str,
    is_on: bool,
    cx: &Context<SettingsView>,
    set: fn(&mut FilemoveConfig, bool),
) -> Checkbox {
    Checkbox::new(control)
        .label(label)
        .checked(is_on)
        .small()
        .on_change(cx.listener(move |view, is_on: &bool, _, cx| {
            let is_on = *is_on;
            view.change(|config| set(config, is_on), cx);
        }))
}

/// A button that shows the current value of a setting and opens a menu with all of them.
fn choice<T: Copy + PartialEq + 'static, L: Clone + Into<SharedString>>(
    control: impl Into<ElementId>,
    choices: &[(T, L)],
    current: T,
    cx: &Context<SettingsView>,
    set: impl Fn(&mut FilemoveConfig, T) + Clone + 'static,
) -> impl IntoElement {
    dropdown(control, choices, current, cx, move |view, value, cx| {
        view.change(|config| set(config, value), cx);
    })
}

/// A number with a button on each side that changes it by one.
fn stepper(
    control: &ElementId,
    number: NonZeroUsize,
    cx: &Context<SettingsView>,
    set: impl Fn(&mut FilemoveConfig, NonZeroUsize) + Clone + 'static,
) -> Div {
    let button = |name: &'static str, icon, label, next: Option<NonZeroUsize>| {
        let set = set.clone();
        Button::new(ElementId::from((control.clone(), name)))
            .icon(icon)
            .accessibility_label(label)
            .xsmall()
            .disabled(next.is_none())
            .on_click(cx.listener(move |view, _, _, cx| {
                if let Some(next) = next {
                    view.change(|config| set(config, next), cx);
                }
            }))
    };
    let less = NonZeroUsize::new(number.get() - 1);
    let more = number.checked_add(1).filter(|more| more.get() <= LARGEST_LIMIT);
    div()
        .flex()
        .items_center()
        .gap_1()
        .child(button("less", IconName::Minus, "Less", less))
        .child(div().w(STEPPER_NUMBER_WIDTH).text_center().child(number.to_string()))
        .child(button("more", IconName::Plus, "More", more))
}

/// What the type of a drive is when the user does not choose one.
fn automatic_label(defaults: &FilemoveConfig, default_type: DriveType, drive: &PhysicalDrive) -> SharedString {
    let config = FilemoveConfig {
        default_drive_type: default_type,
        ..defaults.clone()
    };
    let detected = config.drive_config().classify(drive.clone()).drive_type;
    let name = DRIVE_TYPES
        .iter()
        .find(|(drive_type, _)| *drive_type == detected)
        .map_or("", |(_, name)| name);
    format!("Automatic ({name})").into()
}

/// Store the type of a drive, or forget it.
fn set_drive_type(config: &mut FilemoveConfig, names: &[String], drive_type: Option<DriveType>) {
    // The config can name the drive by its letter or by its share, in any spelling.
    config
        .drives
        .retain(|name, _| !names.contains(&normalize_drive_name(name)));
    if let (Some(drive_type), Some(name)) = (drive_type, names.first()) {
        config.drives.insert(name.clone(), drive_type);
    }
}

/// Store a limit of a drive type, or forget it.
fn set_limit(config: &mut FilemoveConfig, drive_type: DriveType, limit: &Limit, number: Option<NonZeroUsize>) {
    let overrides = config.drive_types.entry(drive_type).or_default();
    *(limit.field)(overrides) = number;
    if *overrides == LimitOverrides::default() {
        config.drive_types.remove(&drive_type);
    }
}

#[cfg(test)]
mod test_drive_settings {
    use super::*;

    #[test]
    fn a_drive_is_stored_once_under_its_first_name() {
        let names = ["Z:".to_string(), r"\\nas\files".to_string()];
        let mut config = FilemoveConfig::default();
        config.drives.insert(r"\\NAS\files\".to_string(), DriveType::Hdd);
        config.drives.insert("C:".to_string(), DriveType::Nvme);
        set_drive_type(&mut config, &names, Some(DriveType::Ssd));
        assert_eq!(
            config.drives,
            [("C:".to_string(), DriveType::Nvme), ("Z:".to_string(), DriveType::Ssd)].into()
        );
        set_drive_type(&mut config, &names, None);
        assert_eq!(config.drives, [("C:".to_string(), DriveType::Nvme)].into());
    }

    #[test]
    fn a_default_limit_is_not_stored() {
        let mut config = FilemoveConfig::default();
        let [reading, _, threads] = &LIMITS;
        set_limit(&mut config, DriveType::Hdd, reading, NonZeroUsize::new(2));
        set_limit(&mut config, DriveType::Hdd, threads, NonZeroUsize::new(1));
        let limits = config.drive_config().limits(DriveType::Hdd);
        assert_eq!((limits.read_jobs.get(), limits.threads.get()), (2, 1));
        set_limit(&mut config, DriveType::Hdd, reading, None);
        set_limit(&mut config, DriveType::Hdd, threads, None);
        assert_eq!(config, FilemoveConfig::default());
    }
}
