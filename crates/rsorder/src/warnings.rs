//! Non-order guideline warnings for Rust source files.
//!
//! Checks a parsed file for large non-test line counts, missing module-level `//!` documentation,
//! missing item docstrings, missing `# Errors` sections on public functions returning `Result`,
//! partially documented struct fields or enum variants, and nested `mod` declarations inside `#[cfg(test)]` modules.

use std::fmt;

use syn::{
    Attribute, Expr, Fields, ImplItem, Item, ItemEnum, ItemStruct, Lit, Meta, ReturnType, TraitItem, Type, Visibility,
};

use crate::layout::{impl_item_span_range, item_span_range, trait_method_start_span};
use crate::rank::{is_cfg_test, is_test_module};
use crate::source::LineIndex;
use crate::violation::Violation;

/// Default maximum number of non-test lines before emitting a large-file warning.
pub const DEFAULT_MAX_LINES: usize = 1000;

/// Options controlling which non-order warnings `rsorder` checks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WarningOptions {
    /// Maximum allowed non-test lines per file, or `None` to disable the file size check.
    pub max_lines: Option<usize>,
    /// Check for missing `//!` module docs, missing item docstrings, missing `# Errors` sections,
    /// and partially documented struct fields or enum variants.
    pub check_docs: bool,
    /// Check for nested `mod` declarations inside inline `#[cfg(test)]` modules.
    pub check_nested_test_mods: bool,
}

/// A non-order guideline warning reported for a Rust source file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Warning {
    /// 1-based line where the warned item starts, or 1 for file-level warnings.
    pub line: usize,
    /// Category of the warning.
    pub kind: WarningKind,
    /// Human-readable description of the warning.
    pub message: String,
}

/// Combined item-order violations and guideline warnings for one Rust source text or file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckReport {
    /// Item-order violations, sorted by line.
    pub violations: Vec<Violation>,
    /// Guideline warnings, sorted by line.
    pub warnings: Vec<Warning>,
}

/// Inclusive 1-based line range `[start, end]` covered by a test-only item.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct LineRange {
    /// First 1-based line of the range.
    start: usize,
    /// Last 1-based line of the range.
    end: usize,
}

/// Category of a non-order guideline warning.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum WarningKind {
    /// File exceeds the configured non-test line limit.
    LargeFile,
    /// File has no module-level `//!` documentation.
    MissingModuleDoc,
    /// Non-test item has no docstring.
    MissingDocstring,
    /// Public function returning `Result` has no `# Errors` doc section.
    MissingErrorsDoc,
    /// Struct or enum documents only some of its fields or variants.
    InconsistentMemberDocs,
    /// Inline `#[cfg(test)]` module contains a nested `mod` declaration.
    NestedTestModule,
}

impl WarningOptions {
    /// Create warning options with all checks enabled and the default line limit.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            max_lines: Some(DEFAULT_MAX_LINES),
            check_docs: true,
            check_nested_test_mods: true,
        }
    }

    /// Set the maximum allowed non-test lines, or `None` to disable the file size check.
    #[must_use]
    pub const fn with_max_lines(mut self, max_lines: Option<usize>) -> Self {
        self.max_lines = max_lines;
        self
    }

    /// Enable or disable docstring, `# Errors`, and member-doc consistency checks.
    #[must_use]
    pub const fn with_check_docs(mut self, check_docs: bool) -> Self {
        self.check_docs = check_docs;
        self
    }

    /// Enable or disable nested test-module checks.
    #[must_use]
    pub const fn with_check_nested_test_mods(mut self, check_nested_test_mods: bool) -> Self {
        self.check_nested_test_mods = check_nested_test_mods;
        self
    }
}

impl Default for WarningOptions {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Display for Warning {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl fmt::Display for WarningKind {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::LargeFile => "large file",
            Self::MissingModuleDoc => "missing module doc",
            Self::MissingDocstring => "missing docstring",
            Self::MissingErrorsDoc => "missing # Errors doc",
            Self::InconsistentMemberDocs => "inconsistent member docs",
            Self::NestedTestModule => "nested test module",
        })
    }
}

/// Collect all enabled guideline warnings for a parsed Rust source file, sorted by line.
pub fn collect_warnings(
    source: &str,
    file: &syn::File,
    index: &LineIndex<'_>,
    options: &WarningOptions,
) -> Vec<Warning> {
    let mut warnings = Vec::new();
    if let Some(limit) = options.max_lines {
        check_file_size(source, file, index, limit, &mut warnings);
    }
    if options.check_docs {
        check_module_doc(file, &mut warnings);
        check_items_docs(&file.items, index, &mut warnings);
    }
    if options.check_nested_test_mods {
        check_nested_test_mods(&file.items, index, &mut warnings);
    }
    warnings.sort_by_key(|warning| (warning.line, warning.kind));
    warnings
}

/// Warn when the non-test line count of `source` exceeds `limit`.
fn check_file_size(source: &str, file: &syn::File, index: &LineIndex<'_>, limit: usize, warnings: &mut Vec<Warning>) {
    let non_test_lines = count_non_test_lines(source, file, index);
    if non_test_lines > limit {
        warnings.push(Warning {
            line: 1,
            kind: WarningKind::LargeFile,
            message: format!("file has {non_test_lines} non-test lines (limit {limit}), consider splitting"),
        });
    }
}

/// Count lines outside `#[cfg(test)]` modules and test-gated items.
fn count_non_test_lines(source: &str, file: &syn::File, index: &LineIndex<'_>) -> usize {
    let first_test_mod_start = file.items.iter().find_map(|item| match item {
        Item::Mod(module) if is_test_module(module) => Some(item_span_range(item, index).start),
        _ => None,
    });
    let prefix = first_test_mod_start
        .and_then(|offset| source.get(..offset))
        .unwrap_or(source)
        .trim_end();
    if prefix.is_empty() {
        return 0;
    }
    let prefix_lines = prefix.lines().count();
    let mut excluded_ranges = Vec::new();
    collect_cfg_test_line_ranges(&file.items, index, prefix_lines, &mut excluded_ranges);
    prefix_lines.saturating_sub(merged_line_count(&mut excluded_ranges))
}

/// Collect inclusive 1-based line ranges of test-only items appearing within `max_line`.
///
/// Excludes `#[cfg(test)]` items, standalone `#[test]` / `#[tokio::test]` functions, `proptest!` macro blocks,
/// and `#[cfg(test)]` or `#[test]` items inside `impl` blocks.
fn collect_cfg_test_line_ranges(items: &[Item], index: &LineIndex<'_>, max_line: usize, ranges: &mut Vec<LineRange>) {
    for item in items {
        if let Item::Mod(module) = item
            && is_test_module(module)
        {
            break;
        }
        let span = item_span_range(item, index);
        let start = index.line_number(span.start);
        if start > max_line {
            break;
        }
        if is_test_only_item(item) {
            let end = index.line_number(span.end.saturating_sub(1)).min(max_line);
            if start <= end {
                ranges.push(LineRange { start, end });
            }
            continue;
        }
        match item {
            Item::Mod(module) => {
                if let Some((_, nested_items)) = &module.content {
                    collect_cfg_test_line_ranges(nested_items, index, max_line, ranges);
                }
            }
            Item::Impl(implementation) => {
                collect_test_impl_item_line_ranges(&implementation.items, index, max_line, ranges);
            }
            _ => {}
        }
    }
}

/// Collect inclusive 1-based line ranges of test-only members inside an `impl` block within `max_line`.
fn collect_test_impl_item_line_ranges(
    items: &[ImplItem],
    index: &LineIndex<'_>,
    max_line: usize,
    ranges: &mut Vec<LineRange>,
) {
    for member in items {
        let Some(attrs) = impl_item_attrs(member) else {
            continue;
        };
        if !attrs.iter().any(|attr| is_cfg_test(attr) || is_test_attr(attr)) {
            continue;
        }
        let span = impl_item_span_range(member, index);
        let start = index.line_number(span.start);
        if start > max_line {
            break;
        }
        let end = index.line_number(span.end.saturating_sub(1)).min(max_line);
        if start <= end {
            ranges.push(LineRange { start, end });
        }
    }
}

/// Return whether an item represents test code that should not count toward non-test file length.
fn is_test_only_item(item: &Item) -> bool {
    if item_has_cfg_test(item) {
        return true;
    }
    match item {
        Item::Fn(function) => function.attrs.iter().any(is_test_attr),
        Item::Macro(call) => call
            .mac
            .path
            .segments
            .last()
            .is_some_and(|segment| segment.ident == "proptest"),
        _ => false,
    }
}

/// Return the outer attributes of an `impl` block member, if supported.
fn impl_item_attrs(member: &ImplItem) -> Option<&[Attribute]> {
    match member {
        ImplItem::Const(item) => Some(&item.attrs),
        ImplItem::Fn(item) => Some(&item.attrs),
        ImplItem::Type(item) => Some(&item.attrs),
        ImplItem::Macro(item) => Some(&item.attrs),
        _ => None,
    }
}

/// Return the total number of distinct lines covered by `ranges`.
fn merged_line_count(ranges: &mut [LineRange]) -> usize {
    if ranges.is_empty() {
        return 0;
    }
    ranges.sort_unstable();
    let mut total = 0;
    let mut current: Option<LineRange> = None;
    for range in ranges.iter().copied() {
        match current {
            None => current = Some(range),
            Some(active) if range.start <= active.end.saturating_add(1) => {
                current = Some(LineRange {
                    start: active.start,
                    end: active.end.max(range.end),
                });
            }
            Some(active) => {
                total += active.end.saturating_sub(active.start) + 1;
                current = Some(range);
            }
        }
    }
    if let Some(active) = current {
        total += active.end.saturating_sub(active.start) + 1;
    }
    total
}

/// Warn when a file lacks module-level `//!` documentation.
fn check_module_doc(file: &syn::File, warnings: &mut Vec<Warning>) {
    if is_doc_hidden(&file.attrs) || has_doc_attr(&file.attrs) {
        return;
    }
    warnings.push(Warning {
        line: 1,
        kind: WarningKind::MissingModuleDoc,
        message: "missing module-level `//!` documentation".to_string(),
    });
}

/// Check non-test items in a file or inline module for missing docstrings, `# Errors`, and member-doc consistency.
fn check_items_docs(items: &[Item], index: &LineIndex<'_>, warnings: &mut Vec<Warning>) {
    for item in items {
        if let Item::Mod(module) = item
            && is_test_module(module)
        {
            break;
        }
        check_item_doc_and_members(item, index, warnings);
    }
}

/// Check one non-test item and any nested non-test items inside it.
fn check_item_doc_and_members(item: &Item, index: &LineIndex<'_>, warnings: &mut Vec<Warning>) {
    match item {
        Item::Struct(structure) => {
            if skip_doc_check(&structure.attrs) {
                return;
            }
            let line = index.line_number(item_span_range(item, index).start);
            if !has_doc_attr(&structure.attrs) {
                warnings.push(missing_docstring_warning(line, &format!("struct {}", structure.ident)));
            }
            check_struct_field_docs(structure, line, warnings);
        }
        Item::Enum(enumeration) => {
            if skip_doc_check(&enumeration.attrs) {
                return;
            }
            let line = index.line_number(item_span_range(item, index).start);
            if !has_doc_attr(&enumeration.attrs) {
                warnings.push(missing_docstring_warning(line, &format!("enum {}", enumeration.ident)));
            }
            check_enum_variant_docs(enumeration, line, warnings);
        }
        Item::Union(union) => {
            if skip_doc_check(&union.attrs) {
                return;
            }
            if !has_doc_attr(&union.attrs) {
                warnings.push(missing_docstring_warning(
                    index.line_number(item_span_range(item, index).start),
                    &format!("union {}", union.ident),
                ));
            }
        }
        Item::Trait(definition) => {
            if skip_doc_check(&definition.attrs) {
                return;
            }
            if !has_doc_attr(&definition.attrs) {
                warnings.push(missing_docstring_warning(
                    index.line_number(item_span_range(item, index).start),
                    &format!("trait {}", definition.ident),
                ));
            }
            let trait_is_public = matches!(definition.vis, Visibility::Public(_));
            for member in &definition.items {
                if let TraitItem::Fn(method) = member {
                    check_function_docs(
                        &method.attrs,
                        trait_is_public,
                        &method.sig,
                        item_line(trait_method_start_span(method), index),
                        warnings,
                    );
                }
            }
        }
        Item::TraitAlias(alias) => {
            if skip_doc_check(&alias.attrs) {
                return;
            }
            if !has_doc_attr(&alias.attrs) {
                warnings.push(missing_docstring_warning(
                    index.line_number(item_span_range(item, index).start),
                    &format!("trait {}", alias.ident),
                ));
            }
        }
        Item::Fn(function) => {
            check_function_docs(
                &function.attrs,
                matches!(function.vis, Visibility::Public(_)),
                &function.sig,
                index.line_number(item_span_range(item, index).start),
                warnings,
            );
        }
        Item::Impl(implementation) => {
            if implementation.trait_.is_some() || skip_doc_check(&implementation.attrs) {
                return;
            }
            for member in &implementation.items {
                if let ImplItem::Fn(method) = member {
                    check_function_docs(
                        &method.attrs,
                        matches!(method.vis, Visibility::Public(_)),
                        &method.sig,
                        index.line_number(impl_item_span_range(member, index).start),
                        warnings,
                    );
                }
            }
        }
        Item::Mod(module) => {
            if !skip_doc_check(&module.attrs)
                && let Some((_, nested_items)) = &module.content
            {
                check_items_docs(nested_items, index, warnings);
            }
        }
        _ => {}
    }
}

/// Warn when a struct with named fields documents some fields but not all of them.
fn check_struct_field_docs(structure: &ItemStruct, line: usize, warnings: &mut Vec<Warning>) {
    let Fields::Named(fields) = &structure.fields else {
        return;
    };
    let mut documented = 0_usize;
    let mut undocumented = Vec::new();
    for field in &fields.named {
        if is_doc_hidden(&field.attrs) {
            continue;
        }
        if has_doc_attr(&field.attrs) {
            documented += 1;
        } else if let Some(ident) = &field.ident {
            undocumented.push(ident.to_string());
        }
    }
    if documented > 0 && !undocumented.is_empty() {
        warnings.push(Warning {
            line,
            kind: WarningKind::InconsistentMemberDocs,
            message: format!(
                "`struct {}` documents some fields, missing docstrings on: {}",
                structure.ident,
                undocumented.join(", ")
            ),
        });
    }
}

/// Warn when an enum documents some variants but not all of them.
fn check_enum_variant_docs(enumeration: &ItemEnum, line: usize, warnings: &mut Vec<Warning>) {
    let mut documented = 0_usize;
    let mut undocumented = Vec::new();
    for variant in &enumeration.variants {
        if is_doc_hidden(&variant.attrs) {
            continue;
        }
        if has_doc_attr(&variant.attrs) {
            documented += 1;
        } else {
            undocumented.push(variant.ident.to_string());
        }
    }
    if documented > 0 && !undocumented.is_empty() {
        warnings.push(Warning {
            line,
            kind: WarningKind::InconsistentMemberDocs,
            message: format!(
                "`enum {}` documents some variants, missing docstrings on: {}",
                enumeration.ident,
                undocumented.join(", ")
            ),
        });
    }
}

/// Check a function or method for a missing docstring or a missing `# Errors` section.
fn check_function_docs(
    attrs: &[Attribute],
    is_public: bool,
    signature: &syn::Signature,
    line: usize,
    warnings: &mut Vec<Warning>,
) {
    if skip_doc_check(attrs) || attrs.iter().any(is_test_attr) {
        return;
    }
    let label = format!("fn {}", signature.ident);
    if !has_doc_attr(attrs) {
        warnings.push(missing_docstring_warning(line, &label));
        return;
    }
    if is_public && returns_result(&signature.output) && !allows_missing_errors_doc(attrs) && !has_errors_section(attrs)
    {
        warnings.push(Warning {
            line,
            kind: WarningKind::MissingErrorsDoc,
            message: format!("public `{label}` returning `Result` is missing an `# Errors` doc section"),
        });
    }
}

/// Scan all items, including multiple sequential root `#[cfg(test)]` modules, for nested `mod` declarations.
fn check_nested_test_mods(items: &[Item], index: &LineIndex<'_>, warnings: &mut Vec<Warning>) {
    for item in items {
        let Item::Mod(module) = item else {
            continue;
        };
        let Some((_, nested_items)) = &module.content else {
            continue;
        };
        if is_test_module(module) {
            report_nested_mods(nested_items, &module.ident.to_string(), index, warnings);
        } else {
            check_nested_test_mods(nested_items, index, warnings);
        }
    }
}

/// Report every `mod` declaration nested inside a `#[cfg(test)]` module.
fn report_nested_mods(items: &[Item], parent_name: &str, index: &LineIndex<'_>, warnings: &mut Vec<Warning>) {
    for item in items {
        let Item::Mod(nested) = item else {
            continue;
        };
        warnings.push(Warning {
            line: index.line_number(item_span_range(item, index).start),
            kind: WarningKind::NestedTestModule,
            message: format!(
                "nested module `mod {}` inside `#[cfg(test)]` module `{parent_name}`",
                nested.ident
            ),
        });
        if let Some((_, deeper_items)) = &nested.content {
            report_nested_mods(deeper_items, &nested.ident.to_string(), index, warnings);
        }
    }
}

/// Build a `MissingDocstring` warning for `label` at `line`.
fn missing_docstring_warning(line: usize, label: &str) -> Warning {
    Warning {
        line,
        kind: WarningKind::MissingDocstring,
        message: format!("missing docstring on `{label}`"),
    }
}

/// Return the 1-based start line of a span.
fn item_line(span: proc_macro2::Span, index: &LineIndex<'_>) -> usize {
    index.line_number(index.range(span).start)
}

/// Return whether an item should be excluded from docstring checks due to `#[cfg(test)]` or `#[doc(hidden)]`.
fn skip_doc_check(attrs: &[Attribute]) -> bool {
    attrs.iter().any(is_cfg_test) || is_doc_hidden(attrs)
}

/// Return whether an item has a `#[cfg(test)]` or `#[cfg(all(test, ...))]` attribute.
fn item_has_cfg_test(item: &Item) -> bool {
    let attrs: &[Attribute] = match item {
        Item::Const(constant) => &constant.attrs,
        Item::Enum(enumeration) => &enumeration.attrs,
        Item::ExternCrate(krate) => &krate.attrs,
        Item::Fn(function) => &function.attrs,
        Item::ForeignMod(foreign) => &foreign.attrs,
        Item::Impl(implementation) => &implementation.attrs,
        Item::Macro(call) => &call.attrs,
        Item::Mod(module) => &module.attrs,
        Item::Static(statik) => &statik.attrs,
        Item::Struct(structure) => &structure.attrs,
        Item::Trait(definition) => &definition.attrs,
        Item::TraitAlias(alias) => &alias.attrs,
        Item::Type(alias) => &alias.attrs,
        Item::Union(union) => &union.attrs,
        Item::Use(import) => &import.attrs,
        _ => return false,
    };
    attrs.iter().any(is_cfg_test)
}

/// Return whether any attribute is a documentation attribute (`///`, `//!`, `/**`, `/*!`, or `#[doc = ...]`).
fn has_doc_attr(attrs: &[Attribute]) -> bool {
    attrs.iter().any(is_doc_attr)
}

/// Return whether an attribute carries documentation content.
fn is_doc_attr(attribute: &Attribute) -> bool {
    attribute.path().is_ident("doc") && matches!(attribute.meta, Meta::NameValue(_))
}

/// Return whether attributes include `#[doc(hidden)]` or `#![doc(hidden)]`.
fn is_doc_hidden(attrs: &[Attribute]) -> bool {
    attrs.iter().any(|attribute| {
        if !attribute.path().is_ident("doc") {
            return false;
        }
        let Meta::List(list) = &attribute.meta else {
            return false;
        };
        list.tokens.to_string().split(',').any(|part| part.trim() == "hidden")
    })
}

/// Return whether an attribute marks a test function, such as `#[test]` or `#[tokio::test]`.
fn is_test_attr(attribute: &Attribute) -> bool {
    attribute
        .path()
        .segments
        .last()
        .is_some_and(|segment| segment.ident == "test")
}

/// Return whether attributes suppress `clippy::missing_errors_doc`.
fn allows_missing_errors_doc(attrs: &[Attribute]) -> bool {
    attrs.iter().any(|attribute| {
        if !(attribute.path().is_ident("allow") || attribute.path().is_ident("expect")) {
            return false;
        }
        let Meta::List(list) = &attribute.meta else {
            return false;
        };
        list.tokens.to_string().contains("missing_errors_doc")
    })
}

/// Return whether a function return type resolves to a `Result` path type.
fn returns_result(output: &ReturnType) -> bool {
    let ReturnType::Type(_, returned) = output else {
        return false;
    };
    let mut current: &Type = returned;
    loop {
        match current {
            Type::Group(inner) => current = &inner.elem,
            Type::Paren(inner) => current = &inner.elem,
            Type::Path(type_path) if type_path.qself.is_none() => {
                return type_path
                    .path
                    .segments
                    .last()
                    .is_some_and(|segment| segment.ident == "Result");
            }
            _ => return false,
        }
    }
}

/// Return whether the doc attributes include an `# Errors` (or `## Errors`) heading.
///
/// Non-literal doc attributes such as `#[doc = include_str!(...)]` are conservatively treated as satisfied.
fn has_errors_section(attrs: &[Attribute]) -> bool {
    for attribute in attrs.iter().filter(|attribute| is_doc_attr(attribute)) {
        let Meta::NameValue(name_value) = &attribute.meta else {
            continue;
        };
        let Expr::Lit(expr_lit) = &name_value.value else {
            return true;
        };
        let Lit::Str(literal) = &expr_lit.lit else {
            return true;
        };
        for line in literal.value().lines() {
            let trimmed = line.trim_start();
            if is_errors_heading(trimmed) {
                return true;
            }
        }
    }
    false
}

/// Return whether a trimmed doc line is an `# Errors` or `## Errors` markdown heading.
fn is_errors_heading(trimmed: &str) -> bool {
    for prefix in ["# Errors", "## Errors"] {
        if let Some(rest) = trimmed.strip_prefix(prefix)
            && (rest.is_empty() || rest.starts_with(char::is_whitespace))
        {
            return true;
        }
    }
    false
}

#[cfg(test)]
mod test_large_file_warnings {
    use std::fmt::Write;

    use super::*;
    use crate::check_source_with_warnings;

    fn make_lines(count: usize) -> String {
        let mut text = String::from("//! Module.\n\n/// Entry.\npub fn entry() {\n");
        for index in 0..count.saturating_sub(5) {
            let _ = writeln!(text, "    let _value_{index} = {index};");
        }
        text.push_str("}\n");
        text
    }

    #[test]
    fn warns_only_when_non_test_lines_exceed_limit() {
        let exact = make_lines(20);
        assert_eq!(exact.lines().count(), 20);
        let options = WarningOptions::new().with_max_lines(Some(20));
        assert_eq!(
            check_source_with_warnings(&exact, &options).unwrap().warnings,
            Vec::new()
        );

        let over = make_lines(21);
        assert_eq!(over.lines().count(), 21);
        let warnings = check_source_with_warnings(&over, &options).unwrap().warnings;
        assert_eq!(warnings.len(), 1);
        assert_eq!(warnings[0].kind, WarningKind::LargeFile);
        assert_eq!(warnings[0].line, 1);
        assert!(
            warnings[0].message.contains("21 non-test lines (limit 20)"),
            "{}",
            warnings[0]
        );
    }

    #[test]
    fn excludes_cfg_test_modules_and_earlier_test_items_from_line_count() {
        let mut source = make_lines(15);
        source.push_str("\n#[cfg(test)]\nmod test_huge {\n");
        for index in 0..50 {
            let _ = writeln!(source, "    #[test]\n    fn case_{index}() {{}}");
        }
        source.push_str("}\n");

        let options = WarningOptions::new().with_max_lines(Some(20));
        let warnings = check_source_with_warnings(&source, &options).unwrap().warnings;
        assert_eq!(warnings, Vec::new());
    }

    #[test]
    fn excludes_earlier_cfg_test_items_before_test_module() {
        let source = concat!(
            "//! Module.\n",
            "\n",
            "#[cfg(test)]\n",
            "fn test_only_helper() {\n",
            "    let first = 1;\n",
            "    let second = 2;\n",
            "    let _ = first + second;\n",
            "}\n",
            "\n",
            "/// Entry.\n",
            "pub fn entry() {}\n",
        );
        let options = WarningOptions::new().with_max_lines(Some(5));
        let warnings = check_source_with_warnings(source, &options).unwrap().warnings;
        assert_eq!(warnings, Vec::new());
    }

    #[test]
    fn none_max_lines_disables_large_file_warning() {
        let source = make_lines(40);
        let options = WarningOptions::new().with_max_lines(None);
        assert_eq!(
            check_source_with_warnings(&source, &options).unwrap().warnings,
            Vec::new()
        );
    }

    #[test]
    fn counts_crlf_non_test_lines_identically() {
        let source = make_lines(21).replace('\n', "\r\n");
        let options = WarningOptions::new().with_max_lines(Some(20));
        let warnings = check_source_with_warnings(&source, &options).unwrap().warnings;
        assert_eq!(warnings.len(), 1);
        assert_eq!(warnings[0].kind, WarningKind::LargeFile);
    }

    #[test]
    fn excludes_standalone_test_functions_and_proptest_blocks_from_line_count() {
        let source = concat!(
            "//! Integration tests.\n",
            "\n",
            "/// Helper.\n",
            "fn helper() {}\n",
            "\n",
            "#[test]\n",
            "fn unit_case() {\n",
            "    let a = 1;\n",
            "    let b = 2;\n",
            "    assert_eq!(a + b, 3);\n",
            "}\n",
            "\n",
            "#[tokio::test]\n",
            "async fn async_case() {\n",
            "    let a = 1;\n",
            "    let b = 2;\n",
            "    assert_eq!(a + b, 3);\n",
            "}\n",
            "\n",
            "proptest! {\n",
            "    #[test]\n",
            "    fn prop_case(value in 0..10u32) {\n",
            "        assert!(value < 10);\n",
            "    }\n",
            "}\n",
        );
        let options = WarningOptions::new().with_max_lines(Some(10));
        let warnings = check_source_with_warnings(source, &options).unwrap().warnings;
        assert_eq!(warnings, Vec::new());
    }

    #[test]
    fn excludes_cfg_test_impl_methods_from_line_count() {
        let source = concat!(
            "//! Module.\n",
            "\n",
            "/// Type.\n",
            "pub struct Demo;\n",
            "\n",
            "impl Demo {\n",
            "    /// Real method.\n",
            "    pub fn run(&self) {}\n",
            "\n",
            "    #[cfg(test)]\n",
            "    fn test_only_helper(&self) {\n",
            "        let a = 1;\n",
            "        let b = 2;\n",
            "        let c = 3;\n",
            "        let _ = a + b + c;\n",
            "    }\n",
            "}\n",
        );
        let options = WarningOptions::new().with_max_lines(Some(12));
        let warnings = check_source_with_warnings(source, &options).unwrap().warnings;
        assert_eq!(warnings, Vec::new());
    }

    #[test]
    fn excludes_cfg_test_items_inside_inline_modules_and_non_fn_impl_members() {
        let source = concat!(
            "//! Module.\n",
            "\n",
            "mod inner {\n",
            "    /// Helper.\n",
            "    pub fn run() {}\n",
            "\n",
            "    #[cfg(test)]\n",
            "    fn test_only_inner() {\n",
            "        let a = 1;\n",
            "        let b = 2;\n",
            "        let _ = a + b;\n",
            "    }\n",
            "}\n",
            "\n",
            "/// Type.\n",
            "pub struct Demo;\n",
            "\n",
            "impl Demo {\n",
            "    #[cfg(test)]\n",
            "    const TEST_CONST: usize = {\n",
            "        let a = 1;\n",
            "        a + 1\n",
            "    };\n",
            "\n",
            "    #[cfg(test)]\n",
            "    type TestType = (\n",
            "        usize,\n",
            "        usize,\n",
            "    );\n",
            "\n",
            "    #[cfg(test)]\n",
            "    some_macro!(\n",
            "        a,\n",
            "        b,\n",
            "    );\n",
            "}\n",
        );
        // 36 total lines minus 6 lines in inner fn, 5 in TEST_CONST, 5 in TestType, 5 in some_macro! = 15 non-test lines.
        let exact = WarningOptions::new().with_max_lines(Some(15));
        assert_eq!(check_source_with_warnings(source, &exact).unwrap().warnings, Vec::new());
        let under = WarningOptions::new().with_max_lines(Some(14));
        let warnings = check_source_with_warnings(source, &under).unwrap().warnings;
        assert_eq!(warnings.len(), 1);
        assert_eq!(warnings[0].kind, WarningKind::LargeFile);
        assert!(warnings[0].message.contains("15 non-test lines"), "{}", warnings[0]);
    }

    #[test]
    fn excludes_all_cfg_test_item_kinds_from_line_count() {
        let source = concat!(
            "//! Module.\n",
            "#[cfg(test)] const A: usize = 1;\n",
            "#[cfg(test)] enum E { V }\n",
            "#[cfg(test)] extern crate std as s;\n",
            "#[cfg(test)] extern \"C\" { fn ext(); }\n",
            "#[cfg(test)] impl S {}\n",
            "#[cfg(test)] foo!();\n",
            "#[cfg(test)] mod m {}\n",
            "#[cfg(test)] static ST: usize = 1;\n",
            "#[cfg(test)] struct S;\n",
            "#[cfg(test)] trait T {}\n",
            "#[cfg(test)] trait TA = Copy;\n",
            "#[cfg(test)] type Ty = usize;\n",
            "#[cfg(test)] union U { x: u32 }\n",
            "#[cfg(test)] use std::fmt;\n",
            "/// Entry.\n",
            "pub fn entry() {}\n",
        );
        let parsed: syn::File = syn::parse_str(source).unwrap();
        assert_eq!(parsed.items.iter().filter(|item| item_has_cfg_test(item)).count(), 14);
    }

    #[test]
    fn merges_adjacent_overlapping_and_disjoint_line_ranges() {
        let mut ranges = vec![
            LineRange { start: 10, end: 12 },
            LineRange { start: 1, end: 3 },
            LineRange { start: 4, end: 5 },
            LineRange { start: 11, end: 14 },
        ];
        // [1..=5] = 5 lines, [10..=14] = 5 lines => 10 total.
        assert_eq!(merged_line_count(&mut ranges), 10);
    }

    #[test]
    fn formats_warning_and_warning_kind_display() {
        let warning = Warning {
            line: 7,
            kind: WarningKind::LargeFile,
            message: "too many lines".to_string(),
        };
        assert_eq!(warning.to_string(), "too many lines");
        assert_eq!(WarningKind::LargeFile.to_string(), "large file");
        assert_eq!(WarningKind::MissingModuleDoc.to_string(), "missing module doc");
        assert_eq!(WarningKind::MissingDocstring.to_string(), "missing docstring");
        assert_eq!(WarningKind::MissingErrorsDoc.to_string(), "missing # Errors doc");
        assert_eq!(
            WarningKind::InconsistentMemberDocs.to_string(),
            "inconsistent member docs"
        );
        assert_eq!(WarningKind::NestedTestModule.to_string(), "nested test module");
    }
}

#[cfg(test)]
mod test_docstring_warnings {
    use super::*;
    use crate::check_source_with_warnings;

    fn kinds_and_lines(source: &str) -> Vec<(usize, WarningKind, String)> {
        let options = WarningOptions::new().with_max_lines(None);
        check_source_with_warnings(source, &options)
            .unwrap()
            .warnings
            .into_iter()
            .map(|warning| (warning.line, warning.kind, warning.message))
            .collect()
    }

    #[test]
    fn warns_on_missing_module_doc_and_item_docstrings() {
        let source = concat!(
            "pub struct Public;\n",
            "enum Private { A }\n",
            "trait Runner {\n",
            "    fn step(&self);\n",
            "}\n",
            "impl Public {\n",
            "    fn helper(&self) {}\n",
            "}\n",
            "impl std::fmt::Display for Public {\n",
            "    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result { Ok(()) }\n",
            "}\n",
            "fn free_fn() {}\n",
        );
        let found = kinds_and_lines(source);
        assert_eq!(
            found.iter().map(|(line, kind, _)| (*line, *kind)).collect::<Vec<_>>(),
            vec![
                (1, WarningKind::MissingModuleDoc),
                (1, WarningKind::MissingDocstring),
                (2, WarningKind::MissingDocstring),
                (3, WarningKind::MissingDocstring),
                (4, WarningKind::MissingDocstring),
                (7, WarningKind::MissingDocstring),
                (12, WarningKind::MissingDocstring),
            ]
        );
    }

    #[test]
    fn skips_doc_hidden_and_test_functions_and_trait_impl_methods() {
        let source = concat!(
            "//! Module.\n",
            "\n",
            "#[doc(hidden)]\n",
            "pub struct Hidden;\n",
            "\n",
            "#[test]\n",
            "fn standalone_test() {}\n",
            "\n",
            "#[tokio::test]\n",
            "async fn async_test() {}\n",
            "\n",
            "#[cfg(test)]\n",
            "fn helper_only_for_tests() {}\n",
        );
        assert_eq!(kinds_and_lines(source), Vec::new());
    }

    #[test]
    fn checks_errors_section_on_public_result_functions_only() {
        let source = concat!(
            "//! Module.\n",
            "\n",
            "/// Documented with errors.\n",
            "///\n",
            "/// # Errors\n",
            "/// Fails on bad input.\n",
            "pub fn ok_pub() -> anyhow::Result<()> { Ok(()) }\n",
            "\n",
            "/// Missing errors section.\n",
            "pub fn bad_pub() -> Result<(), String> { Ok(()) }\n",
            "\n",
            "/// Crate-visible does not require # Errors.\n",
            "pub(crate) fn internal() -> Result<(), String> { Ok(()) }\n",
            "\n",
            "/// Private does not require # Errors.\n",
            "fn private_fn() -> Result<(), String> { Ok(()) }\n",
            "\n",
            "/// Suppressed.\n",
            "#[expect(clippy::missing_errors_doc, reason = \"intentional\")]\n",
            "pub fn suppressed() -> Result<(), String> { Ok(()) }\n",
            "\n",
            "#[doc = include_str!(\"README.md\")]\n",
            "pub fn included_doc() -> Result<(), String> { Ok(()) }\n",
            "\n",
            "pub fn undocumented_pub() -> Result<(), String> { Ok(()) }\n",
        );
        let found = kinds_and_lines(source);
        assert_eq!(
            found.iter().map(|(line, kind, _)| (*line, *kind)).collect::<Vec<_>>(),
            vec![(9, WarningKind::MissingErrorsDoc), (25, WarningKind::MissingDocstring),]
        );
    }

    #[test]
    fn checks_partial_struct_field_and_enum_variant_docstrings() {
        let source = concat!(
            "//! Module.\n",
            "\n",
            "/// Fully documented struct.\n",
            "pub struct Good {\n",
            "    /// First.\n",
            "    pub first: u8,\n",
            "    /// Second.\n",
            "    pub second: u8,\n",
            "}\n",
            "\n",
            "/// Undocumented fields are fine.\n",
            "struct Plain {\n",
            "    first: u8,\n",
            "    second: u8,\n",
            "}\n",
            "\n",
            "/// Partially documented struct.\n",
            "pub struct Partial {\n",
            "    /// First.\n",
            "    pub first: u8,\n",
            "    pub second: u8,\n",
            "}\n",
            "\n",
            "/// Partially documented enum.\n",
            "pub enum Kind {\n",
            "    /// Alpha.\n",
            "    Alpha,\n",
            "    Beta,\n",
            "}\n",
        );
        let found = kinds_and_lines(source);
        assert_eq!(found.len(), 2);
        assert_eq!(found[0].1, WarningKind::InconsistentMemberDocs);
        assert!(
            found[0].2.contains("struct Partial") && found[0].2.contains("second"),
            "{}",
            found[0].2
        );
        assert_eq!(found[1].1, WarningKind::InconsistentMemberDocs);
        assert!(
            found[1].2.contains("enum Kind") && found[1].2.contains("Beta"),
            "{}",
            found[1].2
        );
    }

    #[test]
    fn checks_unions_trait_aliases_inline_modules_and_non_doc_attributes() {
        let source = concat!(
            "//! Module.\n",
            "\n",
            "#[derive(Clone, Copy)]\n",
            "union Raw { a: u32, b: f32 }\n",
            "\n",
            "/// Documented union.\n",
            "union DocRaw { a: u32, b: f32 }\n",
            "\n",
            "#[doc(inline)]\n",
            "trait Alias = Copy;\n",
            "\n",
            "/// Documented alias.\n",
            "trait DocAlias = Copy;\n",
            "\n",
            "mod nested {\n",
            "    fn missing_inner() {}\n",
            "}\n",
            "\n",
            "#[doc(hidden)]\n",
            "mod hidden_nested {\n",
            "    fn ignored_inner() {}\n",
            "}\n",
            "\n",
            "/// Paren result without errors doc.\n",
            "pub fn paren_result() -> (Result<(), String>) { Ok(()) }\n",
            "\n",
            "/// Qualified associated type named Result is not a Result.\n",
            "pub fn qualified_result<T: Iterator>() -> <T as Iterator>::Result { todo!() }\n",
        );
        let found = kinds_and_lines(source);
        assert_eq!(
            found.iter().map(|(line, kind, _)| (*line, *kind)).collect::<Vec<_>>(),
            vec![
                (3, WarningKind::MissingDocstring),
                (9, WarningKind::MissingDocstring),
                (16, WarningKind::MissingDocstring),
                (24, WarningKind::MissingErrorsDoc),
            ]
        );
    }
}

#[cfg(test)]
mod test_nested_test_module_warnings {
    use super::*;
    use crate::check_source_with_warnings;

    #[test]
    fn reports_nested_modules_across_multiple_root_test_modules() {
        let source = concat!(
            "//! Module.\n",
            "\n",
            "#[cfg(test)]\n",
            "mod test_first {\n",
            "    #[test]\n",
            "    fn ok() {}\n",
            "}\n",
            "\n",
            "#[cfg(test)]\n",
            "mod test_second {\n",
            "    mod nested {\n",
            "        mod deeper {}\n",
            "    }\n",
            "}\n",
        );
        let options = WarningOptions::new().with_max_lines(None);
        let warnings = check_source_with_warnings(source, &options).unwrap().warnings;
        assert_eq!(warnings.len(), 2);
        assert_eq!(warnings[0].kind, WarningKind::NestedTestModule);
        assert_eq!(warnings[0].line, 11);
        assert!(warnings[0].message.contains("mod nested") && warnings[0].message.contains("test_second"));
        assert_eq!(warnings[1].kind, WarningKind::NestedTestModule);
        assert_eq!(warnings[1].line, 12);
        assert!(warnings[1].message.contains("mod deeper") && warnings[1].message.contains("nested"));
    }

    #[test]
    fn allows_non_test_inline_modules_and_root_test_modules() {
        let source = concat!(
            "//! Module.\n",
            "\n",
            "mod inner {\n",
            "    /// Helper.\n",
            "    pub fn run() {}\n",
            "}\n",
            "\n",
            "#[cfg(test)]\n",
            "mod test_one {\n",
            "    #[test]\n",
            "    fn one() {}\n",
            "}\n",
            "\n",
            "#[cfg(test)]\n",
            "mod test_two {\n",
            "    #[test]\n",
            "    fn two() {}\n",
            "}\n",
        );
        let options = WarningOptions::new().with_max_lines(None);
        let warnings = check_source_with_warnings(source, &options).unwrap().warnings;
        assert!(warnings.is_empty(), "{warnings:?}");
    }
}
