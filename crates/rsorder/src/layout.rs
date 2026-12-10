//! The ordered regions of a source file and the units they hold.
//!
//! A region is the part of a file, inline module, or inherent impl block whose items are ordered,
//! from after its opening brace or inner attributes to its closing brace or first `#[cfg(test)]` module.
//! Each unit is one item of the region with its byte range, its sort key, and the regions nested inside it.
//! The checker reads the sort keys, and the fixer rearranges the units by them.

use std::collections::HashMap;
use std::ops::Range;

use proc_macro2::Span;
use syn::spanned::Spanned;
use syn::{Attribute, Fields, ImplItem, Item, ItemImpl, ItemMod, Macro, MacroDelimiter, Signature, Visibility};

use crate::rank::{
    ItemClass, RankClass, classify_impl_item, classify_item, has_inner_attribute, is_test_module,
    item_references_macro, unexported_macro_rules_name,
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

/// Return the byte range of `item` directly from its leading and trailing AST token spans.
///
/// Avoids calling `Spanned::span()` on items with bodies (functions, impl blocks, inline modules),
/// which would otherwise re-serialize the entire subtree through `ToTokens`.
pub fn item_span_range(item: &Item, index: &LineIndex<'_>) -> Range<usize> {
    item_span_endpoints(item).map_or_else(
        || index.range(item.span()),
        |(start_span, end_span)| index.endpoints(start_span, end_span),
    )
}

/// Return the byte range of an inherent impl member directly from its leading and trailing AST tokens.
pub fn impl_item_span_range(member: &ImplItem, index: &LineIndex<'_>) -> Range<usize> {
    let endpoints: Option<(Span, Span)> = match member {
        ImplItem::Const(node) => Some((
            item_leading_span(
                &node.attrs,
                &node.vis,
                node.const_token.span,
                node.modifiers.defaultness,
            ),
            node.semi_token.span,
        )),
        ImplItem::Fn(node) => Some((
            item_leading_span(
                &node.attrs,
                &node.vis,
                signature_start(&node.sig),
                node.modifiers.defaultness,
            ),
            node.block.brace_token.span.close(),
        )),
        ImplItem::Type(node) => Some((
            item_leading_span(&node.attrs, &node.vis, node.type_token.span, node.modifiers.defaultness),
            node.semi_token.span,
        )),
        ImplItem::Macro(node) => outer_attr_start(&node.attrs)
            .or_else(|| macro_start(&node.mac))
            .map(|start| {
                let end = node
                    .semi_token
                    .map_or_else(|| macro_delimiter_close(&node.mac.delimiter), |token| token.span);
                (start, end)
            }),
        _ => None,
    };

    endpoints.map_or_else(
        || index.range(member.span()),
        |(start_span, end_span)| index.endpoints(start_span, end_span),
    )
}

/// Return the leading token span of a trait method item without serializing its default body.
pub fn trait_method_start_span(method: &syn::TraitItemFn) -> Span {
    outer_attr_start(&method.attrs).unwrap_or_else(|| signature_start(&method.sig))
}

/// Build the region of a list of file or module items, ending at the first inline test module.
fn item_region(items: &[Item], start: usize, end: usize, index: &LineIndex<'_>) -> Region {
    let mut classified = Vec::with_capacity(items.len());
    let mut region_end = end;
    let mut item_limit = items.len();
    for (position, item) in items.iter().enumerate() {
        if let Item::Mod(module) = item
            && is_test_module(module)
        {
            region_end = item_span_range(item, index).start;
            item_limit = position;
            break;
        }
        let (class, label) = classify_item(item);
        let span = item_span_range(item, index);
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
                            let referenced_in_region = region_items.iter().enumerate().any(|(other_index, other)| {
                                other_index != item_index && item_references_macro(other, &macro_name)
                            });
                            let followed_by_external_mod = region_items
                                .get(item_index + 1..)
                                .unwrap_or_default()
                                .iter()
                                .any(item_contains_external_mod);
                            referenced_in_region || followed_by_external_mod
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
    let span = impl_item_span_range(member, index);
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

/// Return the leading and trailing token spans of `item` when they can be read directly from the AST.
fn item_span_endpoints(item: &Item) -> Option<(Span, Span)> {
    match item {
        Item::Const(node) => Some((
            attr_or_vis_start(&node.attrs, &node.vis, node.const_token.span),
            node.semi_token.span,
        )),
        Item::Enum(node) => Some((
            attr_or_vis_start(&node.attrs, &node.vis, node.enum_token.span),
            node.brace_token.span.close(),
        )),
        Item::ExternCrate(node) => Some((
            attr_or_vis_start(&node.attrs, &node.vis, node.extern_token.span),
            node.semi_token.span,
        )),
        Item::Fn(node) => Some((
            attr_or_vis_start(&node.attrs, &node.vis, signature_start(&node.sig)),
            node.block.brace_token.span.close(),
        )),
        Item::ForeignMod(node) => Some((
            outer_attr_start(&node.attrs)
                .or_else(|| node.unsafety.map(|token| token.span))
                .unwrap_or(node.abi.extern_token.span),
            node.brace_token.span.close(),
        )),
        Item::Impl(node) => Some((
            outer_attr_start(&node.attrs)
                .or_else(|| node.modifiers.defaultness.map(|token| token.span))
                .or_else(|| node.unsafety.map(|token| token.span))
                .unwrap_or(node.impl_token.span),
            node.brace_token.span.close(),
        )),
        Item::Macro(node) => outer_attr_start(&node.attrs)
            .or_else(|| macro_start(&node.mac))
            .map(|start| {
                let end = node
                    .semi_token
                    .map_or_else(|| macro_delimiter_close(&node.mac.delimiter), |token| token.span);
                (start, end)
            }),
        Item::Mod(node) => {
            let fallback = node.unsafety.map_or(node.mod_token.span, |token| token.span);
            let start = attr_or_vis_start(&node.attrs, &node.vis, fallback);
            let end = match &node.content {
                Some((brace, _)) => Some(brace.span.close()),
                None => node.semi.map(|token| token.span),
            };
            end.map(|end_span| (start, end_span))
        }
        Item::Static(node) => Some((
            attr_or_vis_start(&node.attrs, &node.vis, node.static_token.span),
            node.semi_token.span,
        )),
        Item::Struct(node) => {
            let start = attr_or_vis_start(&node.attrs, &node.vis, node.struct_token.span);
            let end = match &node.fields {
                Fields::Named(fields) => Some(fields.brace_token.span.close()),
                Fields::Unnamed(_) | Fields::Unit => node.semi_token.map(|token| token.span),
            };
            end.map(|end_span| (start, end_span))
        }
        Item::Trait(node) => {
            let fallback = node
                .unsafety
                .map(|token| token.span)
                .or_else(|| node.modifiers.auto_token.map(|token| token.span))
                .unwrap_or(node.trait_token.span);
            Some((
                attr_or_vis_start(&node.attrs, &node.vis, fallback),
                node.brace_token.span.close(),
            ))
        }
        Item::TraitAlias(node) => Some((
            attr_or_vis_start(&node.attrs, &node.vis, node.trait_token.span),
            node.semi_token.span,
        )),
        Item::Type(node) => Some((
            attr_or_vis_start(&node.attrs, &node.vis, node.type_token.span),
            node.semi_token.span,
        )),
        Item::Union(node) => Some((
            attr_or_vis_start(&node.attrs, &node.vis, node.union_token.span),
            node.fields.brace_token.span.close(),
        )),
        Item::Use(node) => Some((
            attr_or_vis_start(&node.attrs, &node.vis, node.use_token.span),
            node.semi_token.span,
        )),
        _ => None,
    }
}

/// First token span among outer attributes, visibility, and `fallback`.
fn attr_or_vis_start(attrs: &[Attribute], visibility: &Visibility, fallback: Span) -> Span {
    outer_attr_start(attrs)
        .or_else(|| visibility_start(visibility))
        .unwrap_or(fallback)
}

/// First token span among outer attributes, visibility, optional `default` keyword, and `fallback`.
fn item_leading_span(
    attrs: &[Attribute],
    visibility: &Visibility,
    fallback: Span,
    defaultness: Option<syn::token::Default>,
) -> Span {
    outer_attr_start(attrs)
        .or_else(|| visibility_start(visibility))
        .or_else(|| defaultness.map(|token| token.span))
        .unwrap_or(fallback)
}

/// Span of the first outer attribute (including outer doc comments), if any.
fn outer_attr_start(attrs: &[Attribute]) -> Option<Span> {
    attrs
        .iter()
        .find(|attribute| matches!(attribute.style, syn::AttrStyle::Outer))
        .map(|attribute| attribute.pound_token.span)
}

/// Span of the leading `pub` keyword of a visibility specifier, if present.
const fn visibility_start(visibility: &Visibility) -> Option<Span> {
    match visibility {
        Visibility::Public(token) => Some(token.span),
        Visibility::Restricted(restricted) => Some(restricted.pub_token.span),
        Visibility::Inherited => None,
    }
}

/// Span of the first token of a function signature.
fn signature_start(signature: &Signature) -> Span {
    signature
        .constness
        .map(|token| token.span)
        .or_else(|| signature.asyncness.map(|token| token.span))
        .or(match &signature.safety {
            syn::Safety::Safe(token) => Some(token.span),
            syn::Safety::Unsafe(token) => Some(token.span),
            syn::Safety::Default => None,
        })
        .or_else(|| signature.abi.as_ref().map(|abi| abi.extern_token.span))
        .unwrap_or(signature.fn_token.span)
}

/// Span of the first token of a macro invocation path.
fn macro_start(invocation: &Macro) -> Option<Span> {
    invocation
        .path
        .leading_colon
        .map(|colon| colon.spans[0])
        .or_else(|| invocation.path.segments.first().map(|segment| segment.ident.span()))
}

/// Span of the closing delimiter token of a macro invocation.
fn macro_delimiter_close(delimiter: &MacroDelimiter) -> Span {
    match delimiter {
        MacroDelimiter::Paren(paren) => paren.span.close(),
        MacroDelimiter::Brace(brace) => brace.span.close(),
        MacroDelimiter::Bracket(bracket) => bracket.span.close(),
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

    #[test]
    fn direct_span_extraction_matches_spanned_across_all_item_and_impl_variants() {
        let code = concat!(
            "//! Inner file doc.\n",
            "#![allow(dead_code)]\n",
            "extern crate std as std_alias;\n",
            "pub(crate) use std::fmt;\n",
            "/// Const doc.\n",
            "const A: usize = 1;\n",
            "pub static B: usize = 2;\n",
            "type Alias = u32;\n",
            "struct Unit;\n",
            "pub struct Tuple(u8, u16);\n",
            "#[derive(Debug)]\n",
            "pub(super) struct Named { field: u8 }\n",
            "enum Kind { One, Two }\n",
            "union Raw { a: u32, b: f32 }\n",
            "unsafe trait Marker {\n    #![allow(dead_code)]\n    fn mark(&self);\n}\n",
            "unsafe extern \"C\" {\n    #![allow(dead_code)]\n    fn ext_fn();\n}\n",
            "mod external;\n",
            "/// Module doc.\n",
            "pub mod inline {\n    #![allow(dead_code)]\n    const INNER: u8 = 0;\n    fn f() {}\n}\n",
            "pub const unsafe extern \"C\" fn complex_sig() -> u32 { 42 }\n",
            "async fn async_fn() { let _ = \"äöü\"; }\n",
            "macro_rules! m_brace { () => {}; }\n",
            "m_brace!();\n",
            "m_brace![];\n",
            "m_brace!{}\n",
            "impl Named {\n",
            "    /// Method doc.\n",
            "    pub const ITEM_C: u8 = 1;\n",
            "    pub(crate) fn method(&self) -> u8 { self.field }\n",
            "    async fn async_method(&self) {}\n",
            "    m_brace!();\n",
            "}\n",
        );

        with_parsed(code, |file, index| {
            fn check_items(items: &[Item], index: &LineIndex<'_>) {
                for item in items {
                    assert_eq!(item_span_range(item, index), index.range(item.span()));
                    match item {
                        Item::Mod(module) => {
                            if let Some((_, nested)) = &module.content {
                                check_items(nested, index);
                            }
                        }
                        Item::Impl(implementation) => {
                            for member in &implementation.items {
                                assert_eq!(impl_item_span_range(member, index), index.range(member.span()));
                            }
                        }
                        _ => {}
                    }
                }
            }
            check_items(&file.items, index);
            Ok(())
        })
        .unwrap();
    }
}
