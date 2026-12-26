//! Registering filemove in the Windows registry for Explorer, for the current user only.
//!
//! The context menu gets "Paste with Filemove" on folders and drives, and "Filemove..." on files and folders.
//! Both start the window program, since Explorer would show a terminal for a console program.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use windows_registry::{CURRENT_USER, Key};

/// Key of the user with the file types and the shell extensions.
const CLASSES_KEY: &str = r"Software\Classes";

/// Name of the window program.
const GUI_NAME: &str = "filemove-gui.exe";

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
    /// The window program that Explorer starts.
    gui: PathBuf,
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

impl ExplorerIntegration {
    /// The registration of the programs that are installed next to this one.
    ///
    /// # Errors
    /// Returns an error if the path of this program is unknown.
    pub fn new() -> Result<Self> {
        let program = std::env::current_exe().context("Failed to find the installed programs")?;
        Ok(Self {
            classes: CLASSES_KEY.to_string(),
            gui: program.with_file_name(GUI_NAME),
        })
    }

    /// Add the entries to the context menu, or bring them up to date.
    ///
    /// # Errors
    /// Returns an error if the window program is missing or the registry cannot be written.
    pub fn register(&self) -> Result<()> {
        anyhow::ensure!(
            self.gui.is_file(),
            "The window program is not installed: {}",
            self.gui.display()
        );
        let classes = CURRENT_USER.create(&self.classes)?;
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

    /// Remove everything that [`Self::register`] added.
    ///
    /// # Errors
    /// Returns an error if the registry cannot be written.
    pub fn unregister(&self) -> Result<()> {
        let Ok(classes) = CURRENT_USER.options().read().write().open(&self.classes) else {
            return Ok(());
        };
        for entry in &MENU_ENTRIES {
            remove_key(&classes, entry.key).with_context(|| format!("Failed to remove {}", entry.key))?;
        }
        Ok(())
    }

    /// Whether the context menu starts this installation.
    #[must_use]
    pub fn is_registered(&self) -> bool {
        CURRENT_USER.open(&self.classes).is_ok_and(|classes| {
            MENU_ENTRIES.iter().all(|entry| {
                classes
                    .open(format!(r"{}\command", entry.key))
                    .and_then(|key| key.get_string(""))
                    .is_ok_and(|command| command == format!("\"{}\" {}", self.gui.display(), entry.arguments))
            })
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

/// The text of a path, which the registry functions take.
fn text(path: &Path) -> Result<&str> {
    path.to_str()
        .with_context(|| format!("The path is not valid Unicode: {}", path.display()))
}

#[cfg(test)]
mod test_explorer {
    use cli_tools_common::test_support::TempTree;

    use super::*;

    /// A registration below a key that is deleted again.
    struct TemporaryKey {
        integration: ExplorerIntegration,
        tree: TempTree,
    }

    impl TemporaryKey {
        fn new(name: &str) -> Self {
            let classes = format!(r"Software\filemove-test-{}-{name}", std::process::id());
            let tree = TempTree::new();
            let gui = tree.file("two words/filemove-gui.exe");
            Self {
                integration: ExplorerIntegration { classes, gui },
                tree,
            }
        }

        fn string(&self, path: &str, name: &str) -> String {
            let key = CURRENT_USER
                .open(format!(r"{}\{path}", self.integration.classes))
                .unwrap();
            key.get_string(name).unwrap()
        }

        fn child_count(&self) -> usize {
            CURRENT_USER
                .open(&self.integration.classes)
                .unwrap()
                .keys()
                .unwrap()
                .count()
        }
    }

    impl Drop for TemporaryKey {
        fn drop(&mut self) {
            let _ = CURRENT_USER.remove_tree(&self.integration.classes);
        }
    }

    #[test]
    fn unregister_leaves_nothing_behind() {
        let key = TemporaryKey::new("all");
        let integration = &key.integration;
        let gui = integration.gui.display();
        assert!(!integration.is_registered());
        integration.unregister().unwrap();

        integration.register().unwrap();
        integration.register().unwrap();
        assert!(integration.is_registered());
        assert_eq!(
            key.string(r"Directory\Background\shell\filemove.paste\command", ""),
            format!(r#""{gui}" paste "%V\.""#)
        );
        assert_eq!(
            key.string(r"*\shell\filemove.select\command", ""),
            format!(r#""{gui}" select "%1""#)
        );
        assert_eq!(key.string(r"*\shell\filemove.select", "MUIVerb"), "Filemove...");

        integration.unregister().unwrap();
        assert!(!integration.is_registered());
        assert_eq!(key.child_count(), 0);
    }

    #[test]
    fn entries_of_other_programs_are_kept() {
        let key = TemporaryKey::new("others");
        let classes = CURRENT_USER.create(&key.integration.classes).unwrap();
        classes.create(r"Directory\shell\other").unwrap();
        classes.create("Drive").unwrap().set_string("name", "value").unwrap();
        key.integration.register().unwrap();
        key.integration.unregister().unwrap();
        classes.open(r"Directory\shell\other").unwrap();
        assert!(classes.open(r"Directory\Background").is_err());
        assert_eq!(key.string("Drive", "name"), "value");
        assert_eq!(key.child_count(), 2);
    }

    #[test]
    fn another_installation_is_not_this_one() {
        let key = TemporaryKey::new("moved");
        key.integration.register().unwrap();
        let moved = ExplorerIntegration {
            gui: key.tree.file("moved.exe"),
            ..key.integration.clone()
        };
        assert!(!moved.is_registered());
        moved.register().unwrap();
        assert!(moved.is_registered());
        assert!(!key.integration.is_registered());
    }
}
