//! Source contract that production code in `core` reads proto enum fields through their typed
//! getters, never by comparing the integer with `== X as i32`, `!= X as i32`, `== [X as i32]` or an
//! equality assertion on `X as i32`. Test code is exempt.
//!
//! The scan has limits. A macro body is read only when it parses as a comma-separated expression
//! list, so `select!` arms and most logging macros are not scanned. Casts are found alone, in
//! `Some`, and as elements of an array or a reference to one.

use std::fs;

use syn::{
    spanned::Spanned,
    visit::{self, Visit},
};

use crate::source_scan::{
    is_test_file, is_test_impl_item, is_test_item, macro_expressions, relative_path, source_files,
    source_root, test_gated_modules,
};

#[test]
fn production_code_never_compares_proto_enums_as_integers() {
    let src = source_root();
    let gated = test_gated_modules(&src);
    let mut found = Vec::new();
    for file in source_files(&src) {
        let relative = relative_path(&src, &file);
        if is_test_file(&relative, &gated) {
            continue;
        }
        let source = fs::read_to_string(&file).expect("module source");
        for line in enum_comparison_lines(&relative, &source) {
            found.push(format!("{relative}:{line}"));
        }
    }

    assert!(
        found.is_empty(),
        "proto enum fields compared as integers (`== X as i32`). Read the field through its \
         typed getter (`state.status() == Status::Failed`), or `Status::try_from(state.status)` \
         where an unknown value must be an error or the comparison is against the default \
         variant; `X as i32` only sets a field.\n{}",
        found.join("\n")
    );
}

#[test]
fn enum_comparisons_are_found_in_production_code_only() {
    let source = r#"
fn body(state: &State, range: &Range, engine: &Engine) -> bool {
    let _ = state.status == Status::Failed as i32;
    let _ = Status::Ready as i32 != state.status;
    let _ = (state.status) == (Failed as i32);
    let _ = range.pool == Some(MemoryPool::Host as i32);
    let _ = matches!(range.kind(), Kind::Unsigned if range.pool == Some(MemoryPool::Host as i32));
    assert!(state.status != Status::Unknown as i32);
    let _ = engine.kind() as i32 == state.engine_kind;
    let _ = state.status() == Status::Failed;
    let _ = state.status as i64 == 4;
    state.status = Status::Failed as i32;
    assert_eq!(state.status, Status::Failed as i32);
    debug_assert_ne!(Some(Pool::Host as i32), range.pool, "message");
    std::assert_eq!(state.status, Status::Ready as i32);
    assert_eq!(state.status(), Status::Failed);
    let _ = caps.shapes == [Shape::One as i32];
    let _ = &[Shape::One as i32] != caps.shapes.as_slice();
    assert_eq!(caps.shapes, [Shape::One as i32]);
    let _ = caps.shapes.iter().eq([Shape::One]);
    true
}

impl Holder {
    #[cfg(test)]
    fn only_test(&self) -> bool { self.status == Status::Failed as i32 }
}

#[cfg(test)]
mod tests {
    fn check(state: &State) -> bool { state.status == Status::Failed as i32 }
}
"#;

    assert_eq!(
        enum_comparison_lines("sample.rs", source),
        vec![3, 4, 5, 6, 7, 8, 9, 13, 14, 15, 17, 18, 19]
    );
}

/// Lines of the `==` and `!=` comparisons, and of the equality assertions, in the production code
/// of `source` where either operand is cast to `i32`, alone or wrapped in `Some`. Only proto enums
/// are cast to `i32` for a comparison in `core`, so the cast marks one.
fn enum_comparison_lines(label: &str, source: &str) -> Vec<usize> {
    let file = syn::parse_file(source).unwrap_or_else(|error| panic!("{label} parses: {error}"));
    let mut collector = EnumComparisons { lines: Vec::new() };
    collector.visit_file(&file);
    collector.lines.sort_unstable();
    collector.lines
}

struct EnumComparisons {
    lines: Vec<usize>,
}

impl<'ast> Visit<'ast> for EnumComparisons {
    fn visit_item(&mut self, item: &'ast syn::Item) {
        if !is_test_item(item) {
            visit::visit_item(self, item);
        }
    }

    fn visit_impl_item(&mut self, item: &'ast syn::ImplItem) {
        if !is_test_impl_item(item) {
            visit::visit_impl_item(self, item);
        }
    }

    fn visit_expr_binary(&mut self, expr: &'ast syn::ExprBinary) {
        if matches!(expr.op, syn::BinOp::Eq(_) | syn::BinOp::Ne(_))
            && (is_i32_cast(&expr.left) || is_i32_cast(&expr.right))
        {
            self.lines.push(expr.op.span().start().line);
        }
        visit::visit_expr_binary(self, expr);
    }

    fn visit_macro(&mut self, mac: &'ast syn::Macro) {
        let expressions = macro_expressions(mac);
        let is_equality_assertion = mac.path.segments.last().is_some_and(|last| {
            matches!(
                last.ident.to_string().as_str(),
                "assert_eq" | "assert_ne" | "debug_assert_eq" | "debug_assert_ne"
            )
        });
        if is_equality_assertion && expressions.iter().take(2).any(is_i32_cast) {
            self.lines.push(mac.path.span().start().line);
        }
        for expr in expressions {
            self.visit_expr(&expr);
        }
        visit::visit_macro(self, mac);
    }
}

/// Whether `expr` is `_ as i32`, `Some(_ as i32)`, or an array or `&` reference holding such a
/// cast, ignoring parentheses.
fn is_i32_cast(expr: &syn::Expr) -> bool {
    match unparen(expr) {
        syn::Expr::Cast(cast) => {
            matches!(&*cast.ty, syn::Type::Path(ty) if ty.path.is_ident("i32"))
        }
        syn::Expr::Call(call) => {
            matches!(&*call.func, syn::Expr::Path(func) if func.path.is_ident("Some"))
                && call.args.len() == 1
                && is_i32_cast(&call.args[0])
        }
        syn::Expr::Array(array) => array.elems.iter().any(is_i32_cast),
        syn::Expr::Reference(reference) => is_i32_cast(&reference.expr),
        _ => false,
    }
}

fn unparen(expr: &syn::Expr) -> &syn::Expr {
    match expr {
        syn::Expr::Paren(inner) => unparen(&inner.expr),
        syn::Expr::Group(inner) => unparen(&inner.expr),
        other => other,
    }
}
