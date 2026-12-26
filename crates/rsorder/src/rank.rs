//! Rank classes of items and inherent impl members, and the labels that name them in reports.
//!
//! `classify_item` places a file or module item, and `classify_impl_item` places an inherent impl member.
//! Impl blocks get their final position from the order of the types they implement,
//! which `layout` resolves once every type of the region is known.

use std::fmt;

use proc_macro2::{TokenStream, TokenTree};
use quote::ToTokens;
use syn::{
    Attribute, FnArg, GenericArgument, ImplItem, ImplItemFn, Item, ItemImpl, ItemMacro, ItemMod, Meta, PathArguments,
    ReturnType, Type, Visibility,
};

/// Macros whose calls define statics, which sort with the constants and statics.
const STATIC_MACROS: &[&str] = &["lazy_static", "thread_local"];

/// Macros whose calls define a struct, which sorts with the structs by the visibility the call gives it.
const TYPE_MACROS: &[&str] = &["bitflags", "declare_class", "define_class", "extern_class"];

/// Macros whose calls close a file, which go after the private functions.
const TRAILING_MACROS: &[&str] = &["criterion_group", "criterion_main", "proptest"];

/// A struct that a macro call defines.
#[derive(Debug)]
struct DefinedStruct {
    /// Name of the struct.
    name: String,
    /// Whether the struct has any `pub` visibility.
    public: bool,
}

/// The documented position class of an item or inherent impl member.
///
/// File and module items use the classes from `Header` to `MacroCall`,
/// and impl members use the classes from `AssociatedItem` to `PrivateAssociatedFunction`.
/// The two sets are never compared with each other.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum RankClass {
    /// A `use`, `mod`, or `extern crate` item.
    Header,
    /// A constant or static.
    Constant,
    /// A public struct, union, trait, or type alias.
    PublicType,
    /// A private struct, union, trait, or type alias.
    PrivateType,
    /// A public enum.
    PublicEnum,
    /// A private enum.
    PrivateEnum,
    /// A trait implementation or inherent impl block.
    Impl,
    /// A public function.
    PublicFunction,
    /// A private function.
    PrivateFunction,
    /// An item-level macro call that closes a file, such as `criterion_main!`.
    MacroCall,
    /// An associated constant or type in an impl block.
    AssociatedItem,
    /// A constructor or factory in an impl block.
    Constructor,
    /// A public method with a `self` receiver.
    PublicMethod,
    /// A public associated function without a `self` receiver.
    PublicAssociatedFunction,
    /// A private method with a `self` receiver.
    PrivateMethod,
    /// A private associated function without a `self` receiver.
    PrivateAssociatedFunction,
}

/// How an item takes part in the ordering, before impl blocks know the position of their type.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ItemClass {
    /// An item with a fixed rank class.
    Ranked(RankClass),
    /// An impl block for the named type, or for a type without a plain name.
    Impl {
        /// Last path segment of the implemented type.
        type_name: Option<String>,
    },
    /// An item that keeps its place and splits the surrounding items into separately ordered runs.
    Barrier,
    /// A `macro_rules!` definition, which stays directly after the item before it.
    FollowPrevious,
}

impl RankClass {
    /// Return the plain description used in reports.
    #[must_use]
    pub const fn description(self) -> &'static str {
        match self {
            Self::Header => "use or mod item",
            Self::Constant => "constant or static",
            Self::PublicType => "public type",
            Self::PrivateType => "private type",
            Self::PublicEnum => "public enum",
            Self::PrivateEnum => "private enum",
            Self::Impl => "impl block",
            Self::PublicFunction => "public function",
            Self::PrivateFunction => "private function",
            Self::MacroCall => "macro call",
            Self::AssociatedItem => "associated constant or type",
            Self::Constructor => "constructor or factory",
            Self::PublicMethod => "public method",
            Self::PublicAssociatedFunction => "public associated function",
            Self::PrivateMethod => "private method",
            Self::PrivateAssociatedFunction => "private associated function",
        }
    }

    /// Return whether the class holds type definitions that impl blocks are ordered by.
    pub(crate) const fn is_type_definition(self) -> bool {
        matches!(
            self,
            Self::PublicType | Self::PrivateType | Self::PublicEnum | Self::PrivateEnum
        )
    }
}

impl fmt::Display for RankClass {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.description())
    }
}

/// Classify a file or module item, returning its class and the label that names it.
pub fn classify_item(item: &Item) -> (ItemClass, String) {
    let ranked = |public_class, private_class, visibility: &Visibility| {
        ItemClass::Ranked(if is_public(visibility) {
            public_class
        } else {
            private_class
        })
    };
    match item {
        Item::Use(_) => (ItemClass::Ranked(RankClass::Header), "use".to_string()),
        Item::Mod(module) => {
            let class = if has_macro_use_attribute(&module.attrs) {
                ItemClass::Barrier
            } else {
                ItemClass::Ranked(RankClass::Header)
            };
            (class, format!("mod {}", module.ident))
        }
        Item::ExternCrate(krate) => {
            let class = if has_macro_use_attribute(&krate.attrs) {
                ItemClass::Barrier
            } else {
                ItemClass::Ranked(RankClass::Header)
            };
            (class, format!("extern crate {}", krate.ident))
        }
        Item::Const(constant) => (
            ItemClass::Ranked(RankClass::Constant),
            format!("const {}", constant.ident),
        ),
        Item::Static(statik) => (
            ItemClass::Ranked(RankClass::Constant),
            format!("static {}", statik.ident),
        ),
        Item::Struct(structure) => (
            ranked(RankClass::PublicType, RankClass::PrivateType, &structure.vis),
            format!("struct {}", structure.ident),
        ),
        Item::Union(union) => (
            ranked(RankClass::PublicType, RankClass::PrivateType, &union.vis),
            format!("union {}", union.ident),
        ),
        Item::Trait(definition) => (
            ranked(RankClass::PublicType, RankClass::PrivateType, &definition.vis),
            format!("trait {}", definition.ident),
        ),
        Item::TraitAlias(alias) => (
            ranked(RankClass::PublicType, RankClass::PrivateType, &alias.vis),
            format!("trait {}", alias.ident),
        ),
        Item::Type(alias) => (
            ranked(RankClass::PublicType, RankClass::PrivateType, &alias.vis),
            format!("type {}", alias.ident),
        ),
        Item::Enum(enumeration) => (
            ranked(RankClass::PublicEnum, RankClass::PrivateEnum, &enumeration.vis),
            format!("enum {}", enumeration.ident),
        ),
        Item::Impl(implementation) => (
            ItemClass::Impl {
                type_name: type_name(&implementation.self_ty),
            },
            impl_label(implementation),
        ),
        Item::Fn(function) => (
            ranked(RankClass::PublicFunction, RankClass::PrivateFunction, &function.vis),
            format!("fn {}", function.sig.ident),
        ),
        Item::Macro(call) => classify_macro(call),
        _ => (ItemClass::Barrier, "item".to_string()),
    }
}

/// Classify an inherent impl member, returning its class, or `None` for a member that keeps its place.
pub fn classify_impl_item(item: &ImplItem) -> (Option<RankClass>, String) {
    match item {
        ImplItem::Const(constant) => (Some(RankClass::AssociatedItem), format!("const {}", constant.ident)),
        ImplItem::Type(alias) => (Some(RankClass::AssociatedItem), format!("type {}", alias.ident)),
        ImplItem::Fn(function) => (Some(method_class(function)), format!("fn {}", function.sig.ident)),
        _ => (None, "member".to_string()),
    }
}

/// Return whether a module is an inline `#[cfg(test)]` module, where the ordered part of a region ends.
pub fn is_test_module(module: &ItemMod) -> bool {
    module.content.is_some() && module.attrs.iter().any(is_cfg_test)
}

/// Return whether attributes include an inner attribute, which makes the region start ambiguous.
pub fn has_inner_attribute(attributes: &[Attribute]) -> bool {
    attributes
        .iter()
        .any(|attribute| matches!(attribute.style, syn::AttrStyle::Inner(_)))
}

/// Return the unraw name of an unexported `macro_rules!` item, or `None` for any other item or `#[macro_export]`.
pub fn unexported_macro_rules_name(item: &Item) -> Option<String> {
    let Item::Macro(call) = item else {
        return None;
    };
    if path_name(&call.mac.path) != "macro_rules" {
        return None;
    }
    if call
        .attrs
        .iter()
        .any(|attribute| attribute.path().is_ident("macro_export"))
    {
        return None;
    }
    call.ident.as_ref().map(ident_name)
}

/// Return whether `item`'s token stream contains an invocation `macro_name!`,
/// or passes the name to another macro, which can invoke it.
pub fn item_invokes_macro(item: &Item, macro_name: &str) -> bool {
    tokens_invoke_macro(item.to_token_stream(), macro_name, false)
}

/// Return whether `item` invokes `macro_name!` or imports `macro_name` from the local scope.
///
/// Unexported `macro_rules!` definitions are textually scoped,
/// so both `macro_name!` invocations and local `use` re-exports depend on appearing after the definition.
pub fn item_references_macro(item: &Item, macro_name: &str) -> bool {
    item_invokes_macro(item, macro_name) || item_imports_local_macro(item, macro_name)
}

/// Return whether an attribute is `#[cfg(test)]` or `#[cfg(all(test, ...))]`.
pub fn is_cfg_test(attribute: &Attribute) -> bool {
    if !attribute.path().is_ident("cfg") {
        return false;
    }
    let Meta::List(list) = &attribute.meta else {
        return false;
    };
    let condition: String = list
        .tokens
        .to_string()
        .chars()
        .filter(|character| !character.is_whitespace())
        .collect();
    condition == "test" || condition.starts_with("all(test,")
}

/// Return whether attributes include `macro_use`, directly or inside `cfg_attr`.
fn has_macro_use_attribute(attributes: &[Attribute]) -> bool {
    attributes.iter().any(|attribute| meta_is_macro_use(&attribute.meta))
}

/// Return whether a parsed attribute meta is `macro_use` or a `cfg_attr` that applies `macro_use`.
fn meta_is_macro_use(meta: &Meta) -> bool {
    if meta.path().is_ident("macro_use") {
        return true;
    }
    let Meta::List(list) = meta else {
        return false;
    };
    if !list.path.is_ident("cfg_attr") {
        return false;
    }
    list.parse_args_with(syn::punctuated::Punctuated::<Meta, syn::Token![,]>::parse_terminated)
        .is_ok_and(|arguments| arguments.iter().skip(1).any(meta_is_macro_use))
}

/// Classify an item-level macro call by what it defines.
///
/// `macro_rules!` follows the item before it, calls that define statics sort with the statics,
/// calls that define a struct sort with the structs, and calls that close a file go last.
/// Every other call keeps its place, since its expansion is unknown.
fn classify_macro(call: &ItemMacro) -> (ItemClass, String) {
    let name = path_name(&call.mac.path);
    if name == "macro_rules" {
        let defined = call.ident.as_ref().map_or_default(ToString::to_string);
        return (ItemClass::FollowPrevious, format!("macro_rules! {defined}"));
    }
    let label = format!("{name}!");
    if STATIC_MACROS.contains(&name.as_str()) {
        return (ItemClass::Ranked(RankClass::Constant), label);
    }
    if TRAILING_MACROS.contains(&name.as_str()) {
        return (ItemClass::Ranked(RankClass::MacroCall), label);
    }
    if TYPE_MACROS.contains(&name.as_str())
        && let Some(defined) = defined_struct(&call.mac.tokens)
    {
        let class = if defined.public {
            RankClass::PublicType
        } else {
            RankClass::PrivateType
        };
        return (ItemClass::Ranked(class), format!("{label} {}", defined.name));
    }
    (ItemClass::Barrier, label)
}

/// Return the first struct a macro call defines, from the top-level tokens `pub`, `struct`, and the name.
fn defined_struct(tokens: &TokenStream) -> Option<DefinedStruct> {
    let mut public = false;
    let mut tokens = tokens.clone().into_iter();
    while let Some(token) = tokens.next() {
        match token {
            TokenTree::Ident(ident) if ident == "pub" => public = true,
            TokenTree::Ident(ident) if ident == "struct" => {
                return match tokens.next() {
                    Some(TokenTree::Ident(name)) => Some(DefinedStruct {
                        name: name.to_string(),
                        public,
                    }),
                    _ => None,
                };
            }
            TokenTree::Punct(punct) if punct.as_char() == ';' => public = false,
            _ => {}
        }
    }
    None
}

/// Return the rank class of an inherent impl method or associated function.
fn method_class(function: &ImplItemFn) -> RankClass {
    let signature = &function.sig;
    let name = signature.ident.to_string();
    let has_receiver = signature
        .inputs
        .first()
        .is_some_and(|argument| matches!(argument, FnArg::Receiver(_)));
    let returns_self = returns_self(&signature.output);
    let is_constructor_name =
        name == "new" || name.starts_with("new_") || name == "default" || name.starts_with("from_");
    if (!has_receiver && (is_constructor_name || returns_self)) || (returns_self && name.starts_with("with_")) {
        return RankClass::Constructor;
    }
    match (is_public(&function.vis), has_receiver) {
        (true, true) => RankClass::PublicMethod,
        (true, false) => RankClass::PublicAssociatedFunction,
        (false, true) => RankClass::PrivateMethod,
        (false, false) => RankClass::PrivateAssociatedFunction,
    }
}

/// Return whether a function returns `Self`, or a type that holds `Self`,
/// such as `Result<Self>`, `Option<Self>`, `Arc<Self>`, or `(Self, Receiver)`.
fn returns_self(output: &ReturnType) -> bool {
    match output {
        ReturnType::Type(_, returned) => contains_self(returned),
        ReturnType::Default => false,
    }
}

/// Return whether a type is `Self` or holds it in a generic argument, tuple, reference, slice, or array.
fn contains_self(candidate: &Type) -> bool {
    match candidate {
        Type::Path(path) => {
            is_self_type(candidate)
                || path.path.segments.iter().any(|segment| match &segment.arguments {
                    PathArguments::AngleBracketed(arguments) => arguments
                        .args
                        .iter()
                        .any(|argument| matches!(argument, GenericArgument::Type(inner) if contains_self(inner))),
                    _ => false,
                })
        }
        Type::Tuple(tuple) => tuple.elems.iter().any(contains_self),
        Type::Reference(reference) => contains_self(&reference.elem),
        Type::Slice(slice) => contains_self(&slice.elem),
        Type::Array(array) => contains_self(&array.elem),
        Type::Paren(inner) => contains_self(&inner.elem),
        Type::Group(inner) => contains_self(&inner.elem),
        _ => false,
    }
}

/// Return whether a type is the plain `Self` type.
fn is_self_type(candidate: &Type) -> bool {
    matches!(candidate, Type::Path(path) if path.qself.is_none() && path.path.is_ident("Self"))
}

/// Return whether a visibility counts as public, which every `pub` form does.
const fn is_public(visibility: &Visibility) -> bool {
    !matches!(visibility, Visibility::Inherited)
}

/// Return the last path segment of a type, through references and generic arguments.
fn type_name(implemented: &Type) -> Option<String> {
    match implemented {
        Type::Path(path) => path.path.segments.last().map(|segment| segment.ident.to_string()),
        Type::Reference(reference) => type_name(&reference.elem),
        Type::Slice(slice) => type_name(&slice.elem),
        Type::Array(array) => type_name(&array.elem),
        Type::Ptr(pointer) => type_name(&pointer.elem),
        Type::Paren(inner) => type_name(&inner.elem),
        Type::Group(inner) => type_name(&inner.elem),
        _ => None,
    }
}

/// Return the label of an impl block, such as "impl Display for Report" or "impl From<u8> for Size".
///
/// The trait is named by its last path segment with its generic arguments, and the type is written out in full.
fn impl_label(implementation: &ItemImpl) -> String {
    let type_label = compact_tokens(&implementation.self_ty);
    implementation
        .trait_
        .as_ref()
        .and_then(|(path, _)| path.segments.last())
        .map_or_else(
            || format!("impl {type_label}"),
            |segment| format!("impl {} for {type_label}", compact_tokens(segment)),
        )
}

/// Return the source text of tokens without the spaces that token printing puts around punctuation.
fn compact_tokens(tokens: &impl ToTokens) -> String {
    tokens
        .to_token_stream()
        .to_string()
        .replace(" < ", "<")
        .replace(" >", ">")
        .replace("< ", "<")
        .replace(" :: ", "::")
        .replace("& ", "&")
        .replace(" ,", ",")
        .replace("[ ", "[")
        .replace(" ]", "]")
        .replace("( ", "(")
        .replace(" )", ")")
}

/// Return the last segment of a path as a string.
fn path_name(path: &syn::Path) -> String {
    path.segments.last().map_or_default(|segment| segment.ident.to_string())
}

/// Return the identifier text with any leading `r#` raw prefix removed.
fn ident_name(ident: &proc_macro2::Ident) -> String {
    let raw = ident.to_string();
    raw.strip_prefix("r#").map_or_else(|| raw.clone(), str::to_owned)
}

/// Return whether `item` is a `use` item that imports `macro_name` from the current module scope.
fn item_imports_local_macro(item: &Item, macro_name: &str) -> bool {
    let Item::Use(use_item) = item else {
        return false;
    };
    use_item.leading_colon.is_none() && use_tree_imports_local_macro(&use_item.tree, macro_name)
}

/// Return whether a `use` tree imports `macro_name` directly or through `self::` in the current scope.
fn use_tree_imports_local_macro(tree: &syn::UseTree, macro_name: &str) -> bool {
    match tree {
        syn::UseTree::Name(name) => ident_name(&name.ident) == macro_name,
        syn::UseTree::Rename(rename) => ident_name(&rename.ident) == macro_name,
        syn::UseTree::Group(group) => group
            .items
            .iter()
            .any(|child| use_tree_imports_local_macro(child, macro_name)),
        syn::UseTree::Path(path) => {
            ident_name(&path.ident) == "self" && use_tree_imports_local_macro(&path.tree, macro_name)
        }
        syn::UseTree::Glob(_) => false,
    }
}

/// Scan `tokens` recursively through groups for `Ident == macro_name` immediately followed by `!`.
///
/// Inside the arguments of a macro call, where `in_macro_call` is set, the name alone counts,
/// since the called macro can add the `!` itself.
/// A variable of the same name counts there too, which only keeps the macro definition in its place.
fn tokens_invoke_macro(tokens: TokenStream, macro_name: &str, in_macro_call: bool) -> bool {
    let mut iterator = tokens.into_iter().peekable();
    let mut follows_ident = false;
    let mut expects_arguments = false;
    while let Some(tree) = iterator.next() {
        match tree {
            TokenTree::Group(group) => {
                if tokens_invoke_macro(group.stream(), macro_name, in_macro_call || expects_arguments) {
                    return true;
                }
                follows_ident = false;
                expects_arguments = false;
            }
            TokenTree::Ident(ident) => {
                let is_invoked =
                    in_macro_call || matches!(iterator.peek(), Some(TokenTree::Punct(punct)) if punct.as_char() == '!');
                if is_invoked && ident_name(&ident) == macro_name {
                    return true;
                }
                // The arguments of `macro_rules! name { .. }` come after the name, so an identifier keeps the state.
                follows_ident = true;
            }
            TokenTree::Punct(punct) => {
                expects_arguments = follows_ident && punct.as_char() == '!';
                follows_ident = false;
            }
            TokenTree::Literal(_) => {
                follows_ident = false;
                expects_arguments = false;
            }
        }
    }
    false
}

#[cfg(test)]
mod test_classify_item {
    use super::*;

    fn class_of(code: &str) -> ItemClass {
        classify_item(&syn::parse_str::<Item>(code).unwrap()).0
    }

    #[test]
    fn every_pub_form_counts_as_public() {
        assert_eq!(class_of("pub struct A;"), ItemClass::Ranked(RankClass::PublicType));
        assert_eq!(
            class_of("pub(crate) struct A;"),
            ItemClass::Ranked(RankClass::PublicType)
        );
        assert_eq!(
            class_of("pub(super) fn a() {}"),
            ItemClass::Ranked(RankClass::PublicFunction)
        );
        assert_eq!(class_of("struct A;"), ItemClass::Ranked(RankClass::PrivateType));
        assert_eq!(class_of("fn a() {}"), ItemClass::Ranked(RankClass::PrivateFunction));
    }

    #[test]
    fn traits_unions_and_type_aliases_sort_with_structs() {
        assert_eq!(class_of("pub trait A {}"), ItemClass::Ranked(RankClass::PublicType));
        assert_eq!(class_of("union A { a: u8 }"), ItemClass::Ranked(RankClass::PrivateType));
        assert_eq!(class_of("pub type A = u8;"), ItemClass::Ranked(RankClass::PublicType));
    }

    #[test]
    fn header_constant_enum_and_macro_classes() {
        assert_eq!(class_of("use std::fs;"), ItemClass::Ranked(RankClass::Header));
        assert_eq!(class_of("mod a;"), ItemClass::Ranked(RankClass::Header));
        assert_eq!(class_of("const A: u8 = 1;"), ItemClass::Ranked(RankClass::Constant));
        assert_eq!(class_of("static A: u8 = 1;"), ItemClass::Ranked(RankClass::Constant));
        assert_eq!(class_of("pub enum A { B }"), ItemClass::Ranked(RankClass::PublicEnum));
        assert_eq!(class_of("enum A { B }"), ItemClass::Ranked(RankClass::PrivateEnum));
        assert_eq!(
            class_of("criterion_main!(benches);"),
            ItemClass::Ranked(RankClass::MacroCall)
        );
        assert_eq!(
            class_of("proptest! { #[test] fn a(b in 0..1u8) {} }"),
            ItemClass::Ranked(RankClass::MacroCall)
        );
        assert_eq!(class_of("macro_rules! a { () => {}; }"), ItemClass::FollowPrevious);
        assert_eq!(class_of("extern \"C\" { fn a(); }"), ItemClass::Barrier);
    }

    #[test]
    fn macro_calls_that_define_statics_sort_with_the_statics() {
        assert_eq!(
            class_of("thread_local! { static CACHE: Cell<u8> = Cell::new(0); }"),
            ItemClass::Ranked(RankClass::Constant)
        );
        assert_eq!(
            class_of("lazy_static::lazy_static! { static ref TABLE: Vec<u8> = Vec::new(); }"),
            ItemClass::Ranked(RankClass::Constant)
        );
    }

    #[test]
    fn macro_calls_that_define_a_struct_sort_with_the_structs() {
        assert_eq!(
            class_of("bitflags! { #[derive(Clone)] pub struct Flags: u8 { const A = 1; } }"),
            ItemClass::Ranked(RankClass::PublicType)
        );
        assert_eq!(
            class_of("bitflags::bitflags! { pub(crate) struct Flags: u8 { const A = 1; } }"),
            ItemClass::Ranked(RankClass::PublicType)
        );
        assert_eq!(
            class_of("define_class!(#[unsafe(super(NSObject))] #[name = \"View\"] struct View; impl View {});"),
            ItemClass::Ranked(RankClass::PrivateType)
        );
        assert_eq!(class_of("bitflags! { }"), ItemClass::Barrier);
    }

    #[test]
    fn other_macro_calls_keep_their_place() {
        assert_eq!(class_of("compile_error!(\"unsupported target\");"), ItemClass::Barrier);
        assert_eq!(
            class_of("include!(concat!(env!(\"OUT_DIR\"), \"/generated.rs\"));"),
            ItemClass::Barrier
        );
        assert_eq!(class_of("fuzz_target!(|data: &[u8]| {});"), ItemClass::Barrier);
    }

    #[test]
    fn impl_blocks_name_their_type() {
        assert_eq!(
            class_of("impl std::fmt::Display for crate::Report { }"),
            ItemClass::Impl {
                type_name: Some("Report".to_string())
            }
        );
        assert_eq!(
            class_of("impl Ext for [File] { }"),
            ItemClass::Impl {
                type_name: Some("File".to_string())
            }
        );
        assert_eq!(
            class_of("impl Observer for () { }"),
            ItemClass::Impl { type_name: None }
        );
    }

    #[test]
    fn labels_name_the_item() {
        let label = |code: &str| classify_item(&syn::parse_str::<Item>(code).unwrap()).1;
        assert_eq!(label("impl fmt::Display for Report {}"), "impl Display for Report");
        assert_eq!(label("impl Report {}"), "impl Report");
        assert_eq!(label("impl Observer for () {}"), "impl Observer for ()");
        assert_eq!(label("impl Ext for [File] {}"), "impl Ext for [File]");
        assert_eq!(
            label("impl<T: PartialEq> PartialEq<Deque<T>> for VecDeque<T> {}"),
            "impl PartialEq<Deque<T>> for VecDeque<T>"
        );
        assert_eq!(
            label("impl<'a, T> IntoIterator for &'a mut Deque<T> {}"),
            "impl IntoIterator for &'a mut Deque<T>"
        );
        assert_eq!(
            label("impl From<(u8, usize)> for crate::Deque<HashMap<K, V>> {}"),
            "impl From<(u8, usize)> for crate::Deque<HashMap<K, V>>"
        );
        assert_eq!(label("pub fn run() {}"), "fn run");
        assert_eq!(
            label("macro_rules! print_error { () => {}; }"),
            "macro_rules! print_error"
        );
        assert_eq!(label("thread_local! { static A: u8 = 1; }"), "thread_local!");
        assert_eq!(label("bitflags! { pub struct Flags: u8 {} }"), "bitflags! Flags");
    }
}

#[cfg(test)]
mod test_classify_impl_item {
    use super::*;

    fn class_of(code: &str) -> Option<RankClass> {
        classify_impl_item(&syn::parse_str::<ImplItem>(code).unwrap()).0
    }

    #[test]
    fn constructors_and_factories() {
        assert_eq!(class_of("fn new() -> Self { todo!() }"), Some(RankClass::Constructor));
        assert_eq!(
            class_of("pub fn default() -> Self { todo!() }"),
            Some(RankClass::Constructor)
        );
        assert_eq!(
            class_of("pub fn from_path(path: &Path) -> Config { todo!() }"),
            Some(RankClass::Constructor)
        );
        assert_eq!(
            class_of("pub fn new_from_env() -> anyhow::Result<SharedState> { todo!() }"),
            Some(RankClass::Constructor)
        );
        assert_eq!(
            class_of("pub fn open_at(path: PathBuf) -> Result<Self> { todo!() }"),
            Some(RankClass::Constructor)
        );
        assert_eq!(
            class_of("pub fn load(path: &Path) -> anyhow::Result<Self> { todo!() }"),
            Some(RankClass::Constructor)
        );
        assert_eq!(
            class_of("fn parse(text: &str) -> Option<Self> { todo!() }"),
            Some(RankClass::Constructor)
        );
        assert_eq!(
            class_of("pub const fn with_limit(mut self, limit: usize) -> Self { self }"),
            Some(RankClass::Constructor)
        );
    }

    #[test]
    fn associated_functions_returning_a_wrapped_self_are_factories() {
        assert_eq!(
            class_of("pub fn new_local(store: Store) -> Arc<Self> { todo!() }"),
            Some(RankClass::Constructor)
        );
        assert_eq!(
            class_of("pub fn open_default() -> Result<Arc<Self>> { todo!() }"),
            Some(RankClass::Constructor)
        );
        assert_eq!(
            class_of("pub fn create() -> ComWrapper<Self> { todo!() }"),
            Some(RankClass::Constructor)
        );
        assert_eq!(
            class_of("pub fn channel() -> (Self, Receiver<u8>) { todo!() }"),
            Some(RankClass::Constructor)
        );
        assert_eq!(
            class_of("pub fn with_capacity(mut self, size: usize) -> Result<Self> { todo!() }"),
            Some(RankClass::Constructor)
        );
    }

    #[test]
    fn associated_types_of_self_are_not_self() {
        assert_eq!(
            class_of("pub fn output() -> Self::Output { todo!() }"),
            Some(RankClass::PublicAssociatedFunction)
        );
        assert_eq!(
            class_of("pub fn shared(&self) -> Arc<Self> { todo!() }"),
            Some(RankClass::PublicMethod)
        );
    }

    #[test]
    fn methods_returning_self_without_the_builder_prefix_are_methods() {
        assert_eq!(
            class_of("pub fn normalized(&self) -> Self { todo!() }"),
            Some(RankClass::PublicMethod)
        );
    }

    #[test]
    fn methods_with_receiver_and_constructor_prefix_are_methods() {
        assert_eq!(
            class_of("pub(crate) fn new_path_if_needed(&self) -> anyhow::Result<Option<PathBuf>> { todo!() }"),
            Some(RankClass::PublicMethod)
        );
        assert_eq!(
            class_of("pub fn from_cache(&self, key: &str) -> Option<Value> { todo!() }"),
            Some(RankClass::PublicMethod)
        );
    }

    #[test]
    fn methods_by_visibility_and_receiver() {
        assert_eq!(class_of("pub fn run(&self) {}"), Some(RankClass::PublicMethod));
        assert_eq!(
            class_of("pub fn count() -> usize { 0 }"),
            Some(RankClass::PublicAssociatedFunction)
        );
        assert_eq!(class_of("fn step(&mut self) {}"), Some(RankClass::PrivateMethod));
        assert_eq!(
            class_of("fn helper(value: u8) -> u8 { value }"),
            Some(RankClass::PrivateAssociatedFunction)
        );
        assert_eq!(
            class_of("pub(crate) fn into_parts(self) {}"),
            Some(RankClass::PublicMethod)
        );
    }

    #[test]
    fn associated_items_and_macros() {
        assert_eq!(class_of("const LIMIT: usize = 1;"), Some(RankClass::AssociatedItem));
        assert_eq!(class_of("type Output = u8;"), Some(RankClass::AssociatedItem));
        assert_eq!(class_of("delegate!(run);"), None);
    }
}

#[cfg(test)]
mod test_is_test_module {
    use super::*;

    fn is_test(code: &str) -> bool {
        is_test_module(&syn::parse_str::<ItemMod>(code).unwrap())
    }

    #[test]
    fn only_inline_cfg_test_modules_end_the_region() {
        assert!(is_test("#[cfg(test)] mod tests { }"));
        assert!(is_test("#[cfg(all(test, unix))] mod tests { }"));
        assert!(!is_test("#[cfg(test)] mod test_helpers;"));
        assert!(!is_test("#[cfg(not(test))] mod real { }"));
        assert!(!is_test("mod inline { }"));
    }
}

#[cfg(test)]
mod test_rank_mutation_gaps {
    use super::*;

    #[test]
    fn classifies_extern_crate_and_trait_alias() {
        let extern_crate = syn::parse_str::<Item>("extern crate alloc;").unwrap();
        assert_eq!(
            classify_item(&extern_crate),
            (ItemClass::Ranked(RankClass::Header), "extern crate alloc".to_string())
        );

        let trait_alias = syn::parse_str::<Item>("pub trait CopyClone = Copy + Clone;").unwrap();
        assert_eq!(
            classify_item(&trait_alias),
            (ItemClass::Ranked(RankClass::PublicType), "trait CopyClone".to_string())
        );
    }

    #[test]
    fn defined_struct_resets_visibility_at_semicolon_and_ignores_non_struct_macros() {
        let private_after_pub_const =
            syn::parse_str::<Item>("bitflags! { pub const FLAG: u8 = 1; struct Hidden: u8 {} }").unwrap();
        assert_eq!(
            classify_item(&private_after_pub_const),
            (
                ItemClass::Ranked(RankClass::PrivateType),
                "bitflags! Hidden".to_string()
            )
        );

        let non_struct_macro = syn::parse_str::<Item>("bitflags! { pub fn helper() {} }").unwrap();
        assert_eq!(
            classify_item(&non_struct_macro),
            (ItemClass::Barrier, "bitflags!".to_string())
        );

        let pub_with_punct_before_struct =
            syn::parse_str::<Item>("bitflags! { pub #[allow(dead_code)] struct Visible: u8 {} }").unwrap();
        assert_eq!(
            classify_item(&pub_with_punct_before_struct),
            (
                ItemClass::Ranked(RankClass::PublicType),
                "bitflags! Visible".to_string()
            )
        );
    }

    #[test]
    fn contains_self_detects_reference_slice_array_and_paren_return_types() {
        for signature in [
            "fn get_ref() -> &'static Self { todo!() }",
            "fn get_slice() -> &'static [Self] { todo!() }",
            "fn get_array() -> [Self; 2] { todo!() }",
            "fn get_paren() -> (Self) { todo!() }",
        ] {
            let member = syn::parse_str::<ImplItem>(signature).unwrap();
            assert_eq!(
                classify_impl_item(&member).0,
                Some(RankClass::Constructor),
                "signature {signature}"
            );
        }
    }

    #[test]
    fn type_name_unwraps_reference_array_pointer_and_paren_self_types() {
        for impl_code in [
            "impl Trait for &Target {}",
            "impl Trait for [Target; 2] {}",
            "impl Trait for *const Target {}",
            "impl Trait for (Target) {}",
        ] {
            let item = syn::parse_str::<Item>(impl_code).unwrap();
            assert_eq!(
                classify_item(&item).0,
                ItemClass::Impl {
                    type_name: Some("Target".to_string())
                },
                "impl {impl_code}"
            );
        }
    }

    #[test]
    fn item_invokes_macro_ignores_different_macro_names() {
        let caller = syn::parse_str::<Item>("fn run() { other_macro!(1); }").unwrap();
        assert!(!item_invokes_macro(&caller, "target_macro"));
        assert!(item_invokes_macro(&caller, "other_macro"));
    }

    #[test]
    fn a_name_passed_to_another_macro_counts_as_an_invocation() {
        for code in [
            "fn run() { apply!(seven) }",
            "fn run() { apply![[1, { seven }]] }",
            "fn run() { apply!(r#seven) }",
            "macro_rules! apply { () => { other!(seven) }; }",
        ] {
            let caller = syn::parse_str::<Item>(code).unwrap();
            assert!(item_invokes_macro(&caller, "seven"), "{code}");
        }
        for code in [
            "fn run() { apply(seven) }",
            "fn run() { apply!(1); seven(2) }",
            "fn run() { apply!(\"seven\") }",
            "fn run() { if a != (seven) {} }",
            "fn run() { a + (seven) }",
        ] {
            let caller = syn::parse_str::<Item>(code).unwrap();
            assert!(!item_invokes_macro(&caller, "seven"), "{code}");
        }
    }
}
