//! Order violations that the checker reports, and the direction each misplaced item moves in.

use std::fmt;

use crate::rank::RankClass;

/// An item that is out of place relative to the items around it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Violation {
    /// 1-based line where the misplaced item starts, including its doc comments and attributes.
    pub line: usize,
    /// The misplaced item.
    pub item: ItemLabel,
    /// Whether the misplaced item belongs before or after `other`.
    pub relation: Relation,
    /// The item that the misplaced item should move past.
    pub other: ItemLabel,
}

/// Name and rank class of an item in a report.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ItemLabel {
    /// Item kind and name, such as "fn run" or "impl Display for Report".
    pub name: String,
    /// Rank class that decides the position of the item.
    pub class: RankClass,
}

/// Direction a misplaced item should move in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Relation {
    /// The item belongs before an earlier item.
    Before,
    /// The item belongs after a later item.
    After,
}

impl fmt::Display for Violation {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{} should come {} {}", self.item, self.relation, self.other)
    }
}

impl fmt::Display for ItemLabel {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "`{}` ({})", self.name, self.class)
    }
}

impl fmt::Display for Relation {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::Before => "before",
            Self::After => "after",
        })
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
            relation: Relation::Before,
            other: ItemLabel {
                name: "fn helper".to_string(),
                class: RankClass::PrivateFunction,
            },
        };
        assert_eq!(
            violation.to_string(),
            "`pub fn run` (public function) should come before `fn helper` (private function)"
        );
    }

    #[test]
    fn an_item_that_moves_down_names_the_item_it_follows() {
        let violation = Violation {
            line: 1,
            item: ItemLabel {
                name: "fn helper".to_string(),
                class: RankClass::PrivateFunction,
            },
            relation: Relation::After,
            other: ItemLabel {
                name: "pub fn run".to_string(),
                class: RankClass::PublicFunction,
            },
        };
        assert_eq!(
            violation.to_string(),
            "`fn helper` (private function) should come after `pub fn run` (public function)"
        );
    }
}
