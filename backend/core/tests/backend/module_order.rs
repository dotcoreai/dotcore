//! Source contract that the top-level modules of `core`, and the modules inside `model`, keep
//! their declared order: a module's production code imports only modules in strictly lower rows.
//! Test code is exempt, except under `inference/` and `model/engine/`, which must stay movable
//! into their own crates and so keep the order in their tests too.

use std::{
    collections::BTreeSet,
    fs,
    path::{Path, PathBuf},
};

use syn::visit::{self, Visit};

/// Top-level module rows, lowest first. Mirrors the `core` module order in `backend/AGENTS.md`.
const TOP_LEVEL_ROWS: &[&[&str]] = &[
    &[
        "logging",
        "metrics",
        "secret_generator",
        "management_logs",
        "storage",
        "collection_metrics",
    ],
    &["inference"],
    &["hardware", "dispatch", "deployment_logs", "telemetry"],
    &["serving_state"],
    &["route_manager"],
    &["model", "application"],
    &["router", "scheduler"],
    &["node_memory", "diagnostic", "metric_stream"],
    &["resource_watch", "server"],
    &["composition", "development", "testing"],
];

/// Today's upward imports as (importing file under `core/src`, imported module). Each entry is
/// removed by the increment named above it; never add one.
const TOP_LEVEL_ALLOWED: &[(&str, &str)] = &[
    // removed by 02.20
    ("application/controller/node.rs", "model"),
    // removed by 02.21
    ("model/recommendation/machine.rs", "application"),
    // removed by 02.22
    ("model/controller/reconciliation/crash.rs", "diagnostic"),
    // removed by 02.31
    ("model/placement_preview.rs", "node_memory"),
    // removed by 02.23
    ("inference/simulated.rs", "model"),
    // removed by 02.18
    ("route_manager/service.rs", "application"),
    // removed by 02.19
    ("route_manager/projection.rs", "model"),
    // removed by 02.15
    ("route_manager/projection.rs", "scheduler"),
    // removed by 02.15
    ("router/hold.rs", "scheduler"),
    // removed by 02.15
    ("router/http/connection.rs", "scheduler"),
    // removed by 02.15
    ("router/selection.rs", "scheduler"),
    // removed by 02.14
    ("scheduler/decision.rs", "router"),
    // removed by 02.14
    ("scheduler/idle.rs", "router"),
    // removed by 02.14
    ("scheduler/service.rs", "router"),
    // removed by 02.14
    ("scheduler/swap/queue.rs", "router"),
    // removed by 02.27
    ("telemetry/fit/mod.rs", "model"),
    // removed by 02.15
    ("router/openai/chat.rs", "scheduler"),
];

/// Rows inside `model`, one module per row, lowest first. Mirrors the `model` order in
/// `backend/AGENTS.md`.
const MODEL_ROWS: &[&[&str]] = &[
    &["domain"],
    &["state"],
    &["upstream"],
    &["resolved"],
    &["engine_pin"],
    &["engine"],
    &["selection"],
    &["memory_mode"],
    &["resolution"],
    &["memory_parameter_fit"],
    &["sizing_scenario"],
    &["advisory"],
    &["placement_preview"],
    &["compatibility"],
    &["recommendation"],
    &["repository"],
    &["controller"],
    &["service"],
];

/// Today's upward imports between `model` modules, in the same form as `TOP_LEVEL_ALLOWED`. Each
/// entry is removed by the increment named above it, or kept for the reason it names; never add
/// one.
const MODEL_ALLOWED: &[(&str, &str)] = &[
    // removed by 02.24 (B1)
    ("model/resolved.rs", "engine"),
    // removed by 02.24 (B1)
    ("model/resolved.rs", "engine_pin"),
    // removed by 02.23 (B2)
    ("model/resolved.rs", "memory_mode"),
    // removed by 02.23 (B2)
    ("model/engine/basalt/plan.rs", "memory_mode"),
    // removed by 02.23 (B2)
    ("model/engine/llama_cpp/plan.rs", "memory_mode"),
    // removed by 02.23 (B2)
    ("model/engine/llama_cpp/readiness.rs", "memory_mode"),
    // removed by 02.23 (B2)
    ("model/engine/ninfer/plan.rs", "memory_mode"),
    // removed by 02.23 (B2)
    ("model/engine/strata/plan.rs", "memory_mode"),
    // removed by 02.23 (B2)
    ("model/engine/vllm/plan.rs", "memory_mode"),
    // removed by 02.23 (B2): the declaration tests import `MemoryMode`
    ("model/engine/basalt/declaration.rs", "memory_mode"),
    // removed by 02.23 (B2)
    ("model/engine/strata/declaration.rs", "memory_mode"),
    // removed by 02.23 (B2)
    ("model/engine/vllm/declaration.rs", "memory_mode"),
    // kept unless the crate split gate (06.01) picks a crate: the declaration tests resolve
    // through `model::resolution`
    ("model/engine/basalt/declaration.rs", "resolution"),
    // kept unless the crate split gate (06.01) picks a crate
    ("model/engine/ninfer/declaration.rs", "resolution"),
    // kept unless the crate split gate (06.01) picks a crate
    ("model/engine/strata/declaration.rs", "resolution"),
    // kept unless the crate split gate (06.01) picks a crate
    ("model/engine/vllm/declaration.rs", "resolution"),
    // removed by 02.04c (B3)
    ("model/memory_mode.rs", "resolution"),
    // removed by 02.25 (B5)
    ("model/controller/remote_status.rs", "service"),
    // removed by 02.25 (B5)
    ("model/compatibility.rs", "service"),
    // removed by 02.25 (B5)
    ("model/placement_preview.rs", "service"),
];

#[test]
fn top_level_modules_import_only_lower_rows() {
    let src = source_root();
    check_rows(
        "TOP_LEVEL_ROWS",
        "TOP_LEVEL_ALLOWED",
        TOP_LEVEL_ROWS,
        TOP_LEVEL_ALLOWED,
        &declared_modules(&src.join("lib.rs")),
        &module_imports(&src, 0),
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
        &module_imports(&src, 1),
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
}

mod nested {
    use crate::iota::Item;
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
            "theta::Out",
            "iota::Item",
        ]
    );

    let with_tests: Vec<String> = crate_imports("sample.rs", &module, source, true)
        .iter()
        .map(|path| path.join("::"))
        .filter(|path| path.starts_with("hidden"))
        .collect();
    assert_eq!(
        with_tests,
        vec!["hidden_method::Out", "hidden_use::Item", "hidden_mod::Item"]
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
        "modules missing from {rows_name} (place each in a row, and in the order in \
         backend/AGENTS.md): {unplaced:?}"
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

fn source_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("src")
}

/// Production imports at module `depth` (0 for top-level modules, 1 for the modules inside
/// `model`): each file's owning module at that depth and the module it imports at that depth.
fn module_imports(src: &Path, depth: usize) -> Vec<Import> {
    let mut found = BTreeSet::new();
    for file in source_files(src) {
        let relative = file.strip_prefix(src).expect("file under src");
        let relative = relative.to_string_lossy().replace('\\', "/");
        let strict = is_strict_test_scope(&relative);
        if !strict && is_test_file(&relative) {
            continue;
        }
        let module = module_path(&relative);
        if module.len() <= depth || (depth == 1 && module[0] != "model") {
            continue;
        }
        let source = fs::read_to_string(&file).expect("module source");
        for path in crate_imports(&relative, &module, &source, strict) {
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

/// Names of the modules the file at `path` declares outside test builds.
fn declared_modules(path: &Path) -> Vec<String> {
    let source = fs::read_to_string(path).expect("module source");
    let file = syn::parse_file(&source).expect("module file parses");
    file.items
        .iter()
        .filter_map(|item| match item {
            syn::Item::Mod(module) if !is_test_only(&module.attrs) => {
                Some(module.ident.to_string())
            }
            _ => None,
        })
        .collect()
}

/// Every source file under `src` except `lib.rs`, test files included.
fn source_files(directory: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    for entry in fs::read_dir(directory).expect("source directory entries") {
        let path = entry.expect("source entry").path();
        let name = path
            .file_name()
            .and_then(|name| name.to_str())
            .expect("utf-8 file name")
            .to_string();
        if path.is_dir() {
            found.extend(source_files(&path));
        } else if name.ends_with(".rs") && name != "lib.rs" {
            found.push(path);
        }
    }
    found.sort();
    found
}

/// Whether the file is test support: a `tests` or `test_support` folder or file, or `testing.rs`.
fn is_test_file(relative: &str) -> bool {
    let mut parts: Vec<&str> = relative.split('/').collect();
    let file = parts.pop().unwrap_or_default();
    parts
        .iter()
        .any(|part| matches!(*part, "tests" | "test_support"))
        || matches!(file, "tests.rs" | "test_support.rs" | "testing.rs")
}

/// Whether the file's test code is checked too: the engine folders.
fn is_strict_test_scope(relative: &str) -> bool {
    relative.starts_with("inference/") || relative.starts_with("model/engine/")
}

/// Paths after `crate::` that `source` references, in `use` statements, inline paths and macro
/// arguments, skipping `#[cfg(test)]` code unless `include_tests`. `module` is the path of the
/// file's module, used to resolve `super::` paths to crate paths. Each path is its segments, so a second-level check
/// can read `path[1]`.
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
}

impl<'ast> Visit<'ast> for CrateImports {
    fn visit_item(&mut self, item: &'ast syn::Item) {
        if self.include_tests || !is_test_only(item_attrs(item)) {
            visit::visit_item(self, item);
        }
    }

    fn visit_impl_item(&mut self, item: &'ast syn::ImplItem) {
        let attrs = match item {
            syn::ImplItem::Fn(item) => &item.attrs,
            syn::ImplItem::Const(item) => &item.attrs,
            syn::ImplItem::Type(item) => &item.attrs,
            _ => &[][..],
        };
        if self.include_tests || !is_test_only(attrs) {
            visit::visit_impl_item(self, item);
        }
    }

    fn visit_item_use(&mut self, item: &'ast syn::ItemUse) {
        self.record_use_tree(&item.tree, &mut Vec::new());
    }

    fn visit_path(&mut self, path: &'ast syn::Path) {
        let segments: Vec<String> = path.segments.iter().map(|s| s.ident.to_string()).collect();
        self.record_path(&segments);
        visit::visit_path(self, path);
    }

    // Macro arguments are unparsed tokens, so scan their text for `crate :: a :: b`.
    fn visit_macro(&mut self, mac: &'ast syn::Macro) {
        let tokens = mac.tokens.to_string();
        let words: Vec<&str> = tokens.split_whitespace().collect();
        for (start, word) in words.iter().enumerate() {
            if *word != "crate" {
                continue;
            }
            let mut path = Vec::new();
            let mut position = start + 1;
            while words.get(position) == Some(&"::") {
                let Some(segment) = words.get(position + 1) else {
                    break;
                };
                path.push(segment.trim_matches(|c: char| !c.is_alphanumeric() && c != '_'));
                position += 2;
            }
            if !path.is_empty() {
                self.paths
                    .push(path.into_iter().map(str::to_string).collect());
            }
        }
        visit::visit_macro(self, mac);
    }
}

fn item_attrs(item: &syn::Item) -> &[syn::Attribute] {
    match item {
        syn::Item::Const(item) => &item.attrs,
        syn::Item::Enum(item) => &item.attrs,
        syn::Item::Fn(item) => &item.attrs,
        syn::Item::Impl(item) => &item.attrs,
        syn::Item::Macro(item) => &item.attrs,
        syn::Item::Mod(item) => &item.attrs,
        syn::Item::Static(item) => &item.attrs,
        syn::Item::Struct(item) => &item.attrs,
        syn::Item::Trait(item) => &item.attrs,
        syn::Item::Type(item) => &item.attrs,
        syn::Item::Use(item) => &item.attrs,
        _ => &[],
    }
}

/// Whether the attributes carry a plain `#[cfg(test)]`.
fn is_test_only(attrs: &[syn::Attribute]) -> bool {
    attrs.iter().any(|attr| {
        attr.path().is_ident("cfg")
            && attr
                .meta
                .require_list()
                .is_ok_and(|list| list.tokens.to_string() == "test")
    })
}
