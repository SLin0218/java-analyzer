//! Local scope collection (locals, parameters, `var` inference, enhanced `for`, lambdas)
//! and Java expression type evaluator (chained calls, generics, static access, casts, arrays).

use crate::types::{
    collect_class_members, find_enclosing_class, resolve_type_name, resolve_type_ref,
    substitute_type, TypeSubst,
};
use ja_bytecode::TypeRef;
use ja_index::WorkspaceIndex;
use ja_syntax::{parse_java, parse_type_ref_from_node, ClassStub, FileStub};
use ja_vfs::{LineCol, LineIndex, TextRange};
use std::collections::HashMap;
use tree_sitter::{Node, Tree};

#[derive(Debug, Clone)]
pub struct LocalVar {
    pub name: String,
    pub ty: TypeRef,
    pub range: TextRange,
    pub is_param: bool,
}

#[derive(Debug, Clone)]
pub struct ScopeContext<'a> {
    pub file: &'a FileStub,
    pub enclosing_class: Option<&'a ClassStub>,
    pub locals: Vec<LocalVar>,
}

/// Build the lexical scope visible at `byte_offset` inside `src` / `tree`.
pub fn build_scope_at<'a>(
    index: &WorkspaceIndex,
    file: &'a FileStub,
    src: &str,
    tree: &Tree,
    byte_offset: usize,
) -> ScopeContext<'a> {
    let line_idx = LineIndex::new(src);
    let pos = line_idx.byte_to_line_col(src, byte_offset);
    let enclosing_class = find_enclosing_class(file, pos);

    let mut ctx = ScopeContext {
        file,
        enclosing_class,
        locals: Vec::new(),
    };

    let root = tree.root_node();
    let target_byte = byte_offset.min(src.len().saturating_sub(1));
    let mut node_opt = root.descendant_for_byte_range(target_byte, target_byte);

    // Walk up from cursor to enclosing method/constructor/initializer collecting scopes from outermost to innermost
    let mut chain = Vec::new();
    while let Some(n) = node_opt {
        chain.push(n);
        if matches!(
            n.kind(),
            "method_declaration"
                | "constructor_declaration"
                | "compact_constructor_declaration"
                | "static_initializer"
                | "block"
        ) && n.parent().is_some_and(|p| p.kind() == "class_body")
        {
            break;
        }
        node_opt = n.parent();
    }
    chain.reverse();

    for ancestor in chain {
        match ancestor.kind() {
            "method_declaration" | "constructor_declaration" => {
                if let Some(params) = ancestor.child_by_field_name("parameters") {
                    collect_formal_params(index, &mut ctx, params, src, &line_idx);
                }
            }
            "lambda_expression" => {
                collect_lambda_params(index, &mut ctx, ancestor, src, &line_idx);
            }
            "enhanced_for_statement" => {
                collect_enhanced_for_var(index, &mut ctx, ancestor, src, &line_idx);
            }
            "catch_clause" => {
                if let Some(param) = ancestor.child_by_field_name("parameter") {
                    collect_catch_param(index, &mut ctx, param, src, &line_idx);
                }
            }
            "for_statement" => {
                if let Some(init) = ancestor.child_by_field_name("init") {
                    if init.kind() == "local_variable_declaration" {
                        collect_local_decl(index, &mut ctx, init, src, &line_idx);
                    }
                }
            }
            "try_with_resources_statement" => {
                if let Some(res) = ancestor.child_by_field_name("resources") {
                    let mut c = res.walk();
                    for r in res.children(&mut c) {
                        if r.kind() == "resource" {
                            collect_resource_var(index, &mut ctx, r, src, &line_idx);
                        }
                    }
                }
            }
            "if_statement" => {
                if let Some(cond) = ancestor.child_by_field_name("condition") {
                    collect_instanceof_pattern_vars(index, &mut ctx, cond, src, &line_idx);
                }
            }
            "block" | "switch_block_statement_group" => {
                let mut c = ancestor.walk();
                for stmt in ancestor.children(&mut c) {
                    if stmt.start_byte() >= byte_offset {
                        break;
                    }
                    if stmt.kind() == "local_variable_declaration" {
                        collect_local_decl(index, &mut ctx, stmt, src, &line_idx);
                    }
                }
            }
            _ => {}
        }
    }

    ctx
}

fn node_text<'a>(n: Node<'_>, src: &'a str) -> &'a str {
    n.utf8_text(src.as_bytes()).unwrap_or("")
}

fn node_range(n: Node<'_>, src: &str, idx: &LineIndex) -> TextRange {
    TextRange {
        start: idx.byte_to_line_col(src, n.start_byte()),
        end: idx.byte_to_line_col(src, n.end_byte()),
    }
}

fn collect_formal_params(
    index: &WorkspaceIndex,
    ctx: &mut ScopeContext<'_>,
    params: Node<'_>,
    src: &str,
    idx: &LineIndex,
) {
    let mut c = params.walk();
    for ch in params.children(&mut c) {
        if ch.kind() == "formal_parameter" {
            let raw_ty = ch
                .child_by_field_name("type")
                .map(|t| parse_type_ref_from_node(t, src))
                .unwrap_or_else(TypeRef::object);
            let ty = resolve_type_ref(index, Some(ctx.file), ctx.enclosing_class, &raw_ty);
            if let Some(name_node) = ch.child_by_field_name("name") {
                ctx.locals.push(LocalVar {
                    name: node_text(name_node, src).to_string(),
                    ty,
                    range: node_range(name_node, src, idx),
                    is_param: true,
                });
            }
        } else if ch.kind() == "spread_parameter" {
            let mut base_ty = TypeRef::object();
            let mut name_node_opt = None;
            let mut sc = ch.walk();
            for sub in ch.children(&mut sc) {
                if sub.kind() == "variable_declarator" {
                    name_node_opt = sub.child_by_field_name("name");
                } else if sub.kind().ends_with("type") || sub.kind().contains("type_identifier") {
                    base_ty = parse_type_ref_from_node(sub, src);
                    base_ty.array_dims = base_ty.array_dims.saturating_add(1);
                }
            }
            if let Some(name_node) = name_node_opt {
                let ty = resolve_type_ref(index, Some(ctx.file), ctx.enclosing_class, &base_ty);
                ctx.locals.push(LocalVar {
                    name: node_text(name_node, src).to_string(),
                    ty,
                    range: node_range(name_node, src, idx),
                    is_param: true,
                });
            }
        }
    }
}

fn collect_local_decl(
    index: &WorkspaceIndex,
    ctx: &mut ScopeContext<'_>,
    decl: Node<'_>,
    src: &str,
    idx: &LineIndex,
) {
    let raw_ty = decl
        .child_by_field_name("type")
        .map(|t| parse_type_ref_from_node(t, src))
        .unwrap_or_else(TypeRef::object);
    let is_var = raw_ty.name == "var";

    let mut c = decl.walk();
    for ch in decl.children(&mut c) {
        if ch.kind() == "variable_declarator" {
            let Some(name_node) = ch.child_by_field_name("name") else {
                continue;
            };
            let ty = if is_var {
                ch.child_by_field_name("value")
                    .and_then(|v| infer_expr_node_type(index, ctx, v, src))
                    .unwrap_or_else(TypeRef::object)
            } else {
                resolve_type_ref(index, Some(ctx.file), ctx.enclosing_class, &raw_ty)
            };
            ctx.locals.push(LocalVar {
                name: node_text(name_node, src).to_string(),
                ty,
                range: node_range(name_node, src, idx),
                is_param: false,
            });
        }
    }
}

fn collect_enhanced_for_var(
    index: &WorkspaceIndex,
    ctx: &mut ScopeContext<'_>,
    for_node: Node<'_>,
    src: &str,
    idx: &LineIndex,
) {
    let raw_ty = for_node
        .child_by_field_name("type")
        .map(|t| parse_type_ref_from_node(t, src))
        .unwrap_or_else(TypeRef::object);
    let Some(name_node) = for_node.child_by_field_name("name") else {
        return;
    };
    let ty = if raw_ty.name == "var" {
        for_node
            .child_by_field_name("value")
            .and_then(|v| infer_expr_node_type(index, ctx, v, src))
            .map(|iter_ty| extract_iterable_element_type(&iter_ty))
            .unwrap_or_else(TypeRef::object)
    } else {
        resolve_type_ref(index, Some(ctx.file), ctx.enclosing_class, &raw_ty)
    };
    ctx.locals.push(LocalVar {
        name: node_text(name_node, src).to_string(),
        ty,
        range: node_range(name_node, src, idx),
        is_param: false,
    });
}

fn extract_iterable_element_type(iter_ty: &TypeRef) -> TypeRef {
    if iter_ty.array_dims > 0 {
        let mut elem = iter_ty.clone();
        elem.array_dims -= 1;
        return elem;
    }
    if let Some(first_arg) = iter_ty.type_args.first() {
        return crate::types::unwrap_wildcard(first_arg);
    }
    TypeRef::object()
}

fn collect_catch_param(
    index: &WorkspaceIndex,
    ctx: &mut ScopeContext<'_>,
    param: Node<'_>,
    src: &str,
    idx: &LineIndex,
) {
    let Some(name_node) = param.child_by_field_name("name") else {
        return;
    };
    let mut ty = TypeRef::simple("java.lang.Exception");
    let mut c = param.walk();
    for ch in param.children(&mut c) {
        if ch.kind() == "catch_type" {
            if let Some(first) = ch.child(0) {
                let raw = parse_type_ref_from_node(first, src);
                ty = resolve_type_ref(index, Some(ctx.file), ctx.enclosing_class, &raw);
            }
        }
    }
    ctx.locals.push(LocalVar {
        name: node_text(name_node, src).to_string(),
        ty,
        range: node_range(name_node, src, idx),
        is_param: true,
    });
}

fn collect_instanceof_pattern_vars(
    index: &WorkspaceIndex,
    ctx: &mut ScopeContext<'_>,
    cond: Node<'_>,
    src: &str,
    idx: &LineIndex,
) {
    let mut stack = vec![cond];
    while let Some(n) = stack.pop() {
        if n.kind() == "instanceof_expression" {
            if let (Some(ty_n), Some(name_n)) = (
                n.child_by_field_name("right"),
                n.child_by_field_name("name"),
            ) {
                let raw = parse_type_ref_from_node(ty_n, src);
                let ty = resolve_type_ref(index, Some(ctx.file), ctx.enclosing_class, &raw);
                ctx.locals.push(LocalVar {
                    name: node_text(name_n, src).to_string(),
                    ty,
                    range: node_range(name_n, src, idx),
                    is_param: false,
                });
            }
        }
        for i in (0..n.child_count()).rev() {
            if let Some(ch) = n.child(i) {
                stack.push(ch);
            }
        }
    }
}

fn collect_resource_var(
    index: &WorkspaceIndex,
    ctx: &mut ScopeContext<'_>,
    res: Node<'_>,
    src: &str,
    idx: &LineIndex,
) {
    let Some(name_node) = res.child_by_field_name("name") else {
        return;
    };
    let raw_ty = res
        .child_by_field_name("type")
        .map(|t| parse_type_ref_from_node(t, src))
        .unwrap_or_else(TypeRef::object);
    let ty = if raw_ty.name == "var" {
        res.child_by_field_name("value")
            .and_then(|v| infer_expr_node_type(index, ctx, v, src))
            .unwrap_or_else(TypeRef::object)
    } else {
        resolve_type_ref(index, Some(ctx.file), ctx.enclosing_class, &raw_ty)
    };
    ctx.locals.push(LocalVar {
        name: node_text(name_node, src).to_string(),
        ty,
        range: node_range(name_node, src, idx),
        is_param: false,
    });
}

fn collect_lambda_params(
    index: &WorkspaceIndex,
    ctx: &mut ScopeContext<'_>,
    lambda: Node<'_>,
    src: &str,
    idx: &LineIndex,
) {
    let Some(params) = lambda.child_by_field_name("parameters") else {
        return;
    };
    // Infer target functional interface parameter type if lambda is an argument to e.g. `list.stream().map(u -> ...)`
    let inferred_arg_type = infer_lambda_target_param_type(index, ctx, lambda, src);

    match params.kind() {
        "identifier" => {
            ctx.locals.push(LocalVar {
                name: node_text(params, src).to_string(),
                ty: inferred_arg_type.unwrap_or_else(TypeRef::object),
                range: node_range(params, src, idx),
                is_param: true,
            });
        }
        "inferred_parameters" => {
            let mut c = params.walk();
            for ch in params.children(&mut c) {
                if ch.kind() == "identifier" {
                    ctx.locals.push(LocalVar {
                        name: node_text(ch, src).to_string(),
                        ty: inferred_arg_type.clone().unwrap_or_else(TypeRef::object),
                        range: node_range(ch, src, idx),
                        is_param: true,
                    });
                }
            }
        }
        "formal_parameters" => {
            collect_formal_params(index, ctx, params, src, idx);
        }
        _ => {}
    }
}

fn infer_lambda_target_param_type(
    index: &WorkspaceIndex,
    ctx: &ScopeContext<'_>,
    lambda: Node<'_>,
    src: &str,
) -> Option<TypeRef> {
    // Check if parent is argument_list of a method_invocation like `users.stream().map(u -> ...)` or `users.forEach(u -> ...)`
    let arg_list = lambda.parent()?;
    if arg_list.kind() != "argument_list" {
        return None;
    }
    let call = arg_list.parent()?;
    if call.kind() != "method_invocation" {
        return None;
    }
    let obj = call.child_by_field_name("object")?;
    let recv_ty = infer_expr_node_type(index, ctx, obj, src)?;
    // If receiver has a generic type arg (Stream<User>, List<User>, Optional<User>), use it!
    recv_ty.type_args.first().map(crate::types::unwrap_wildcard)
}

/// Evaluated expression result: distinguishes a runtime value type from a static class reference
/// (e.g. `Collections.` accesses static members, whereas `list.` accesses instance members).
#[derive(Debug, Clone)]
pub struct ExprType {
    pub ty: TypeRef,
    pub is_static_class_ref: bool,
}

/// Evaluate the type of an arbitrary Java expression string in `ctx` (used for trailing-dot completion!).
pub fn infer_expr_type(
    index: &WorkspaceIndex,
    ctx: &ScopeContext<'_>,
    expr_str: &str,
) -> Option<ExprType> {
    let trimmed = expr_str.trim();
    if trimmed.is_empty() {
        return None;
    }
    let wrapped = format!("class _JaExpr {{ void _m() {{ var _x = {trimmed}; }} }}");
    let tree = parse_java(&wrapped)?;
    let root = tree.root_node();
    // Locate the variable_declarator value node
    let expr_node = find_first_kind(root, "variable_declarator")
        .and_then(|vd| vd.child_by_field_name("value"))?;
    infer_expr_node(index, ctx, expr_node, &wrapped)
}

fn find_first_kind<'a>(node: Node<'a>, kind: &str) -> Option<Node<'a>> {
    if node.kind() == kind {
        return Some(node);
    }
    let mut c = node.walk();
    for ch in node.children(&mut c) {
        if let Some(found) = find_first_kind(ch, kind) {
            return Some(found);
        }
    }
    None
}

pub fn infer_expr_node_type(
    index: &WorkspaceIndex,
    ctx: &ScopeContext<'_>,
    node: Node<'_>,
    src: &str,
) -> Option<TypeRef> {
    infer_expr_node(index, ctx, node, src).map(|e| e.ty)
}

/// Evaluate a tree-sitter expression CST node to its `ExprType`.
pub fn infer_expr_node(
    index: &WorkspaceIndex,
    ctx: &ScopeContext<'_>,
    node: Node<'_>,
    src: &str,
) -> Option<ExprType> {
    match node.kind() {
        "parenthesized_expression" => {
            let mut c = node.walk();
            for ch in node.children(&mut c) {
                if ch.is_named() {
                    return infer_expr_node(index, ctx, ch, src);
                }
            }
            None
        }
        "string_literal" | "text_block" => Some(ExprType {
            ty: TypeRef::simple("java.lang.String"),
            is_static_class_ref: false,
        }),
        "decimal_integer_literal" | "hex_integer_literal" | "octal_integer_literal" | "binary_integer_literal" => {
            let txt = node_text(node, src);
            let name = if txt.ends_with('L') || txt.ends_with('l') {
                "long"
            } else {
                "int"
            };
            Some(ExprType {
                ty: TypeRef::simple(name),
                is_static_class_ref: false,
            })
        }
        "decimal_floating_point_literal" | "hex_floating_point_literal" => {
            let txt = node_text(node, src);
            let name = if txt.ends_with('F') || txt.ends_with('f') {
                "float"
            } else {
                "double"
            };
            Some(ExprType {
                ty: TypeRef::simple(name),
                is_static_class_ref: false,
            })
        }
        "true" | "false" => Some(ExprType {
            ty: TypeRef::simple("boolean"),
            is_static_class_ref: false,
        }),
        "character_literal" => Some(ExprType {
            ty: TypeRef::simple("char"),
            is_static_class_ref: false,
        }),
        "this" => {
            let cls = ctx.enclosing_class?;
            let args = cls
                .type_params
                .iter()
                .map(|tp| TypeRef::type_var(tp.name.clone()))
                .collect();
            Some(ExprType {
                ty: TypeRef::with_args(cls.fqn.clone(), args),
                is_static_class_ref: false,
            })
        }
        "super" => {
            let cls = ctx.enclosing_class?;
            let sup = cls.super_class.as_ref()?;
            Some(ExprType {
                ty: resolve_type_ref(index, Some(ctx.file), Some(cls), sup),
                is_static_class_ref: false,
            })
        }
        "object_creation_expression" => {
            let ty_node = node.child_by_field_name("type")?;
            let raw = parse_type_ref_from_node(ty_node, src);
            Some(ExprType {
                ty: resolve_type_ref(index, Some(ctx.file), ctx.enclosing_class, &raw),
                is_static_class_ref: false,
            })
        }
        "array_creation_expression" => {
            let ty_node = node.child_by_field_name("type")?;
            let mut raw = parse_type_ref_from_node(ty_node, src);
            let dims = node_text(node, src).matches('[').count().max(1) as u8;
            raw.array_dims = dims;
            Some(ExprType {
                ty: resolve_type_ref(index, Some(ctx.file), ctx.enclosing_class, &raw),
                is_static_class_ref: false,
            })
        }
        "cast_expression" => {
            let ty_node = node.child_by_field_name("type")?;
            let raw = parse_type_ref_from_node(ty_node, src);
            Some(ExprType {
                ty: resolve_type_ref(index, Some(ctx.file), ctx.enclosing_class, &raw),
                is_static_class_ref: false,
            })
        }
        "array_access" => {
            let arr = node.child_by_field_name("array")?;
            let mut arr_ty = infer_expr_node(index, ctx, arr, src)?;
            arr_ty.ty.array_dims = arr_ty.ty.array_dims.saturating_sub(1);
            arr_ty.is_static_class_ref = false;
            Some(arr_ty)
        }
        "class_literal" => {
            let mut inner = TypeRef::object();
            let mut c = node.walk();
            for ch in node.children(&mut c) {
                if ch.kind().contains("type") {
                    let raw = parse_type_ref_from_node(ch, src);
                    inner = resolve_type_ref(index, Some(ctx.file), ctx.enclosing_class, &raw);
                    break;
                }
            }
            Some(ExprType {
                ty: TypeRef::with_args("java.lang.Class", vec![inner]),
                is_static_class_ref: false,
            })
        }
        "identifier" | "type_identifier" => {
            let name = node_text(node, src);
            resolve_identifier_expr(index, ctx, name)
        }
        "field_access" => {
            let obj_node = node.child_by_field_name("object")?;
            let field_node = node.child_by_field_name("field")?;
            let field_name = node_text(field_node, src);

            // Check if whole expression is a qualified FQN class name (e.g. `java.util.Collections`)
            let full_txt = node_text(node, src);
            if index.get_class(full_txt).is_some() {
                return Some(ExprType {
                    ty: TypeRef::simple(full_txt),
                    is_static_class_ref: true,
                });
            }

            let recv = infer_expr_node(index, ctx, obj_node, src)?;
            if recv.ty.array_dims > 0 && field_name == "length" {
                return Some(ExprType {
                    ty: TypeRef::simple("int"),
                    is_static_class_ref: false,
                });
            }

            // Check nested class (e.g. `Map.Entry`)
            let nested_fqn = format!("{}.{field_name}", recv.ty.name);
            if index.get_class(&nested_fqn).is_some() {
                return Some(ExprType {
                    ty: TypeRef::simple(nested_fqn),
                    is_static_class_ref: true,
                });
            }

            let members = collect_class_members(index, &recv.ty.name, &recv.ty.type_args);
            let f = members.fields.into_iter().find(|f| f.field.name == field_name)?;
            Some(ExprType {
                ty: f.resolved_type,
                is_static_class_ref: false,
            })
        }
        "method_invocation" => {
            let name_node = node.child_by_field_name("name")?;
            let method_name = node_text(name_node, src);
            let arg_count = node
                .child_by_field_name("arguments")
                .map(|a| count_arguments(a))
                .unwrap_or(0);

            let (recv_fqn, recv_args) = if let Some(obj_node) = node.child_by_field_name("object") {
                let recv = infer_expr_node(index, ctx, obj_node, src)?;
                (recv.ty.name, recv.ty.type_args)
            } else {
                // Unqualified method call: check enclosing class first, then static imports
                if let Some(cls) = ctx.enclosing_class {
                    let args: Vec<TypeRef> = cls
                        .type_params
                        .iter()
                        .map(|tp| TypeRef::type_var(tp.name.clone()))
                        .collect();
                    let members = collect_class_members(index, &cls.fqn, &args);
                    if let Some(ret) = pick_method_return(&members.methods, method_name, arg_count) {
                        return Some(ExprType {
                            ty: ret,
                            is_static_class_ref: false,
                        });
                    }
                }
                // Static imports (`import static java.util.Collections.emptyList;`)
                if let Some(ret) = resolve_static_imported_method(index, ctx.file, method_name, arg_count) {
                    return Some(ExprType {
                        ty: ret,
                        is_static_class_ref: false,
                    });
                }
                return None;
            };

            let members = collect_class_members(index, &recv_fqn, &recv_args);
            let matched = pick_resolved_method(&members.methods, method_name, arg_count)?;
            let mut ret = matched.resolved_return.clone();

            // Special high-value JDK Collector/Stream propagation:
            // e.g. `stream.collect(Collectors.toList())` / `toSet()` / `toMap(k, v)` / `groupingBy(k)`
            if recv_fqn == "java.util.stream.Stream" && method_name == "collect" && arg_count == 1 {
                if let Some(inferred_collect) = infer_stream_collect_return(
                    index,
                    ctx,
                    node,
                    src,
                    recv_args.first(),
                ) {
                    return Some(ExprType {
                        ty: inferred_collect,
                        is_static_class_ref: false,
                    });
                }
            }

            // Method-level generic type parameter inference from:
            // (a) explicit type arguments (`obj.<Foo>method(...)`), AND
            // (b) structural unification of formal parameter types against actual argument expressions
            //     (handles `Optional.of(user)`, `List.of(user)`, `paramMap.toJavaObject(DTO.class)`,
            //      `stream.map(u -> u.getName())`, `stream.map(User::getName)`, `stream.flatMap(...)`!)
            if !matched.method.type_params.is_empty() {
                let tp_names: std::collections::HashSet<&str> = matched
                    .method
                    .type_params
                    .iter()
                    .map(|tp| tp.name.as_str())
                    .collect();
                let mut m_subst: TypeSubst = HashMap::new();

                // (a) Explicit `<Foo, Bar>method(...)`
                if let Some(targs) = node.child_by_field_name("type_arguments") {
                    let mut c = targs.walk();
                    let explicit: Vec<TypeRef> = targs
                        .children(&mut c)
                        .filter(|ch| ch.is_named())
                        .map(|ch| {
                            let raw = parse_type_ref_from_node(ch, src);
                            resolve_type_ref(index, Some(ctx.file), ctx.enclosing_class, &raw)
                        })
                        .collect();
                    for (tp, arg) in matched.method.type_params.iter().zip(explicit.into_iter()) {
                        m_subst.insert(tp.name.clone(), arg);
                    }
                }

                // (b) Infer remaining type params from actual arguments (including lambdas & method refs!)
                if let Some(arg_list) = node.child_by_field_name("arguments") {
                    let arg_nodes = collect_argument_nodes(arg_list);
                    let recv_elem = recv_args.first().map(crate::types::unwrap_wildcard);

                    for (idx_a, arg_node) in arg_nodes.iter().enumerate() {
                        let formal = matched
                            .resolved_params
                            .get(idx_a)
                            .or_else(|| {
                                matched
                                    .resolved_params
                                    .last()
                                    .filter(|(_, _, is_va)| *is_va)
                            });
                        let Some((_, formal_ty, is_va)) = formal else {
                            continue;
                        };
                        let mut expected_formal = formal_ty.clone();
                        if *is_va && expected_formal.array_dims > 0 {
                            expected_formal.array_dims -= 1;
                        }

                        if let Some(actual_ty) = infer_arg_type_for_unification(
                            index,
                            ctx,
                            *arg_node,
                            src,
                            &expected_formal,
                            recv_elem.as_ref(),
                        ) {
                            unify_type_params(&expected_formal, &actual_ty, &tp_names, &mut m_subst);
                        }
                    }
                }

                if !m_subst.is_empty() {
                    ret = substitute_type(&ret, &m_subst);
                }
            }

            Some(ExprType {
                ty: ret,
                is_static_class_ref: false,
            })
        }
        "binary_expression" => {
            // String concatenation yields java.lang.String
            let left = node.child_by_field_name("left")?;
            let right = node.child_by_field_name("right")?;
            let lt = infer_expr_node_type(index, ctx, left, src);
            let rt = infer_expr_node_type(index, ctx, right, src);
            if lt.as_ref().is_some_and(|t| t.name == "java.lang.String")
                || rt.as_ref().is_some_and(|t| t.name == "java.lang.String")
            {
                return Some(ExprType {
                    ty: TypeRef::simple("java.lang.String"),
                    is_static_class_ref: false,
                });
            }
            lt.or(rt).map(|ty| ExprType {
                ty,
                is_static_class_ref: false,
            })
        }
        "ternary_expression" => {
            node.child_by_field_name("consequence")
                .and_then(|c| infer_expr_node(index, ctx, c, src))
                .or_else(|| {
                    node.child_by_field_name("alternative")
                        .and_then(|a| infer_expr_node(index, ctx, a, src))
                })
        }
        _ => None,
    }
}

fn resolve_identifier_expr(
    index: &WorkspaceIndex,
    ctx: &ScopeContext<'_>,
    name: &str,
) -> Option<ExprType> {
    // 1. Local variables & parameters (innermost wins)
    if let Some(lv) = ctx.locals.iter().rev().find(|l| l.name == name) {
        return Some(ExprType {
            ty: lv.ty.clone(),
            is_static_class_ref: false,
        });
    }

    // 2. Fields in enclosing class hierarchy
    if let Some(cls) = ctx.enclosing_class {
        let args: Vec<TypeRef> = cls
            .type_params
            .iter()
            .map(|tp| TypeRef::type_var(tp.name.clone()))
            .collect();
        let members = collect_class_members(index, &cls.fqn, &args);
        if let Some(f) = members.fields.into_iter().find(|f| f.field.name == name) {
            return Some(ExprType {
                ty: f.resolved_type,
                is_static_class_ref: false,
            });
        }
    }

    // 3. Static imported field (`import static Foo.BAR;`)
    for imp in &ctx.file.imports {
        if imp.is_static && !imp.is_wildcard {
            if let Some((owner_fqn, member)) = imp.path.rsplit_once('.') {
                if member == name {
                    let members = collect_class_members(index, owner_fqn, &[]);
                    if let Some(f) = members.fields.into_iter().find(|f| f.field.name == name) {
                        return Some(ExprType {
                            ty: f.resolved_type,
                            is_static_class_ref: false,
                        });
                    }
                }
            }
        }
    }

    // 4. Class name (for static member access like `Collections.` or `User.builder()`)
    if let Some(fqn) = resolve_type_name(index, Some(ctx.file), ctx.enclosing_class, name) {
        return Some(ExprType {
            ty: TypeRef::simple(fqn),
            is_static_class_ref: true,
        });
    }

    None
}

fn pick_resolved_method<'a>(
    methods: &'a [crate::types::ResolvedMethod],
    method_name: &str,
    arg_count: usize,
) -> Option<&'a crate::types::ResolvedMethod> {
    methods
        .iter()
        .find(|m| m.method.name == method_name && m.resolved_params.len() == arg_count)
        .or_else(|| {
            methods.iter().find(|m| {
                m.method.name == method_name
                    && m.resolved_params.last().is_some_and(|(_, _, va)| *va)
                    && arg_count + 1 >= m.resolved_params.len()
            })
        })
        .or_else(|| methods.iter().find(|m| m.method.name == method_name))
}

fn pick_method_return(
    methods: &[crate::types::ResolvedMethod],
    method_name: &str,
    arg_count: usize,
) -> Option<TypeRef> {
    pick_resolved_method(methods, method_name, arg_count).map(|m| m.resolved_return.clone())
}

fn collect_argument_nodes<'a>(arg_list: Node<'a>) -> Vec<Node<'a>> {
    let mut out = Vec::new();
    let mut c = arg_list.walk();
    for ch in arg_list.children(&mut c) {
        if ch.is_named() && !matches!(ch.kind(), "comment" | "line_comment" | "block_comment") {
            out.push(ch);
        }
    }
    out
}

/// Structurally unify `formal` (which may contain method type variables from `tp_names`)
/// with `actual` to bind type arguments (e.g., `Class<T>` with `Class<User>` -> `T = User`,
/// `Function<? super User, ? extends R>` with `Function<User, String>` -> `R = String`).
fn unify_type_params(
    formal: &TypeRef,
    actual: &TypeRef,
    tp_names: &std::collections::HashSet<&str>,
    subst: &mut TypeSubst,
) {
    if let Some(wb) = &formal.wildcard {
        match wb {
            ja_bytecode::WildcardBound::Extends(inner)
            | ja_bytecode::WildcardBound::Super(inner) => {
                unify_type_params(inner, actual, tp_names, subst);
            }
            ja_bytecode::WildcardBound::Unbounded => {}
        }
        return;
    }

    let actual_unwrapped = crate::types::unwrap_wildcard(actual);
    if tp_names.contains(formal.name.as_str()) {
        if !subst.contains_key(&formal.name) {
            let mut bound = actual_unwrapped;
            bound.array_dims = bound.array_dims.saturating_sub(formal.array_dims);
            subst.insert(formal.name.clone(), bound);
        }
        return;
    }

    if !formal.type_args.is_empty() && !actual_unwrapped.type_args.is_empty() {
        for (f_arg, a_arg) in formal.type_args.iter().zip(actual_unwrapped.type_args.iter()) {
            unify_type_params(f_arg, a_arg, tp_names, subst);
        }
    }
}

/// Infer the type of an argument expression for generic unification, including
/// Lambda expressions (`u -> u.getName()`) and Method References (`User::getName`)!
fn infer_arg_type_for_unification(
    index: &WorkspaceIndex,
    ctx: &ScopeContext<'_>,
    arg_node: Node<'_>,
    src: &str,
    formal_ty: &TypeRef,
    recv_elem: Option<&TypeRef>,
) -> Option<TypeRef> {
    match arg_node.kind() {
        "lambda_expression" => {
            let ret_ty = infer_lambda_return_type(index, ctx, arg_node, src, recv_elem)?;
            let mut synthesized_args = Vec::new();
            // Function<T, R> / BiFunction<T, U, R> / Supplier<R>
            if formal_ty.type_args.len() >= 2 {
                synthesized_args.push(recv_elem.cloned().unwrap_or_else(TypeRef::object));
                while synthesized_args.len() + 1 < formal_ty.type_args.len() {
                    synthesized_args.push(TypeRef::object());
                }
                synthesized_args.push(ret_ty);
            } else {
                synthesized_args.push(ret_ty);
            }
            Some(TypeRef::with_args(formal_ty.name.clone(), synthesized_args))
        }
        "method_reference" => {
            let ret_ty = infer_method_ref_return_type(index, ctx, arg_node, src, recv_elem)?;
            let mut synthesized_args = Vec::new();
            if formal_ty.type_args.len() >= 2 {
                synthesized_args.push(recv_elem.cloned().unwrap_or_else(TypeRef::object));
                while synthesized_args.len() + 1 < formal_ty.type_args.len() {
                    synthesized_args.push(TypeRef::object());
                }
                synthesized_args.push(ret_ty);
            } else {
                synthesized_args.push(ret_ty);
            }
            Some(TypeRef::with_args(formal_ty.name.clone(), synthesized_args))
        }
        _ => infer_expr_node_type(index, ctx, arg_node, src),
    }
}

fn infer_lambda_return_type(
    index: &WorkspaceIndex,
    ctx: &ScopeContext<'_>,
    lambda: Node<'_>,
    src: &str,
    recv_elem: Option<&TypeRef>,
) -> Option<TypeRef> {
    let mut sub_ctx = ctx.clone();
    if let Some(params) = lambda.child_by_field_name("parameters") {
        let param_ty = recv_elem.cloned().unwrap_or_else(TypeRef::object);
        match params.kind() {
            "identifier" => {
                sub_ctx.locals.push(LocalVar {
                    name: node_text(params, src).to_string(),
                    ty: param_ty,
                    range: TextRange::default(),
                    is_param: true,
                });
            }
            "inferred_parameters" => {
                let mut c = params.walk();
                for ch in params.children(&mut c) {
                    if ch.kind() == "identifier" {
                        sub_ctx.locals.push(LocalVar {
                            name: node_text(ch, src).to_string(),
                            ty: param_ty.clone(),
                            range: TextRange::default(),
                            is_param: true,
                        });
                    }
                }
            }
            "formal_parameters" => {
                let idx = LineIndex::new(src);
                collect_formal_params(index, &mut sub_ctx, params, src, &idx);
            }
            _ => {}
        }
    }

    let body = lambda.child_by_field_name("body")?;
    if body.kind() == "block" {
        // Find first `return <expr>;` inside lambda block
        let ret_stmt = find_first_kind(body, "return_statement")?;
        let mut c = ret_stmt.walk();
        for ch in ret_stmt.children(&mut c) {
            if ch.is_named() {
                return infer_expr_node_type(index, &sub_ctx, ch, src);
            }
        }
        None
    } else {
        infer_expr_node_type(index, &sub_ctx, body, src)
    }
}

fn infer_method_ref_return_type(
    index: &WorkspaceIndex,
    ctx: &ScopeContext<'_>,
    mref: Node<'_>,
    src: &str,
    recv_elem: Option<&TypeRef>,
) -> Option<TypeRef> {
    let count = mref.named_child_count();
    if count < 2 {
        return None;
    }
    let lhs = mref.named_child(0)?;
    let rhs = mref.child_by_field_name("name").or_else(|| mref.named_child(count - 1))?;
    let mname = node_text(rhs, src);

    if mname == "new" {
        let lhs_txt = node_text(lhs, src);
        let fqn = resolve_type_name(index, Some(ctx.file), ctx.enclosing_class, lhs_txt)?;
        return Some(TypeRef::simple(fqn));
    }

    let lhs_ty = infer_expr_node(index, ctx, lhs, src)
        .map(|e| e.ty)
        .or_else(|| {
            let fqn = resolve_type_name(index, Some(ctx.file), ctx.enclosing_class, node_text(lhs, src))?;
            Some(TypeRef::simple(fqn))
        })
        .or_else(|| recv_elem.cloned())?;

    let members = collect_class_members(index, &lhs_ty.name, &lhs_ty.type_args);
    members
        .methods
        .iter()
        .find(|m| m.method.name == mname)
        .map(|m| m.resolved_return.clone())
}

/// Infer concrete result type for `stream.collect(Collectors.toList() / toSet() / toMap(...) / groupingBy(...) / joining(...))`.
fn infer_stream_collect_return(
    index: &WorkspaceIndex,
    ctx: &ScopeContext<'_>,
    collect_call: Node<'_>,
    src: &str,
    stream_elem: Option<&TypeRef>,
) -> Option<TypeRef> {
    let args = collect_call.child_by_field_name("arguments")?;
    let arg_nodes = collect_argument_nodes(args);
    let collector_node = *arg_nodes.first()?;
    if collector_node.kind() != "method_invocation" {
        return None;
    }
    let cname = collector_node
        .child_by_field_name("name")
        .map(|n| node_text(n, src))?;
    let elem = stream_elem
        .map(crate::types::unwrap_wildcard)
        .unwrap_or_else(TypeRef::object);

    match cname {
        "toList" | "toUnmodifiableList" => Some(TypeRef::with_args("java.util.List", vec![elem])),
        "toSet" | "toUnmodifiableSet" => Some(TypeRef::with_args("java.util.Set", vec![elem])),
        "joining" => Some(TypeRef::simple("java.lang.String")),
        "counting" => Some(TypeRef::simple("java.lang.Long")),
        "groupingBy" | "groupingByConcurrent" => {
            let cargs = collector_node
                .child_by_field_name("arguments")
                .map(collect_argument_nodes)
                .unwrap_or_default();
            let key_ty = cargs
                .first()
                .and_then(|k| match k.kind() {
                    "lambda_expression" => infer_lambda_return_type(index, ctx, *k, src, Some(&elem)),
                    "method_reference" => infer_method_ref_return_type(index, ctx, *k, src, Some(&elem)),
                    _ => None,
                })
                .unwrap_or_else(TypeRef::object);
            let val_ty = TypeRef::with_args("java.util.List", vec![elem]);
            Some(TypeRef::with_args("java.util.Map", vec![key_ty, val_ty]))
        }
        "toMap" | "toConcurrentMap" | "toUnmodifiableMap" => {
            let cargs = collector_node
                .child_by_field_name("arguments")
                .map(collect_argument_nodes)
                .unwrap_or_default();
            let infer_fn = |n: Node<'_>| match n.kind() {
                "lambda_expression" => infer_lambda_return_type(index, ctx, n, src, Some(&elem)),
                "method_reference" => infer_method_ref_return_type(index, ctx, n, src, Some(&elem)),
                _ => {
                    // `Function.identity()` returns `elem`
                    if node_text(n, src).contains("identity") {
                        Some(elem.clone())
                    } else {
                        None
                    }
                }
            };
            let key_ty = cargs
                .first()
                .and_then(|n| infer_fn(*n))
                .unwrap_or_else(TypeRef::object);
            let val_ty = cargs
                .get(1)
                .and_then(|n| infer_fn(*n))
                .unwrap_or_else(|| elem.clone());
            Some(TypeRef::with_args("java.util.Map", vec![key_ty, val_ty]))
        }
        _ => None,
    }
}

fn resolve_static_imported_method(
    index: &WorkspaceIndex,
    file: &FileStub,
    method_name: &str,
    arg_count: usize,
) -> Option<TypeRef> {
    for imp in &file.imports {
        if !imp.is_static {
            continue;
        }
        if imp.is_wildcard {
            let members = collect_class_members(index, &imp.path, &[]);
            if let Some(ret) = pick_method_return(&members.methods, method_name, arg_count) {
                return Some(ret);
            }
        } else if let Some((owner, member)) = imp.path.rsplit_once('.') {
            if member == method_name {
                let members = collect_class_members(index, owner, &[]);
                if let Some(ret) = pick_method_return(&members.methods, method_name, arg_count) {
                    return Some(ret);
                }
            }
        }
    }
    None
}

pub fn count_arguments(arg_list: Node<'_>) -> usize {
    let mut count = 0;
    let mut c = arg_list.walk();
    for ch in arg_list.children(&mut c) {
        if ch.is_named() && ch.kind() != "comment" && ch.kind() != "line_comment" && ch.kind() != "block_comment" {
            count += 1;
        }
    }
    count
}

/// Extract the prefix text before a dot (`.`) at `byte_offset` for error-tolerant completion
/// (handles `user.getName().|` and `User.builder().|` even when the AST has syntax errors).
pub fn extract_dot_receiver(src: &str, byte_offset: usize) -> Option<(String, String)> {
    let before = &src[..byte_offset.min(src.len())];
    // Walk backward across partial identifier characters
    let mut ident_start = before.len();
    for (i, ch) in before.char_indices().rev() {
        if ch.is_alphanumeric() || ch == '_' || ch == '$' {
            ident_start = i;
        } else {
            break;
        }
    }
    let prefix = before[ident_start..].to_string();
    let before_ident = before[..ident_start].trim_end();
    if !before_ident.ends_with('.') {
        return None;
    }
    let before_dot = before_ident[..before_ident.len() - 1].trim_end();
    if before_dot.is_empty() {
        return None;
    }

    // Walk backward balancing (), [], <> to extract the full receiver expression
    let bytes = before_dot.as_bytes();
    let mut i = bytes.len();
    let mut paren_depth = 0usize;
    let mut bracket_depth = 0usize;
    let mut angle_depth = 0usize;

    while i > 0 {
        i -= 1;
        let b = bytes[i];
        match b {
            b')' => paren_depth += 1,
            b'(' => {
                if paren_depth == 0 {
                    i += 1;
                    break;
                }
                paren_depth -= 1;
            }
            b']' => bracket_depth += 1,
            b'[' => {
                if bracket_depth == 0 {
                    i += 1;
                    break;
                }
                bracket_depth -= 1;
            }
            b'>' => angle_depth += 1,
            b'<' if angle_depth > 0 => angle_depth -= 1,
            _ if paren_depth == 0 && bracket_depth == 0 && angle_depth == 0 => {
                if !(b.is_ascii_alphanumeric() || b == b'_' || b == b'$' || b == b'.') {
                    // Check for `new Foo()` prefix
                    let candidate = before_dot[..=i].trim_end();
                    if candidate.ends_with("new")
                        && (candidate.len() == 3
                            || !candidate.as_bytes()[candidate.len() - 4].is_ascii_alphanumeric())
                    {
                        i = candidate.len() - 3;
                        break;
                    }
                    i += 1;
                    break;
                }
            }
            _ => {}
        }
    }

    let receiver = before_dot[i..].trim().to_string();
    if receiver.is_empty() {
        None
    } else {
        Some((receiver, prefix))
    }
}

/// Extract the word/identifier token right at or immediately preceding `pos`.
pub fn identifier_at_offset(src: &str, byte_offset: usize) -> Option<(String, usize, usize)> {
    let bytes = src.as_bytes();
    if bytes.is_empty() {
        return None;
    }
    let mut pos = byte_offset.min(bytes.len());
    if pos == bytes.len() || !is_ident_byte(bytes[pos]) {
        if pos > 0 && is_ident_byte(bytes[pos - 1]) {
            pos -= 1;
        } else {
            return None;
        }
    }
    let mut start = pos;
    while start > 0 && is_ident_byte(bytes[start - 1]) {
        start -= 1;
    }
    let mut end = pos;
    while end < bytes.len() && is_ident_byte(bytes[end]) {
        end += 1;
    }
    Some((src[start..end].to_string(), start, end))
}

pub fn is_ident_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'$'
}

pub fn line_col_of(src: &str, byte_offset: usize) -> LineCol {
    LineIndex::new(src).byte_to_line_col(src, byte_offset)
}
