//! Checking regions for items that come after an item they should precede.
//!
//! Within each run of ranked units between barriers,
//! a unit is misplaced when an earlier unit has a greater sort key.
//! The report names the first such earlier unit, which is where a fix would move the unit to.

use crate::layout::{Placement, Region, SortKey, Unit};
use crate::violation::{ItemLabel, Violation};

/// Return the violations of a region and the regions nested in it, sorted by line.
pub fn violations(region: &Region) -> Vec<Violation> {
    let mut found = Vec::new();
    collect_violations(region, &mut found);
    found.sort_by_key(|violation| violation.line);
    found
}

/// Add the violations of one region and its nested regions to `found`.
fn collect_violations(region: &Region, found: &mut Vec<Violation>) {
    let mut earlier: Vec<(SortKey, &Unit)> = Vec::new();
    for unit in &region.units {
        match unit.placement {
            Placement::Barrier => earlier.clear(),
            Placement::FollowPrevious => {}
            Placement::Ranked(key) => {
                if let Some((before_key, before)) = earlier.iter().find(|(earlier_key, _)| *earlier_key > key) {
                    found.push(Violation {
                        line: unit.line,
                        item: ItemLabel {
                            name: unit.label.clone(),
                            class: key.class,
                        },
                        before: ItemLabel {
                            name: before.label.clone(),
                            class: before_key.class,
                        },
                    });
                }
                earlier.push((key, unit));
            }
        }
        for nested in &unit.nested {
            collect_violations(nested, found);
        }
    }
}
