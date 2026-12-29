//! Architecture invariants turning Paneru's `AGENTS.md` boundaries into deterministic AST checks.
//!
//! `#[allow(...)]` and `std::thread::sleep` rules are enforced directly by Clippy
//! (`[workspace.lints.clippy]` in `Cargo.toml` and `disallowed-methods` in `clippy.toml`).
//! This file checks only the boundaries Clippy cannot express.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use proc_macro2::{Delimiter, TokenStream, TokenTree};
use syn::ext::IdentExt;
use syn::punctuated::Punctuated;
use syn::visit::{self, Visit};
use syn::{
    AttrStyle, Attribute, ExprMethodCall, ForeignItem, Ident, Item, ItemFn, ItemForeignMod,
    ItemMod, ItemUse, Lit, Meta, Path as SynPath, Token, UseTree, Visibility,
};

fn collect_rs_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect_rs_files(&path, out);
        } else if path.extension().and_then(|ext| ext.to_str()) == Some("rs") {
            out.push(path);
        }
    }
}

fn parse_rust_file(path: &Path) -> syn::File {
    let text = fs::read_to_string(path).expect("read Rust source file");
    syn::parse_file(&text).unwrap_or_else(|err| panic!("failed to parse {}: {err}", path.display()))
}

fn ident_name(ident: &Ident) -> String {
    ident.unraw().to_string()
}

fn path_string(path: &SynPath) -> String {
    path.segments
        .iter()
        .map(|seg| ident_name(&seg.ident))
        .collect::<Vec<_>>()
        .join("::")
}

fn has_cfg_test(attrs: &[Attribute]) -> bool {
    attrs.iter().any(|attr| {
        if path_string(attr.path()) != "cfg" {
            return false;
        }
        let mut is_test = false;
        let _ = attr.parse_nested_meta(|meta| {
            if path_string(&meta.path) == "test" && meta.input.is_empty() {
                is_test = true;
            }
            Ok(())
        });
        is_test
    })
}

fn cfg_attr_nested_metas(list: &syn::MetaList) -> Option<Vec<Meta>> {
    list.parse_args_with(Punctuated::<Meta, Token![,]>::parse_terminated)
        .ok()
        .map(|args| args.into_iter().skip(1).collect())
}

fn attr_targets_tests_rs(attr: &Attribute) -> bool {
    fn check_meta(meta: &Meta) -> bool {
        match meta {
            Meta::NameValue(nv) if path_string(&nv.path) == "path" => {
                if let syn::Expr::Lit(expr_lit) = &nv.value
                    && let Lit::Str(lit) = &expr_lit.lit
                {
                    let val = lit.value();
                    return val == "tests.rs" || val.ends_with("/tests.rs");
                }
                false
            }
            Meta::List(list) if path_string(&list.path) == "cfg_attr" => {
                cfg_attr_nested_metas(list).is_some_and(|nested| nested.iter().any(check_meta))
            }
            _ => false,
        }
    }
    check_meta(&attr.meta)
}

struct TestsModGateChecker {
    in_cfg_test: bool,
    saw_gated: bool,
    saw_ungated: bool,
}

impl<'ast> Visit<'ast> for TestsModGateChecker {
    fn visit_item(&mut self, item: &'ast Item) {
        let prev = self.in_cfg_test;
        self.in_cfg_test = prev || has_cfg_test(item_attrs(item));
        if let Item::Mod(ItemMod {
            attrs,
            ident,
            content: None,
            ..
        }) = item
        {
            let points_to_tests =
                ident_name(ident) == "tests" || attrs.iter().any(attr_targets_tests_rs);
            if points_to_tests {
                if self.in_cfg_test {
                    self.saw_gated = true;
                } else {
                    self.saw_ungated = true;
                }
            }
        }
        visit::visit_item(self, item);
        self.in_cfg_test = prev;
    }
}

fn is_tests_rs_cfg_test_gated(owner: &syn::File) -> bool {
    let mut checker = TestsModGateChecker {
        in_cfg_test: false,
        saw_gated: false,
        saw_ungated: false,
    };
    checker.visit_file(owner);
    checker.saw_gated && !checker.saw_ungated
}

fn resolve_tests_rs_owner(manifest_dir: &Path, rel: &str) -> Option<PathBuf> {
    let path = manifest_dir.join(rel);
    let parent_dir = path.parent()?;
    let parent_file = parent_dir.with_extension("rs");
    if parent_file.exists() {
        return Some(parent_file);
    }
    let mod_file = parent_dir.join("mod.rs");
    mod_file.exists().then_some(mod_file)
}

fn is_test_only_source(manifest_dir: &Path, rel: &str) -> bool {
    if rel == "crates/paneru-engine/src/test_support.rs"
        || rel.starts_with("crates/paneru-engine/src/test_support/")
    {
        return true;
    }
    if Path::new(rel).file_name().and_then(|name| name.to_str()) == Some("tests.rs") {
        return resolve_tests_rs_owner(manifest_dir, rel)
            .is_some_and(|owner| is_tests_rs_cfg_test_gated(&parse_rust_file(&owner)));
    }
    false
}

/// Visits only production AST nodes, skipping any item, field, variant, arm, or
/// statement gated with `#[cfg(test)]`.
trait ProdVisitor<'ast>: Sized {
    fn check_use_tree(&mut self, _prefix: &[String], _tree: &'ast UseTree) {}
    fn check_path(&mut self, _path: &'ast SynPath) {}
    fn check_method_call(&mut self, _call: &'ast ExprMethodCall) {}
    fn check_token_stream(&mut self, _tokens: &'ast TokenStream) {}
    fn check_attrs(&mut self, _attrs: &'ast [Attribute]) {}
}

struct ProdWalk<'a, V>(&'a mut V);

impl<'a, V: ProdVisitor<'a>> ProdWalk<'_, V> {
    fn walk_use_tree(&mut self, prefix: &mut Vec<String>, tree: &'a UseTree) {
        self.0.check_use_tree(prefix, tree);
        match tree {
            UseTree::Path(p) => {
                prefix.push(ident_name(&p.ident));
                self.walk_use_tree(prefix, &p.tree);
                prefix.pop();
            }
            UseTree::Group(g) => {
                for item in &g.items {
                    self.walk_use_tree(prefix, item);
                }
            }
            UseTree::Name(_) | UseTree::Rename(_) | UseTree::Glob(_) => {}
        }
    }
}

fn item_attrs(item: &Item) -> &[Attribute] {
    match item {
        Item::Const(i) => &i.attrs,
        Item::Enum(i) => &i.attrs,
        Item::ExternCrate(i) => &i.attrs,
        Item::Fn(i) => &i.attrs,
        Item::ForeignMod(i) => &i.attrs,
        Item::Impl(i) => &i.attrs,
        Item::Macro(i) => &i.attrs,
        Item::Mod(i) => &i.attrs,
        Item::Static(i) => &i.attrs,
        Item::Struct(i) => &i.attrs,
        Item::Trait(i) => &i.attrs,
        Item::TraitAlias(i) => &i.attrs,
        Item::Type(i) => &i.attrs,
        Item::Union(i) => &i.attrs,
        Item::Use(i) => &i.attrs,
        _ => &[],
    }
}

fn expr_attrs(expr: &syn::Expr) -> &[Attribute] {
    match expr {
        syn::Expr::Array(e) => &e.attrs,
        syn::Expr::Assign(e) => &e.attrs,
        syn::Expr::Async(e) => &e.attrs,
        syn::Expr::Await(e) => &e.attrs,
        syn::Expr::Binary(e) => &e.attrs,
        syn::Expr::Block(e) => &e.attrs,
        syn::Expr::Break(e) => &e.attrs,
        syn::Expr::Call(e) => &e.attrs,
        syn::Expr::Cast(e) => &e.attrs,
        syn::Expr::Closure(e) => &e.attrs,
        syn::Expr::Const(e) => &e.attrs,
        syn::Expr::Continue(e) => &e.attrs,
        syn::Expr::Field(e) => &e.attrs,
        syn::Expr::ForLoop(e) => &e.attrs,
        syn::Expr::Group(e) => &e.attrs,
        syn::Expr::If(e) => &e.attrs,
        syn::Expr::Index(e) => &e.attrs,
        syn::Expr::Let(e) => &e.attrs,
        syn::Expr::Lit(e) => &e.attrs,
        syn::Expr::Loop(e) => &e.attrs,
        syn::Expr::Macro(e) => &e.attrs,
        syn::Expr::Match(e) => &e.attrs,
        syn::Expr::MethodCall(e) => &e.attrs,
        syn::Expr::Paren(e) => &e.attrs,
        syn::Expr::Path(e) => &e.attrs,
        syn::Expr::Range(e) => &e.attrs,
        syn::Expr::RawAddr(e) => &e.attrs,
        syn::Expr::Reference(e) => &e.attrs,
        syn::Expr::Repeat(e) => &e.attrs,
        syn::Expr::Return(e) => &e.attrs,
        syn::Expr::Struct(e) => &e.attrs,
        syn::Expr::Try(e) => &e.attrs,
        syn::Expr::TryBlock(e) => &e.attrs,
        syn::Expr::Tuple(e) => &e.attrs,
        syn::Expr::Unary(e) => &e.attrs,
        syn::Expr::Unsafe(e) => &e.attrs,
        syn::Expr::While(e) => &e.attrs,
        syn::Expr::Yield(e) => &e.attrs,
        _ => &[],
    }
}

impl<'ast, V: ProdVisitor<'ast>> Visit<'ast> for ProdWalk<'_, V> {
    fn visit_file(&mut self, file: &'ast syn::File) {
        self.0.check_attrs(&file.attrs);
        visit::visit_file(self, file);
    }

    fn visit_item(&mut self, item: &'ast Item) {
        let attrs = item_attrs(item);
        if has_cfg_test(attrs) {
            return;
        }
        self.0.check_attrs(attrs);
        visit::visit_item(self, item);
    }

    fn visit_impl_item(&mut self, item: &'ast syn::ImplItem) {
        let attrs: &[Attribute] = match item {
            syn::ImplItem::Const(i) => &i.attrs,
            syn::ImplItem::Fn(i) => &i.attrs,
            syn::ImplItem::Type(i) => &i.attrs,
            syn::ImplItem::Macro(i) => &i.attrs,
            _ => &[],
        };
        if has_cfg_test(attrs) {
            return;
        }
        self.0.check_attrs(attrs);
        visit::visit_impl_item(self, item);
    }

    fn visit_trait_item(&mut self, item: &'ast syn::TraitItem) {
        let attrs: &[Attribute] = match item {
            syn::TraitItem::Const(i) => &i.attrs,
            syn::TraitItem::Fn(i) => &i.attrs,
            syn::TraitItem::Type(i) => &i.attrs,
            syn::TraitItem::Macro(i) => &i.attrs,
            _ => &[],
        };
        if has_cfg_test(attrs) {
            return;
        }
        self.0.check_attrs(attrs);
        visit::visit_trait_item(self, item);
    }

    fn visit_field(&mut self, field: &'ast syn::Field) {
        if has_cfg_test(&field.attrs) {
            return;
        }
        self.0.check_attrs(&field.attrs);
        visit::visit_field(self, field);
    }

    fn visit_variant(&mut self, variant: &'ast syn::Variant) {
        if has_cfg_test(&variant.attrs) {
            return;
        }
        self.0.check_attrs(&variant.attrs);
        visit::visit_variant(self, variant);
    }

    fn visit_arm(&mut self, arm: &'ast syn::Arm) {
        if has_cfg_test(&arm.attrs) {
            return;
        }
        self.0.check_attrs(&arm.attrs);
        visit::visit_arm(self, arm);
    }

    fn visit_stmt(&mut self, stmt: &'ast syn::Stmt) {
        let attrs: &[Attribute] = match stmt {
            syn::Stmt::Local(l) => &l.attrs,
            syn::Stmt::Macro(m) => &m.attrs,
            syn::Stmt::Expr(_, _) | syn::Stmt::Item(_) => &[],
        };
        if has_cfg_test(attrs) {
            return;
        }
        self.0.check_attrs(attrs);
        visit::visit_stmt(self, stmt);
    }

    fn visit_expr(&mut self, expr: &'ast syn::Expr) {
        let attrs = expr_attrs(expr);
        if has_cfg_test(attrs) {
            return;
        }
        self.0.check_attrs(attrs);
        visit::visit_expr(self, expr);
    }

    fn visit_item_use(&mut self, item_use: &'ast ItemUse) {
        let mut prefix = Vec::new();
        self.walk_use_tree(&mut prefix, &item_use.tree);
    }

    fn visit_path(&mut self, path: &'ast SynPath) {
        self.0.check_path(path);
        visit::visit_path(self, path);
    }

    fn visit_expr_method_call(&mut self, call: &'ast ExprMethodCall) {
        self.0.check_method_call(call);
        visit::visit_expr_method_call(self, call);
    }

    fn visit_token_stream(&mut self, tokens: &'ast TokenStream) {
        self.0.check_token_stream(tokens);
    }
}

const ECS_FORBIDDEN: &[(&str, &str)] = &[
    (
        "objc2_app_kit",
        "route AppKit calls through src/platform/ or src/overlay.rs",
    ),
    (
        "objc2_foundation",
        "route Foundation calls through src/platform/ or src/overlay.rs",
    ),
    (
        "objc2_quartz_core",
        "route CoreAnimation calls through src/overlay.rs or src/cover_screen.rs",
    ),
    (
        "objc2_screen_capture_kit",
        "route ScreenCaptureKit calls through src/slice_screen.rs or src/cover_screen.rs",
    ),
    (
        "objc2::rc",
        "route autoreleasepool through crate::platform::with_autoreleasepool",
    ),
    (
        "accessibility_sys",
        "route Accessibility FFI through crates/paneru-engine/src/manager/ wrappers",
    ),
    (
        "ax_ffi",
        "route Accessibility FFI through WindowApi/ApplicationApi in crates/paneru-engine/src/manager/",
    ),
    (
        "skylight",
        "route SkyLight FFI through crates/paneru-engine/src/manager/ wrappers",
    ),
    (
        "AXUIElementCopyAttributeValue",
        "route Accessibility IPC through crates/paneru-engine/src/manager/ax_ffi.rs",
    ),
];

struct EcsBoundaryChecker<'a> {
    rel: &'a str,
    violations: &'a mut Vec<String>,
}

impl EcsBoundaryChecker<'_> {
    fn check_segments(&mut self, segments: &[String]) {
        let joined = segments.join("::");
        for &(token, guidance) in ECS_FORBIDDEN {
            let matched = if token.contains("::") {
                joined.contains(token)
            } else {
                segments.iter().any(|seg| seg == token)
            };
            if matched {
                self.violations.push(format!(
                    "{}: forbidden `{token}` in src/ecs ({guidance})",
                    self.rel
                ));
            }
        }
    }

    fn check_tokens(&mut self, stream: TokenStream) {
        let mut prev_ident = String::new();
        let mut saw_colons = 0u8;
        for tree in stream {
            match tree {
                TokenTree::Group(g) => {
                    prev_ident.clear();
                    saw_colons = 0;
                    self.check_tokens(g.stream());
                }
                TokenTree::Ident(id) => {
                    let s = ident_name(&id);
                    if saw_colons == 2 && prev_ident == "objc2" && s == "rc" {
                        self.check_segments(&[prev_ident.clone(), s.clone()]);
                    } else {
                        self.check_segments(std::slice::from_ref(&s));
                    }
                    prev_ident = s;
                    saw_colons = 0;
                }
                TokenTree::Punct(p) if p.as_char() == ':' => {
                    saw_colons = saw_colons.saturating_add(1);
                }
                TokenTree::Punct(_) | TokenTree::Literal(_) => {
                    prev_ident.clear();
                    saw_colons = 0;
                }
            }
        }
    }
}

impl ProdVisitor<'_> for EcsBoundaryChecker<'_> {
    fn check_use_tree(&mut self, prefix: &[String], tree: &UseTree) {
        let leaf = match tree {
            UseTree::Name(n) => Some(ident_name(&n.ident)),
            UseTree::Rename(r) => Some(ident_name(&r.ident)),
            UseTree::Path(p) => Some(ident_name(&p.ident)),
            UseTree::Glob(_) | UseTree::Group(_) => None,
        };
        if let Some(leaf) = leaf {
            let mut full = prefix.to_vec();
            full.push(leaf);
            self.check_segments(&full);
        }
    }

    fn check_path(&mut self, path: &SynPath) {
        let segs: Vec<String> = path.segments.iter().map(|s| ident_name(&s.ident)).collect();
        self.check_segments(&segs);
    }

    fn check_token_stream(&mut self, tokens: &TokenStream) {
        self.check_tokens(tokens.clone());
    }
}

#[test]
fn ecs_modules_do_not_call_appkit_foundation_or_raw_ax_directly() {
    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut files = Vec::new();
    collect_rs_files(
        &manifest_dir.join("crates/paneru-engine/src/ecs"),
        &mut files,
    );
    files.sort();
    assert!(
        !files.is_empty(),
        "expected Rust sources under crates/paneru-engine/src/ecs"
    );

    let mut violations = Vec::new();
    for path in files {
        let rel = path
            .strip_prefix(manifest_dir)
            .unwrap_or(&path)
            .to_string_lossy()
            .into_owned();
        if is_test_only_source(manifest_dir, &rel) {
            continue;
        }
        let ast = parse_rust_file(&path);
        let mut checker = EcsBoundaryChecker {
            rel: &rel,
            violations: &mut violations,
        };
        ProdWalk(&mut checker).visit_file(&ast);
    }

    assert!(
        violations.is_empty(),
        "ECS boundary violations:\n{}",
        violations.join("\n")
    );
}

struct AxMethodCounter(usize);

impl AxMethodCounter {
    fn is_tracked(name: &str) -> bool {
        matches!(name, "window_list" | "focused_window" | "ax_window_ids")
    }

    fn has_call_suffix(rest: &[TokenTree]) -> bool {
        match rest {
            [TokenTree::Group(g), ..] => g.delimiter() == Delimiter::Parenthesis,
            [TokenTree::Punct(p1), TokenTree::Punct(p2), ..] => {
                p1.as_char() == ':' && p2.as_char() == ':'
            }
            _ => false,
        }
    }

    fn scan_tokens(&mut self, stream: TokenStream) {
        let trees: Vec<TokenTree> = stream.into_iter().collect();
        for (i, tree) in trees.iter().enumerate() {
            match tree {
                TokenTree::Group(g) => self.scan_tokens(g.stream()),
                TokenTree::Punct(p) if p.as_char() == '.' => {
                    if let Some(TokenTree::Ident(id)) = trees.get(i + 1)
                        && Self::is_tracked(&ident_name(id))
                        && Self::has_call_suffix(&trees[i + 2..])
                    {
                        self.0 += 1;
                    }
                }
                _ => {}
            }
        }
    }
}

impl ProdVisitor<'_> for AxMethodCounter {
    fn check_method_call(&mut self, call: &ExprMethodCall) {
        if Self::is_tracked(&ident_name(&call.method)) {
            self.0 += 1;
        }
    }

    fn check_token_stream(&mut self, tokens: &TokenStream) {
        self.scan_tokens(tokens.clone());
    }
}

#[test]
fn ecs_ax_ipc_call_sites_stay_allowlisted() {
    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut files = Vec::new();
    collect_rs_files(
        &manifest_dir.join("crates/paneru-engine/src/ecs"),
        &mut files,
    );
    files.sort();

    // Synchronous AX IPC calls on the main thread can stall CGEventTap. Keep every
    // ECS-layer call narrowed to a targeted app/window and explicitly accounted for here.
    let expected_counts: BTreeMap<&str, usize> = BTreeMap::from([
        ("crates/paneru-engine/src/ecs/native_membership.rs", 1),
        ("crates/paneru-engine/src/ecs/systems.rs", 2),
        ("crates/paneru-engine/src/ecs/systems/native_tabs.rs", 4),
        ("crates/paneru-engine/src/ecs/triggers.rs", 1),
    ]);

    let mut actual_counts: BTreeMap<String, usize> = BTreeMap::new();
    let mut unexpected = Vec::new();
    for path in files {
        let rel = path
            .strip_prefix(manifest_dir)
            .unwrap_or(&path)
            .to_string_lossy()
            .into_owned();
        if is_test_only_source(manifest_dir, &rel) {
            continue;
        }
        let ast = parse_rust_file(&path);
        let mut counter = AxMethodCounter(0);
        ProdWalk(&mut counter).visit_file(&ast);
        if counter.0 > 0 {
            if !expected_counts.contains_key(rel.as_str()) {
                unexpected.push(format!(
                    "{rel}: {} unallowlisted synchronous AX call(s) in src/ecs; narrow via WindowServer metadata or audit and update arch_invariants.rs",
                    counter.0
                ));
            }
            actual_counts.insert(rel, counter.0);
        }
    }

    assert!(
        unexpected.is_empty(),
        "Unexpected AX IPC call sites in src/ecs:\n{}",
        unexpected.join("\n")
    );
    for (file, max_count) in &expected_counts {
        let seen = actual_counts.get(*file).copied().unwrap_or(0);
        assert!(
            seen <= *max_count,
            "{file}: synchronous AX IPC call count grew from {max_count} to {seen}; avoid adding new main-thread AX fan-out"
        );
    }
}

fn collect_lint_metas(meta: &Meta, kind: &str, out: &mut Vec<(Vec<String>, bool)>) {
    fn from_meta(meta: &Meta, kind: &str, via_cfg_attr: bool, out: &mut Vec<(Vec<String>, bool)>) {
        let Meta::List(list) = meta else { return };
        let name = path_string(&list.path);
        if name == kind {
            let mut lints = Vec::new();
            let _ = list.parse_nested_meta(|inner| {
                if path_string(&inner.path) == "reason" {
                    let _ = inner
                        .value()
                        .and_then(syn::parse::ParseBuffer::parse::<syn::LitStr>);
                } else {
                    lints.push(path_string(&inner.path));
                }
                Ok(())
            });
            out.push((lints, via_cfg_attr));
        } else if name == "cfg_attr" {
            match cfg_attr_nested_metas(list) {
                Some(nested) => {
                    for item in nested {
                        from_meta(&item, kind, true, out);
                    }
                }
                None if kind == "allow" => {
                    // Reject unparseable macro-templated inner `cfg_attr`
                    // (for example `#![cfg_attr($pred, allow(...))]`).
                    out.push((Vec::new(), true));
                }
                None => {}
            }
        }
    }
    from_meta(meta, kind, false, out);
}

struct LintAttrChecker<'a> {
    rel: &'a str,
    ceilings: &'a BTreeMap<&'static str, usize>,
    inner_allowlist: &'a BTreeMap<&'static str, &'static [&'static str]>,
    occurrences: &'a mut BTreeMap<&'static str, Vec<String>>,
    inner_allow_violations: &'a mut Vec<String>,
}

impl LintAttrChecker<'_> {
    fn check_meta(&mut self, meta: &Meta, is_inner: bool) {
        let mut expects = Vec::new();
        collect_lint_metas(meta, "expect", &mut expects);
        for (lints, _) in expects {
            for lint in lints {
                if let Some((&tracked, _)) = self.ceilings.get_key_value(lint.as_str()) {
                    self.occurrences
                        .entry(tracked)
                        .or_default()
                        .push(format!("{}: #[expect({tracked})]", self.rel));
                }
            }
        }
        if !is_inner {
            return;
        }
        let mut inner_allows = Vec::new();
        collect_lint_metas(meta, "allow", &mut inner_allows);
        for (lints, via_cfg_attr) in inner_allows {
            let allowed = !via_cfg_attr
                && !lints.is_empty()
                && self
                    .inner_allowlist
                    .get(self.rel)
                    .is_some_and(|ok| lints.iter().all(|lint| ok.contains(&lint.as_str())));
            if !allowed {
                let cond = if via_cfg_attr { " via cfg_attr" } else { "" };
                self.inner_allow_violations.push(format!(
                    "{}: disallowed production inner `#![allow({})]`{cond}",
                    self.rel,
                    lints.join(", ")
                ));
            }
        }
    }

    fn scan_tokens(&mut self, stream: TokenStream) {
        let trees: Vec<TokenTree> = stream.into_iter().collect();
        for (i, tree) in trees.iter().enumerate() {
            match tree {
                TokenTree::Group(g) => self.scan_tokens(g.stream()),
                TokenTree::Punct(p) if p.as_char() == '#' => {
                    let (is_inner, bracket_idx) = match trees.get(i + 1) {
                        Some(TokenTree::Punct(bang)) if bang.as_char() == '!' => (true, i + 2),
                        _ => (false, i + 1),
                    };
                    let Some(TokenTree::Group(g)) = trees.get(bracket_idx) else {
                        continue;
                    };
                    if g.delimiter() != Delimiter::Bracket {
                        continue;
                    }
                    if let Ok(meta) = syn::parse2::<Meta>(g.stream()) {
                        self.check_meta(&meta, is_inner);
                    } else if is_inner
                        && let Some(TokenTree::Ident(id)) = g.stream().into_iter().next()
                        && matches!(ident_name(&id).as_str(), "allow" | "cfg_attr")
                    {
                        self.inner_allow_violations.push(format!(
                            "{}: disallowed production inner `#![{}]` inside macro",
                            self.rel,
                            g.stream()
                        ));
                    }
                }
                _ => {}
            }
        }
    }
}

impl ProdVisitor<'_> for LintAttrChecker<'_> {
    fn check_attrs(&mut self, attrs: &[Attribute]) {
        for attr in attrs {
            self.check_meta(&attr.meta, matches!(attr.style, AttrStyle::Inner(_)));
        }
    }

    fn check_token_stream(&mut self, tokens: &TokenStream) {
        self.scan_tokens(tokens.clone());
    }
}

#[test]
fn production_expect_suppressions_stay_within_ratchet() {
    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut files = Vec::new();
    for dir in [
        "src",
        "crates/paneru-bevy/src",
        "crates/paneru-types/src",
        "crates/paneru-engine/src",
    ] {
        collect_rs_files(&manifest_dir.join(dir), &mut files);
    }
    files.sort();
    assert!(!files.is_empty(), "expected production Rust sources");

    // Per-lint upper bounds equal to post-cleanup counts so complexity
    // suppressions can only ever decrease, never grow back.
    // The single remaining `clippy::too_many_arguments` is the
    // `#[cfg(any(test, feature = "test-support"))]` helper
    // `ecs/layout.rs::relative_positions_with_minimums`.
    let ceilings: BTreeMap<&str, usize> = BTreeMap::from([
        ("clippy::too_many_arguments", 1),
        ("clippy::too_many_lines", 0),
        ("clippy::struct_excessive_bools", 0),
    ]);
    // Clippy's `allow_attributes` permits reasoned inner `#![allow(...)]`, so
    // keep inner allows restricted by file and lint so submodules cannot
    // bypass the complexity ratchet with `#![allow(clippy::too_many_lines)]`.
    let inner_allowlist: BTreeMap<&str, &[&str]> = BTreeMap::from([(
        "crates/paneru-engine/src/lib.rs",
        &[
            "clippy::missing_errors_doc",
            "clippy::missing_panics_doc",
            "clippy::must_use_candidate",
            "clippy::return_self_not_must_use",
        ][..],
    )]);
    let mut occurrences: BTreeMap<&str, Vec<String>> = BTreeMap::new();
    let mut inner_allow_violations: Vec<String> = Vec::new();

    for path in files {
        let rel = path
            .strip_prefix(manifest_dir)
            .unwrap_or(&path)
            .to_string_lossy()
            .into_owned();
        if is_test_only_source(manifest_dir, &rel) {
            continue;
        }
        let ast = parse_rust_file(&path);
        let mut checker = LintAttrChecker {
            rel: &rel,
            ceilings: &ceilings,
            inner_allowlist: &inner_allowlist,
            occurrences: &mut occurrences,
            inner_allow_violations: &mut inner_allow_violations,
        };
        ProdWalk(&mut checker).visit_file(&ast);
    }

    assert!(
        inner_allow_violations.is_empty(),
        "Disallowed production inner `#![allow(...)]` attributes:\n{}",
        inner_allow_violations.join("\n")
    );

    let mut breaches = Vec::new();
    for (&lint, &ceiling) in &ceilings {
        let sites = occurrences.get(lint).map_or(&[][..], Vec::as_slice);
        if sites.len() > ceiling {
            breaches.push(format!(
                "{lint}: found {} production #[expect] sites, ceiling is {ceiling}:\n  {}",
                sites.len(),
                sites.join("\n  ")
            ));
        }
    }
    assert!(
        breaches.is_empty(),
        "Production #[expect] suppression ratchet exceeded:\n{}",
        breaches.join("\n")
    );
}

#[test]
fn tests_rs_submodules_are_cfg_test_gated() {
    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut files = Vec::new();
    for dir in [
        "src",
        "crates/paneru-bevy/src",
        "crates/paneru-types/src",
        "crates/paneru-engine/src",
    ] {
        collect_rs_files(&manifest_dir.join(dir), &mut files);
    }
    files.sort();

    for path in files {
        if path.file_name().and_then(|name| name.to_str()) != Some("tests.rs") {
            continue;
        }
        let rel = path
            .strip_prefix(manifest_dir)
            .unwrap_or(&path)
            .to_string_lossy();
        let owner = resolve_tests_rs_owner(manifest_dir, &rel)
            .unwrap_or_else(|| panic!("no parent module found for {rel}"));
        assert!(
            is_tests_rs_cfg_test_gated(&parse_rust_file(&owner)),
            "{}: `mod tests;` must be gated by `#[cfg(test)]` regardless of visibility",
            owner.display()
        );
    }
}

fn is_raw_ax_ffi_symbol(ident: &str) -> bool {
    const ALLOWED_TYPES: &[&str] = &[
        "AXUIElementRef",
        "AXObserverRef",
        "AXObserverCallback",
        "AXObserverCallbackWithInfo",
    ];
    if ident.is_empty()
        || !ident
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_')
        || ALLOWED_TYPES.contains(&ident)
    {
        return false;
    }
    ident.starts_with("AXUIElement")
        || ident.starts_with("_AXUIElement")
        || ident.starts_with("AXObserver")
        || ident.starts_with("_AXObserver")
}

struct RawAxFinder {
    symbols: Vec<String>,
    saw_note_ax_error: bool,
}

impl RawAxFinder {
    fn new() -> Self {
        Self {
            symbols: Vec::new(),
            saw_note_ax_error: false,
        }
    }

    fn check_str_candidate(&mut self, raw: &str, prefix: &str) {
        let candidate = raw.trim_end_matches('\0');
        if is_raw_ax_ffi_symbol(candidate) {
            self.symbols.push(format!("{prefix}\"{candidate}\""));
        }
    }

    fn check_lit(&mut self, lit: &Lit) {
        match lit {
            Lit::Str(s) => self.check_str_candidate(&s.value(), ""),
            Lit::ByteStr(b) => {
                if let Ok(text) = std::str::from_utf8(&b.value()) {
                    self.check_str_candidate(text, "b");
                }
            }
            Lit::CStr(c) => {
                if let Ok(text) = c.value().to_str() {
                    self.check_str_candidate(text, "c");
                }
            }
            _ => {}
        }
    }

    fn scan_tokens(&mut self, stream: TokenStream) {
        for tree in stream {
            match tree {
                TokenTree::Group(g) => self.scan_tokens(g.stream()),
                TokenTree::Ident(id) => {
                    let s = ident_name(&id);
                    if s == "note_ax_error" {
                        self.saw_note_ax_error = true;
                    } else if is_raw_ax_ffi_symbol(&s) {
                        self.symbols.push(s);
                    }
                }
                TokenTree::Literal(lit) => {
                    if let Ok(parsed) = syn::parse_str::<Lit>(&lit.to_string()) {
                        self.check_lit(&parsed);
                    }
                }
                TokenTree::Punct(_) => {}
            }
        }
    }
}

impl<'ast> Visit<'ast> for RawAxFinder {
    fn visit_ident(&mut self, ident: &'ast Ident) {
        let s = ident_name(ident);
        if s == "note_ax_error" {
            self.saw_note_ax_error = true;
        } else if is_raw_ax_ffi_symbol(&s) {
            self.symbols.push(s);
        }
    }

    fn visit_lit(&mut self, lit: &'ast Lit) {
        self.check_lit(lit);
    }

    fn visit_token_stream(&mut self, tokens: &'ast TokenStream) {
        self.scan_tokens(tokens.clone());
    }
}

#[test]
fn raw_ax_ffi_is_confined_to_manager_ax_ffi() {
    const AX_FFI_PATH: &str = "crates/paneru-engine/src/manager/ax_ffi.rs";

    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let ax_ffi_ast = parse_rust_file(&manifest_dir.join(AX_FFI_PATH));

    let mut has_c_extern = false;
    for item in &ax_ffi_ast.items {
        match item {
            Item::ForeignMod(ItemForeignMod { abi, items, .. }) => {
                if abi.name.as_ref().is_none_or(|name| name.value() == "C") {
                    has_c_extern = true;
                }
                for foreign in items {
                    let vis = match foreign {
                        ForeignItem::Fn(f) => &f.vis,
                        ForeignItem::Static(s) => &s.vis,
                        ForeignItem::Type(t) => &t.vis,
                        _ => continue,
                    };
                    assert!(
                        matches!(vis, Visibility::Inherited),
                        "{AX_FFI_PATH}: `extern \"C\"` must not expose raw AX FFI symbols as `pub`"
                    );
                }
            }
            Item::Fn(ItemFn { vis, sig, .. }) if !matches!(vis, Visibility::Inherited) => {
                assert!(
                    !is_raw_ax_ffi_symbol(&ident_name(&sig.ident)),
                    "{AX_FFI_PATH}: raw AX FFI symbol `{}` must remain private",
                    sig.ident
                );
            }
            _ => {}
        }
    }
    assert!(
        has_c_extern,
        "{AX_FFI_PATH} must own the private `extern \"C\"` AX bindings"
    );

    let mut own_symbols = RawAxFinder::new();
    own_symbols.visit_file(&ax_ffi_ast);
    assert!(
        own_symbols.saw_note_ax_error,
        "{AX_FFI_PATH} must latch kAXErrorAPIDisabled via note_ax_error"
    );
    assert!(
        own_symbols
            .symbols
            .iter()
            .any(|sym| sym.starts_with("AXUIElement") || sym.starts_with("_AXUIElement"))
            && own_symbols
                .symbols
                .iter()
                .any(|sym| sym.starts_with("AXObserver")),
        "{AX_FFI_PATH} must contain both AXUIElement* and AXObserver* FFI bindings"
    );

    let mut files = Vec::new();
    for dir in ["src", "crates"] {
        collect_rs_files(&manifest_dir.join(dir), &mut files);
    }
    files.sort();
    assert!(!files.is_empty(), "expected workspace Rust sources");

    let mut violations = Vec::new();
    for path in files {
        let rel = path
            .strip_prefix(manifest_dir)
            .unwrap_or(&path)
            .to_string_lossy()
            .into_owned();
        if rel == AX_FFI_PATH {
            continue;
        }
        let ast = parse_rust_file(&path);
        let mut finder = RawAxFinder::new();
        finder.visit_file(&ast);
        for token in finder.symbols {
            violations.push(format!(
                "{rel}: forbidden raw AX FFI reference `{token}`; route through `{AX_FFI_PATH}` so kAXErrorAPIDisabled is unconditionally latched"
            ));
        }
    }

    assert!(
        violations.is_empty(),
        "Raw AX FFI boundary violations:\n{}",
        violations.join("\n")
    );
}

#[test]
fn syn_helpers_check_test_gates_and_lint_attrs() {
    let ast = syn::parse_file(
        r#"
        #[cfg(test)]
        mod tests;
        #[cfg_attr(not(test), path = "config/tests.rs")]
        mod prod_alias;
        "#,
    )
    .unwrap();
    assert!(!is_tests_rs_cfg_test_gated(&ast));

    let nested_ungated = syn::parse_file(
        r#"
        #[cfg(test)]
        mod tests;
        mod inner {
            #[path = "tests.rs"]
            mod shared;
        }
        "#,
    )
    .unwrap();
    assert!(!is_tests_rs_cfg_test_gated(&nested_ungated));

    let nested_gated = syn::parse_file(
        r#"
        #[cfg(test)]
        mod inner {
            #[path = "tests.rs"]
            mod shared;
        }
        "#,
    )
    .unwrap();
    assert!(is_tests_rs_cfg_test_gated(&nested_gated));

    let raw_path_ungated = syn::parse_file(
        r#"
        #[cfg(test)]
        mod tests;
        #[r#path = "tests.rs"]
        mod shared;
        "#,
    )
    .unwrap();
    assert!(!is_tests_rs_cfg_test_gated(&raw_path_ungated));

    let expect_ast = syn::parse_file(
        r#"
        #![allow(clippy::too_many_lines, reason = "legacy")]
        #[cfg_attr(not(feature = "lua"), expect(clippy::too_many_lines, reason = "x"))]
        fn f() {}
        macro_rules! gen_mod {
            ($pred:meta) => {
                mod generated {
                    #![allow(clippy::too_many_lines, reason = "legacy")]
                    #![cfg_attr($pred, allow(clippy::too_many_lines, reason = "legacy"))]
                }
            };
        }
        "#,
    )
    .unwrap();
    let ceilings = BTreeMap::from([("clippy::too_many_lines", 0)]);
    let inner_allowlist = BTreeMap::from([(
        "crates/paneru-engine/src/lib.rs",
        &["clippy::missing_errors_doc"][..],
    )]);
    let mut occ = BTreeMap::new();
    let mut inner_violations = Vec::new();
    let mut checker = LintAttrChecker {
        rel: "crates/paneru-engine/src/ecs/foo.rs",
        ceilings: &ceilings,
        inner_allowlist: &inner_allowlist,
        occurrences: &mut occ,
        inner_allow_violations: &mut inner_violations,
    };
    ProdWalk(&mut checker).visit_file(&expect_ast);
    assert_eq!(occ.get("clippy::too_many_lines").map(Vec::len), Some(1));
    assert_eq!(inner_violations.len(), 3);
}

#[test]
fn syn_helpers_catch_macro_ax_calls_and_raw_symbols() {
    let macro_ax_ast = syn::parse_file(
        r#"
        #[instrument(skip_all, fields(ids = ?app.ax_window_ids()))]
        fn log_it(app: &App) {
            debug!("{:?}", app.ax_window_ids());
            trace!("{:?}", (app.window_list(), app.r#focused_window()));
        }
        "#,
    )
    .unwrap();
    let mut counter = AxMethodCounter(0);
    ProdWalk(&mut counter).visit_file(&macro_ax_ast);
    assert_eq!(counter.0, 4);

    let ax_ast = syn::parse_file(
        r##"
        unsafe extern "C" {
            #[link_name = "\x41XObserverCreate"]
            fn aliased(pid: i32) -> i32;
            #[cfg_attr(target_os = "macos", link_name = "AXObserverCreate")]
            fn cfg_aliased(pid: i32) -> i32;
        }
        fn f() {
            let _ = r#AXObserverCreate;
            let _ = b"AXUIElementCopyAttributeValue\0";
            let _ = cr#"_AXUIElementGetWindow"#;
        }
        "##,
    )
    .unwrap();
    let mut finder = RawAxFinder::new();
    finder.visit_file(&ax_ast);
    assert_eq!(
        finder.symbols,
        vec![
            "\"AXObserverCreate\"",
            "\"AXObserverCreate\"",
            "AXObserverCreate",
            "b\"AXUIElementCopyAttributeValue\"",
            "c\"_AXUIElementGetWindow\"",
        ]
    );
}
