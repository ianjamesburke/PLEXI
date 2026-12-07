//! Keep the mutable grant-store interface inside the broker.

use crate::testing::source_tree::{crate_sources, is_cfg_test};
use syn::visit::Visit;

const RAW_WRITERS: &[&str] = &[
    "claim_once",
    "commit_grants",
    "commit_rows",
    "migrate_legacy",
    "records_mut",
    "replace_loaded",
    "reset_grants_for_test",
    "save_decisions",
    "seal_rows",
    "seed_grants_for_test",
];

#[derive(Default)]
struct RawGrantAccess(Vec<String>);

impl<'ast> Visit<'ast> for RawGrantAccess {
    fn visit_item_mod(&mut self, item: &'ast syn::ItemMod) {
        if !is_cfg_test(&item.attrs) {
            syn::visit::visit_item_mod(self, item);
        }
    }

    fn visit_item_fn(&mut self, item: &'ast syn::ItemFn) {
        if !is_cfg_test(&item.attrs) {
            syn::visit::visit_item_fn(self, item);
        }
    }

    fn visit_item_impl(&mut self, item: &'ast syn::ItemImpl) {
        if !is_cfg_test(&item.attrs) {
            syn::visit::visit_item_impl(self, item);
        }
    }

    fn visit_impl_item_fn(&mut self, item: &'ast syn::ImplItemFn) {
        if !is_cfg_test(&item.attrs) {
            syn::visit::visit_impl_item_fn(self, item);
        }
    }

    fn visit_expr_method_call(&mut self, call: &'ast syn::ExprMethodCall) {
        let method = call.method.to_string();
        if (method == "store" && call.args.is_empty()) || RAW_WRITERS.contains(&method.as_str()) {
            self.0.push(method);
        }
        syn::visit::visit_expr_method_call(self, call);
    }

    fn visit_expr_path(&mut self, expr: &'ast syn::ExprPath) {
        let names: Vec<_> = expr
            .path
            .segments
            .iter()
            .map(|p| p.ident.to_string())
            .collect();
        if let [.., ty, method] = names.as_slice() {
            if (ty == "PermissionMonitor" && method == "store")
                || (ty == "GrantStore"
                    && (RAW_WRITERS.contains(&method.as_str())
                        || matches!(
                            method.as_str(),
                            "load_sealed"
                                | "load_or_default"
                                | "record"
                                | "retire_pane"
                                | "revoke"
                                | "save"
                                | "try_save"
                        )))
            {
                self.0.push(format!("{ty}::{method}"));
            }
        }
        syn::visit::visit_expr_path(self, expr);
    }
}

#[test]
fn raw_grant_store_methods_are_private() {
    let source = syn::parse_file(include_str!("mod.rs")).unwrap();
    for item in source.items {
        let syn::Item::Impl(item) = item else {
            continue;
        };
        if !matches!(&*item.self_ty, syn::Type::Path(ty) if ty.path.is_ident("GrantStore")) {
            continue;
        }
        for member in item.items {
            let syn::ImplItem::Fn(method) = member else {
                continue;
            };
            let name = method.sig.ident.to_string();
            let writes = method
                .sig
                .receiver()
                .is_some_and(|r| r.mutability.is_some())
                || matches!(
                    name.as_str(),
                    "save" | "try_save" | "load_or_default" | "load_sealed"
                );
            if writes {
                assert!(
                    matches!(method.vis, syn::Visibility::Inherited),
                    "GrantStore::{name} must be confined to src/broker"
                );
            }
        }
    }
}

fn confined(vis: &syn::Visibility) -> bool {
    match vis {
        syn::Visibility::Inherited => true,
        syn::Visibility::Restricted(vis) => vis.path.is_ident("super"),
        syn::Visibility::Public(_) => false,
    }
}

/// The staged commit and the general sealed writers cannot be named outside
/// `src/broker`: these modules sit directly in it.
#[test]
fn staged_commits_and_sealed_writers_are_confined_to_the_broker() {
    let staged = syn::parse_file(include_str!("staged.rs")).unwrap();
    for item in staged.items {
        let syn::Item::Impl(item) = item else {
            continue;
        };
        for member in item.items {
            let syn::ImplItem::Fn(method) = member else {
                continue;
            };
            assert!(
                confined(&method.vis),
                "staged::{} must be confined to src/broker",
                method.sig.ident
            );
        }
    }
    for (source, names) in [
        (
            include_str!("seal.rs"),
            &[
                "write_toml",
                "write_authority_toml",
                "write_sealed",
                "commit_authority",
                "write_seal_state",
            ][..],
        ),
        (include_str!("seal_record.rs"), &["write", "publish"][..]),
    ] {
        let mut seen = Vec::new();
        for item in syn::parse_file(source).unwrap().items {
            let syn::Item::Fn(function) = item else {
                continue;
            };
            let name = function.sig.ident.to_string();
            if names.contains(&name.as_str()) {
                assert!(
                    confined(&function.vis),
                    "{name} must be confined to src/broker"
                );
                seen.push(name);
            }
        }
        assert_eq!(
            seen.len(),
            names.len(),
            "a sealed writer was renamed: {seen:?}"
        );
    }
}

#[test]
fn host_code_seals_only_the_legacy_permissions_file() {
    let dir = tempfile::tempdir().unwrap();
    let grants = dir.path().join("grants.toml");
    let error = super::seal::write_permissions_toml(
        &super::custody::HostProcess::for_test(),
        &grants,
        "test",
        &toml::Table::new(),
    )
    .unwrap_err();
    assert!(error.contains("permissions.toml"), "{error}");
    assert!(!grants.exists());
}

#[test]
fn production_grant_writes_go_through_the_monitor() {
    let mut violations = Vec::new();
    for (path, source, test) in crate_sources() {
        if test || path.starts_with("broker/") {
            continue;
        }
        let mut access = RawGrantAccess::default();
        access.visit_file(&syn::parse_file(&source).unwrap());
        violations.extend(
            access
                .0
                .into_iter()
                .map(|method| format!("src/{path}: {method}")),
        );
    }
    assert!(
        violations.is_empty(),
        "raw grant-store access:\n{}",
        violations.join("\n")
    );
}
