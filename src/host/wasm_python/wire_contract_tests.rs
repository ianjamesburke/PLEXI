//! Contract between the Python SDK runtime and `LivePythonPane`: the two sides
//! must agree on every message type string. Each set is derived from its own
//! source (Python via `ast`, Rust via `syn`), never from a hand-copied list.
//! A hand-kept list exists only for host kinds the SDK cannot emit
//! (`HOST_ONLY_GUEST_KINDS`); the test fails when it goes stale in either
//! direction.
//!
//! Born from the `save_app_state` / `save_plugin_state` rename regression: the
//! SDK kept the old name, the host dropped the message with a warning, and
//! plugin state silently stopped persisting.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use proc_macro2::{TokenStream, TokenTree};
use serde_json::Value;
use syn::visit::Visit;

/// Guest-to-host kinds the host accepts but the SDK runtime has no effect to
/// emit (raw-bridge and WIT-parity commands). Adding a host kind not listed
/// here and not emitted by the SDK fails the test; so does listing a kind the
/// SDK now emits.
const HOST_ONLY_GUEST_KINDS: &[&str] = &[
    "command_preview",
    "focus_pane",
    "insert_path_token",
    "query_context_state",
    "run_update",
    "show_notification",
    "spawn_pane",
    "spawn_view",
];

/// Host-to-guest kinds the SDK runtime dispatches on that the host has no
/// sender for today. `capability_granted` / `capability_denied` are superseded
/// by `capability_decision`; `focus_changed` has no host sender at all (the
/// stats plugin listens for it). Reported as findings of the wire audit, not
/// fixed here. Stale entries fail the test.
const SDK_ONLY_HANDLED_KINDS: &[&str] =
    &["capability_denied", "capability_granted", "focus_changed"];

/// Classes in `effects.py` that are values nested inside other effects, never
/// returned from `update()` on their own.
const NESTED_EFFECT_VALUES: &[&str] = &["AiMessage", "AiTool", "EventStreamDecl"];

/// Effects the live runtime refuses loudly because the host has no handler.
/// A follow-up wires or deletes them; until then the SDK must raise, not drop.
const UNSUPPORTED_EFFECTS: &[&str] = &[];

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

fn parse(path: &Path) -> syn::File {
    let text = std::fs::read_to_string(path).unwrap_or_else(|e| panic!("read {path:?}: {e}"));
    syn::parse_file(&text).unwrap_or_else(|e| panic!("parse {path:?}: {e}"))
}

fn is_cfg_test(attrs: &[syn::Attribute]) -> bool {
    attrs.iter().any(|a| {
        a.path().is_ident("cfg")
            && a.parse_args::<syn::Ident>()
                .is_ok_and(|ident| ident == "test")
    })
}

fn pat_strings(pat: &syn::Pat, out: &mut BTreeSet<String>) {
    match pat {
        syn::Pat::Lit(lit) => {
            if let syn::Lit::Str(s) = &lit.lit {
                out.insert(s.value());
            }
        }
        syn::Pat::Or(or) => or.cases.iter().for_each(|p| pat_strings(p, out)),
        syn::Pat::TupleStruct(ts) => ts.elems.iter().for_each(|p| pat_strings(p, out)),
        syn::Pat::Paren(p) => pat_strings(&p.pat, out),
        _ => {}
    }
}

fn is_inline_message_type(expr: &syn::Expr) -> bool {
    let syn::Expr::MethodCall(and_then) = expr else {
        return false;
    };
    let syn::Expr::MethodCall(get) = and_then.receiver.as_ref() else {
        return false;
    };
    let Some(syn::Expr::Path(as_str)) = and_then.args.first() else {
        return false;
    };
    let Some(syn::Expr::Lit(syn::ExprLit {
        lit: syn::Lit::Str(key),
        ..
    })) = get.args.first()
    else {
        return false;
    };

    get.method == "get"
        && get.args.len() == 1
        && key.value() == "type"
        && and_then.method == "and_then"
        && and_then.args.len() == 1
        && as_str.path.segments.len() == 2
        && as_str.path.segments[0].ident == "Value"
        && as_str.path.segments[1].ident == "as_str"
}

/// String patterns from `match message_type` and the decoder's inline type lookup.
#[derive(Default)]
struct MessageTypeMatches {
    kinds: BTreeSet<String>,
    in_decode_loop: bool,
}

impl<'ast> Visit<'ast> for MessageTypeMatches {
    fn visit_item_mod(&mut self, item: &'ast syn::ItemMod) {
        if !is_cfg_test(&item.attrs) {
            syn::visit::visit_item_mod(self, item);
        }
    }
    fn visit_item_fn(&mut self, item: &'ast syn::ItemFn) {
        let was_in_decode_loop = self.in_decode_loop;
        self.in_decode_loop = item.sig.ident == "decode_loop";
        syn::visit::visit_item_fn(self, item);
        self.in_decode_loop = was_in_decode_loop;
    }
    fn visit_expr_match(&mut self, node: &'ast syn::ExprMatch) {
        if matches!(&*node.expr, syn::Expr::Path(p) if p.path.is_ident("message_type"))
            || (self.in_decode_loop && is_inline_message_type(&node.expr))
        {
            for arm in &node.arms {
                pat_strings(&arm.pat, &mut self.kinds);
            }
        }
        syn::visit::visit_expr_match(self, node);
    }
}

/// `"type": "literal"` pairs inside macro bodies (`json!`) and string
/// arguments of `wire.push(..)` (the pane-presence kinds), in non-test code.
#[derive(Default)]
struct TypeLiterals {
    kinds: BTreeSet<String>,
}

fn string_literal(tt: &TokenTree) -> Option<String> {
    let TokenTree::Literal(lit) = tt else {
        return None;
    };
    match syn::parse_str::<syn::Lit>(&lit.to_string()).ok()? {
        syn::Lit::Str(s) => Some(s.value()),
        _ => None,
    }
}

fn scan_tokens(stream: TokenStream, out: &mut BTreeSet<String>) {
    let trees: Vec<TokenTree> = stream.into_iter().collect();
    for window in trees.windows(3) {
        if string_literal(&window[0]).as_deref() == Some("type")
            && matches!(&window[1], TokenTree::Punct(p) if p.as_char() == ':')
        {
            if let Some(kind) = string_literal(&window[2]) {
                out.insert(kind);
            }
        }
    }
    for tt in &trees {
        if let TokenTree::Group(group) = tt {
            scan_tokens(group.stream(), out);
        }
    }
}

impl<'ast> Visit<'ast> for TypeLiterals {
    fn visit_item_mod(&mut self, item: &'ast syn::ItemMod) {
        if !is_cfg_test(&item.attrs) {
            syn::visit::visit_item_mod(self, item);
        }
    }
    fn visit_stmt_macro(&mut self, node: &'ast syn::StmtMacro) {
        scan_tokens(node.mac.tokens.clone(), &mut self.kinds);
    }
    fn visit_expr_macro(&mut self, node: &'ast syn::ExprMacro) {
        scan_tokens(node.mac.tokens.clone(), &mut self.kinds);
    }
    fn visit_expr_method_call(&mut self, node: &'ast syn::ExprMethodCall) {
        if node.method == "push"
            && matches!(&*node.receiver, syn::Expr::Path(p) if p.path.is_ident("wire"))
        {
            if let Some(syn::Expr::Lit(lit)) = node.args.first() {
                if let syn::Lit::Str(s) = &lit.lit {
                    self.kinds.insert(s.value());
                }
            }
        }
        syn::visit::visit_expr_method_call(self, node);
    }
}

fn snake_case(ident: &str) -> String {
    let mut out = String::new();
    for (i, ch) in ident.chars().enumerate() {
        if ch.is_uppercase() {
            if i > 0 {
                out.push('_');
            }
            out.extend(ch.to_lowercase());
        } else {
            out.push(ch);
        }
    }
    out
}

/// Variant names (snake_case) of every `#[serde(tag = "type", rename_all =
/// "snake_case")]` enum in the file.
fn tagged_enum_kinds(path: &Path) -> BTreeSet<String> {
    let mut kinds = BTreeSet::new();
    for item in parse(path).items {
        let syn::Item::Enum(item) = item else {
            continue;
        };
        let (mut tag, mut snake) = (false, false);
        for attr in item.attrs.iter().filter(|a| a.path().is_ident("serde")) {
            attr.parse_nested_meta(|meta| {
                if meta.path.is_ident("tag") {
                    tag = meta.value()?.parse::<syn::LitStr>()?.value() == "type";
                } else if meta.path.is_ident("rename_all") {
                    snake = meta.value()?.parse::<syn::LitStr>()?.value() == "snake_case";
                } else if meta.input.peek(syn::Token![=]) {
                    meta.value()?.parse::<syn::Expr>()?;
                }
                Ok(())
            })
            .unwrap_or_else(|e| panic!("serde attribute on {} in {path:?}: {e}", item.ident));
        }
        if tag && snake {
            kinds.extend(
                item.variants
                    .iter()
                    .map(|v| snake_case(&v.ident.to_string())),
            );
        }
    }
    kinds
}

struct SdkWire {
    emits: BTreeSet<String>,
    handles: BTreeSet<String>,
    effect_classes: BTreeSet<String>,
    effect_arms: BTreeSet<String>,
    effect_refused: BTreeSet<String>,
}

fn sdk_wire_output(args: &[&str]) -> Value {
    let output = std::process::Command::new("python3")
        .args(["-I", "-B"])
        .arg(repo_root().join("scripts/sdk-wire-kinds.py"))
        .args(args)
        .output()
        .expect("run scripts/sdk-wire-kinds.py");
    assert!(
        output.status.success(),
        "sdk-wire-kinds.py failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).expect("sdk-wire-kinds.py prints JSON")
}

fn sdk_wire_kinds() -> SdkWire {
    let parsed = sdk_wire_output(&[]);
    let set = |key: &str| -> BTreeSet<String> {
        parsed[key]
            .as_array()
            .unwrap_or_else(|| panic!("sdk-wire-kinds.py output has no '{key}' array"))
            .iter()
            .map(|v| v.as_str().expect("string kind").to_string())
            .collect()
    };
    SdkWire {
        emits: set("emits"),
        handles: set("handles"),
        effect_classes: set("effect_classes"),
        effect_arms: set("effect_arms"),
        effect_refused: set("effect_refused"),
    }
}

#[derive(Default)]
struct NodeKinds(BTreeSet<String>);

impl<'ast> Visit<'ast> for NodeKinds {
    fn visit_expr_match(&mut self, node: &'ast syn::ExprMatch) {
        if matches!(&*node.expr, syn::Expr::Path(p) if p.path.is_ident("kind")) {
            for arm in &node.arms {
                assert!(!matches!(arm.pat, syn::Pat::Or(_)), "UI node kind alias");
                pat_strings(&arm.pat, &mut self.0);
            }
        }
        syn::visit::visit_expr_match(self, node);
    }
}

fn host_ui_node_kinds() -> BTreeSet<String> {
    let host = parse(&repo_root().join("src/host/wasm_python.rs"));
    let decoder = host
        .items
        .iter()
        .find_map(|item| match item {
            syn::Item::Fn(f) if f.sig.ident == "decode_node_fields" => Some(f),
            _ => None,
        })
        .expect("UI node decoder");
    let mut kinds = NodeKinds::default();
    kinds.visit_item_fn(decoder);
    kinds.0
}

fn ui_node_read_fields(value: &Value) -> Vec<&'static str> {
    let fields = super::UiFields::new(value);
    super::decode_node_fields(&fields).expect("valid SDK node");
    fields.read.into_inner()
}

#[test]
fn sdk_and_host_agree_on_ui_node_fields() {
    let samples = sdk_wire_output(&["--ui"]);
    let mut fields_by_kind = BTreeMap::<&str, (BTreeSet<&str>, BTreeSet<&str>)>::new();
    for (name, sample) in samples.as_object().expect("widget samples") {
        let tree = super::decode_python_ui_tree_value(&sample["tree"])
            .unwrap_or_else(|error| panic!("{name} cannot be decoded: {error}"));
        let nodes = sample["tree"]["nodes"].as_array().expect("wire nodes");
        let children = sample["children"].as_array().expect("SDK child refs");
        for ((wire, node), expected_children) in nodes.iter().zip(&tree.tree.nodes).zip(children) {
            let value = &wire["data"];
            let kind = value["type"].as_str().expect("node type");
            let (emitted, read) = fields_by_kind.entry(kind).or_default();
            emitted.extend(
                value
                    .as_object()
                    .expect("node data")
                    .keys()
                    .map(String::as_str),
            );
            read.extend(ui_node_read_fields(value));
            assert_eq!(
                serde_json::json!(crate::host::wasm_view::children(&node.data)),
                *expected_children,
                "{name} {kind}: SDK and host disagree on child references"
            );
        }
    }
    for (kind, (emitted, read)) in &fields_by_kind {
        let missing: Vec<_> = read.difference(emitted).collect();
        assert!(
            missing.is_empty(),
            "{kind} fields read by the host but never emitted by the SDK: {missing:?}"
        );
    }

    let sampled: BTreeSet<_> = fields_by_kind.keys().map(ToString::to_string).collect();
    assert_eq!(
        host_ui_node_kinds(),
        sampled,
        "every canonical node type must have a sample"
    );
}

#[test]
fn ui_node_defaults_require_only_type_and_single_child() {
    let samples = sdk_wire_output(&["--ui"]);
    let mut single_child_kinds = BTreeSet::new();
    // --ui emits the SDK's child_refs output, which uses CONTAINER_FIELDS.
    // A single edge has a scalar child id in the node and one matching ref.
    for sample in samples.as_object().expect("widget samples").values() {
        let nodes = sample["tree"]["nodes"].as_array().expect("wire nodes");
        let children = sample["children"].as_array().expect("SDK child refs");
        for (wire, refs) in nodes.iter().zip(children) {
            let data = &wire["data"];
            if data["child"].is_u64()
                && matches!(refs.as_array().expect("SDK child refs").as_slice(),
                    [child] if child == &data["child"])
            {
                single_child_kinds.insert(data["type"].as_str().expect("node type"));
            }
        }
    }
    for kind in host_ui_node_kinds() {
        let mut value = serde_json::json!({ "type": kind });
        if single_child_kinds.contains(kind.as_str()) {
            let error = super::decode_node_data(&value).expect_err("missing single child");
            assert!(error.to_string().contains("child"), "{kind}: {error}");
            value["child"] = serde_json::json!(0);
        }
        super::decode_node_data(&value)
            .unwrap_or_else(|error| panic!("{kind} requires a non-structural field: {error}"));
    }
}

#[test]
fn ui_node_fields_reject_wrong_types() {
    let samples = sdk_wire_output(&["--ui"]);
    for sample in samples.as_object().expect("widget samples").values() {
        for wire in sample["tree"]["nodes"].as_array().expect("wire nodes") {
            let value = &wire["data"];
            let kind = value["type"].as_str().expect("node type");
            for field in ui_node_read_fields(value) {
                let mut malformed = value.clone();
                malformed[field] = serde_json::json!({});
                assert!(
                    super::decode_node_data(&malformed).is_err(),
                    "{kind}.{field} accepted an object in place of its declared type"
                );
            }
        }
    }
}

#[test]
fn sdk_and_host_agree_on_wire_message_kinds() {
    let SdkWire {
        emits: sdk_emits,
        handles: sdk_handles,
        effect_classes,
        effect_arms,
        effect_refused,
    } = sdk_wire_kinds();
    let wasm_python = parse(&repo_root().join("src/host/wasm_python.rs"));

    // Guest to host: everything `LivePythonPane` / the decoder thread /
    // `plugin_command_from_python_message` match on.
    let mut matches = MessageTypeMatches::default();
    matches.visit_file(&wasm_python);
    let host_accepts = matches.kinds;

    let host_only: BTreeSet<String> = HOST_ONLY_GUEST_KINDS
        .iter()
        .map(|s| s.to_string())
        .collect();
    let dropped_by_host: Vec<_> = sdk_emits.difference(&host_accepts).collect();
    assert!(
        dropped_by_host.is_empty(),
        "SDK emits message kinds the host does not accept (silently dropped with an \
         'unhandled' warning): {dropped_by_host:?}"
    );
    let unemitted: BTreeSet<_> = host_accepts.difference(&sdk_emits).cloned().collect();
    let unexpected: Vec<_> = unemitted.difference(&host_only).collect();
    assert!(
        unexpected.is_empty(),
        "host accepts kinds the SDK never emits and that are not in HOST_ONLY_GUEST_KINDS \
         (renamed on one side only?): {unexpected:?}"
    );
    let stale: Vec<_> = host_only.difference(&unemitted).collect();
    assert!(
        stale.is_empty(),
        "HOST_ONLY_GUEST_KINDS lists kinds that are emitted by the SDK or no longer accepted \
         by the host; drop them: {stale:?}"
    );

    // Host to guest: every kind the SDK dispatches on must be something the
    // host can send. The host's sendable set is the `"type"` literals of
    // its wire builders plus the tagged protocol enums; it is a superset of
    // what python panes receive, so the reverse direction is not asserted.
    let mut sent = TypeLiterals::default();
    sent.visit_file(&wasm_python);
    sent.visit_file(&parse(&repo_root().join("src/host/cli_ops/service.rs")));
    let mut host_sends = sent.kinds;
    for file in ["events.rs", "commands.rs"] {
        host_sends.extend(tagged_enum_kinds(
            &repo_root().join("crates/plexi-protocol/src").join(file),
        ));
    }
    let sdk_only: BTreeSet<String> = SDK_ONLY_HANDLED_KINDS
        .iter()
        .map(|s| s.to_string())
        .collect();
    let unsendable: BTreeSet<_> = sdk_handles.difference(&host_sends).cloned().collect();
    let unexpected: Vec<_> = unsendable.difference(&sdk_only).collect();
    assert!(
        unexpected.is_empty(),
        "SDK runtime dispatches on kinds the host never sends and that are not in \
         SDK_ONLY_HANDLED_KINDS (renamed on one side only?): {unexpected:?}"
    );
    let stale: Vec<_> = sdk_only.difference(&unsendable).collect();
    assert!(
        stale.is_empty(),
        "SDK_ONLY_HANDLED_KINDS lists kinds the host now sends or the SDK no longer handles; \
         drop them: {stale:?}"
    );

    // Effects: every class `effects.py` defines is either executed by the live
    // runtime (its arm emits kinds checked above), a nested value, or
    // explicitly refused. An effect that is none of these is silently dropped.
    let nested: BTreeSet<String> = NESTED_EFFECT_VALUES.iter().map(|s| s.to_string()).collect();
    let unsupported: BTreeSet<String> = UNSUPPORTED_EFFECTS.iter().map(|s| s.to_string()).collect();
    let covered: BTreeSet<String> = effect_arms
        .iter()
        .chain(&effect_refused)
        .chain(&nested)
        .cloned()
        .collect();
    let dropped: Vec<_> = effect_classes.difference(&covered).collect();
    assert!(
        dropped.is_empty(),
        "effects.py defines effects the live runtime neither executes nor refuses \
         (silently dropped): {dropped:?}"
    );
    assert_eq!(
        effect_refused, unsupported,
        "the runtime's refusing arms must match UNSUPPORTED_EFFECTS"
    );
    let stale: Vec<_> = nested.intersection(&effect_arms).collect();
    assert!(
        stale.is_empty(),
        "NESTED_EFFECT_VALUES lists effects that now have a runtime arm; drop them: {stale:?}"
    );
}
