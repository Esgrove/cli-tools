//! Registering filemove in the Windows registry for Explorer, for the current user only.
//!
//! The context menu gets "Paste with Filemove" on folders and drives, and "Filemove..." on files and folders.
//! Both start the window program, since Explorer would show a terminal for a console program.
//! The shell extension also takes over the pastes and drops that Explorer would perform itself.
//! It reads [`ShellSettings`] from the registry, so it needs no config file inside Explorer.

use std::path::{Path, PathBuf};
use std::ptr;

use anyhow::{Context, Result};
use windows_registry::{CURRENT_USER, Key};
use windows_sys::Win32::UI::Shell::{SHCNE_ASSOCCHANGED, SHCNF_IDLIST, SHChangeNotify};

use crate::config::BypassKey;

/// Key of the user with the file types and the shell extensions.
const CLASSES_KEY: &str = r"Software\Classes";

/// Key of the user with the settings of the shell extension.
const SETTINGS_KEY: &str = r"Software\filemove";

/// Name of the window program.
const GUI_NAME: &str = "filemove-gui.exe";

/// Name of the shell extension.
const LIBRARY_NAME: &str = "filemove_shell.dll";

/// Class identifier of the shell extension, which has the same number in its code.
const HANDLER_CLASS: &str = "{0324EBBD-72E7-4735-8C31-0F05B5ED527E}";

/// Keys below the classes that name the drop handlers of folders.
const HANDLER_KEYS: [&str; 3] = [
    r"Directory\shellex\DragDropHandlers\filemove",
    r"Drive\shellex\DragDropHandlers\filemove",
    r"Folder\shellex\DragDropHandlers\filemove",
];

/// Value with the path of the window program.
const PROGRAM_VALUE: &str = "Program";

/// Value with the key that leaves a drop to Explorer.
const BYPASS_KEY_VALUE: &str = "BypassKey";

/// The entries of the context menu.
const MENU_ENTRIES: [MenuEntry; 6] = [
    MenuEntry::paste(r"Directory\shell\filemove.paste"),
    MenuEntry::paste(r"Directory\Background\shell\filemove.paste"),
    MenuEntry::paste(r"Drive\shell\filemove.paste"),
    MenuEntry::paste(r"DesktopBackground\shell\filemove.paste"),
    MenuEntry::select(r"*\shell\filemove.select"),
    MenuEntry::select(r"Directory\shell\filemove.select"),
];

/// The registration of one installation.
#[derive(Debug, Clone)]
pub struct ExplorerIntegration {
    /// Key below the one of the user that holds the classes.
    classes: String,
    /// Key below the one of the user for the settings of the shell extension.
    settings: String,
    /// The window program that Explorer starts.
    gui: PathBuf,
    /// The shell extension.
    library: PathBuf,
}

/// What the shell extension has to know.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShellSettings {
    /// The window program that takes the files.
    pub gui: PathBuf,
    /// Windows number of the key that leaves a drop to Explorer while it is held, or 0.
    pub bypass_key: u32,
}

/// One entry of the context menu.
struct MenuEntry {
    /// Key below the classes. Its last part names the entry.
    key: &'static str,
    /// What the menu shows.
    label: &'static str,
    /// Arguments of the window program.
    arguments: &'static str,
    /// How Explorer treats several selected items.
    multiple: &'static str,
}

/// How much of Explorer goes through filemove.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExplorerScope {
    /// Nothing.
    Off,
    /// Only the entries in the context menu.
    Menu,
    /// The entries, and every paste and drop that filemove can take.
    Full,
}

impl ExplorerIntegration {
    /// The registration of the programs that are installed next to this one.
    ///
    /// # Errors
    /// Returns an error if the path of this program is unknown.
    pub fn new() -> Result<Self> {
        let program = std::env::current_exe().context("Failed to find the installed programs")?;
        Ok(Self {
            classes: CLASSES_KEY.to_string(),
            settings: SETTINGS_KEY.to_string(),
            gui: program.with_file_name(GUI_NAME),
            library: program.with_file_name(LIBRARY_NAME),
        })
    }

    /// A registration below another key of the user, for the programs in a directory.
    #[cfg(any(test, feature = "test-support"))]
    pub(crate) fn below(root: &str, directory: &Path) -> Self {
        Self {
            classes: format!(r"{root}\classes"),
            settings: format!(r"{root}\settings"),
            gui: directory.join(GUI_NAME),
            library: directory.join(LIBRARY_NAME),
        }
    }

    /// Register this installation with the given scope, and remove what the scope does not include.
    ///
    /// The entries of another installation are replaced.
    ///
    /// # Errors
    /// Returns an error if a program is missing or the registry cannot be written.
    pub fn set(&self, scope: ExplorerScope, bypass_key: BypassKey) -> Result<()> {
        let has_menu = scope != ExplorerScope::Off;
        let has_library = scope == ExplorerScope::Full;
        for (is_needed, path) in [(has_menu, &self.gui), (has_library, &self.library)] {
            anyhow::ensure!(!is_needed || path.is_file(), "Not installed: {}", path.display());
        }
        let classes = CURRENT_USER.create(&self.classes)?;
        if has_menu {
            self.write_menu(&classes)?;
        } else {
            for entry in &MENU_ENTRIES {
                remove_key(&classes, entry.key)?;
            }
        }
        if has_library {
            self.write_library(&classes, bypass_key)
                .context("Failed to register the shell extension")?;
        } else {
            for key in HANDLER_KEYS {
                remove_key(&classes, key)?;
            }
            remove_key(&classes, &class_key())?;
            remove_key(CURRENT_USER, &self.settings)?;
        }
        if self.classes == CLASSES_KEY {
            notify_explorer();
        }
        Ok(())
    }

    /// The settings of the shell extension, while it is on.
    #[must_use]
    pub fn shell_settings(&self) -> Option<ShellSettings> {
        ShellSettings::load_from(&self.settings)
    }

    /// What is registered for this installation.
    #[must_use]
    pub fn scope(&self) -> ExplorerScope {
        let has_value = |path: &str, expected: &str| {
            CURRENT_USER
                .open(format!(r"{}\{path}", self.classes))
                .and_then(|key| key.get_string(""))
                .is_ok_and(|value| value == expected)
        };
        let has_menu = MENU_ENTRIES.iter().all(|entry| {
            let command = format!("\"{}\" {}", self.gui.display(), entry.arguments);
            has_value(&format!(r"{}\command", entry.key), &command)
        });
        let has_library = HANDLER_KEYS.iter().all(|key| has_value(key, HANDLER_CLASS))
            && has_value(
                &format!(r"{}\InprocServer32", class_key()),
                &self.library.to_string_lossy(),
            )
            && ShellSettings::load_from(&self.settings).is_some_and(|settings| settings.gui == self.gui);
        match (has_menu, has_library) {
            (true, true) => ExplorerScope::Full,
            (true, false) => ExplorerScope::Menu,
            (false, _) => ExplorerScope::Off,
        }
    }

    /// Write the entries of the context menu.
    fn write_menu(&self, classes: &Key) -> Result<()> {
        let gui = text(&self.gui)?;
        for entry in &MENU_ENTRIES {
            let write = || {
                let key = classes.create(entry.key)?;
                key.set_string("MUIVerb", entry.label)?;
                key.set_string("Icon", format!("\"{gui}\""))?;
                key.set_string("MultiSelectModel", entry.multiple)?;
                key.create("command")?
                    .set_string("", format!("\"{gui}\" {}", entry.arguments))
            };
            write().with_context(|| format!("Failed to register {}", entry.key))?;
        }
        Ok(())
    }

    /// Write the shell extension with its settings, and at last the handlers that make Explorer load it.
    fn write_library(&self, classes: &Key, bypass_key: BypassKey) -> Result<()> {
        let settings = CURRENT_USER.create(&self.settings)?;
        settings.set_string(PROGRAM_VALUE, text(&self.gui)?)?;
        settings.set_u32(BYPASS_KEY_VALUE, bypass_key.virtual_key())?;
        let class = classes.create(class_key())?;
        class.set_string("", "Filemove drop handler")?;
        // Without this value Explorer ignores the default item of a handler.
        class.set_string("MayChangeDefaultMenu", "")?;
        let server = class.create("InprocServer32")?;
        server.set_string("", text(&self.library)?)?;
        server.set_string("ThreadingModel", "Apartment")?;
        for key in HANDLER_KEYS {
            classes.create(key)?.set_string("", HANDLER_CLASS)?;
        }
        Ok(())
    }
}

impl ShellSettings {
    /// Read what [`ExplorerIntegration::set`] stored. Returns `None` when the shell extension is off.
    #[must_use]
    pub fn load() -> Option<Self> {
        Self::load_from(SETTINGS_KEY)
    }

    /// Read the settings below this key of the user.
    fn load_from(path: &str) -> Option<Self> {
        let key = CURRENT_USER.open(path).ok()?;
        Some(Self {
            gui: key.get_string(PROGRAM_VALUE).ok()?.into(),
            bypass_key: key.get_u32(BYPASS_KEY_VALUE).unwrap_or(0),
        })
    }
}

impl MenuEntry {
    /// An entry that pastes into the folder that was clicked.
    const fn paste(key: &'static str) -> Self {
        Self {
            key,
            label: "Paste with Filemove",
            // The root of a drive ends with a backslash, which would escape the quote that follows it.
            arguments: r#"paste "%V\.""#,
            multiple: "Single",
        }
    }

    /// An entry that hands the clicked items to the window. Explorer starts the program once per item.
    const fn select(key: &'static str) -> Self {
        Self {
            key,
            label: "Filemove...",
            arguments: r#"select "%1""#,
            // Other models hide the entry when more than 15 items are selected.
            multiple: "Player",
        }
    }
}

/// Delete a key with everything below it, and the keys above it that are empty then.
fn remove_key(classes: &Key, path: &str) -> Result<()> {
    if classes.open(path).is_err() {
        return Ok(());
    }
    classes.remove_tree(path)?;
    let mut path = path;
    while let Some((parent, _)) = path.rsplit_once('\\') {
        let key = classes.open(parent)?;
        if key.keys()?.next().is_some() || key.values()?.next().is_some() {
            break;
        }
        drop(key);
        classes.remove_tree(parent)?;
        path = parent;
    }
    Ok(())
}

/// Key of the shell extension below the classes.
fn class_key() -> String {
    format!(r"CLSID\{HANDLER_CLASS}")
}

/// Tell Explorer that handlers were added or removed, so it needs no restart.
fn notify_explorer() {
    #[expect(unsafe_code, reason = "calls the Win32 shell API")]
    // SAFETY: This event takes no items.
    unsafe {
        SHChangeNotify(SHCNE_ASSOCCHANGED.cast_signed(), SHCNF_IDLIST, ptr::null(), ptr::null());
    }
}

/// The text of a path, which the registry functions take.
fn text(path: &Path) -> Result<&str> {
    path.to_str()
        .with_context(|| format!("The path is not valid Unicode: {}", path.display()))
}

#[cfg(test)]
mod test_explorer {
    use super::*;
    use crate::test_support::TemporaryExplorer;

    /// A registration below a key that is deleted again.
    struct Setup(TemporaryExplorer);

    impl Setup {
        fn new(name: &str) -> Self {
            Self(TemporaryExplorer::new(name))
        }

        fn set(&self, scope: ExplorerScope) {
            self.0.integration.set(scope, BypassKey::ScrollLock).unwrap();
            assert_eq!(self.0.integration.scope(), scope);
        }

        fn string(&self, path: &str, name: &str) -> String {
            let key = CURRENT_USER.open(format!(r"{}\{path}", self.0.integration.classes));
            key.unwrap().get_string(name).unwrap()
        }

        /// Names of the keys below the classes.
        fn classes(&self) -> Vec<String> {
            let classes = CURRENT_USER.open(&self.0.integration.classes).unwrap();
            classes.keys().unwrap().collect()
        }
    }

    #[test]
    fn turning_it_off_leaves_nothing_behind() {
        let setup = Setup::new("all");
        assert_eq!(setup.0.integration.scope(), ExplorerScope::Off);
        for scope in [
            ExplorerScope::Off,
            ExplorerScope::Menu,
            ExplorerScope::Menu,
            ExplorerScope::Off,
            ExplorerScope::Full,
            ExplorerScope::Full,
            ExplorerScope::Off,
        ] {
            setup.set(scope);
            if scope == ExplorerScope::Off {
                assert_eq!(setup.classes(), Vec::<String>::new());
                assert_eq!(setup.0.integration.shell_settings(), None);
            }
        }
    }

    #[test]
    fn the_menu_starts_the_window_program() {
        let setup = Setup::new("menu");
        setup.set(ExplorerScope::Menu);
        let gui = setup.0.integration.gui.display();
        assert_eq!(
            setup.string(r"Directory\Background\shell\filemove.paste\command", ""),
            format!(r#""{gui}" paste "%V\.""#)
        );
        assert_eq!(
            setup.string(r"*\shell\filemove.select\command", ""),
            format!(r#""{gui}" select "%1""#)
        );
        assert_eq!(setup.string(r"*\shell\filemove.select", "MUIVerb"), "Filemove...");
    }

    #[test]
    fn the_shell_extension_is_registered_with_its_settings() {
        let setup = Setup::new("full");
        setup.set(ExplorerScope::Full);
        let server = format!(r"CLSID\{HANDLER_CLASS}\InprocServer32");
        assert_eq!(setup.string(&server, ""), setup.0.integration.library.to_string_lossy());
        assert_eq!(setup.string(&server, "ThreadingModel"), "Apartment");
        assert_eq!(
            setup.string(&format!(r"CLSID\{HANDLER_CLASS}"), "MayChangeDefaultMenu"),
            ""
        );
        assert_eq!(
            setup.0.integration.shell_settings(),
            Some(ShellSettings {
                gui: setup.0.integration.gui.clone(),
                bypass_key: BypassKey::ScrollLock.virtual_key(),
            })
        );
        // The menu alone turns the shell extension off again.
        setup.set(ExplorerScope::Menu);
        assert_eq!(setup.0.integration.shell_settings(), None);
        assert!(!setup.classes().contains(&"CLSID".to_string()));
    }

    #[test]
    fn entries_of_other_programs_are_kept() {
        let setup = Setup::new("others");
        let classes = CURRENT_USER.create(&setup.0.integration.classes).unwrap();
        classes.create(r"Directory\shell\other").unwrap();
        classes.create("Drive").unwrap().set_string("name", "value").unwrap();
        setup.set(ExplorerScope::Full);
        setup.set(ExplorerScope::Off);
        classes.open(r"Directory\shell\other").unwrap();
        assert!(classes.open(r"Directory\Background").is_err());
        assert_eq!(setup.string("Drive", "name"), "value");
        assert_eq!(setup.classes(), ["Directory", "Drive"]);
    }

    #[test]
    fn another_installation_is_not_this_one() {
        let setup = Setup::new("moved");
        setup.set(ExplorerScope::Menu);
        let moved = ExplorerIntegration {
            gui: setup.0.tree.file("moved.exe"),
            ..setup.0.integration.clone()
        };
        assert_eq!(moved.scope(), ExplorerScope::Off);
        moved.set(ExplorerScope::Full, BypassKey::Off).unwrap();
        assert_eq!(moved.scope(), ExplorerScope::Full);
        assert_eq!(setup.0.integration.scope(), ExplorerScope::Off);
    }

    #[test]
    fn missing_programs_are_not_registered() {
        let setup = Setup::new("missing");
        let missing = ExplorerIntegration {
            library: setup.0.tree.join("missing.dll"),
            ..setup.0.integration.clone()
        };
        missing.set(ExplorerScope::Full, BypassKey::Off).unwrap_err();
        assert_eq!(missing.scope(), ExplorerScope::Off);
        missing.set(ExplorerScope::Menu, BypassKey::Off).unwrap();
        assert_eq!(missing.scope(), ExplorerScope::Menu);
    }
}
