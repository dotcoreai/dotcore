//! Shared helpers for the source contract tests that scan `core/src`: walking its files, telling
//! test code apart from production code, reading macro arguments and checking per-file allow
//! lists.
//!
//! Test code is a test support file, a file of a module declared under a plain `#[cfg(test)]`,
//! or an item gated by one.

use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Path, PathBuf},
};

use syn::{parse::Parser, punctuated::Punctuated};

#[test]
fn allow_entries_hold_the_exact_counts() {
    let found = BTreeMap::from([
        (
            "listed.rs".to_string(),
            vec!["listed.rs:4".to_string(), "listed.rs:9".to_string()],
        ),
        (
            "unlisted.rs".to_string(),
            vec!["unlisted.rs:12".to_string()],
        ),
    ]);

    assert_eq!(
        allow_list_problems(&found, &[("listed.rs", 1), ("gone.rs", 2)]),
        vec![
            "listed.rs: 2 found, 1 allowed\n    listed.rs:4\n    listed.rs:9",
            "unlisted.rs: 1 found, 0 allowed\n    unlisted.rs:12",
            "stale allow entry: gone.rs holds 0, not 2; lower or remove its entry",
        ]
    );
    assert_eq!(
        allow_list_problems(&found, &[("listed.rs", 3), ("unlisted.rs", 1)]),
        vec!["stale allow entry: listed.rs holds 2, not 3; lower or remove its entry"]
    );
    assert_eq!(
        allow_list_problems(
            &found,
            &[("listed.rs", 1), ("unlisted.rs", 1), ("listed.rs", 1)]
        ),
        Vec::<String>::new()
    );
}

#[test]
fn test_files_are_support_files_and_files_of_test_gated_modules() {
    let gated = BTreeSet::from(["composition/local_node".to_string(), "proof".to_string()]);

    let test_files: Vec<&str> = [
        "composition/local_node.rs",
        "composition/local_node/helpers.rs",
        "proof/mod.rs",
        "router/tests.rs",
        "model/controller/test_support/fakes.rs",
        "testing.rs",
        "composition/local_node_more.rs",
        "composition/mod.rs",
        "proofs.rs",
    ]
    .into_iter()
    .filter(|relative| is_test_file(relative, &gated))
    .collect();
    assert_eq!(
        test_files,
        vec![
            "composition/local_node.rs",
            "composition/local_node/helpers.rs",
            "proof/mod.rs",
            "router/tests.rs",
            "model/controller/test_support/fakes.rs",
            "testing.rs",
        ]
    );
}

/// Problems with the violations `found` per file, each a location, against the `allowed` count
/// per file, summed when a file has several entries: a file holding more than its count, with
/// every location since any may be the new one, and a count above what its file holds, so each
/// fix lowers its entry.
pub fn allow_list_problems(
    found: &BTreeMap<String, Vec<String>>,
    allowed: &[(&str, usize)],
) -> Vec<String> {
    let mut allowed_counts: BTreeMap<&str, usize> = BTreeMap::new();
    for (file, count) in allowed {
        *allowed_counts.entry(file).or_default() += count;
    }

    let mut problems = Vec::new();
    for (file, locations) in found {
        let allowed = allowed_counts
            .get(file.as_str())
            .copied()
            .unwrap_or_default();
        if locations.len() > allowed {
            problems.push(format!(
                "{file}: {} found, {allowed} allowed\n    {}",
                locations.len(),
                locations.join("\n    ")
            ));
        }
    }
    for (file, count) in allowed_counts {
        let held = found.get(file).map_or(0, Vec::len);
        if held < count {
            problems.push(format!(
                "stale allow entry: {file} holds {held}, not {count}; lower or remove its entry"
            ));
        }
    }
    problems
}

/// The `core` crate's `src` folder.
pub fn source_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("src")
}

/// Every source file under `directory` except `lib.rs`, test files included, sorted.
pub fn source_files(directory: &Path) -> Vec<PathBuf> {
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

/// Path of `file` relative to `src`, with `/` separators.
pub fn relative_path(src: &Path, file: &Path) -> String {
    let relative = file.strip_prefix(src).expect("file under src");
    relative.to_string_lossy().replace('\\', "/")
}

/// Whether the file is test code: a `tests` or `test_support` folder or file, `testing.rs`, or a
/// file of one of the `gated` modules from `test_gated_modules`.
pub fn is_test_file(relative: &str, gated: &BTreeSet<String>) -> bool {
    let mut parts: Vec<&str> = relative.split('/').collect();
    let file = parts.pop().unwrap_or_default();
    let module = relative.trim_end_matches(".rs").trim_end_matches("/mod");
    parts
        .iter()
        .any(|part| matches!(*part, "tests" | "test_support"))
        || matches!(file, "tests.rs" | "test_support.rs" | "testing.rs")
        || gated.iter().any(|gated| {
            module
                .strip_prefix(gated.as_str())
                .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
        })
}

/// Paths under `src` of the modules declared in their own file under a plain `#[cfg(test)]`,
/// such as `composition/local_node`.
pub fn test_gated_modules(src: &Path) -> BTreeSet<String> {
    let mut gated = BTreeSet::new();
    for file in source_files(src).into_iter().chain([src.join("lib.rs")]) {
        let relative = relative_path(src, &file);
        // Where the file's child modules live: its folder for `lib.rs` and `mod.rs`, else a
        // folder named after it.
        let children = match relative.strip_suffix("lib.rs") {
            Some(folder) => folder.to_string(),
            None => match relative.strip_suffix("mod.rs") {
                Some(folder) => folder.to_string(),
                None => format!("{}/", relative.trim_end_matches(".rs")),
            },
        };
        let source = fs::read_to_string(&file).expect("module source");
        let parsed =
            syn::parse_file(&source).unwrap_or_else(|error| panic!("{relative} parses: {error}"));
        for item in &parsed.items {
            if let syn::Item::Mod(module) = item
                && module.content.is_none()
                && is_test_only(&module.attrs)
            {
                gated.insert(format!("{children}{}", module.ident));
            }
        }
    }
    gated
}

/// Whether the item is compiled only in test builds.
pub fn is_test_item(item: &syn::Item) -> bool {
    let attrs = match item {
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
        _ => &[][..],
    };
    is_test_only(attrs)
}

/// Whether the impl item is compiled only in test builds.
pub fn is_test_impl_item(item: &syn::ImplItem) -> bool {
    let attrs = match item {
        syn::ImplItem::Fn(item) => &item.attrs,
        syn::ImplItem::Const(item) => &item.attrs,
        syn::ImplItem::Type(item) => &item.attrs,
        _ => &[][..],
    };
    is_test_only(attrs)
}

/// Whether the attributes carry a plain `#[cfg(test)]`.
pub fn is_test_only(attrs: &[syn::Attribute]) -> bool {
    attrs.iter().any(|attr| {
        attr.path().is_ident("cfg")
            && attr
                .meta
                .require_list()
                .is_ok_and(|list| list.tokens.to_string() == "test")
    })
}

/// The expressions in a macro's arguments, which syn keeps as unparsed tokens: every argument
/// when they parse as a comma-separated list, the guard of `matches!(value, pattern if guard)`,
/// and none otherwise.
pub fn macro_expressions(mac: &syn::Macro) -> Vec<syn::Expr> {
    let parser = Punctuated::<syn::Expr, syn::Token![,]>::parse_terminated;
    if let Ok(arguments) = parser.parse2(mac.tokens.clone()) {
        return arguments.into_iter().collect();
    }
    if mac.path.is_ident("matches")
        && let Ok(Some(guard)) = matches_guard.parse2(mac.tokens.clone())
    {
        return vec![guard];
    }
    Vec::new()
}

/// The guard of a `matches!(expression, pattern if guard)` call, absent without one.
fn matches_guard(input: syn::parse::ParseStream) -> syn::Result<Option<syn::Expr>> {
    input.parse::<syn::Expr>()?;
    input.parse::<syn::Token![,]>()?;
    syn::Pat::parse_multi_with_leading_vert(input)?;
    if input.parse::<Option<syn::Token![if]>>()?.is_none() {
        return Ok(None);
    }
    let guard = input.parse()?;
    input.parse::<Option<syn::Token![,]>>()?;
    Ok(Some(guard))
}
