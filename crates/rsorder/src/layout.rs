//! The ordered regions of a source file and the units they hold.
//!
//! A region is the part of a file, inline module, or inherent impl block whose items are ordered,
//! from after its opening brace or inner attributes to its closing brace or first `#[cfg(test)]` module.
//! Each unit is one item of the region with its byte range, its sort key, and the regions nested inside it.
//! The checker reads the sort keys, and the fixer rearranges the units by them.

use std::collections::HashMap;
use std::ops::Range;

use syn::spanned::Spanned;
use syn::{ImplItem, Item, ItemImpl, ItemMod};

use crate::rank::{
    ItemClass, RankClass, classify_impl_item, classify_item, has_inner_attribute, is_test_module, item_invokes_macro,
    unexported_macro_rules_name,
};
use crate::source::LineIndex;

/// Ordered part of a file, inline module, or inherent impl block.
#[derive(Debug)]
pub struct Region {
    /// Byte offset where the ordered part starts.
    pub(crate) start: usize,
    /// Byte offset where the ordered part ends.
    pub(crate) end: usize,
    /// Items of the region in source order.
    pub(crate) units: Vec<Unit>,
}

/// One item of a region.
#[derive(Debug)]
pub struct Unit {
    /// Label naming the item in reports.
    pub(crate) label: String,
    /// Byte range of the item, from its first attribute or doc comment to its last token.
    pub(crate) span: Range<usize>,
    /// 1-based line where the item starts.
    pub(crate) line: usize,
    /// How the item takes part in the ordering.
    pub(crate) placement: Placement,
    /// Regions inside the item, from an inline module or an inherent impl block.
    pub(crate) nested: Vec<Region>,
}

/// Sort key of a ranked item.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct SortKey {
    /// Rank class of the item.
    pub(crate) class: RankClass,
    /// Position among items of the same class, used for impl blocks in the order of their types.
    pub(crate) position: usize,
}

/// How a unit takes part in the ordering.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Placement {
    /// An item ordered by its sort key.
    Ranked(SortKey),
    /// An item that keeps its place and splits the region into separately ordered runs.
    Barrier,
    /// A `macro_rules!` definition that stays directly after the item before it.
    FollowPrevious,
}

/// Build the ordered region of a whole file.
pub fn file_region(file: &syn::File, index: &LineIndex<'_>) -> Region {
    let start = file
        .attrs
        .iter()
        .map(|attribute| index.range(attribute.span()).end)
        .max()
        .unwrap_or(0);
    item_region(&file.items, index.before_carriage_return(start), index.len(), index)
}

/// Build the region of a list of file or module items, ending at the first inline test module.
fn item_region(items: &[Item], start: usize, end: usize, index: &LineIndex<'_>) -> Region {
    let mut classified = Vec::new();
    let mut region_end = end;
    let mut item_limit = items.len();
    for (position, item) in items.iter().enumerate() {
        if let Item::Mod(module) = item
            && is_test_module(module)
        {
            region_end = index.range(item.span()).start;
            item_limit = position;
            break;
        }
        let (class, label) = classify_item(item);
        let span = index.range(item.span());
        let unit = Unit {
            label,
            line: index.line_number(span.start),
            span,
            placement: Placement::Barrier,
            nested: nested_regions(item, index),
        };
        classified.push((class, unit));
    }
    let region_items = items.get(..item_limit).unwrap_or(items);
    let type_positions = type_positions(&classified);
    let units = classified
        .into_iter()
        .enumerate()
        .map(|(item_index, (class, mut unit))| {
            unit.placement = match class {
                ItemClass::Ranked(class) => Placement::Ranked(SortKey { class, position: 0 }),
                ItemClass::Impl { type_name } => Placement::Ranked(SortKey {
                    class: RankClass::Impl,
                    position: type_name
                        .and_then(|name| type_positions.get(&name).copied())
                        .unwrap_or(usize::MAX),
                }),
                ItemClass::Barrier => Placement::Barrier,
                ItemClass::FollowPrevious => {
                    let is_macro_barrier = region_items
                        .get(item_index)
                        .and_then(unexported_macro_rules_name)
                        .is_some_and(|macro_name| {
                            let invoked_in_region = region_items.iter().enumerate().any(|(other_index, other)| {
                                other_index != item_index && item_invokes_macro(other, &macro_name)
                            });
                            let followed_by_external_mod = region_items
                                .get(item_index + 1..)
                                .unwrap_or_default()
                                .iter()
                                .any(item_contains_external_mod);
                            invoked_in_region || followed_by_external_mod
                        });
                    if is_macro_barrier {
                        Placement::Barrier
                    } else {
                        Placement::FollowPrevious
                    }
                }
            };
            unit
        })
        .collect();
    Region {
        start,
        end: region_end,
        units,
    }
}

/// Return the position of every type defined in the region, in the order the types end up after sorting.
///
/// Using the sorted order keeps the impl blocks in place once a fix has moved the types,
/// so checking a fixed file reports nothing.
fn type_positions(classified: &[(ItemClass, Unit)]) -> HashMap<String, usize> {
    let mut types: Vec<(RankClass, &str)> = classified
        .iter()
        .filter_map(|(class, unit)| match class {
            ItemClass::Ranked(rank) if rank.is_type_definition() => {
                unit.label.split_once(' ').map(|(_, name)| (*rank, name))
            }
            _ => None,
        })
        .collect();
    types.sort_by_key(|(rank, _)| *rank);
    let mut positions = HashMap::new();
    for (position, (_, name)) in types.into_iter().enumerate() {
        positions.entry(name.to_string()).or_insert(position);
    }
    positions
}

/// Return the regions inside an item: the body of an inline module or of an inherent impl block.
fn nested_regions(item: &Item, index: &LineIndex<'_>) -> Vec<Region> {
    match item {
        Item::Mod(module) => module_region(module, index).into_iter().collect(),
        Item::Impl(implementation) => impl_region(implementation, index).into_iter().collect(),
        _ => Vec::new(),
    }
}

/// Build the region of an inline module body.
fn module_region(module: &ItemMod, index: &LineIndex<'_>) -> Option<Region> {
    let (brace, items) = module.content.as_ref()?;
    let open = index.range(brace.span.open()).end;
    let start = module
        .attrs
        .iter()
        .filter(|attribute| matches!(attribute.style, syn::AttrStyle::Inner(_)))
        .map(|attribute| index.range(attribute.span()).end)
        .fold(open, usize::max);
    let end = index.range(brace.span.close()).start;
    Some(item_region(items, index.before_carriage_return(start), end, index))
}

/// Build the region of an inherent impl block body, or `None` for a trait implementation.
fn impl_region(implementation: &ItemImpl, index: &LineIndex<'_>) -> Option<Region> {
    if implementation.trait_.is_some() || has_inner_attribute(&implementation.attrs) {
        return None;
    }
    let start = index.range(implementation.brace_token.span.open()).end;
    let end = index.range(implementation.brace_token.span.close()).start;
    let units = implementation
        .items
        .iter()
        .map(|member| impl_unit(member, index))
        .collect();
    Some(Region { start, end, units })
}

/// Build the unit of one inherent impl member.
fn impl_unit(member: &ImplItem, index: &LineIndex<'_>) -> Unit {
    let (class, label) = classify_impl_item(member);
    let span = index.range(member.span());
    Unit {
        label,
        line: index.line_number(span.start),
        span,
        placement: class.map_or(Placement::Barrier, |class| {
            Placement::Ranked(SortKey { class, position: 0 })
        }),
        nested: Vec::new(),
    }
}

/// Return whether `item` is an external `mod name;` declaration,
/// or an inline module containing one, whose separate file could invoke a textually scoped macro.
fn item_contains_external_mod(item: &Item) -> bool {
    let Item::Mod(module) = item else {
        return false;
    };
    match &module.content {
        None => true,
        Some((_, nested_items)) => nested_items.iter().any(item_contains_external_mod),
    }
}

#[cfg(test)]
mod test_regions {
    use super::*;
    use crate::source::with_parsed;

    fn labels_and_keys(code: &str) -> Vec<(String, Placement)> {
        with_parsed(code, |file, index| {
            let region = file_region(file, index);
            Ok(region
                .units
                .into_iter()
                .map(|unit| (unit.label, unit.placement))
                .collect())
        })
        .unwrap()
    }

    #[test]
    fn spans_start_at_the_doc_comment() {
        let code = "//! Module.\n\n/// Docs.\n#[derive(Debug)]\nstruct A;\n";
        with_parsed(code, |file, index| {
            let region = file_region(file, index);
            let unit = &region.units[0];
            assert_eq!(
                code.get(unit.span.clone()).unwrap(),
                "/// Docs.\n#[derive(Debug)]\nstruct A;"
            );
            assert_eq!(unit.line, 3);
            assert_eq!(code.get(..region.start).unwrap(), "//! Module.");
            Ok(())
        })
        .unwrap();
    }

    #[test]
    fn the_region_ends_at_the_first_inline_test_module() {
        let code = "fn a() {}\n\n#[cfg(test)]\nmod tests {}\n\nfn b() {}\n";
        with_parsed(code, |file, index| {
            let region = file_region(file, index);
            assert_eq!(region.units.len(), 1);
            assert_eq!(
                code.get(region.end..).unwrap(),
                "#[cfg(test)]\nmod tests {}\n\nfn b() {}\n"
            );
            Ok(())
        })
        .unwrap();
    }

    #[test]
    fn impl_blocks_follow_the_sorted_type_order() {
        let keys = labels_and_keys(
            "struct Private;\npub struct Public;\nimpl Private {}\nimpl Public {}\nimpl Display for Other {}\n",
        );
        let position = |label: &str| match keys.iter().find(|(name, _)| name == label).unwrap().1 {
            Placement::Ranked(key) => key.position,
            other => panic!("unexpected placement {other:?}"),
        };
        assert_eq!(position("impl Public"), 0);
        assert_eq!(position("impl Private"), 1);
        assert_eq!(position("impl Display for Other"), usize::MAX);
    }

    #[test]
    fn inherent_impls_and_inline_modules_have_nested_regions() {
        let code = "impl A {\n    fn b(&self) {}\n}\nimpl Clone for A {\n    fn clone(&self) -> Self { todo!() }\n}\nmod inner {\n    fn c() {}\n}\n";
        with_parsed(code, |file, index| {
            let region = file_region(file, index);
            assert_eq!(region.units[0].nested.len(), 1);
            assert_eq!(region.units[0].nested[0].units[0].label, "fn b");
            assert!(region.units[1].nested.is_empty());
            assert_eq!(region.units[2].nested[0].units[0].label, "fn c");
            Ok(())
        })
        .unwrap();
    }
}

#[cfg(test)]
mod test_layout_mutation_gaps {
    use super::*;
    use crate::source::with_parsed;

    #[test]
    fn macro_rules_only_becomes_barrier_when_external_mod_follows_it() {
        // External mod comes BEFORE macro_rules at index 2, so the macro stays FollowPrevious.
        let before = concat!(
            "mod external;\n",
            "fn setup() {}\n",
            "macro_rules! unused { () => {}; }\n",
            "pub fn entry() {}\n",
        );
        with_parsed(before, |file, index| {
            let region = file_region(file, index);
            assert_eq!(region.units[2].placement, Placement::FollowPrevious);
            Ok(())
        })
        .unwrap();

        // External mod comes AFTER macro_rules at index 2, so the macro becomes a Barrier.
        let after = concat!(
            "const LIMIT: u8 = 1;\n",
            "fn setup() {}\n",
            "macro_rules! unused { () => {}; }\n",
            "mod external;\n",
        );
        with_parsed(after, |file, index| {
            let region = file_region(file, index);
            assert_eq!(region.units[2].placement, Placement::Barrier);
            Ok(())
        })
        .unwrap();
    }

    #[test]
    fn non_type_item_sharing_name_with_external_impl_does_not_claim_local_position() {
        let code = concat!(
            "const External: u8 = 1;\n",
            "pub struct Local;\n",
            "impl Local {}\n",
            "impl External {}\n",
        );
        with_parsed(code, |file, index| {
            let region = file_region(file, index);
            let local_impl = region.units.iter().find(|unit| unit.label == "impl Local").unwrap();
            let external_impl = region.units.iter().find(|unit| unit.label == "impl External").unwrap();
            assert_eq!(
                local_impl.placement,
                Placement::Ranked(SortKey {
                    class: RankClass::Impl,
                    position: 0,
                })
            );
            assert_eq!(
                external_impl.placement,
                Placement::Ranked(SortKey {
                    class: RankClass::Impl,
                    position: usize::MAX,
                })
            );
            Ok(())
        })
        .unwrap();
    }

    #[test]
    fn inherent_impl_with_inner_attribute_has_no_nested_region() {
        let code = "impl Demo {\n    #![allow(dead_code)]\n    fn helper(&self) {}\n    pub fn entry(&self) {}\n}\n";
        with_parsed(code, |file, index| {
            let region = file_region(file, index);
            assert!(region.units[0].nested.is_empty());
            Ok(())
        })
        .unwrap();
    }
}
