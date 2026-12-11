//! Source contract that RPC envelopes stop at the service: production code under `model/` and
//! `application/` names no RPC request (`*Request`) or list response (`List*Response`) outside
//! its `service.rs`. Controllers, planners and repositories take typed arguments and return the
//! messages themselves. Test code is exempt.
//!
//! A use is one item naming one envelope: a function (or method) and an envelope it names in its
//! signature or body count once, however many times it repeats there; outside functions, the
//! enclosing item (struct, const, trait) counts the same way. Imports don't count, since the
//! code they serve does; a name an import renames an envelope to counts as that envelope.
//!
//! The scan has limits. The envelope list is read from one-line `rpc` declarations only, and a
//! macro body is read only when it parses as a comma-separated expression list, so `select!` arms
//! and most logging macros are not scanned.

use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Path, PathBuf},
};

use syn::visit::{self, Visit};

use crate::source_scan::{
    allow_list_problems, is_test_file, is_test_impl_item, is_test_item, macro_expressions,
    relative_path, source_files, source_root, test_gated_modules,
};

/// Envelopes that may cross the service, each with its reason. Not allow entries: they stay.
const STANDING_EXCEPTIONS: &[(&str, &str)] = &[
    (
        "ListCatalogSupportResponse",
        "a multi-field answer message: the catalog crate builds it and the CLI's sizing reads it \
         whole",
    ),
    (
        "CreateApplicationDeploymentRequest",
        "a creation payload the service passes through whole to the application controller",
    ),
];

/// Today's uses as (file under `core/src`, how many it holds); a file split between groups
/// has one entry each, and they add up. Each count is lowered and then its entry removed as the
/// group named above it returns domain values; never add one or raise a count.
const ALLOWED: &[(&str, usize)] = &[
    // removed when the returns convert: model lifecycle lists (`ListModelDeploymentsResponse`)
    ("model/lifecycle.rs", 1),
    ("model/owner/operations.rs", 2),
    ("model/owner/projection.rs", 2),
    // removed when the returns convert: model planner answers (`ListModelProfileCompatibilityResponse`,
    // `ListModelRecommendationsResponse`)
    ("model/compatibility.rs", 1),
    ("model/lifecycle.rs", 2),
    ("model/owner/declarations.rs", 4),
    ("model/owner/operations.rs", 4),
    ("model/repository.rs", 3),
    // removed when the returns convert: application lifecycle (`ListApplicationDeploymentsResponse`,
    // `ListApplicationTargetsResponse`)
    ("application/controller/mod.rs", 5),
    ("application/controller/operations.rs", 1),
    ("application/controller/owner.rs", 1),
];

#[test]
fn rpc_envelopes_stop_at_the_service() {
    let envelopes = rpc_envelopes(&proto_root());
    let src = source_root();
    let gated = test_gated_modules(&src);
    let mut found: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for file in source_files(&src) {
        let relative = relative_path(&src, &file);
        if !is_below_service(&relative) || is_test_file(&relative, &gated) {
            continue;
        }
        let source = fs::read_to_string(&file).expect("module source");
        let uses = envelope_uses(&relative, &source, &envelopes);
        if !uses.is_empty() {
            let locations = uses.iter().map(|envelope_use| {
                format!(
                    "{relative}:{}: `{}` uses `{}`",
                    envelope_use.line, envelope_use.item, envelope_use.envelope
                )
            });
            found.insert(relative.clone(), locations.collect());
        }
    }

    let problems = allow_list_problems(&found, ALLOWED);
    assert!(
        problems.is_empty(),
        "RPC envelopes used below the service. Take typed arguments and return the messages \
         themselves (`Vec<ModelDeployment>`), and let the service build the envelope; a \
         creation payload passed through whole goes in STANDING_EXCEPTIONS with its reason. A \
         stale entry is lowered or removed from ALLOWED.\n{}",
        problems.join("\n")
    );
}

#[test]
fn envelope_uses_count_once_per_item_in_production_code() {
    let source = r#"
use crate::proto::{ListThingsResponse, ThingRequest, ThingRequest as Renamed};

fn list(request: ThingRequest) -> ListThingsResponse {
    let _ = ThingRequest::default();
    ListThingsResponse { things: vec![] }
}

struct Holder {
    last: Option<ListThingsResponse>,
}

impl Holder {
    fn read(&self) -> Vec<Thing> {
        let response: crate::proto::ListThingsResponse = self.last.clone().unwrap_or_default();
        assert!(response == ListThingsResponse::default());
        response.things
    }

    #[cfg(test)]
    fn only_test(&self) -> ListThingsResponse { unimplemented!() }
}

fn domain(answer: EstimateResponse, chat: ChatRequest) {}

fn aliased(request: Renamed) {}

fn empty() -> bool {
    assert!(ListThingsResponse::default().things.is_empty());
    true
}

#[cfg(test)]
mod tests {
    fn check(request: ThingRequest) {}
}
"#;
    let envelopes = BTreeSet::from(["ListThingsResponse".to_string(), "ThingRequest".to_string()]);

    let uses: Vec<(usize, String, String)> = envelope_uses("sample.rs", source, &envelopes)
        .into_iter()
        .map(|found| (found.line, found.item, found.envelope))
        .collect();
    assert_eq!(
        uses,
        vec![
            (4, "list".to_string(), "ThingRequest".to_string()),
            (4, "list".to_string(), "ListThingsResponse".to_string()),
            (10, "Holder".to_string(), "ListThingsResponse".to_string()),
            (
                15,
                "Holder::read".to_string(),
                "ListThingsResponse".to_string()
            ),
            (26, "aliased".to_string(), "ThingRequest".to_string()),
            (29, "empty".to_string(), "ListThingsResponse".to_string()),
        ]
    );
}

#[test]
fn rpc_envelopes_are_the_request_and_list_response_messages_of_rpcs() {
    let proto = "\
service Things {
  // Lists things.
  rpc ListThings(ListThingsRequest) returns (ListThingsResponse);
  rpc Estimate(EstimateRequest) returns (EstimateResponse);
  rpc Follow(stream FollowRequest) returns (stream dotcore.things.v1.FollowEvent);
}

message ListThingsRequest {}
message ChatRequest {}
";

    assert_eq!(
        rpc_envelope_names(proto),
        vec![
            "ListThingsRequest",
            "ListThingsResponse",
            "EstimateRequest",
            "FollowRequest",
        ]
    );
}

/// One item naming one envelope, at its first mention.
struct EnvelopeUse {
    line: usize,
    item: String,
    envelope: String,
}

/// Whether the file is under `model/` or `application/`, outside their `service.rs`.
fn is_below_service(relative: &str) -> bool {
    (relative.starts_with("model/") || relative.starts_with("application/"))
        && !relative.ends_with("/service.rs")
}

/// The repository's proto contracts, through the link the proto crate holds.
fn proto_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../proto/dotcore")
}

/// Names of the RPC envelopes the `.proto` files under `root` declare, less the standing
/// exceptions.
fn rpc_envelopes(root: &Path) -> BTreeSet<String> {
    let mut envelopes = BTreeSet::new();
    for file in proto_files(root) {
        let source = fs::read_to_string(&file).expect("proto source");
        envelopes.extend(rpc_envelope_names(&source));
    }
    for (exception, _) in STANDING_EXCEPTIONS {
        assert!(
            envelopes.remove(*exception),
            "standing exception `{exception}` is no RPC envelope; remove it"
        );
    }
    assert!(
        !envelopes.is_empty(),
        "no RPC envelopes found under {}",
        root.display()
    );
    envelopes
}

/// Every `.proto` file under `directory`.
fn proto_files(directory: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    for entry in fs::read_dir(directory).expect("proto directory entries") {
        let path = entry.expect("proto entry").path();
        if path.is_dir() {
            found.extend(proto_files(&path));
        } else if path
            .extension()
            .is_some_and(|extension| extension == "proto")
        {
            found.push(path);
        }
    }
    found
}

/// Request and list response messages of the `rpc` lines in one proto file, in order.
fn rpc_envelope_names(source: &str) -> Vec<String> {
    let mut names = Vec::new();
    for line in source.lines().map(str::trim) {
        if !line.starts_with("rpc ") {
            continue;
        }
        for message in line.split('(').skip(1) {
            let message = message.split(')').next().unwrap_or_default();
            let message = message.trim().trim_start_matches("stream ").trim();
            let name = message.rsplit('.').next().unwrap_or_default();
            if name.ends_with("Request") || (name.starts_with("List") && name.ends_with("Response"))
            {
                names.push(name.to_string());
            }
        }
    }
    names
}

/// Uses of `envelopes` in the production code of `source`, by line.
fn envelope_uses(label: &str, source: &str, envelopes: &BTreeSet<String>) -> Vec<EnvelopeUse> {
    let file = syn::parse_file(source).unwrap_or_else(|error| panic!("{label} parses: {error}"));
    let mut aliases = EnvelopeAliases {
        envelopes,
        aliases: BTreeMap::new(),
    };
    aliases.visit_file(&file);
    let mut collector = EnvelopeUses {
        envelopes,
        aliases: aliases.aliases,
        items: Vec::new(),
        seen: BTreeSet::new(),
        uses: Vec::new(),
    };
    collector.visit_file(&file);
    collector.uses.sort_by_key(|found| found.line);
    collector.uses
}

struct EnvelopeUses<'a> {
    envelopes: &'a BTreeSet<String>,

    /// Names imports rename envelopes to, each with its envelope.
    aliases: BTreeMap<String, String>,

    /// Names of the enclosing items, outermost first.
    items: Vec<String>,
    seen: BTreeSet<(String, String)>,
    uses: Vec<EnvelopeUse>,
}

impl EnvelopeUses<'_> {
    fn within(&mut self, name: String, visit: impl FnOnce(&mut Self)) {
        self.items.push(name);
        visit(self);
        self.items.pop();
    }
}

impl<'ast> Visit<'ast> for EnvelopeUses<'_> {
    fn visit_item(&mut self, item: &'ast syn::Item) {
        if is_test_item(item) {
            return;
        }
        let name = match item {
            syn::Item::Use(_) => return,
            syn::Item::Const(item) => Some(item.ident.to_string()),
            syn::Item::Enum(item) => Some(item.ident.to_string()),
            syn::Item::Fn(item) => Some(item.sig.ident.to_string()),
            syn::Item::Static(item) => Some(item.ident.to_string()),
            syn::Item::Struct(item) => Some(item.ident.to_string()),
            syn::Item::Trait(item) => Some(item.ident.to_string()),
            syn::Item::Type(item) => Some(item.ident.to_string()),
            syn::Item::Impl(item) => match &*item.self_ty {
                syn::Type::Path(ty) => ty.path.segments.last().map(|s| s.ident.to_string()),
                _ => None,
            },
            _ => None,
        };
        match name {
            Some(name) => self.within(name, |this| visit::visit_item(this, item)),
            None => visit::visit_item(self, item),
        }
    }

    fn visit_impl_item(&mut self, item: &'ast syn::ImplItem) {
        if is_test_impl_item(item) {
            return;
        }
        match item {
            syn::ImplItem::Fn(function) => self.within(function.sig.ident.to_string(), |this| {
                visit::visit_impl_item(this, item)
            }),
            _ => visit::visit_impl_item(self, item),
        }
    }

    fn visit_trait_item_fn(&mut self, item: &'ast syn::TraitItemFn) {
        self.within(item.sig.ident.to_string(), |this| {
            visit::visit_trait_item_fn(this, item)
        });
    }

    fn visit_path(&mut self, path: &'ast syn::Path) {
        for segment in &path.segments {
            let name = segment.ident.to_string();
            let name = match self.aliases.get(&name) {
                Some(envelope) => envelope.clone(),
                None if self.envelopes.contains(&name) => name,
                None => continue,
            };
            let item = self.items.join("::");
            if self.seen.insert((item.clone(), name.clone())) {
                self.uses.push(EnvelopeUse {
                    line: segment.ident.span().start().line,
                    item,
                    envelope: name,
                });
            }
        }
        visit::visit_path(self, path);
    }

    fn visit_macro(&mut self, mac: &'ast syn::Macro) {
        for expr in macro_expressions(mac) {
            self.visit_expr(&expr);
        }
        visit::visit_macro(self, mac);
    }
}

/// Collects the names a file's imports rename envelopes to, wherever the import sits.
struct EnvelopeAliases<'a> {
    envelopes: &'a BTreeSet<String>,
    aliases: BTreeMap<String, String>,
}

impl<'ast> Visit<'ast> for EnvelopeAliases<'_> {
    fn visit_use_rename(&mut self, rename: &'ast syn::UseRename) {
        let envelope = rename.ident.to_string();
        if self.envelopes.contains(&envelope) {
            self.aliases.insert(rename.rename.to_string(), envelope);
        }
    }
}
