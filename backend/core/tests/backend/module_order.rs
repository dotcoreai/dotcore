//! Source contract that the top-level modules of `core` keep their declared order: a module's
//! production code imports only modules in strictly lower rows. Test code is exempt.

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
    // removed by 02.09
    ("model/engine/loopback_http.rs", "router"),
    // removed by 02.09
    ("model/engine/openai_compatible_transport.rs", "router"),
    // removed by 02.09
    ("model/engine/system_one_transport.rs", "router"),
    // removed by 02.05
    ("model/engine/thinking.rs", "router"),
    // removed by 02.23
    ("inference/simulated.rs", "model"),
    // removed by 02.18
    ("route_manager/service.rs", "application"),
    // removed by 02.19 and 02.13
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

#[test]
fn top_level_modules_import_only_lower_rows() {
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");

    let mut declared = declared_modules(&src);
    declared.sort();
    let unplaced: Vec<&String> = declared
        .iter()
        .filter(|module| top_level_row(module).is_none())
        .collect();
    assert!(
        unplaced.is_empty(),
        "modules missing from TOP_LEVEL_ROWS (place each in a row, and in the order in \
         backend/AGENTS.md): {unplaced:?}"
    );

    let mut found = BTreeSet::new();
    for file in production_files(&src) {
        let relative = file.strip_prefix(&src).expect("file under src");
        let relative = relative.to_string_lossy().replace('\\', "/");
        let importer = relative
            .split(['/', '.'])
            .next()
            .expect("file name")
            .to_string();
        let source = fs::read_to_string(&file).expect("module source");
        for path in crate_imports(&relative, &source) {
            found.insert((relative.clone(), importer.clone(), path[0].clone()));
        }
    }

    let mut problems = Vec::new();
    let mut reported = BTreeSet::new();
    for (file, importer, imported) in &found {
        let (Some(from), Some(to)) = (top_level_row(importer), top_level_row(imported)) else {
            continue;
        };
        if to < from || importer == imported {
            continue;
        }
        reported.insert((file.as_str(), imported.as_str()));
        if !TOP_LEVEL_ALLOWED.contains(&(file.as_str(), imported.as_str())) {
            problems.push(format!(
                "{file}: `{importer}` (row {from}) imports `{imported}` (row {to}); a module \
                 imports only strictly lower rows"
            ));
        }
    }
    for (file, module) in TOP_LEVEL_ALLOWED {
        if !reported.contains(&(*file, *module)) {
            problems.push(format!(
                "stale allow entry: {file} no longer imports `{module}` against the order; \
                 remove it from TOP_LEVEL_ALLOWED"
            ));
        }
    }

    assert_eq!(problems, Vec::<String>::new());
}

#[test]
fn production_imports_skip_test_code_and_cover_every_path_form() {
    let source = r#"
use crate::{alpha, beta::inner, gamma::{self, deep::Item}};
use crate::delta as renamed;
use std::fmt;

fn body() -> crate::epsilon::Kind {
    let _ = crate::zeta::call();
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

    let paths: Vec<String> = crate_imports("sample.rs", source)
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
            "epsilon::Kind",
            "zeta::call",
            "eta::VALUE",
            "theta::Out",
            "iota::Item",
        ]
    );
}

/// Row of a top-level module, lowest first.
fn top_level_row(module: &str) -> Option<usize> {
    TOP_LEVEL_ROWS.iter().position(|row| row.contains(&module))
}

/// Names of the modules `lib.rs` declares outside test builds.
fn declared_modules(src: &Path) -> Vec<String> {
    let source = fs::read_to_string(src.join("lib.rs")).expect("lib.rs source");
    let file = syn::parse_file(&source).expect("lib.rs parses");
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

/// Every production source file under `src` except `lib.rs`: test files, `test_support` and
/// `tests` folders and `testing.rs` are left out.
fn production_files(directory: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    for entry in fs::read_dir(directory).expect("source directory entries") {
        let path = entry.expect("source entry").path();
        let name = path
            .file_name()
            .and_then(|name| name.to_str())
            .expect("utf-8 file name")
            .to_string();
        if path.is_dir() {
            if !matches!(name.as_str(), "tests" | "test_support") {
                found.extend(production_files(&path));
            }
        } else if name.ends_with(".rs")
            && !matches!(
                name.as_str(),
                "lib.rs" | "tests.rs" | "test_support.rs" | "testing.rs"
            )
        {
            found.push(path);
        }
    }
    found.sort();
    found
}

/// Paths after `crate::` that `source` references outside `#[cfg(test)]` code, in `use`
/// statements, inline paths and macro arguments. Each path is its segments, so a second-level
/// check can read `path[1]`.
fn crate_imports(label: &str, source: &str) -> Vec<Vec<String>> {
    let file = syn::parse_file(source).unwrap_or_else(|error| panic!("{label} parses: {error}"));
    let mut collector = CrateImports::default();
    collector.visit_file(&file);
    collector.paths
}

#[derive(Default)]
struct CrateImports {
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
        if path.first().is_some_and(|first| first == "crate") && path.len() > 1 {
            self.paths.push(path[1..].to_vec());
        }
    }
}

impl<'ast> Visit<'ast> for CrateImports {
    fn visit_item(&mut self, item: &'ast syn::Item) {
        if !is_test_only(item_attrs(item)) {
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
        if !is_test_only(attrs) {
            visit::visit_impl_item(self, item);
        }
    }

    fn visit_item_use(&mut self, item: &'ast syn::ItemUse) {
        self.record_use_tree(&item.tree, &mut Vec::new());
    }

    fn visit_path(&mut self, path: &'ast syn::Path) {
        let segments: Vec<String> = path.segments.iter().map(|s| s.ident.to_string()).collect();
        if segments.first().is_some_and(|first| first == "crate") && segments.len() > 1 {
            self.paths.push(segments[1..].to_vec());
        }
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
