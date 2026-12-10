//! Source contract that production code in `core` reads proto enum fields through their typed
//! getters, never by comparing the integer with `== X as i32`, `!= X as i32` or an equality
//! assertion on `X as i32`. Test code is exempt.

use std::{collections::BTreeMap, fs};

use syn::{
    spanned::Spanned,
    visit::{self, Visit},
};

use crate::source_scan::{
    allow_list_problems, is_test_file, is_test_impl_item, is_test_item, macro_expressions,
    relative_path, source_files, source_root, test_gated_modules,
};

/// Today's comparisons as (file under `core/src`, how many it holds). Each count is lowered and
/// then its entry removed as the files named above it convert; never add one or raise a count.
const ALLOWED: &[(&str, usize)] = &[
    // removed when the comparisons convert: model owner, realizer and root
    ("model/controller/launch_pins.rs", 2),
    ("model/controller/node_targets.rs", 3),
    ("model/controller/node_view/mod.rs", 2),
    ("model/controller/operations.rs", 1),
    ("model/controller/reconciliation/mod.rs", 2),
    ("model/controller/remote_status.rs", 1),
    ("model/controller/resource_telemetry.rs", 2),
    ("model/controller/state.rs", 3),
    ("model/controller/teardown.rs", 1),
    ("model/controller/upstream.rs", 1),
    ("model/repository.rs", 3),
    ("model/resolution/memory_mode.rs", 1),
    // removed when the comparisons convert: engines basalt, strata and ninfer
    ("model/engine/basalt/declaration.rs", 6),
    ("model/engine/basalt/plan.rs", 1),
    ("model/engine/basalt/realization.rs", 1),
    ("model/engine/basalt/workload.rs", 2),
    ("model/engine/ninfer/declaration.rs", 4),
    ("model/engine/ninfer/plan.rs", 1),
    ("model/engine/ninfer/realization.rs", 1),
    ("model/engine/ninfer/workload.rs", 2),
    ("model/engine/strata/declaration.rs", 5),
    ("model/engine/strata/plan.rs", 1),
    ("model/engine/strata/realization.rs", 1),
    ("model/engine/strata/workload.rs", 2),
    // removed when the comparisons convert: engines vllm, llama_cpp and omlx, and the shared engine files
    ("model/engine/definition.rs", 1),
    ("model/engine/instruction_roles.rs", 2),
    ("model/engine/llama_cpp/declaration.rs", 2),
    ("model/engine/llama_cpp/plan.rs", 2),
    ("model/engine/llama_cpp/workload.rs", 2),
    ("model/engine/omlx/declaration.rs", 4),
    ("model/engine/omlx/plan.rs", 1),
    ("model/engine/omlx/workload.rs", 2),
    ("model/engine/vllm/declaration.rs", 5),
    ("model/engine/vllm/mod.rs", 1),
    ("model/engine/vllm/plan.rs", 1),
    ("model/engine/vllm/realization.rs", 1),
    ("model/engine/vllm/workload.rs", 2),
    // removed when the comparisons convert: application
    ("application/controller/crash.rs", 2),
    ("application/controller/launch.rs", 1),
    ("application/controller/logs.rs", 1),
    ("application/controller/node.rs", 1),
    ("application/controller/owner.rs", 1),
    ("application/controller/reconciliation.rs", 1),
    ("application/controller/remote_status.rs", 1),
    ("application/controller/startup.rs", 1),
    ("application/repository.rs", 2),
    // removed when the comparisons convert: the rest
    ("deployment_logs/client.rs", 2),
    ("diagnostic/site.rs", 2),
    ("inference/openai_compatible_codec.rs", 1),
    ("route_manager/repository.rs", 1),
    ("router/adapters/peer.rs", 1),
    ("router/openai/responses.rs", 2),
    ("scheduler/repository.rs", 1),
    ("telemetry/fit/check.rs", 1),
    ("telemetry/fit/mod.rs", 1),
];

#[test]
fn production_code_never_compares_proto_enums_as_integers() {
    let src = source_root();
    let gated = test_gated_modules(&src);
    let mut found: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for file in source_files(&src) {
        let relative = relative_path(&src, &file);
        if is_test_file(&relative, &gated) {
            continue;
        }
        let source = fs::read_to_string(&file).expect("module source");
        let lines = enum_comparison_lines(&relative, &source);
        if !lines.is_empty() {
            let locations = lines.iter().map(|line| format!("{relative}:{line}"));
            found.insert(relative.clone(), locations.collect());
        }
    }

    let problems = allow_list_problems(&found, ALLOWED);
    assert!(
        problems.is_empty(),
        "proto enum fields compared as integers (`== X as i32`). Read the field through its \
         typed getter (`state.status() == Status::Failed`), or `Status::try_from(state.status)` \
         where an unknown value must be an error or the comparison is against the default \
         variant; `X as i32` only sets a field. A stale entry is lowered or removed from \
         ALLOWED.\n{}",
        problems.join("\n")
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
        vec![3, 4, 5, 6, 7, 8, 9, 13, 14, 15]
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

/// Whether `expr` is `_ as i32` or `Some(_ as i32)`, ignoring parentheses.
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
