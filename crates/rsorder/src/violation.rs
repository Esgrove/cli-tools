//! Order violations that the checker reports.

use std::fmt;

use crate::rank::RankClass;

/// An item that comes after an item it should precede.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Violation {
    /// 1-based line where the misplaced item starts, including its doc comments and attributes.
    pub line: usize,
    /// The misplaced item.
    pub item: ItemLabel,
    /// The first earlier item that the misplaced item should come before.
    pub before: ItemLabel,
}

/// Name and rank class of an item in a report.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ItemLabel {
    /// Item kind and name, such as "fn run" or "impl Display for Report".
    pub name: String,
    /// Rank class that decides the position of the item.
    pub class: RankClass,
}

impl fmt::Display for Violation {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{} should come before {}", self.item, self.before)
    }
}

impl fmt::Display for ItemLabel {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "`{}` ({})", self.name, self.class)
    }
}

#[cfg(test)]
mod test_display {
    use super::*;

    #[test]
    fn names_both_items_and_their_classes() {
        let violation = Violation {
            line: 3,
            item: ItemLabel {
                name: "pub fn run".to_string(),
                class: RankClass::PublicFunction,
            },
            before: ItemLabel {
                name: "fn helper".to_string(),
                class: RankClass::PrivateFunction,
            },
        };
        assert_eq!(
            violation.to_string(),
            "`pub fn run` (public function) should come before `fn helper` (private function)"
        );
    }
}
