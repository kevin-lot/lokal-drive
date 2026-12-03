//! Checks the order of the Rust code, as CLAUDE.md asks ("Order"): the items of each file,
//! `impl` block and module, the struct fields, the enum variants, the match arms and the
//! function arguments. It only reports: it never changes the code.
//!
//! Usage: `cargo run --package order-check [FILE…]` (default: the `*.rs` files under `crates/`).

use std::collections::HashSet;
use std::path::Path;
use std::process::ExitCode;

use quote::ToTokens as _;
use syn::spanned::Spanned as _;
use syn::visit::{self, Visit};

/// The sort key of a match arm: integers by value, then the other patterns by text.
type ArmKey = (bool, i128, String);

/// The findings in one file.
struct Checker {
    file: String,
    findings: Vec<String>,
}

impl Checker {
    /// Reports arguments that are not in alphabetical order (`self` stays first, a leading `_`
    /// does not count).
    fn check_arguments(&mut self, signature: &syn::Signature) {
        let names: Vec<_> = signature
            .inputs
            .iter()
            .filter_map(|input| match input {
                syn::FnArg::Receiver(_) => None,
                syn::FnArg::Typed(typed) => Some(typed),
            })
            .map(|typed| (typed.pat.to_token_stream().to_string(), line(typed.span())))
            .collect();
        let key = |name: &str| {
            name.trim_start_matches("mut ")
                .trim_start_matches('_')
                .to_owned()
        };
        let pair = match names
            .windows(2)
            .find(|pair| key(&pair[0].0) > key(&pair[1].0))
        {
            None => return,
            Some(pair) => pair,
        };
        let message = format!(
            "argument `{}` of `{}` comes before `{}`",
            pair[1].0, signature.ident, pair[0].0
        );
        self.report(pair[1].1, &message);
    }

    /// Reports the first entry of `entries` that is not where the order puts it.
    fn check_entries(&mut self, entries: &[Entry]) {
        let expected = expected_order(entries);
        let (found, wanted) = match (0..entries.len())
            .map(|at| (at, expected[at]))
            .find(|(at, wanted)| at != wanted)
        {
            Some((found, wanted)) => (found, wanted),
            _ => return,
        };
        let message = format!(
            "{} is out of order: {} comes here",
            entries[found].label(),
            entries[wanted].label()
        );
        self.report(entries[found].line, &message);
    }

    /// Reports names that are not in alphabetical order.
    fn check_names(&mut self, names: &[(String, usize)], what: &str) {
        let pair = match names.windows(2).find(|pair| pair[0].0 > pair[1].0) {
            None => return,
            Some(pair) => pair,
        };
        let message = format!("{what} `{}` comes before `{}`", pair[1].0, pair[0].0);
        self.report(pair[1].1, &message);
    }

    fn report(&mut self, line: usize, message: &str) {
        self.findings
            .push(format!("{}:{line}: {message}", self.file));
    }
}

impl Visit<'_> for Checker {
    fn visit_expr_match(&mut self, node: &syn::ExprMatch) {
        if let Some(keys) = arm_keys(&node.arms) {
            let pair = match keys.windows(2).find(|pair| pair[0].0 > pair[1].0) {
                None => {
                    visit::visit_expr_match(self, node);
                    return;
                }
                Some(pair) => pair,
            };
            let message = format!("match arm `{}` comes before `{}`", pair[1].0.2, pair[0].0.2);
            self.report(pair[1].1, &message);
        }
        visit::visit_expr_match(self, node);
    }

    fn visit_expr_struct(&mut self, node: &syn::ExprStruct) {
        let names: Vec<_> = node.fields.iter().filter_map(member_name).collect();
        self.check_names(&names, "field");
        visit::visit_expr_struct(self, node);
    }

    fn visit_fields_named(&mut self, node: &syn::FieldsNamed) {
        let names: Vec<_> = node
            .named
            .iter()
            .filter_map(|f| f.ident.as_ref())
            .map(|i| (i.to_string(), line(i.span())))
            .collect();
        self.check_names(&names, "field");
        visit::visit_fields_named(self, node);
    }

    fn visit_item_enum(&mut self, node: &syn::ItemEnum) {
        // A derived comparison uses the order of the variants: a business order (reason 3).
        if !derives_order(&node.attrs) {
            let names: Vec<_> = node
                .variants
                .iter()
                .map(|v| (v.ident.to_string(), line(v.ident.span())))
                .collect();
            self.check_names(&names, "variant");
        }
        visit::visit_item_enum(self, node);
    }

    fn visit_item_fn(&mut self, node: &syn::ItemFn) {
        self.check_arguments(&node.sig);
        visit::visit_item_fn(self, node);
    }

    fn visit_item_impl(&mut self, node: &syn::ItemImpl) {
        // A trait sets the arguments of its methods; D-Bus reads them by position (reason 2).
        if node.trait_.is_none() && !has_attribute(&node.attrs, "interface") {
            for item in &node.items {
                if let syn::ImplItem::Fn(function) = item {
                    self.check_arguments(&function.sig);
                }
            }
        }
        let entries: Vec<_> = node.items.iter().filter_map(Entry::of_impl_item).collect();
        self.check_entries(&entries);
        visit::visit_item_impl(self, node);
    }

    fn visit_item_mod(&mut self, node: &syn::ItemMod) {
        if let Some((_, items)) = &node.content {
            let entries: Vec<_> = items.iter().filter_map(Entry::of_item).collect();
            self.check_entries(&entries);
        }
        visit::visit_item_mod(self, node);
    }

    fn visit_item_trait(&mut self, node: &syn::ItemTrait) {
        // A D-Bus proxy reads the arguments by position (reason 2).
        if !has_attribute(&node.attrs, "proxy") {
            for item in &node.items {
                if let syn::TraitItem::Fn(function) = item {
                    self.check_arguments(&function.sig);
                }
            }
        }
        visit::visit_item_trait(self, node);
    }

    fn visit_pat_struct(&mut self, node: &syn::PatStruct) {
        let names: Vec<_> = node
            .fields
            .iter()
            .filter_map(|f| match &f.member {
                syn::Member::Named(i) => Some((i.to_string(), line(i.span()))),
                syn::Member::Unnamed(_) => None,
            })
            .collect();
        self.check_names(&names, "field");
        visit::visit_pat_struct(self, node);
    }
}

/// One item, as the order sees it.
#[derive(Clone, Debug)]
struct Entry {
    group: Group,
    /// For an `impl` block: the name of its type.
    impl_of: Option<String>,
    line: usize,
    name: String,
    public: bool,
    /// For an `impl` block: its trait (empty for the inherent one).
    trait_name: String,
}

impl Entry {
    fn label(&self) -> String {
        match (&self.impl_of, self.trait_name.as_str()) {
            (Some(of), "") => format!("`impl {of}` (line {})", self.line),
            (Some(of), name) => format!("`impl {name} for {of}` (line {})", self.line),
            (None, _) => format!("`{}` (line {})", self.name, self.line),
        }
    }

    fn new(group: Group, name: String, public: bool, span: proc_macro2::Span) -> Self {
        Self {
            group,
            impl_of: None,
            line: line(span),
            name,
            public,
            trait_name: String::new(),
        }
    }

    fn of_impl_item(item: &syn::ImplItem) -> Option<Self> {
        let (group, ident, vis) = match item {
            syn::ImplItem::Const(c) => (Group::Const, &c.ident, &c.vis),
            syn::ImplItem::Fn(f) => (Group::Fn, &f.sig.ident, &f.vis),
            syn::ImplItem::Type(t) => (Group::Alias, &t.ident, &t.vis),
            _ => return None,
        };
        Some(Self::new(
            group,
            ident.to_string(),
            is_public(vis),
            ident.span(),
        ))
    }

    fn of_item(item: &syn::Item) -> Option<Self> {
        let span = item.span();
        let entry = |group, ident: &syn::Ident, vis| {
            Self::new(group, ident.to_string(), is_public(vis), span)
        };
        Some(match item {
            syn::Item::Const(i) => entry(Group::Const, &i.ident, &i.vis),
            syn::Item::Enum(i) => entry(Group::Type, &i.ident, &i.vis),
            syn::Item::ExternCrate(i) => entry(Group::Use, &i.ident, &i.vis),
            syn::Item::Fn(i) => entry(Group::Fn, &i.sig.ident, &i.vis),
            syn::Item::Impl(i) => {
                let mut impl_entry = Self::new(Group::ForeignImpl, String::new(), false, span);
                impl_entry.impl_of = Some(type_name(&i.self_ty));
                impl_entry.trait_name = i.trait_.as_ref().map_or_default(|t| path_text(&t.0));
                impl_entry.name = impl_entry.impl_of.clone().unwrap_or_default();
                impl_entry
            }
            syn::Item::Macro(i) => return proptest_entry(i, span),
            syn::Item::Mod(i) if is_test_module(i) => entry(Group::Test, &i.ident, &i.vis),
            syn::Item::Mod(i) => entry(Group::Mod, &i.ident, &i.vis),
            syn::Item::Static(i) => entry(Group::Const, &i.ident, &i.vis),
            syn::Item::Struct(i) => entry(Group::Type, &i.ident, &i.vis),
            syn::Item::Trait(i) => entry(Group::Type, &i.ident, &i.vis),
            syn::Item::Type(i) => entry(Group::Alias, &i.ident, &i.vis),
            syn::Item::Union(i) => entry(Group::Type, &i.ident, &i.vis),
            // `use` keeps the order of rustfmt: an empty name.
            syn::Item::Use(i) => Self::new(Group::Use, String::new(), is_public(&i.vis), span),
            _ => return None,
        })
    }
}

/// The groups of items in a file, in the order of CLAUDE.md (Rust: "Order of the items in a
/// file"). Business order (reason 3): the checker compares the groups in this order.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
enum Group {
    Mod,
    Use,
    Const,
    Alias,
    Type,
    ForeignImpl,
    Fn,
    Test,
}

fn arm_key(head: &str) -> ArmKey {
    match head.parse::<i128>() {
        Err(_) => (true, 0, head.trim_matches('"').to_owned()),
        Ok(number) => (false, number, String::new()),
    }
}

/// The sort keys of the arms of a match, or none when the arms can overlap: a guard, a binding
/// with `@`, a tuple, a slice, a range or a reference. A last catch-all arm is not sorted.
fn arm_keys(arms: &[syn::Arm]) -> Option<Vec<(ArmKey, usize)>> {
    let mut arms: Vec<_> = arms.iter().collect();
    if arms.last().is_some_and(|arm| is_catch_all(&arm.pat)) {
        arms.pop();
    }
    if arms.len() < 2 || arms.iter().any(|arm| matches!(arm.pat, syn::Pat::Guard(_))) {
        return None;
    }
    let mut heads = HashSet::new();
    let mut keys = Vec::new();
    for arm in arms {
        let cases: Vec<_> = match &arm.pat {
            syn::Pat::Or(or) => or.cases.iter().collect(),
            pat => vec![pat],
        };
        for case in &cases {
            if !heads.insert(pattern_head(case)?) {
                return None;
            }
        }
        keys.push((arm_key(&pattern_head(cases[0])?), line(arm.pat.span())));
    }
    Some(keys)
}

/// The findings in `source`, read from `file`.
fn check_source(file: &str, source: &str) -> Vec<String> {
    let mut checker = Checker {
        file: file.to_owned(),
        findings: Vec::new(),
    };
    let syntax = match syn::parse_file(source) {
        Err(e) => {
            checker.report(line(e.span()), &format!("cannot parse: {e}"));
            return checker.findings;
        }
        Ok(syntax) => syntax,
    };
    let entries: Vec<_> = syntax.items.iter().filter_map(Entry::of_item).collect();
    checker.check_entries(&entries);
    checker.visit_file(&syntax);
    checker.findings
}

/// Whether `attrs` derive `PartialOrd` or `Ord`.
fn derives_order(attrs: &[syn::Attribute]) -> bool {
    attrs
        .iter()
        .filter(|a| a.path().is_ident("derive"))
        .any(|a| {
            let text = a.meta.to_token_stream().to_string();
            text.contains("Ord")
        })
}

/// The positions of `entries` in the order: groups, then public first, then names. Each `impl`
/// of a type of the same list comes right after it, the inherent one first.
fn expected_order(entries: &[Entry]) -> Vec<usize> {
    let types: HashSet<&str> = entries
        .iter()
        .filter(|e| e.group == Group::Type)
        .map(|e| e.name.as_str())
        .collect();
    let attached = |e: &Entry| e.impl_of.as_deref().is_some_and(|of| types.contains(of));
    let mut main: Vec<usize> = (0..entries.len())
        .filter(|&i| !attached(&entries[i]))
        .collect();
    main.sort_by(|&a, &b| {
        let key = |e: &Entry| (e.group, !e.public, e.name.clone(), e.trait_name.clone());
        key(&entries[a]).cmp(&key(&entries[b]))
    });
    let mut order = Vec::new();
    for at in main {
        order.push(at);
        if entries[at].group != Group::Type {
            continue;
        }
        let mut impls: Vec<usize> = (0..entries.len())
            .filter(|&i| {
                attached(&entries[i]) && entries[i].impl_of.as_deref() == Some(&entries[at].name)
            })
            .collect();
        impls.sort_by(|&a, &b| entries[a].trait_name.cmp(&entries[b].trait_name));
        order.extend(impls);
    }
    order
}

/// Whether `attrs` hold `#[name]` or `#[path::name(…)]`.
fn has_attribute(attrs: &[syn::Attribute], name: &str) -> bool {
    attrs
        .iter()
        .any(|a| a.path().segments.last().is_some_and(|s| s.ident == name))
}

fn is_catch_all(pat: &syn::Pat) -> bool {
    match pat {
        syn::Pat::Ident(i) => {
            i.subpat.is_none()
                && i.ident
                    .to_string()
                    .starts_with(|c: char| c.is_lowercase() || c == '_')
        }
        syn::Pat::Wild(_) => true,
        _ => false,
    }
}

fn is_public(vis: &syn::Visibility) -> bool {
    !matches!(vis, syn::Visibility::Inherited)
}

fn is_test_module(module: &syn::ItemMod) -> bool {
    module.ident == "tests"
        && module.attrs.iter().any(|a| {
            a.path().is_ident("cfg") && a.meta.to_token_stream().to_string().contains("test")
        })
}

fn line(span: proc_macro2::Span) -> usize {
    span.start().line
}

fn main() -> ExitCode {
    let mut files: Vec<String> = std::env::args().skip(1).collect();
    if files.is_empty() {
        files = rust_files(Path::new("crates"));
        // An empty list would check nothing: stop instead.
        assert!(
            !files.is_empty(),
            "no Rust file under crates/: run from the workspace"
        );
    }
    let mut findings = Vec::new();
    for file in &files {
        let source = std::fs::read_to_string(file).unwrap_or_default();
        findings.extend(check_source(file, &source));
    }
    for finding in &findings {
        eprintln!("{finding}");
    }
    if findings.is_empty() {
        return ExitCode::SUCCESS;
    }
    eprintln!("{} finding(s): see CLAUDE.md, \"Order\"", findings.len());
    ExitCode::FAILURE
}

fn member_name(field: &syn::FieldValue) -> Option<(String, usize)> {
    match &field.member {
        syn::Member::Named(i) => Some((i.to_string(), line(i.span()))),
        syn::Member::Unnamed(_) => None,
    }
}

fn path_text(path: &syn::Path) -> String {
    path.to_token_stream().to_string().replace(' ', "")
}

/// The head of a simple pattern: its path or its literal.
fn pattern_head(pat: &syn::Pat) -> Option<String> {
    match pat {
        syn::Pat::Ident(i) if i.subpat.is_none() && !is_catch_all(pat) => Some(i.ident.to_string()),
        syn::Pat::Lit(l) => Some(l.lit.to_token_stream().to_string()),
        syn::Pat::Path(p) => Some(path_text(&p.path)),
        syn::Pat::Struct(s) => Some(path_text(&s.path)),
        syn::Pat::TupleStruct(t) => Some(path_text(&t.path)),
        _ => None,
    }
}

/// A `proptest! { … }` block holds test functions: named after its first one.
fn proptest_entry(item: &syn::ItemMacro, span: proc_macro2::Span) -> Option<Entry> {
    if !item.mac.path.is_ident("proptest") {
        return None;
    }
    let tokens: Vec<String> = item
        .mac
        .tokens
        .clone()
        .into_iter()
        .map(|t| t.to_string())
        .collect();
    let name = tokens
        .windows(2)
        .find(|pair| pair[0] == "fn")
        .map_or_default(|pair| pair[1].clone());
    Some(Entry::new(Group::Fn, name, false, span))
}

/// The Rust files under `dir`, sorted.
fn rust_files(dir: &Path) -> Vec<String> {
    let entries =
        std::fs::read_dir(dir).unwrap_or_else(|e| panic!("cannot read {}: {e}", dir.display()));
    let mut files = Vec::new();
    for path in entries.flatten().map(|entry| entry.path()) {
        if path.is_dir() {
            files.extend(rust_files(&path));
            continue;
        }
        if path.extension().is_some_and(|e| e == "rs") {
            files.push(path.display().to_string());
        }
    }
    files.sort();
    files
}

fn type_name(ty: &syn::Type) -> String {
    match ty {
        syn::Type::Path(p) => p
            .path
            .segments
            .last()
            .map_or_default(|s| s.ident.to_string()),
        syn::Type::Reference(r) => type_name(&r.elem),
        _ => ty.to_token_stream().to_string(),
    }
}

#[cfg(test)]
mod tests;
