//! Source contract that the top-level modules of `core`, and the modules inside `model`, keep
//! their declared order: a module's production code imports only modules in strictly lower rows.
//! Test code is exempt, except under `inference/` and `model/engine/`, which must stay movable
//! into their own crates and so keep the order in their tests too. Test-only modules take a row
//! like any other, so those tests can't reach shared test support placed above them. An import
//! through a name that `lib.rs` or `model/mod.rs` re-exports counts against the module that holds
//! the item.

use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::Path,
};

use proc_macro2::{TokenStream, TokenTree};
use syn::visit::{self, Visit};

use crate::source_scan::{
    is_test_file, is_test_impl_item, is_test_item, relative_path, source_files, source_root,
    test_gated_modules,
};

/// Top-level module rows, lowest first.
const TOP_LEVEL_ROWS: &[&[&str]] = &[
    &[
        "logging",
        "metrics",
        "secret_generator",
        "management_logs",
        "workload_storage",
        "workload_metrics",
    ],
    &["inference"],
    &["capacity"],
    &["hardware", "dispatch", "deployment_logs", "telemetry"],
    &["serving_state"],
    &["route_manager"],
    &["model", "application"],
    &["router", "scheduler"],
    &[
        "diagnostic",
        "metric_stream",
        "machine_recommendation",
        "sizing_fit",
    ],
    &["resource_watch", "server"],
    &["composition", "development", "testing", "test_support"],
];

/// Rows inside `model`, one module per row, lowest first.
const MODEL_ROWS: &[&[&str]] = &[
    &["domain"],
    &["current_state"],
    &["upstream"],
    &["engine"],
    &["selection"],
    &["resolution"],
    &["memory_parameter_fit"],
    &["sizing_scenario"],
    &["advisory"],
    &["placement_preview"],
    &["compatibility"],
    &["recommendation"],
    &["repository"],
    &["deployment_state"],
    &["realizer"],
    &["owner"],
    &["controller"],
    &["service"],
];

/// Today's upward imports between `model` modules, as (importing file under `core/src`, imported
/// module). Each entry goes away once the move named above it lands, or is kept for the reason it
/// names; never add one.
const MODEL_ALLOWED: &[(&str, &str)] = &[
    // kept while engines stay in this crate: the declaration tests resolve through
    // `model::resolution`
    ("model/engine/basalt/declaration.rs", "resolution"),
    // kept while engines stay in this crate
    ("model/engine/ninfer/declaration.rs", "resolution"),
    // kept while engines stay in this crate
    ("model/engine/strata/declaration.rs", "resolution"),
    // kept while engines stay in this crate
    ("model/engine/vllm/declaration.rs", "resolution"),
    // kept until the shared traits and errors leave `model/controller/`
    ("model/deployment_state.rs", "controller"),
    // kept until the owner's collaborators move out of `model/controller/`
    ("model/owner/logs.rs", "controller"),
    // kept until the owner's collaborators move out of `model/controller/`
    ("model/owner/mod.rs", "controller"),
    // kept until the owner's collaborators move out of `model/controller/`
    ("model/owner/node_targets.rs", "controller"),
    // kept until the owner's collaborators move out of `model/controller/`
    ("model/owner/operations.rs", "controller"),
    // kept until the owner's collaborators move out of `model/controller/`
    ("model/owner/projection.rs", "controller"),
    // kept until the owner's collaborators move out of `model/controller/`
    ("model/owner/remote_status.rs", "controller"),
    // kept until the owner's collaborators move out of `model/controller/`
    ("model/owner/upstream_reconciliation.rs", "controller"),
    // kept until the realizer's collaborators move out of `model/controller/`
    ("model/realizer/launch.rs", "controller"),
    // kept until the realizer's collaborators move out of `model/controller/`
    ("model/realizer/launch_pins.rs", "controller"),
    // kept until the realizer's collaborators move out of `model/controller/`
    ("model/realizer/node_logs.rs", "controller"),
    // kept until the realizer's collaborators move out of `model/controller/`
    ("model/realizer/node_view/mod.rs", "controller"),
    // kept until the realizer's collaborators move out of `model/controller/`
    ("model/realizer/ownership.rs", "controller"),
    // kept until the realizer's collaborators move out of `model/controller/`
    ("model/realizer/preparation.rs", "controller"),
    // kept until the realizer's collaborators move out of `model/controller/`
    ("model/realizer/realization.rs", "controller"),
    // kept until the realizer's collaborators move out of `model/controller/`
    ("model/realizer/reconciliation/crash.rs", "controller"),
    // kept until the realizer's collaborators move out of `model/controller/`
    ("model/realizer/reconciliation/mod.rs", "controller"),
    // kept until the realizer's collaborators move out of `model/controller/`
    ("model/realizer/resource_telemetry.rs", "controller"),
    // kept until the realizer's collaborators move out of `model/controller/`
    ("model/realizer/teardown.rs", "controller"),
];

#[test]
fn top_level_modules_import_only_lower_rows() {
    let src = source_root();
    check_rows(
        "TOP_LEVEL_ROWS",
        "no allow list",
        TOP_LEVEL_ROWS,
        &[],
        &declared_modules(&src.join("lib.rs")),
        &module_imports(&src, 0, &roots(&src)),
    );
}

#[test]
fn model_modules_import_only_lower_rows() {
    let src = source_root();
    check_rows(
        "MODEL_ROWS",
        "MODEL_ALLOWED",
        MODEL_ROWS,
        MODEL_ALLOWED,
        &declared_modules(&src.join("model/mod.rs")),
        &module_imports(&src, 1, &roots(&src)),
    );
}

#[test]
fn production_imports_skip_test_code_and_cover_every_path_form() {
    let source = r#"
use crate::{alpha, beta::inner, gamma::{self, deep::Item}};
use crate::delta as renamed;
use super::sibling::{Thing, other::Deep};
use std::fmt;

fn body() -> crate::epsilon::Kind {
    let _ = crate::zeta::call();
    let _ = super::super::upper::call();
    tracing::info!(value = crate::eta::VALUE, "message");
    let _ = matches!(x, Some(crate::lambda::Kind));
    info!(v = f(super::mu::call()));
    unimplemented!()
}

impl Holder {
    fn method(&self) -> crate::theta::Out { unimplemented!() }

    #[cfg(test)]
    fn only_test(&self) -> crate::hidden_method::Out { unimplemented!() }
}

#[cfg(test)]
use crate::hidden_use::Item;

#[cfg(test)]
mod tests {
    use crate::hidden_mod::Item;
    use super::super::hidden_sibling::Item;
}

mod nested {
    use crate::iota::Item;
    use super::kappa::Item;
}
"#;

    let module = ["model", "controller", "leaf"].map(str::to_string);
    let paths: Vec<String> = crate_imports("sample.rs", &module, source, false)
        .iter()
        .map(|path| path.join("::"))
        .collect();

    assert_eq!(
        paths,
        vec![
            "alpha",
            "beta::inner",
            "gamma",
            "gamma::deep::Item",
            "delta",
            "model::controller::sibling::Thing",
            "model::controller::sibling::other::Deep",
            "epsilon::Kind",
            "zeta::call",
            "model::upper::call",
            "eta::VALUE",
            "lambda::Kind",
            "model::controller::mu::call",
            "theta::Out",
            "iota::Item",
            "model::controller::leaf::kappa::Item",
        ]
    );

    let with_tests: Vec<String> = crate_imports("sample.rs", &module, source, true)
        .iter()
        .map(|path| path.join("::"))
        .filter(|path| path.contains("hidden"))
        .collect();
    assert_eq!(
        with_tests,
        vec![
            "hidden_method::Out",
            "hidden_use::Item",
            "hidden_mod::Item",
            "model::controller::hidden_sibling::Item",
        ]
    );
}

#[test]
fn imports_resolve_through_root_reexports() {
    let lib = r#"
mod inference;
mod model;
mod router;

pub use router::Exported;
pub(crate) use self::router::{Inner as Renamed, nested::{self}};
pub use model::Recommendation;
use dotcore_site::External;

#[cfg(test)]
mod test_support;

fn helper() {}
"#;
    let model = r#"
mod engine;
mod recommendation;

pub use recommendation::Recommendation;
#[cfg(test)]
pub(crate) use recommendation::tests::fixture;
pub(crate) use crate::router::Routed;
use super::inference::Request;

pub fn rules() {}
"#;
    let roots = [
        RootNames::parse("lib.rs", Vec::new(), lib),
        RootNames::parse("model/mod.rs", vec!["model".to_string()], model),
    ];
    let resolve = |path: &str| {
        let segments: Vec<String> = path.split("::").map(str::to_string).collect();
        resolve(&segments, &roots).map(|path| path.join("::"))
    };

    assert_eq!(resolve("router::Item"), Ok("router::Item".to_string()));
    assert_eq!(resolve("Exported"), Ok("router::Exported".to_string()));
    assert_eq!(
        resolve("Renamed::new"),
        Ok("router::Inner::new".to_string())
    );
    assert_eq!(
        resolve("nested::Deep"),
        Ok("router::nested::Deep".to_string())
    );
    assert_eq!(
        resolve("Recommendation"),
        Ok("model::recommendation::Recommendation".to_string())
    );
    assert_eq!(
        resolve("test_support::Fake"),
        Ok("test_support::Fake".to_string())
    );
    assert_eq!(resolve("External"), Ok("External".to_string()));
    assert_eq!(resolve("helper"), Ok("helper".to_string()));
    assert_eq!(
        resolve("model::fixture"),
        Ok("model::recommendation::tests::fixture".to_string())
    );
    assert_eq!(resolve("model::Routed"), Ok("router::Routed".to_string()));
    assert_eq!(
        resolve("model::Request"),
        Ok("inference::Request".to_string())
    );
    assert_eq!(resolve("model::rules"), Ok("model::rules".to_string()));
    assert_eq!(
        resolve("Missing::Item"),
        Err("`crate::Missing` is no module, item or import of lib.rs".to_string())
    );
    assert_eq!(
        resolve("model::Missing"),
        Err("`crate::model::Missing` is no module, item or import of model/mod.rs".to_string())
    );
}

/// One production import: the file, the module that owns it and the module it imports, all at
/// the level being checked.
struct Import {
    file: String,
    importer: String,
    imported: String,
}

/// Fails on modules missing from `rows`, imports that are not into a strictly lower row and are
/// not in `allowed`, and `allowed` entries that no import needs.
fn check_rows(
    rows_name: &str,
    allowed_name: &str,
    rows: &[&[&str]],
    allowed: &[(&str, &str)],
    declared: &[String],
    imports: &[Import],
) {
    let row_of = |module: &str| rows.iter().position(|row| row.contains(&module));

    let unplaced: Vec<&String> = declared
        .iter()
        .filter(|module| row_of(module).is_none())
        .collect();
    assert!(
        unplaced.is_empty(),
        "modules missing from {rows_name} (place each in a row): {unplaced:?}"
    );

    let stale: Vec<&&str> = rows
        .iter()
        .flat_map(|row| row.iter())
        .filter(|module| !declared.iter().any(|name| name == **module))
        .collect();
    assert!(
        stale.is_empty(),
        "{rows_name} names modules that no longer exist (remove them from the rows): {stale:?}"
    );

    let mut problems = Vec::new();
    let mut reported = BTreeSet::new();
    for Import {
        file,
        importer,
        imported,
    } in imports
    {
        let (Some(from), Some(to)) = (row_of(importer), row_of(imported)) else {
            continue;
        };
        if to < from || importer == imported {
            continue;
        }
        reported.insert((file.as_str(), imported.as_str()));
        if !allowed.contains(&(file.as_str(), imported.as_str())) {
            problems.push(format!(
                "{file}: `{importer}` (row {from}) imports `{imported}` (row {to}); a module \
                 imports only strictly lower rows"
            ));
        }
    }
    for (file, module) in allowed {
        if !reported.contains(&(*file, *module)) {
            problems.push(format!(
                "stale allow entry: {file} no longer imports `{module}` against the order; \
                 remove it from {allowed_name}"
            ));
        }
    }

    assert_eq!(problems, Vec::<String>::new());
}

/// Production imports at module `depth` (0 for top-level modules, 1 for the modules inside
/// `model`): each file's owning module at that depth and the module it imports at that depth,
/// after resolving re-exports through `roots`. Fails on a path no root resolves.
fn module_imports(src: &Path, depth: usize, roots: &[RootNames]) -> Vec<Import> {
    let mut found = BTreeSet::new();
    let mut unresolved = BTreeSet::new();
    let gated = test_gated_modules(src);
    for file in source_files(src) {
        let relative = relative_path(src, &file);
        let strict = is_strict_test_scope(&relative);
        if !strict && is_test_file(&relative, &gated) {
            continue;
        }
        let module = module_path(&relative);
        if module.len() <= depth || (depth == 1 && module[0] != "model") {
            continue;
        }
        let source = fs::read_to_string(&file).expect("module source");
        for path in crate_imports(&relative, &module, &source, strict) {
            let path = match resolve(&path, roots) {
                Ok(path) => path,
                Err(problem) => {
                    unresolved.insert(format!("{relative}: {problem}"));
                    continue;
                }
            };
            let imported = match depth {
                0 => path.first(),
                _ => path
                    .first()
                    .filter(|first| *first == "model")
                    .and(path.get(1)),
            };
            if let Some(imported) = imported {
                found.insert((relative.clone(), module[depth].clone(), imported.clone()));
            }
        }
    }
    assert_eq!(
        unresolved,
        BTreeSet::new(),
        "imports the module order can't place: declare the module, or re-export the item by \
         name (no glob) from lib.rs or model/mod.rs"
    );
    found
        .into_iter()
        .map(|(file, importer, imported)| Import {
            file,
            importer,
            imported,
        })
        .collect()
}

/// Module path of a file under `src`, such as `model/engine/mod.rs` -> `["model", "engine"]`.
fn module_path(relative: &str) -> Vec<String> {
    let mut module: Vec<String> = relative
        .trim_end_matches(".rs")
        .split('/')
        .map(str::to_string)
        .collect();
    if module.last().is_some_and(|last| last == "mod") {
        module.pop();
    }
    module
}

/// Names of the modules the file at `path` declares, test-only ones included.
fn declared_modules(path: &Path) -> Vec<String> {
    let source = fs::read_to_string(path).expect("module source");
    let file = syn::parse_file(&source).expect("module file parses");
    file.items
        .iter()
        .filter_map(|item| match item {
            syn::Item::Mod(module) => Some(module.ident.to_string()),
            _ => None,
        })
        .collect()
}

/// The root files whose names an import may go through, outermost first: `lib.rs` and
/// `model/mod.rs`.
fn roots(src: &Path) -> Vec<RootNames> {
    [
        ("lib.rs", Vec::new()),
        ("model/mod.rs", vec!["model".to_string()]),
    ]
    .into_iter()
    .map(|(file, prefix)| {
        let source = fs::read_to_string(src.join(file)).expect("root source");
        RootNames::parse(file, prefix, &source)
    })
    .collect()
}

/// Resolves an import path (after `crate::`) through the roots' imports and re-exports, so it
/// starts with the modules that hold the item. Fails on a name a root neither declares nor
/// imports.
fn resolve(path: &[String], roots: &[RootNames]) -> Result<Vec<String>, String> {
    let mut path = path.to_vec();
    // Bounds a chain of re-exports, which the compiler keeps acyclic.
    'chain: for _ in 0..16 {
        for root in roots {
            let depth = root.prefix.len();
            if path.len() <= depth || !path.starts_with(&root.prefix) {
                continue;
            }
            let name = &path[depth];
            if root.modules.contains(name) {
                continue;
            }
            if let Some(source) = root.imports.get(name) {
                path = source.iter().chain(&path[depth + 1..]).cloned().collect();
                continue 'chain;
            }
            if root.items.contains(name) {
                return Ok(path);
            }
            let scope: Vec<&str> = std::iter::once("crate")
                .chain(path[..=depth].iter().map(String::as_str))
                .collect();
            return Err(format!(
                "`{}` is no module, item or import of {}",
                scope.join("::"),
                root.file
            ));
        }
        return Ok(path);
    }
    panic!("re-export chain of `{}` doesn't end", path.join("::"))
}

/// The names a module root file declares, test-only ones included, so an import through the root
/// resolves to the module that holds the item.
struct RootNames {
    file: String,

    /// Crate path of the root's module: empty for the crate, `model` for `model/mod.rs`.
    prefix: Vec<String>,
    modules: BTreeSet<String>,

    /// Names the root imports or re-exports from the crate, each with the crate path it names.
    imports: BTreeMap<String, Vec<String>>,

    /// Items the root defines, and names it imports from other crates.
    items: BTreeSet<String>,
}

impl RootNames {
    fn parse(file: &str, prefix: Vec<String>, source: &str) -> Self {
        let parsed =
            syn::parse_file(source).unwrap_or_else(|error| panic!("{file} parses: {error}"));
        let mut names = Self {
            file: file.to_string(),
            prefix,
            modules: BTreeSet::new(),
            imports: BTreeMap::new(),
            items: BTreeSet::new(),
        };

        // Modules first, since a relative import starts with one.
        for item in &parsed.items {
            match item {
                syn::Item::Mod(module) => {
                    names.modules.insert(module.ident.to_string());
                }
                syn::Item::Use(_) => {}
                other => names.items.extend(item_name(other)),
            }
        }
        for item in &parsed.items {
            if let syn::Item::Use(item) = item {
                names.record_use_tree(&item.tree, &mut Vec::new());
            }
        }
        names
    }

    fn record_use_tree(&mut self, tree: &syn::UseTree, prefix: &mut Vec<String>) {
        let (name, path) = match tree {
            syn::UseTree::Path(path) => {
                prefix.push(path.ident.to_string());
                self.record_use_tree(&path.tree, prefix);
                prefix.pop();
                return;
            }
            syn::UseTree::Group(group) => {
                for item in &group.items {
                    self.record_use_tree(item, prefix);
                }
                return;
            }
            syn::UseTree::Name(name) if name.ident == "self" => {
                let Some(last) = prefix.last() else { return };
                (last.clone(), prefix.clone())
            }
            syn::UseTree::Name(name) => {
                let ident = name.ident.to_string();
                (ident.clone(), [prefix.as_slice(), &[ident]].concat())
            }
            syn::UseTree::Rename(rename) => (
                rename.rename.to_string(),
                [prefix.as_slice(), &[rename.ident.to_string()]].concat(),
            ),
            // A glob's names are unknown here; an import through one fails as unresolved.
            syn::UseTree::Glob(_) => return,
        };
        match self.crate_path(&path) {
            Some(source) => self.imports.insert(name, source),
            None => self.items.insert(name).then_some(Vec::new()),
        };
    }

    /// The crate path a `use` path in the root names, or none for another crate's.
    fn crate_path(&self, path: &[String]) -> Option<Vec<String>> {
        let first = path.first()?;
        if first == "crate" {
            return Some(path[1..].to_vec());
        }
        if first == "self" {
            return Some([self.prefix.as_slice(), &path[1..]].concat());
        }
        let supers = path
            .iter()
            .take_while(|segment| *segment == "super")
            .count();
        if supers > 0 {
            let kept = self.prefix.len().checked_sub(supers)?;
            return Some([&self.prefix[..kept], &path[supers..]].concat());
        }
        self.modules
            .contains(first)
            .then(|| [self.prefix.as_slice(), path].concat())
    }
}

/// The name an item defines in its module's namespace, if any.
fn item_name(item: &syn::Item) -> Option<String> {
    let ident = match item {
        syn::Item::Const(item) => &item.ident,
        syn::Item::Enum(item) => &item.ident,
        syn::Item::Fn(item) => &item.sig.ident,
        syn::Item::Macro(item) => item.ident.as_ref()?,
        syn::Item::Static(item) => &item.ident,
        syn::Item::Struct(item) => &item.ident,
        syn::Item::Trait(item) => &item.ident,
        syn::Item::Type(item) => &item.ident,
        syn::Item::Union(item) => &item.ident,
        _ => return None,
    };
    Some(ident.to_string())
}

/// Whether the file's test code is checked too: the engine folders.
fn is_strict_test_scope(relative: &str) -> bool {
    relative.starts_with("inference/") || relative.starts_with("model/engine/")
}

/// Paths after `crate::` that `source` references, in `use` statements, inline paths and macro
/// arguments, skipping `#[cfg(test)]` code unless `include_tests`. `module` is the path of the
/// file's module, used to resolve `super::` paths to crate paths. Each path is its segments, so a
/// second-level check can read `path[1]`.
fn crate_imports(
    label: &str,
    module: &[String],
    source: &str,
    include_tests: bool,
) -> Vec<Vec<String>> {
    let file = syn::parse_file(source).unwrap_or_else(|error| panic!("{label} parses: {error}"));
    let mut collector = CrateImports {
        module: module.to_vec(),
        include_tests,
        paths: Vec::new(),
    };
    collector.visit_file(&file);
    collector.paths
}

struct CrateImports {
    module: Vec<String>,
    include_tests: bool,
    paths: Vec<Vec<String>>,
}

impl CrateImports {
    fn record_use_tree(&mut self, tree: &syn::UseTree, prefix: &mut Vec<String>) {
        match tree {
            syn::UseTree::Path(path) => {
                prefix.push(path.ident.to_string());
                self.record_use_tree(&path.tree, prefix);
                prefix.pop();
            }
            syn::UseTree::Group(group) => {
                for item in &group.items {
                    self.record_use_tree(item, prefix);
                }
            }
            syn::UseTree::Name(name) => self.record_leaf(prefix, Some(name.ident.to_string())),
            syn::UseTree::Rename(rename) => {
                self.record_leaf(prefix, Some(rename.ident.to_string()));
            }
            syn::UseTree::Glob(_) => self.record_leaf(prefix, None),
        }
    }

    fn record_leaf(&mut self, prefix: &[String], leaf: Option<String>) {
        let mut path: Vec<String> = prefix.to_vec();
        path.extend(leaf.filter(|leaf| leaf != "self"));
        self.record_path(&path);
    }

    /// Records a `crate::` path, or a `super::` path resolved against the file's module.
    fn record_path(&mut self, segments: &[String]) {
        let supers = segments.iter().take_while(|s| *s == "super").count();
        if segments.first().is_some_and(|first| first == "crate") && segments.len() > 1 {
            self.paths.push(segments[1..].to_vec());
        } else if supers > 0 && supers <= self.module.len() {
            let mut path = self.module[..self.module.len() - supers].to_vec();
            path.extend_from_slice(&segments[supers..]);
            if !path.is_empty() {
                self.paths.push(path);
            }
        }
    }

    /// Records every path in `tokens` that starts with `crate` or `super`, descending into groups.
    fn record_token_paths(&mut self, tokens: TokenStream) {
        let tokens: Vec<TokenTree> = tokens.into_iter().collect();
        let mut position = 0;
        while position < tokens.len() {
            match &tokens[position] {
                TokenTree::Group(group) => {
                    self.record_token_paths(group.stream());
                    position += 1;
                }
                TokenTree::Ident(ident) if ident == "crate" || ident == "super" => {
                    let mut segments = vec![ident.to_string()];
                    position += 1;
                    while let Some(segment) = path_segment_after(&tokens, position) {
                        segments.push(segment);
                        position += 3;
                    }
                    self.record_path(&segments);
                }
                _ => position += 1,
            }
        }
    }
}

impl<'ast> Visit<'ast> for CrateImports {
    fn visit_item(&mut self, item: &'ast syn::Item) {
        if self.include_tests || !is_test_item(item) {
            visit::visit_item(self, item);
        }
    }

    fn visit_impl_item(&mut self, item: &'ast syn::ImplItem) {
        if self.include_tests || !is_test_impl_item(item) {
            visit::visit_impl_item(self, item);
        }
    }

    // `super::` inside an inline module starts from that module.
    fn visit_item_mod(&mut self, item: &'ast syn::ItemMod) {
        self.module.push(item.ident.to_string());
        visit::visit_item_mod(self, item);
        self.module.pop();
    }

    fn visit_item_use(&mut self, item: &'ast syn::ItemUse) {
        self.record_use_tree(&item.tree, &mut Vec::new());
    }

    fn visit_path(&mut self, path: &'ast syn::Path) {
        let segments: Vec<String> = path.segments.iter().map(|s| s.ident.to_string()).collect();
        self.record_path(&segments);
        visit::visit_path(self, path);
    }

    // Macro arguments are unparsed tokens, so walk them for `crate::` and `super::` paths.
    fn visit_macro(&mut self, mac: &'ast syn::Macro) {
        self.record_token_paths(mac.tokens.clone());
        visit::visit_macro(self, mac);
    }
}

/// The identifier of the `:: ident` pair that sits at `position` in `tokens`, if there is one.
fn path_segment_after(tokens: &[TokenTree], position: usize) -> Option<String> {
    match (
        tokens.get(position)?,
        tokens.get(position + 1)?,
        tokens.get(position + 2)?,
    ) {
        (TokenTree::Punct(first), TokenTree::Punct(second), TokenTree::Ident(ident))
            if first.as_char() == ':' && second.as_char() == ':' =>
        {
            Some(ident.to_string())
        }
        _ => None,
    }
}
