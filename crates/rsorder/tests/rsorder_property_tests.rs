//! Property tests for the `rsorder` check and fix.
//!
//! Generated files hold every kind of ranked item in a random order,
//! with optional doc comments, blank lines, and an inherent impl block with random members.
//! A fix must succeed, keep every non-blank line, pass the check, and need no second pass,
//! and the check must report nothing exactly when the fix changes nothing.

use proptest::prelude::*;

use cli_tools_rsorder::{check_source, fix_source};

/// One generated item, before its unique name is filled in.
#[derive(Debug, Clone, Copy)]
enum ItemTemplate {
    Use,
    Constant,
    Static,
    PublicStruct,
    PrivateStruct,
    PublicEnum,
    PrivateEnum,
    PublicFunction,
    PrivateFunction,
    MacroCall,
    StaticMacro,
    StructMacro,
    OtherMacro,
}

/// One generated inherent impl member.
#[derive(Debug, Clone, Copy)]
enum MemberTemplate {
    Constant,
    Constructor,
    PublicMethod,
    PublicAssociatedFunction,
    PrivateMethod,
    PrivateAssociatedFunction,
}

/// Render an item with a name unique to its position.
fn render_item(template: ItemTemplate, index: usize, documented: bool) -> String {
    let code = match template {
        ItemTemplate::Use => format!("use std::collections::HashMap as Map{index};"),
        ItemTemplate::Constant => format!("const LIMIT_{index}: usize = {index};"),
        ItemTemplate::Static => format!("static NAME_{index}: &str = \"name\";"),
        ItemTemplate::PublicStruct => format!("pub struct Public{index};"),
        ItemTemplate::PrivateStruct => format!("struct Private{index} {{\n    value: u8,\n}}"),
        ItemTemplate::PublicEnum => format!("pub enum Kind{index} {{\n    First,\n}}"),
        ItemTemplate::PrivateEnum => format!("enum State{index} {{\n    Idle,\n}}"),
        ItemTemplate::PublicFunction => format!("pub fn entry_{index}() -> usize {{\n    {index}\n}}"),
        ItemTemplate::PrivateFunction => format!("fn helper_{index}() {{}}"),
        ItemTemplate::MacroCall => format!("criterion_main!(benches_{index});"),
        ItemTemplate::StaticMacro => format!(
            "thread_local! {{
    static CACHE_{index}: u8 = 0;
}}"
        ),
        ItemTemplate::StructMacro => format!(
            "bitflags! {{
    pub struct Flags{index}: u8 {{}}
}}"
        ),
        ItemTemplate::OtherMacro => format!("declare!(item_{index});"),
    };
    if documented {
        format!("/// Item {index}.\n{code}")
    } else {
        code
    }
}

/// Render an inherent impl member with a name unique to its position.
fn render_member(template: MemberTemplate, index: usize) -> String {
    match template {
        MemberTemplate::Constant => format!("    const SIZE_{index}: usize = {index};"),
        MemberTemplate::Constructor => {
            format!("    pub fn from_value_{index}(value: u8) -> Self {{\n        Self {{ value }}\n    }}")
        }
        MemberTemplate::PublicMethod => format!("    pub fn value_{index}(&self) -> u8 {{\n        self.value\n    }}"),
        MemberTemplate::PublicAssociatedFunction => {
            format!("    pub fn count_{index}() -> usize {{\n        {index}\n    }}")
        }
        MemberTemplate::PrivateMethod => format!("    fn step_{index}(&mut self) {{}}"),
        MemberTemplate::PrivateAssociatedFunction => format!("    fn helper_{index}() {{}}"),
    }
}

/// Strategy for one item template.
fn item_template() -> impl Strategy<Value = ItemTemplate> {
    prop_oneof![
        Just(ItemTemplate::Use),
        Just(ItemTemplate::Constant),
        Just(ItemTemplate::Static),
        Just(ItemTemplate::PublicStruct),
        Just(ItemTemplate::PrivateStruct),
        Just(ItemTemplate::PublicEnum),
        Just(ItemTemplate::PrivateEnum),
        Just(ItemTemplate::PublicFunction),
        Just(ItemTemplate::PrivateFunction),
        Just(ItemTemplate::MacroCall),
        Just(ItemTemplate::StaticMacro),
        Just(ItemTemplate::StructMacro),
        Just(ItemTemplate::OtherMacro),
    ]
}

/// Strategy for one impl member template.
fn member_template() -> impl Strategy<Value = MemberTemplate> {
    prop_oneof![
        Just(MemberTemplate::Constant),
        Just(MemberTemplate::Constructor),
        Just(MemberTemplate::PublicMethod),
        Just(MemberTemplate::PublicAssociatedFunction),
        Just(MemberTemplate::PrivateMethod),
        Just(MemberTemplate::PrivateAssociatedFunction),
    ]
}

/// Strategy for a whole generated source file.
fn source_file() -> impl Strategy<Value = String> {
    (
        prop::collection::vec((item_template(), any::<bool>(), any::<bool>()), 0..14),
        prop::collection::vec(member_template(), 0..8),
        0..15_usize,
    )
        .prop_map(|(items, members, impl_position)| {
            let mut blocks: Vec<(String, bool)> = items
                .into_iter()
                .enumerate()
                .map(|(index, (template, documented, blank_before))| {
                    (render_item(template, index, documented), blank_before)
                })
                .collect();
            let body: Vec<String> = members
                .into_iter()
                .enumerate()
                .map(|(index, template)| render_member(template, index))
                .collect();
            let implementation = format!("impl Holder {{\n{}\n}}", body.join("\n\n"));
            let position = impl_position.min(blocks.len());
            blocks.insert(position, ("struct Holder {\n    value: u8,\n}".to_string(), true));
            blocks.insert(position + 1, (implementation, true));
            let mut source = String::from("//! Generated module.\n");
            for (block, blank_before) in blocks {
                source.push('\n');
                if blank_before {
                    source.push('\n');
                }
                source.push_str(&block);
            }
            source.push('\n');
            source
        })
}

/// Return the sorted non-blank lines of a text.
fn non_blank_lines(text: &str) -> Vec<&str> {
    let mut lines: Vec<&str> = text.lines().filter(|line| !line.trim().is_empty()).collect();
    lines.sort_unstable();
    lines
}

proptest! {
    #[test]
    fn property_a_fix_keeps_every_line_and_passes_the_check(source in source_file()) {
        if let Some(fixed) = fix_source(&source).unwrap() {
            prop_assert_eq!(non_blank_lines(&fixed), non_blank_lines(&source));
            prop_assert!(check_source(&fixed).unwrap().is_empty(), "{}", fixed);
            prop_assert_eq!(fix_source(&fixed).unwrap(), None, "{}", fixed);
        }
    }

    #[test]
    fn property_the_check_passes_exactly_when_the_fix_changes_nothing(source in source_file()) {
        let violations = check_source(&source).unwrap();
        let fixed = fix_source(&source).unwrap();
        prop_assert_eq!(violations.is_empty(), fixed.is_none(), "{}", source);
    }

    #[test]
    fn property_crlf_files_stay_crlf(source in source_file()) {
        let crlf = source.replace('\n', "\r\n");
        if let Some(fixed) = fix_source(&crlf).unwrap() {
            prop_assert!(!fixed.replace("\r\n", "").contains('\n'), "{:?}", fixed);
        }
    }
}
