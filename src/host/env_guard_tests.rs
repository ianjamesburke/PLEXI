//! Guard for stint 2066: the host's children and its reads of login-shell
//! variables go through `crate::host::env`, parsed with `syn`.
//!
//! Outside `host/env.rs`, production code may not construct a process
//! (`Command::new`, `Helper::new`) or read the whole process environment
//! (`std::env::vars`, `vars_os`). It may read one variable with
//! `std::env::var`/`var_os` only when the name, a literal or a `&str` const,
//! is Plexi's own (`PLEXI_*`) or on the skip list (`env::SKIP`) other than
//! PATH: for those the process env and the host env agree. Any other name,
//! including a computed one, goes through `crate::host::env::var`.
//!
//! Limits, stated: this is a syntax check. It does not see macro-generated
//! code or a `use std::env::var` alias called bare.

use crate::testing::source_tree::crate_sources;
use std::collections::{HashMap, HashSet};
use syn::visit::Visit;

const DOOR: &str = "host/env.rs";

/// Not part of the crate: a fixture program the approved-operation tests
/// compile separately with rustc.
const NOT_CRATE: &[&str] = &["host/cli_ops/fixture_cli.rs"];

/// Raw reads with a computed name or of the whole env, each reading or
/// matching only `PLEXI_*` names.
const RAW_READS: &[(&str, &str)] = &[
    // The IDENTITY list, cleared before a CLI command runs; no probe exists.
    ("cli/mod.rs", "settle_caller_identity"),
    // Test-only hook overrides (`TEST_HOOKS`), all `PLEXI_TEST_*`; the
    // report only checks whether one is set.
    ("config/test_hooks.rs", "value"),
    ("config/test_hooks.rs", "report_ignored"),
];

/// `#[test]`, `#[cfg(test)]` or `#[cfg(all(test, ..))]`.
fn is_test_attr(attr: &syn::Attribute) -> bool {
    if attr.path().is_ident("test") {
        return true;
    }
    if !attr.path().is_ident("cfg") {
        return false;
    }
    let Ok(meta) = attr.parse_args::<syn::Meta>() else {
        return false;
    };
    match &meta {
        syn::Meta::Path(p) => p.is_ident("test"),
        syn::Meta::List(list) if list.path.is_ident("all") => list
            .parse_args_with(
                syn::punctuated::Punctuated::<syn::Meta, syn::Token![,]>::parse_terminated,
            )
            .is_ok_and(|items| items.iter().any(|m| m.path().is_ident("test"))),
        _ => false,
    }
}

fn raw_read_allowed(name: &str) -> bool {
    name.starts_with("PLEXI_") || (name != "PATH" && crate::host::env::SKIP.contains(&name))
}

#[derive(Debug)]
struct Violation {
    file: String,
    func: String,
    what: String,
}

struct Visitor<'a> {
    file: &'a str,
    test_depth: usize,
    fns: Vec<String>,
    consts: &'a HashMap<String, HashSet<String>>,
    out: &'a mut Vec<Violation>,
}

fn segments(path: &syn::Path) -> Vec<String> {
    path.segments.iter().map(|s| s.ident.to_string()).collect()
}

impl Visitor<'_> {
    fn flag(&mut self, what: String) {
        if self.test_depth > 0 {
            return;
        }
        let func = self.fns.last().cloned().unwrap_or_default();
        self.out.push(Violation {
            file: self.file.to_string(),
            func,
            what,
        });
    }

    fn name_of(&self, arg: Option<&syn::Expr>) -> Option<Vec<String>> {
        match arg? {
            syn::Expr::Lit(syn::ExprLit {
                lit: syn::Lit::Str(s),
                ..
            }) => Some(vec![s.value()]),
            syn::Expr::Path(p) => {
                let name = p.path.segments.last()?.ident.to_string();
                self.consts.get(&name).map(|v| v.iter().cloned().collect())
            }
            _ => None,
        }
    }

    fn with_test<F: FnOnce(&mut Self)>(&mut self, attrs: &[syn::Attribute], f: F) {
        let test = attrs.iter().any(is_test_attr);
        self.test_depth += usize::from(test);
        f(self);
        self.test_depth -= usize::from(test);
    }
}

impl<'ast> Visit<'ast> for Visitor<'_> {
    fn visit_item_mod(&mut self, i: &'ast syn::ItemMod) {
        self.with_test(&i.attrs, |v| syn::visit::visit_item_mod(v, i));
    }
    fn visit_item_impl(&mut self, i: &'ast syn::ItemImpl) {
        self.with_test(&i.attrs, |v| syn::visit::visit_item_impl(v, i));
    }
    fn visit_item_fn(&mut self, i: &'ast syn::ItemFn) {
        self.fns.push(i.sig.ident.to_string());
        self.with_test(&i.attrs, |v| syn::visit::visit_item_fn(v, i));
        self.fns.pop();
    }
    fn visit_impl_item_fn(&mut self, i: &'ast syn::ImplItemFn) {
        self.fns.push(i.sig.ident.to_string());
        self.with_test(&i.attrs, |v| syn::visit::visit_impl_item_fn(v, i));
        self.fns.pop();
    }
    fn visit_stmt(&mut self, s: &'ast syn::Stmt) {
        let attrs: &[syn::Attribute] = match s {
            syn::Stmt::Local(l) => &l.attrs,
            syn::Stmt::Macro(m) => &m.attrs,
            _ => &[],
        };
        self.with_test(attrs, |v| syn::visit::visit_stmt(v, s));
    }
    fn visit_expr_block(&mut self, b: &'ast syn::ExprBlock) {
        self.with_test(&b.attrs, |v| syn::visit::visit_expr_block(v, b));
    }
    fn visit_expr_call(&mut self, call: &'ast syn::ExprCall) {
        if let syn::Expr::Path(p) = &*call.func {
            let segs = segments(&p.path);
            let n = segs.len();
            // `crate::host::env::var` is the door, not `std::env::var`.
            let door = n >= 3 && segs[n - 3] == "host";
            let pair = (
                n.checked_sub(2).map(|i| segs[i].as_str()),
                segs.last().map(String::as_str),
            );
            match pair {
                _ if door => {}
                (Some("Command" | "Helper"), Some("new")) if segs[0] != "clap" => {
                    self.flag(format!(
                        "{} starts a process outside crate::host::env",
                        segs.join("::")
                    ));
                }
                (Some("env"), Some("vars" | "vars_os"))
                    if !RAW_READS.contains(&(
                        self.file,
                        self.fns.last().map(String::as_str).unwrap_or(""),
                    )) =>
                {
                    self.flag(format!(
                        "std::env::{} reads the launcher env; use crate::host::env::vars",
                        segs[n - 1]
                    ));
                }
                (Some("env"), Some("var" | "var_os")) => {
                    let func = self.fns.last().map(String::as_str).unwrap_or("");
                    let computed_ok = RAW_READS.contains(&(self.file, func));
                    match self.name_of(call.args.first()) {
                        Some(names) if names.iter().all(|n| raw_read_allowed(n)) => {}
                        None if computed_ok => {}
                        names => self.flag(
                            format!(
                                "std::env::{} of {names:?} reads the launcher env; use crate::host::env::var",
                                segs[n - 1]
                            ),
                        ),
                    }
                }
                _ => {}
            }
        }
        syn::visit::visit_expr_call(self, call);
    }
}

/// Every `const NAME: &str = "..."` in the crate, by name.
fn str_consts(sources: &[(String, String, bool)]) -> HashMap<String, HashSet<String>> {
    struct Consts(HashMap<String, HashSet<String>>);
    impl<'ast> Visit<'ast> for Consts {
        fn visit_item_const(&mut self, c: &'ast syn::ItemConst) {
            if let syn::Expr::Lit(syn::ExprLit {
                lit: syn::Lit::Str(s),
                ..
            }) = &*c.expr
            {
                self.0
                    .entry(c.ident.to_string())
                    .or_default()
                    .insert(s.value());
            }
            syn::visit::visit_item_const(self, c);
        }
    }
    let mut consts = Consts(HashMap::new());
    for (_, src, _) in sources {
        consts.visit_file(&syn::parse_file(src).unwrap());
    }
    consts.0
}

fn violations_in(sources: &[(String, String, bool)]) -> Vec<Violation> {
    let consts = str_consts(sources);
    let mut out = Vec::new();
    for (file, src, test) in sources {
        if *test || file == DOOR || NOT_CRATE.contains(&file.as_str()) {
            continue;
        }
        let ast = syn::parse_file(src).unwrap();
        let mut visitor = Visitor {
            file,
            test_depth: 0,
            fns: Vec::new(),
            consts: &consts,
            out: &mut out,
        };
        visitor.visit_file(&ast);
    }
    out
}

#[test]
fn children_and_login_vars_go_through_the_host_env() {
    let found = violations_in(&crate_sources());
    assert!(
        found.is_empty(),
        "bypasses of crate::host::env:\n{}",
        found
            .iter()
            .map(|v| format!("  {} in {}: {}", v.file, v.func, v.what))
            .collect::<Vec<_>>()
            .join("\n")
    );
}

#[test]
fn the_guard_catches_each_bypass() {
    let src = r#"
        const KEY: &str = "OPENROUTER_API_KEY";
        const OWN: &str = "PLEXI_OWN";
        fn spawn() { std::process::Command::new("sh"); }
        fn helper() { plexi_distribution::bounded::Helper::new("uv"); }
        fn all() { let _ = std::env::vars_os(); }
        fn path() { let _ = std::env::var_os("PATH"); }
        fn key() { let _ = std::env::var(KEY); }
        fn computed(name: &str) { let _ = std::env::var(name); }
        fn fine() {
            let _ = std::env::var("PLEXI_PANE_ID");
            let _ = std::env::var_os("HOME");
            let _ = std::env::var(OWN);
            let _ = clap::Command::new("plexi");
            let _ = crate::host::env::helper("uv");
        }
        #[cfg(all(test, unix))]
        mod tests { fn t() { std::process::Command::new("sh"); } }
        fn mixed() {
            #[cfg(test)]
            { std::process::Command::new("sh"); }
            let _ = crate::host::env::var("EDITOR");
        }
    "#;
    let found = violations_in(&[("x.rs".into(), src.into(), false)]);
    let funcs: Vec<&str> = found.iter().map(|v| v.func.as_str()).collect();
    assert_eq!(funcs, ["spawn", "helper", "all", "path", "key", "computed"]);
}
