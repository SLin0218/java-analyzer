//! Semantic, scope-aware & type-verified Find References (`xref-find-references`),
//! Prepare Rename, and Workspace Rename.
//!
//! Uses `WorkspaceIndex::candidate_files_for_identifier` for O(1) file pre-filtering, then
//! verifies receiver types / declaring class hierarchy / resolved FQN so unrelated symbols
//! sharing the same name (e.g. `OtherService.saveInfo()` or `com.other.User`) are excluded.

use crate::navigation::{collect_all_subtypes, NavLocation};
use crate::scope::{build_scope_at, count_arguments, identifier_at_offset, infer_expr_node};
use crate::types::{collect_class_members, find_enclosing_class, resolve_type_name};
use ja_index::WorkspaceIndex;
use ja_syntax::{parse_java, FileStub};
use ja_vfs::{LineCol, LineIndex, TextRange, Vfs};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use tree_sitter::{Node, Tree};

pub type WorkspaceEditMap = HashMap<PathBuf, Vec<(TextRange, String)>>;

#[derive(Debug, Clone)]
enum TargetSymbol {
    Local {
        decl_range: TextRange,
    },
    Method {
        family_fqns: HashSet<String>,
        name: String,
        arity: Option<usize>,
        is_private: bool,
        decl_file: Option<PathBuf>,
    },
    Field {
        family_fqns: HashSet<String>,
        name: String,
        is_private: bool,
        decl_file: Option<PathBuf>,
        /// Lombok-synthesized accessor methods tied to this field (`(owner_fqn, method_name, arity)`).
        lombok_accessors: Vec<(String, String, usize)>,
    },
    Type {
        fqn: String,
    },
}

/// Find semantic references to the exact symbol at `pos` across the workspace
/// (including Lombok-synthesized getter/setter/builder usages when invoked on a Lombok field).
pub fn find_references(
    vfs: &Vfs,
    index: &WorkspaceIndex,
    file: &FileStub,
    src: &str,
    tree: &Tree,
    pos: LineCol,
    include_declaration: bool,
) -> Vec<NavLocation> {
    find_references_inner(vfs, index, file, src, tree, pos, include_declaration, true)
}

fn find_references_inner(
    vfs: &Vfs,
    index: &WorkspaceIndex,
    file: &FileStub,
    src: &str,
    tree: &Tree,
    pos: LineCol,
    include_declaration: bool,
    include_lombok_accessors: bool,
) -> Vec<NavLocation> {
    let line_idx = LineIndex::new(src);
    let byte_offset = line_idx.line_col_to_byte(src, pos);
    let Some((ident, _, _)) = identifier_at_offset(src, byte_offset) else {
        return Vec::new();
    };
    let target = classify_target_symbol(index, file, src, tree, byte_offset, pos, &ident);

    match target {
        Some(TargetSymbol::Local { decl_range }) => {
            let root = tree.root_node();
            let target_byte = byte_offset.min(src.len().saturating_sub(1));
            let scope_root = find_enclosing_method_node(root, target_byte).unwrap_or(root);
            let mut refs = Vec::new();
            collect_ident_nodes(scope_root, src, &line_idx, &ident, true, &mut |rng| {
                if include_declaration || rng != decl_range {
                    refs.push(NavLocation {
                        path: file.path.clone(),
                        range: rng,
                    });
                }
            });
            refs
        }
        Some(TargetSymbol::Method {
            family_fqns,
            name,
            arity,
            is_private,
            decl_file,
        }) => {
            let candidates = if is_private {
                decl_file
                    .map(|p| vec![p])
                    .unwrap_or_else(|| vec![file.path.clone()])
            } else {
                index.candidate_files_for_identifier(&name)
            };
            find_method_references(
                vfs,
                index,
                &candidates,
                &family_fqns,
                &name,
                arity,
                include_declaration,
                &file.path,
                pos,
            )
        }
        Some(TargetSymbol::Field {
            family_fqns,
            name,
            is_private,
            decl_file,
            lombok_accessors,
        }) => {
            let candidates = if is_private {
                decl_file
                    .map(|p| vec![p])
                    .unwrap_or_else(|| vec![file.path.clone()])
            } else {
                index.candidate_files_for_identifier(&name)
            };
            let mut refs = find_field_references(
                vfs,
                index,
                &candidates,
                &family_fqns,
                &name,
                include_declaration,
                &file.path,
                pos,
            );

            // Also find all workspace calls & method references (`DTO::getProductId`, `dto.getProductId()`,
            // `dto.setProductId(...)`, `DTO.builder().productId(...)`) to Lombok-synthesized accessors!
            if include_lombok_accessors {
                for (acc_owner, acc_name, acc_arity) in lombok_accessors {
                    let mut acc_family = HashSet::new();
                    acc_family.insert(acc_owner.clone());
                    for sub in collect_all_subtypes(index, &acc_owner) {
                        acc_family.insert(sub.fqn.clone());
                    }
                    let acc_cands = index.candidate_files_for_identifier(&acc_name);
                    let acc_refs = find_method_references(
                        vfs,
                        index,
                        &acc_cands,
                        &acc_family,
                        &acc_name,
                        Some(acc_arity),
                        false,
                        &file.path,
                        pos,
                    );
                    refs.extend(acc_refs);
                }
                // Deduplicate & sort deterministically
                let mut seen = HashSet::new();
                refs.retain(|loc| seen.insert((loc.path.clone(), loc.range)));
                refs.sort_by(|a, b| a.path.cmp(&b.path).then_with(|| a.range.start.cmp(&b.range.start)));
            }
            refs
        }
        Some(TargetSymbol::Type { fqn }) => {
            let simple = fqn.rsplit('.').next().unwrap_or(&ident);
            let candidates = index.candidate_files_for_identifier(simple);
            find_type_references(
                vfs,
                index,
                &candidates,
                &fqn,
                simple,
                include_declaration,
                &file.path,
                pos,
            )
        }
        None => Vec::new(),
    }
}

fn classify_target_symbol(
    index: &WorkspaceIndex,
    file: &FileStub,
    src: &str,
    tree: &Tree,
    byte_offset: usize,
    pos: LineCol,
    ident: &str,
) -> Option<TargetSymbol> {
    let ctx = build_scope_at(index, file, src, tree, byte_offset);
    let root = tree.root_node();
    let target_byte = byte_offset.min(src.len().saturating_sub(1));
    let node = root.descendant_for_byte_range(target_byte, target_byte);
    let parent = node.and_then(|n| n.parent());

    // 1. Check import statement first -> Type target
    for imp in &file.imports {
        if imp.range.contains(pos) && !imp.is_wildcard && !imp.is_static {
            if index.has_class(&imp.path) || imp.path.rsplit('.').next() == Some(ident) {
                return Some(TargetSymbol::Type {
                    fqn: imp.path.clone(),
                });
            }
        }
    }

    // 2. Method invocation (`expr.foo(...)` or `foo(...)`)
    if let (Some(n), Some(p)) = (node, parent) {
        if p.kind() == "method_invocation" && p.child_by_field_name("name") == Some(n) {
            let arg_count = p.child_by_field_name("arguments").map(count_arguments);
            let owner_fqn = if let Some(obj) = p.child_by_field_name("object") {
                infer_expr_node(index, &ctx, obj, src).map(|e| e.ty.name)
            } else {
                ctx.enclosing_class.map(|c| c.fqn.clone())
            };
            if let Some(fqn) = owner_fqn {
                return Some(build_method_target(index, &fqn, ident, arg_count));
            }
        }

        // 2b. Method reference (`Foo::bar` or `obj::bar`)
        if p.kind() == "method_reference" && method_ref_name_node(p) == Some(n) {
            if let Some(obj) = p.named_child(0) {
                if let Some(recv) = infer_expr_node(index, &ctx, obj, src) {
                    return Some(build_method_target(index, &recv.ty.name, ident, None));
                }
            }
        }

        // 3. Method declaration (`public void foo(...)`)
        if p.kind() == "method_declaration" && p.child_by_field_name("name") == Some(n) {
            if let Some(cls) = ctx.enclosing_class {
                let arity = cls
                    .methods
                    .iter()
                    .find(|m| m.name == ident && m.name_range.contains(pos))
                    .map(|m| m.params.len());
                return Some(build_method_target(index, &cls.fqn, ident, arity));
            }
        }

        // 4. Field access (`expr.field`)
        if p.kind() == "field_access" && p.child_by_field_name("field") == Some(n) {
            if let Some(obj) = p.child_by_field_name("object") {
                if let Some(recv) = infer_expr_node(index, &ctx, obj, src) {
                    return Some(build_field_target(index, &recv.ty.name, ident));
                }
            }
        }

        // 5. Field declaration (`private Foo bar;`)
        if p.kind() == "variable_declarator"
            && p.child_by_field_name("name") == Some(n)
            && p.parent()
                .is_some_and(|gp| matches!(gp.kind(), "field_declaration" | "constant_declaration"))
        {
            if let Some(cls) = ctx.enclosing_class {
                return Some(build_field_target(index, &cls.fqn, ident));
            }
        }

        // 6. Type declaration (`class Foo` / `interface Foo` / `enum Foo` / `record Foo`)
        if matches!(
            p.kind(),
            "class_declaration"
                | "interface_declaration"
                | "enum_declaration"
                | "record_declaration"
                | "annotation_type_declaration"
        ) && p.child_by_field_name("name") == Some(n)
        {
            if let Some(cls) = ctx.enclosing_class {
                return Some(TargetSymbol::Type {
                    fqn: cls.fqn.clone(),
                });
            }
        }
    }

    // 7. Local variable / parameter
    if let Some(lv) = ctx.locals.iter().rev().find(|l| l.name == ident) {
        return Some(TargetSymbol::Local {
            decl_range: lv.range,
        });
    }

    // 8. Unqualified field or method in enclosing class
    if let Some(cls) = ctx.enclosing_class {
        let members = collect_class_members(index, &cls.fqn, &[]);
        if let Some(rf) = members.fields.iter().find(|f| f.field.name == ident) {
            return Some(build_field_target(index, &rf.owner_fqn, ident));
        }
        if let Some(rm) = members.methods.iter().find(|m| m.method.name == ident) {
            return Some(build_method_target(index, &rm.owner_fqn, ident, None));
        }
    }

    // 9. Type reference anywhere in file (`List`, `ProcessHookResultVO`, etc.)
    if let Some(fqn) = resolve_type_name(index, Some(file), ctx.enclosing_class, ident) {
        return Some(TargetSymbol::Type { fqn });
    }

    None
}

/// Build the complete type family (supertypes declaring `name` + `owner_fqn` + all transitive subtypes)
/// for a method so finding references from either an interface or an impl finds ALL usages!
fn build_method_target(
    index: &WorkspaceIndex,
    owner_fqn: &str,
    method_name: &str,
    arity: Option<usize>,
) -> TargetSymbol {
    let mut is_private = false;
    let mut decl_file = None;

    if let Some(cls) = index.get_class(owner_fqn) {
        if let Some(m) = cls.methods.iter().find(|m| {
            m.name == method_name && arity.is_none_or(|a| m.params.len() == a)
        }) {
            is_private = m.modifiers.is_private;
            decl_file = cls.source_path.clone();
        }
    }

    let mut roots = HashSet::new();
    roots.insert(owner_fqn.to_string());

    // Include supertypes/interfaces that also declare `method_name` (so Impl.saveInfo links to Interface.saveInfo)
    if !is_private {
        let members = collect_class_members(index, owner_fqn, &[]);
        for rm in members.methods {
            if rm.method.name == method_name
                && rm.owner_fqn != "java.lang.Object"
                && arity.is_none_or(|a| rm.resolved_params.len() == a)
            {
                roots.insert(rm.owner_fqn);
            }
        }
    }

    let mut family = HashSet::new();
    for r in &roots {
        family.insert(r.clone());
        if !is_private {
            for sub in collect_all_subtypes(index, r) {
                family.insert(sub.fqn.clone());
            }
        }
    }

    TargetSymbol::Method {
        family_fqns: family,
        name: method_name.to_string(),
        arity,
        is_private,
        decl_file,
    }
}

fn build_field_target(index: &WorkspaceIndex, owner_fqn: &str, field_name: &str) -> TargetSymbol {
    let mut is_private = false;
    let mut decl_file = None;
    let mut family = HashSet::new();
    let mut lombok_accessors = Vec::new();
    family.insert(owner_fqn.to_string());

    if let Some(cls) = index.get_class(owner_fqn) {
        if let Some(f) = cls.fields.iter().find(|f| f.name == field_name) {
            is_private = f.modifiers.is_private;
            decl_file = cls.source_path.clone();

            // Collect Lombok-synthesized getter/setter/with methods pointing to this field
            for m in &cls.methods {
                if matches!(m.origin, ja_syntax::MemberOrigin::Lombok(_))
                    && m.name_range == f.name_range
                {
                    lombok_accessors.push((cls.fqn.clone(), m.name.clone(), m.params.len()));
                }
            }
            // Collect Lombok @Builder / @SuperBuilder fluent setter on `*Builder` nested class
            let builder_fqn = format!("{}.{}Builder", cls.fqn, cls.simple_name);
            if let Some(bcls) = index.get_class(&builder_fqn) {
                for m in &bcls.methods {
                    if m.name == field_name && matches!(m.origin, ja_syntax::MemberOrigin::Lombok(_)) {
                        lombok_accessors.push((bcls.fqn.clone(), m.name.clone(), m.params.len()));
                    }
                }
            }
        }
    }
    if !is_private {
        for sub in collect_all_subtypes(index, owner_fqn) {
            family.insert(sub.fqn.clone());
        }
    }

    TargetSymbol::Field {
        family_fqns: family,
        name: field_name.to_string(),
        is_private,
        decl_file,
        lombok_accessors,
    }
}

fn method_ref_name_node<'a>(node: Node<'a>) -> Option<Node<'a>> {
    node.child_by_field_name("name").or_else(|| {
        let count = node.named_child_count();
        if count >= 2 {
            node.named_child(count - 1)
        } else {
            None
        }
    })
}

#[allow(clippy::too_many_arguments)]
fn find_method_references(
    vfs: &Vfs,
    index: &WorkspaceIndex,
    candidates: &[PathBuf],
    family_fqns: &HashSet<String>,
    method_name: &str,
    arity: Option<usize>,
    include_declaration: bool,
    origin_path: &PathBuf,
    origin_pos: LineCol,
) -> Vec<NavLocation> {
    let mut results = Vec::new();

    for cand_path in candidates {
        let Some(doc) = vfs.get_or_read(cand_path) else {
            continue;
        };
        let Some(cand_stub) = index.get_file(cand_path) else {
            continue;
        };
        let Some(cand_tree) = parse_java(&doc.text) else {
            continue;
        };

        let mut stack = vec![cand_tree.root_node()];
        while let Some(node) = stack.pop() {
            match node.kind() {
                "method_invocation" => {
                    if let Some(name_n) = node.child_by_field_name("name") {
                        if name_n.utf8_text(doc.text.as_bytes()).ok() == Some(method_name) {
                            let call_arity =
                                node.child_by_field_name("arguments").map(count_arguments);
                            if arity.is_some() && call_arity.is_some() && arity != call_arity {
                                // Still descend into arguments in case of nested call
                            } else {
                                let ctx = build_scope_at(
                                    index,
                                    &cand_stub,
                                    &doc.text,
                                    &cand_tree,
                                    node.start_byte(),
                                );
                                let recv_fqn = if let Some(obj) = node.child_by_field_name("object")
                                {
                                    infer_expr_node(index, &ctx, obj, &doc.text).map(|e| e.ty.name)
                                } else {
                                    ctx.enclosing_class.map(|c| c.fqn.clone())
                                };
                                if recv_fqn
                                    .as_deref()
                                    .is_some_and(|f| family_fqns.contains(f))
                                {
                                    let rng = doc.byte_range_to_text_range(
                                        name_n.start_byte(),
                                        name_n.end_byte(),
                                    );
                                    if include_declaration
                                        || cand_path != origin_path
                                        || !rng.contains(origin_pos)
                                    {
                                        results.push(NavLocation {
                                            path: cand_path.clone(),
                                            range: rng,
                                        });
                                    }
                                }
                            }
                        }
                    }
                }
                "method_reference" => {
                    if let Some(name_n) = method_ref_name_node(node) {
                        if name_n.utf8_text(doc.text.as_bytes()).ok() == Some(method_name) {
                            let ctx = build_scope_at(
                                index,
                                &cand_stub,
                                &doc.text,
                                &cand_tree,
                                node.start_byte(),
                            );
                            if let Some(obj) = node.named_child(0) {
                                if let Some(recv) = infer_expr_node(index, &ctx, obj, &doc.text) {
                                    if family_fqns.contains(&recv.ty.name) {
                                        let rng = doc.byte_range_to_text_range(
                                            name_n.start_byte(),
                                            name_n.end_byte(),
                                        );
                                        results.push(NavLocation {
                                            path: cand_path.clone(),
                                            range: rng,
                                        });
                                    }
                                }
                            }
                        }
                    }
                }
                "method_declaration" if include_declaration => {
                    if let Some(name_n) = node.child_by_field_name("name") {
                        if name_n.utf8_text(doc.text.as_bytes()).ok() == Some(method_name) {
                            let rng = doc.byte_range_to_text_range(
                                name_n.start_byte(),
                                name_n.end_byte(),
                            );
                            if let Some(cls) = find_enclosing_class(&cand_stub, rng.start) {
                                if family_fqns.contains(&cls.fqn) {
                                    results.push(NavLocation {
                                        path: cand_path.clone(),
                                        range: rng,
                                    });
                                }
                            }
                        }
                    }
                }
                _ => {}
            }

            for i in (0..node.child_count()).rev() {
                if let Some(ch) = node.child(i) {
                    stack.push(ch);
                }
            }
        }
    }

    results
}

#[allow(clippy::too_many_arguments)]
fn find_field_references(
    vfs: &Vfs,
    index: &WorkspaceIndex,
    candidates: &[PathBuf],
    family_fqns: &HashSet<String>,
    field_name: &str,
    include_declaration: bool,
    origin_path: &PathBuf,
    origin_pos: LineCol,
) -> Vec<NavLocation> {
    let mut results = Vec::new();

    for cand_path in candidates {
        let Some(doc) = vfs.get_or_read(cand_path) else {
            continue;
        };
        let Some(cand_stub) = index.get_file(cand_path) else {
            continue;
        };
        let Some(cand_tree) = parse_java(&doc.text) else {
            continue;
        };

        let mut stack = vec![cand_tree.root_node()];
        while let Some(node) = stack.pop() {
            match node.kind() {
                "field_access" => {
                    if let Some(fn_node) = node.child_by_field_name("field") {
                        if fn_node.utf8_text(doc.text.as_bytes()).ok() == Some(field_name) {
                            let ctx = build_scope_at(
                                index,
                                &cand_stub,
                                &doc.text,
                                &cand_tree,
                                node.start_byte(),
                            );
                            if let Some(obj) = node.child_by_field_name("object") {
                                if let Some(recv) = infer_expr_node(index, &ctx, obj, &doc.text) {
                                    if family_fqns.contains(&recv.ty.name) {
                                        let rng = doc.byte_range_to_text_range(
                                            fn_node.start_byte(),
                                            fn_node.end_byte(),
                                        );
                                        if include_declaration
                                            || cand_path != origin_path
                                            || !rng.contains(origin_pos)
                                        {
                                            results.push(NavLocation {
                                                path: cand_path.clone(),
                                                range: rng,
                                            });
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
                "identifier" => {
                    if node.utf8_text(doc.text.as_bytes()).ok() == Some(field_name) {
                        let parent_kind = node.parent().map(|p| p.kind()).unwrap_or("");
                        // Skip member RHS of other expressions & method names
                        let is_field_decl = parent_kind == "variable_declarator"
                            && node.parent().and_then(|p| p.child_by_field_name("name"))
                                == Some(node)
                            && node
                                .parent()
                                .and_then(|p| p.parent())
                                .is_some_and(|gp| {
                                    matches!(gp.kind(), "field_declaration" | "constant_declaration")
                                });
                        let is_other_rhs = (parent_kind == "field_access"
                            && node.parent().and_then(|p| p.child_by_field_name("field"))
                                == Some(node))
                            || (parent_kind == "method_invocation"
                                && node.parent().and_then(|p| p.child_by_field_name("name"))
                                    == Some(node))
                            || parent_kind == "method_declaration"
                            || parent_kind == "formal_parameter";

                        if !is_other_rhs {
                            let rng = doc.byte_range_to_text_range(node.start_byte(), node.end_byte());
                            if let Some(cls) = find_enclosing_class(&cand_stub, rng.start) {
                                if family_fqns.contains(&cls.fqn) {
                                    if is_field_decl {
                                        if include_declaration {
                                            results.push(NavLocation {
                                                path: cand_path.clone(),
                                                range: rng,
                                            });
                                        }
                                    } else {
                                        // Make sure it's not shadowed by a local variable/parameter
                                        let ctx = build_scope_at(
                                            index,
                                            &cand_stub,
                                            &doc.text,
                                            &cand_tree,
                                            node.start_byte(),
                                        );
                                        if !ctx.locals.iter().any(|l| l.name == field_name)
                                            && (include_declaration
                                                || cand_path != origin_path
                                                || !rng.contains(origin_pos))
                                        {
                                            results.push(NavLocation {
                                                path: cand_path.clone(),
                                                range: rng,
                                            });
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
                _ => {}
            }

            for i in (0..node.child_count()).rev() {
                if let Some(ch) = node.child(i) {
                    stack.push(ch);
                }
            }
        }
    }

    results
}

#[allow(clippy::too_many_arguments)]
fn find_type_references(
    vfs: &Vfs,
    index: &WorkspaceIndex,
    candidates: &[PathBuf],
    target_fqn: &str,
    simple_name: &str,
    include_declaration: bool,
    origin_path: &PathBuf,
    origin_pos: LineCol,
) -> Vec<NavLocation> {
    let mut results = Vec::new();

    for cand_path in candidates {
        let Some(doc) = vfs.get_or_read(cand_path) else {
            continue;
        };
        let Some(cand_stub) = index.get_file(cand_path) else {
            continue;
        };
        // Quick file-level semantic pre-check: can `simple_name` even resolve to `target_fqn` in this file?
        let resolved_in_file = resolve_type_name(
            index,
            Some(&cand_stub),
            cand_stub.classes.first(),
            simple_name,
        );
        let explicitly_mentions_fqn = doc.text.contains(target_fqn);
        if resolved_in_file.as_deref() != Some(target_fqn) && !explicitly_mentions_fqn {
            continue;
        }

        let Some(cand_tree) = parse_java(&doc.text) else {
            continue;
        };

        let mut stack = vec![cand_tree.root_node()];
        while let Some(node) = stack.pop() {
            if matches!(node.kind(), "type_identifier" | "identifier")
                && node.utf8_text(doc.text.as_bytes()).ok() == Some(simple_name)
            {
                let parent = node.parent();
                let is_type_usage = match node.kind() {
                    "type_identifier" => true,
                    "identifier" => parent.is_some_and(|p| {
                        matches!(
                            p.kind(),
                            "class_declaration"
                                | "interface_declaration"
                                | "enum_declaration"
                                | "record_declaration"
                                | "annotation_type_declaration"
                                | "scoped_identifier"
                                | "marker_annotation"
                                | "annotation"
                                | "field_access"
                                | "method_invocation"
                                | "method_reference"
                                | "class_literal"
                        ) && !(p.kind() == "method_invocation"
                            && p.child_by_field_name("name") == Some(node))
                            && !(p.kind() == "field_access"
                                && p.child_by_field_name("field") == Some(node))
                    }),
                    _ => false,
                };

                if is_type_usage {
                    let is_decl = parent.is_some_and(|p| {
                        matches!(
                            p.kind(),
                            "class_declaration"
                                | "interface_declaration"
                                | "enum_declaration"
                                | "record_declaration"
                                | "annotation_type_declaration"
                        ) && p.child_by_field_name("name") == Some(node)
                    });
                    // Skip `import` statement itself if only showing usages, or include if matching exact FQN
                    let is_import_other = parent
                        .and_then(|p| if p.kind() == "scoped_identifier" { p.parent() } else { Some(p) })
                        .is_some_and(|gp| {
                            gp.kind() == "import_declaration"
                                && !gp
                                    .utf8_text(doc.text.as_bytes())
                                    .unwrap_or("")
                                    .contains(target_fqn)
                        });
                    if !is_import_other && (!is_decl || include_declaration) {
                        let rng = doc.byte_range_to_text_range(node.start_byte(), node.end_byte());
                        if include_declaration
                            || cand_path != origin_path
                            || !rng.contains(origin_pos)
                        {
                            results.push(NavLocation {
                                path: cand_path.clone(),
                                range: rng,
                            });
                        }
                    }
                }
            }

            for i in (0..node.child_count()).rev() {
                if let Some(ch) = node.child(i) {
                    stack.push(ch);
                }
            }
        }
    }

    results
}

/// Validate that the cursor is on a renameable identifier and return its range + placeholder.
pub fn prepare_rename(src: &str, pos: LineCol) -> Option<(TextRange, String)> {
    let idx = LineIndex::new(src);
    let byte_offset = idx.line_col_to_byte(src, pos);
    let (ident, start_b, end_b) = identifier_at_offset(src, byte_offset)?;
    if matches!(
        ident.as_str(),
        "this" | "super" | "class" | "void" | "return" | "public" | "private" | "static" | "final" | "var"
    ) {
        return None;
    }
    Some((
        TextRange {
            start: idx.byte_to_line_col(src, start_b),
            end: idx.byte_to_line_col(src, end_b),
        },
        ident,
    ))
}

/// Compute a workspace-wide (or local-scope) semantic rename edit map.
/// When renaming a Lombok field (`productId` -> `itemId`), automatically renames its
/// Lombok-synthesized `getProductId` -> `getItemId`, `setProductId` -> `setItemId`,
/// `withProductId` -> `withItemId`, `builder().productId` -> `builder().itemId`, and `DTO::getProductId`!
pub fn rename_symbol(
    vfs: &Vfs,
    index: &WorkspaceIndex,
    file: &FileStub,
    src: &str,
    tree: &Tree,
    pos: LineCol,
    new_name: &str,
) -> Option<WorkspaceEditMap> {
    if new_name.is_empty() || !new_name.chars().all(|c| c.is_alphanumeric() || c == '_' || c == '$') {
        return None;
    }

    let line_idx = LineIndex::new(src);
    let byte_offset = line_idx.line_col_to_byte(src, pos);
    let (old_ident, _, _) = identifier_at_offset(src, byte_offset)?;
    let target = classify_target_symbol(index, file, src, tree, byte_offset, pos, &old_ident);

    let refs = find_references_inner(vfs, index, file, src, tree, pos, true, false);
    if refs.is_empty() {
        return None;
    }
    let mut map: WorkspaceEditMap = HashMap::new();
    for loc in refs {
        map.entry(loc.path)
            .or_default()
            .push((loc.range, new_name.to_string()));
    }

    // Linked Lombok accessor rename when renaming a Lombok field!
    if let Some(TargetSymbol::Field {
        name: old_field,
        lombok_accessors,
        ..
    }) = target
    {
        let old_cap = capitalize_first(&old_field);
        let new_cap = capitalize_first(new_name);
        for (acc_owner, acc_name, acc_arity) in lombok_accessors {
            let new_acc_name = if acc_name == format!("get{old_cap}") {
                format!("get{new_cap}")
            } else if acc_name == format!("is{old_cap}") {
                format!("is{new_cap}")
            } else if acc_name == format!("set{old_cap}") {
                format!("set{new_cap}")
            } else if acc_name == format!("with{old_cap}") {
                format!("with{new_cap}")
            } else if acc_name == old_field {
                new_name.to_string()
            } else {
                continue;
            };

            let mut acc_family = HashSet::new();
            acc_family.insert(acc_owner.clone());
            for sub in collect_all_subtypes(index, &acc_owner) {
                acc_family.insert(sub.fqn.clone());
            }
            let acc_cands = index.candidate_files_for_identifier(&acc_name);
            let acc_refs = find_method_references(
                vfs,
                index,
                &acc_cands,
                &acc_family,
                &acc_name,
                Some(acc_arity),
                false,
                &file.path,
                pos,
            );
            for loc in acc_refs {
                let entry = map.entry(loc.path).or_default();
                if !entry.iter().any(|(r, _)| *r == loc.range) {
                    entry.push((loc.range, new_acc_name.clone()));
                }
            }
        }
    }

    Some(map)
}

fn capitalize_first(s: &str) -> String {
    let mut chars = s.chars();
    match chars.next() {
        Some(c) => format!("{}{}", c.to_uppercase(), chars.as_str()),
        None => String::new(),
    }
}

fn find_enclosing_method_node<'a>(root: Node<'a>, byte_offset: usize) -> Option<Node<'a>> {
    let mut cur = root.descendant_for_byte_range(byte_offset, byte_offset)?;
    loop {
        if matches!(
            cur.kind(),
            "method_declaration" | "constructor_declaration" | "compact_constructor_declaration"
        ) {
            return Some(cur);
        }
        cur = cur.parent()?;
    }
}

fn collect_ident_nodes(
    root: Node<'_>,
    src: &str,
    idx: &LineIndex,
    target: &str,
    skip_member_rhs: bool,
    on_match: &mut impl FnMut(TextRange),
) {
    let mut stack = vec![root];
    while let Some(node) = stack.pop() {
        if matches!(node.kind(), "identifier" | "type_identifier")
            && node.utf8_text(src.as_bytes()).ok() == Some(target)
        {
            let is_member_rhs = skip_member_rhs
                && node.parent().is_some_and(|p| {
                    (p.kind() == "field_access" && p.child_by_field_name("field") == Some(node))
                        || (p.kind() == "method_invocation"
                            && p.child_by_field_name("name") == Some(node))
                });
            if !is_member_rhs {
                let rng = TextRange {
                    start: idx.byte_to_line_col(src, node.start_byte()),
                    end: idx.byte_to_line_col(src, node.end_byte()),
                };
                on_match(rng);
            }
        }
        let count = node.child_count();
        for i in (0..count).rev() {
            if let Some(ch) = node.child(i) {
                stack.push(ch);
            }
        }
    }
}
