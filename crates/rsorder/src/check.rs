//! Checking regions for items that are out of order.
//!
//! Within each run of ranked units between barriers,
//! the longest subsequence of units that is already in order stays put,
//! and every other unit is reported once.
//! When several such subsequences are equally long, the earlier units stay put,
//! so of two swapped items the later one is reported.
//! A reported unit names the first earlier unit it belongs before,
//! or when it only sorts after later units, the last of those.

use crate::layout::{Placement, Region, SortKey, Unit};
use crate::violation::{ItemLabel, Relation, Violation};

/// A ranked unit of a run with its sort key.
#[derive(Clone, Copy)]
struct RankedUnit<'a> {
    /// Sort key of the unit.
    key: SortKey,
    /// The unit itself.
    unit: &'a Unit,
}

/// Return the violations of a region and the regions nested in it, sorted by line.
pub fn violations(region: &Region) -> Vec<Violation> {
    let mut found = Vec::new();
    collect_violations(region, &mut found);
    found.sort_by_key(|violation| violation.line);
    found
}

/// Add the violations of one region and its nested regions to `found`.
fn collect_violations(region: &Region, found: &mut Vec<Violation>) {
    let mut run: Vec<RankedUnit<'_>> = Vec::new();
    for unit in &region.units {
        match unit.placement {
            Placement::Barrier => {
                report_run(&run, found);
                run.clear();
            }
            Placement::FollowPrevious => {}
            Placement::Ranked(key) => run.push(RankedUnit { key, unit }),
        }
        for nested in &unit.nested {
            collect_violations(nested, found);
        }
    }
    report_run(&run, found);
}

/// Add a violation for every unit of a run outside its longest ordered subsequence.
fn report_run(run: &[RankedUnit<'_>], found: &mut Vec<Violation>) {
    let kept = ordered_subsequence(run);
    for (position, (entry, is_kept)) in run.iter().zip(kept).enumerate() {
        if is_kept {
            continue;
        }
        let earlier_greater = run.iter().take(position).find(|earlier| earlier.key > entry.key);
        let (relation, other) = match earlier_greater {
            Some(earlier) => (Relation::Before, earlier),
            None => match run.iter().skip(position + 1).rev().find(|later| later.key < entry.key) {
                Some(later) => (Relation::After, later),
                None => continue,
            },
        };
        found.push(Violation {
            line: entry.unit.line,
            item: label(entry),
            relation,
            other: label(other),
        });
    }
}

/// Return for each unit whether it belongs to a longest subsequence with non-decreasing keys.
///
/// The run is scanned from the end, keeping for every length the subsequence with the greatest first key,
/// which prefers keeping earlier units when several subsequences are equally long.
fn ordered_subsequence(run: &[RankedUnit<'_>]) -> Vec<bool> {
    let key_at = |position: usize| run.get(position).map(|entry| entry.key);
    let mut heads: Vec<usize> = Vec::new();
    let mut successors: Vec<Option<usize>> = vec![None; run.len()];
    for position in (0..run.len()).rev() {
        let key = key_at(position);
        let length = heads.partition_point(|&head| key_at(head) >= key);
        if let Some(successor) = successors.get_mut(position) {
            *successor = length.checked_sub(1).and_then(|previous| heads.get(previous).copied());
        }
        match heads.get_mut(length) {
            Some(head) => *head = position,
            None => heads.push(position),
        }
    }
    let mut kept = vec![false; run.len()];
    let mut next = heads.last().copied();
    while let Some(position) = next {
        if let Some(flag) = kept.get_mut(position) {
            *flag = true;
        }
        next = successors.get(position).copied().flatten();
    }
    kept
}

/// Return the report label of a ranked unit.
fn label(entry: &RankedUnit<'_>) -> ItemLabel {
    ItemLabel {
        name: entry.unit.label.clone(),
        class: entry.key.class,
    }
}

#[cfg(test)]
mod test_report_run_relations {
    use crate::{Relation, check_source};

    #[test]
    fn prefers_first_strictly_greater_earlier_item_over_equal_rank() {
        let code = "const FIRST: u8 = 1;\nfn helper() {}\nconst SECOND: u8 = 2;\n";
        let violations = check_source(code).unwrap();
        assert_eq!(violations.len(), 1);
        assert_eq!(violations[0].item.name, "const SECOND");
        assert_eq!(violations[0].relation, Relation::Before);
        assert_eq!(violations[0].other.name, "fn helper");
    }

    #[test]
    fn reports_after_strictly_smaller_later_item_skipping_self_and_equal_ranks() {
        // Position 2 (fn helper) is misplaced with no earlier greater item,
        // and must report `after fn b`, not itself or `fn tail`.
        let code = concat!(
            "const A: u8 = 1;\n",
            "pub struct Item;\n",
            "fn helper() {}\n",
            "pub fn a() {}\n",
            "pub fn b() {}\n",
            "fn tail() {}\n",
        );
        let violations = check_source(code).unwrap();
        assert_eq!(violations.len(), 1);
        assert_eq!(violations[0].item.name, "fn helper");
        assert_eq!(violations[0].relation, Relation::After);
        assert_eq!(violations[0].other.name, "fn b");
    }
}
