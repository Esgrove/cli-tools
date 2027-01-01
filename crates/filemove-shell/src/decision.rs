//! Deciding which drops filemove takes from Explorer.
//!
//! [`Offer::decide`] is the whole rule. Everything that it does not clearly understand stays with Explorer.

use std::path::{Path, PathBuf};

use cli_tools_filemove::Operation;

/// Identifier of "Copy here" in the drop menu of Explorer.
pub const EXPLORER_COPY_ITEM: u32 = 1;

/// Identifier of "Move here" in the drop menu of Explorer.
pub const EXPLORER_MOVE_ITEM: u32 = 2;

/// What Explorer is about to do, and what filemove is allowed to do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Offer {
    /// The item that Explorer runs when the user does not choose one, if there is any.
    pub default_item: Option<u32>,
    /// Whether the data names items of the shell, which Explorer always adds and most other programs do not.
    pub has_shell_items: bool,
    /// The files and directories. Virtual items, as from a zip folder or a phone, have no paths.
    pub sources: Vec<PathBuf>,
    /// The folder that receives them, if it is one of the file system.
    pub target: Option<PathBuf>,
    /// Whether the user holds the key that leaves the operation to Explorer.
    pub is_bypassed: bool,
    /// Whether the window program exists.
    pub has_program: bool,
}

/// Why a drop stays with Explorer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Declined {
    /// The user holds the bypass key.
    Bypassed,
    /// The window program is not installed.
    NoProgram,
    /// Explorer would create a link, or something that is not known here.
    OtherOperation,
    /// Another program made the data, and may delete its files right after the drop.
    ForeignData,
    /// The items are not files, or their paths cannot be used.
    NoFiles,
    /// The target is not a folder of the file system, such as the recycle bin.
    NoTarget,
    /// Explorer has its own names for a copy next to its source, and nothing to do for such a move.
    SameFolder,
    /// A folder cannot go into itself. Explorer explains that.
    InsideItself,
}

impl Offer {
    /// Decide whether filemove copies or moves the files, or why it does not.
    ///
    /// # Errors
    /// Returns the reason when the drop is left to Explorer.
    pub fn decide(&self) -> Result<Operation, Declined> {
        if self.is_bypassed {
            return Err(Declined::Bypassed);
        }
        if !self.has_program {
            return Err(Declined::NoProgram);
        }
        let operation = match self.default_item {
            Some(EXPLORER_COPY_ITEM) => Operation::Copy,
            Some(EXPLORER_MOVE_ITEM) => Operation::Move,
            _ => return Err(Declined::OtherOperation),
        };
        if !self.has_shell_items {
            return Err(Declined::ForeignData);
        }
        let is_usable = |path: &PathBuf| path.is_absolute() && path.file_name().is_some() && !has_line_break(path);
        if self.sources.is_empty() || !self.sources.iter().all(is_usable) {
            return Err(Declined::NoFiles);
        }
        let target = self
            .target
            .as_deref()
            .filter(|path| path.is_absolute())
            .ok_or(Declined::NoTarget)?;
        for source in &self.sources {
            if source.parent().is_some_and(|parent| is_same_path(parent, target)) {
                return Err(Declined::SameFolder);
            }
            if target.ancestors().any(|ancestor| is_same_path(ancestor, source)) {
                return Err(Declined::InsideItself);
            }
        }
        Ok(operation)
    }
}

/// Whether a path would take more than one line of the list that names the sources.
fn has_line_break(path: &Path) -> bool {
    path.as_os_str()
        .as_encoded_bytes()
        .iter()
        .any(|byte| matches!(byte, b'\n' | b'\r'))
}

/// Compare two paths without regard to letter case and a trailing separator, as Windows does.
fn is_same_path(first: &Path, second: &Path) -> bool {
    let lowercase = |path: &Path| PathBuf::from(path.to_string_lossy().to_lowercase());
    first == second || lowercase(first) == lowercase(second)
}

#[cfg(test)]
mod test_decision {
    use super::*;

    /// A drop that is taken as a move.
    fn offer() -> Offer {
        Offer {
            default_item: Some(EXPLORER_MOVE_ITEM),
            has_shell_items: true,
            sources: vec![PathBuf::from(r"C:\from\one.txt"), PathBuf::from(r"C:\from\directory")],
            target: Some(PathBuf::from(r"D:\to")),
            is_bypassed: false,
            has_program: true,
        }
    }

    /// An offer with other sources and another target.
    fn paths(sources: &[&str], target: &str) -> Offer {
        Offer {
            sources: sources.iter().map(PathBuf::from).collect(),
            target: Some(PathBuf::from(target)),
            ..offer()
        }
    }

    #[test]
    fn explorer_decides_between_copy_and_move() {
        assert_eq!(offer().decide(), Ok(Operation::Move));
        let copy = Offer {
            default_item: Some(EXPLORER_COPY_ITEM),
            ..offer()
        };
        assert_eq!(copy.decide(), Ok(Operation::Copy));
        assert_eq!(paths(&[r"\\server\share\one"], r"C:\").decide(), Ok(Operation::Move));
        // A longer name only starts like the source.
        assert_eq!(paths(&[r"C:\from"], r"C:\from here\to").decide(), Ok(Operation::Move));
    }

    #[test]
    fn everything_else_stays_with_explorer() {
        for (expected, offer) in [
            (
                Declined::Bypassed,
                Offer {
                    is_bypassed: true,
                    ..offer()
                },
            ),
            (
                Declined::NoProgram,
                Offer {
                    has_program: false,
                    ..offer()
                },
            ),
            (
                Declined::OtherOperation,
                Offer {
                    default_item: Some(3),
                    ..offer()
                },
            ),
            (
                Declined::OtherOperation,
                Offer {
                    default_item: None,
                    ..offer()
                },
            ),
            (
                Declined::ForeignData,
                Offer {
                    has_shell_items: false,
                    ..offer()
                },
            ),
            (Declined::NoFiles, paths(&[], r"D:\to")),
            (Declined::NoFiles, paths(&[r"C:\"], r"D:\to")),
            (Declined::NoFiles, paths(&[r"C:\from\one", "relative"], r"D:\to")),
            (Declined::NoFiles, paths(&["C:\\from\\one\ntwo"], r"D:\to")),
            (
                Declined::NoTarget,
                Offer {
                    target: None,
                    ..offer()
                },
            ),
            (Declined::NoTarget, paths(&[r"C:\from\one"], "")),
            (Declined::SameFolder, paths(&[r"C:\from\one"], r"c:\FROM")),
            (Declined::SameFolder, paths(&[r"C:\one"], r"C:\")),
            (Declined::InsideItself, paths(&[r"C:\from"], r"C:\From\a\b")),
            (Declined::InsideItself, paths(&[r"D:\x", r"C:\from"], r"C:\from")),
            (Declined::InsideItself, paths(&[r"C:\from\"], r"C:\FROM")),
            (Declined::SameFolder, paths(&[r"C:\from\one"], r"C:\FROM\")),
        ] {
            assert_eq!(offer.decide(), Err(expected), "{offer:?}");
        }
    }
}

#[cfg(test)]
mod test_decision_properties {
    use proptest::prelude::*;

    use super::*;

    /// Paths that often contain each other.
    fn path() -> impl Strategy<Value = PathBuf> {
        proptest::collection::vec(prop_oneof!["a", "A", "b", "..", ""], 0..4)
            .prop_map(|parts| PathBuf::from(format!(r"C:\{}", parts.join(r"\"))))
    }

    proptest! {
        #[test]
        fn a_taken_drop_is_always_safe(
            default_item in proptest::option::of(0_u32..4),
            has_shell_items: bool,
            sources in proptest::collection::vec(path(), 0..3),
            target in proptest::option::of(path()),
            is_bypassed: bool,
            has_program: bool,
        ) {
            let offer = Offer { default_item, has_shell_items, sources, target, is_bypassed, has_program };
            if let Ok(operation) = offer.decide() {
                prop_assert!(has_shell_items && has_program && !is_bypassed);
                prop_assert!(!offer.sources.is_empty());
                let expected = if operation == Operation::Copy { EXPLORER_COPY_ITEM } else { EXPLORER_MOVE_ITEM };
                prop_assert_eq!(default_item, Some(expected));
                let lowercase = |path: &Path| PathBuf::from(path.to_string_lossy().to_lowercase());
                let target = lowercase(offer.target.as_deref().unwrap());
                for source in &offer.sources {
                    prop_assert!(!target.starts_with(lowercase(source)));
                    prop_assert!(lowercase(source).parent() != Some(&target));
                }
            }
        }
    }
}
