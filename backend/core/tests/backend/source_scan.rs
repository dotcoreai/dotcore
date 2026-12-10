//! Shared helpers for the source contract tests that scan `core/src`: walking its files and telling
//! test code apart from production code.
//!
//! Test code is a test support file, or an item gated by a plain `#[cfg(test)]`.

use std::{
    fs,
    path::{Path, PathBuf},
};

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

/// Whether the file is test support: a `tests` or `test_support` folder or file, or `testing.rs`.
pub fn is_test_file(relative: &str) -> bool {
    let mut parts: Vec<&str> = relative.split('/').collect();
    let file = parts.pop().unwrap_or_default();
    parts
        .iter()
        .any(|part| matches!(*part, "tests" | "test_support"))
        || matches!(file, "tests.rs" | "test_support.rs" | "testing.rs")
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
