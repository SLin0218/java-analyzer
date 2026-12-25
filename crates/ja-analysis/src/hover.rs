//! Hover documentation & Signature Help (`foo(a, b, |)`).

use crate::scope::{build_scope_at, count_arguments, identifier_at_offset, infer_expr_node};
use crate::types::{collect_class_members, format_method_signature, resolve_type_name};
use ja_bytecode::ClassKind;
use ja_index::WorkspaceIndex;
use ja_syntax::{ClassStub, FileStub, MemberOrigin};
use ja_vfs::{LineCol, LineIndex, TextRange};
use tree_sitter::Tree;

#[derive(Debug, Clone)]
pub struct HoverResult {
    pub markdown: String,
    pub range: Option<TextRange>,
}

#[derive(Debug, Clone)]
pub struct SignatureItem {
    pub label: String,
    pub documentation: Option<String>,
    pub params: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct SignatureHelpResult {
    pub signatures: Vec<SignatureItem>,
    pub active_signature: u32,
    pub active_parameter: u32,
}

/// Compute rich Markdown hover info at `pos`.
pub fn compute_hover(
    index: &WorkspaceIndex,
    file: &FileStub,
    src: &str,
    tree: &Tree,
    pos: LineCol,
) -> Option<HoverResult> {
    let line_idx = LineIndex::new(src);
    let byte_offset = line_idx.line_col_to_byte(src, pos);
    let ctx = build_scope_at(index, file, src, tree, byte_offset);

    let root = tree.root_node();
    let target_byte = byte_offset.min(src.len().saturating_sub(1));
    let node = root.descendant_for_byte_range(target_byte, target_byte)?;
    let node_rng = TextRange {
        start: line_idx.byte_to_line_col(src, node.start_byte()),
        end: line_idx.byte_to_line_col(src, node.end_byte()),
    };

    if let Some(parent) = node.parent() {
        // 1. Method invocation hover
        if parent.kind() == "method_invocation" && parent.child_by_field_name("name") == Some(node) {
            let mname = node.utf8_text(src.as_bytes()).ok()?;
            let arg_count = parent
                .child_by_field_name("arguments")
                .map(count_arguments)
                .unwrap_or(0);
            let (owner_fqn, type_args) = if let Some(obj) = parent.child_by_field_name("object") {
                let r = infer_expr_node(index, &ctx, obj, src)?;
                (r.ty.name, r.ty.type_args)
            } else if let Some(cls) = ctx.enclosing_class {
                (cls.fqn.clone(), Vec::new())
            } else {
                return None;
            };
            let members = collect_class_members(index, &owner_fqn, &type_args);
            if let Some(rm) = members
                .methods
                .iter()
                .find(|m| m.method.name == mname && m.resolved_params.len() == arg_count)
                .or_else(|| members.methods.iter().find(|m| m.method.name == mname))
            {
                let mut md = format!("```java\n{}\n```\n\nDeclared in `{}`", format_method_signature(rm), rm.owner_fqn);
                if let MemberOrigin::Lombok(ann) = &rm.method.origin {
                    md.push_str(&format!("\n\n✨ *Synthesized by Lombok `{ann}`*"));
                }
                let doc_opt = rm.method.javadoc.clone().or_else(|| {
                    if matches!(rm.method.origin, MemberOrigin::Bytecode) {
                        index
                            .get_class(&rm.owner_fqn)
                            .and_then(|c| index.get_external_javadoc(&c).method_docs.get(mname).cloned())
                    } else {
                        None
                    }
                });
                if let Some(doc) = doc_opt {
                    md.push_str("\n\n---\n\n");
                    md.push_str(&doc);
                }
                return Some(HoverResult {
                    markdown: md,
                    range: Some(node_rng),
                });
            }
        }

        // 2. Field access hover
        if parent.kind() == "field_access" && parent.child_by_field_name("field") == Some(node) {
            let fname = node.utf8_text(src.as_bytes()).ok()?;
            if let Some(obj) = parent.child_by_field_name("object") {
                if let Some(r) = infer_expr_node(index, &ctx, obj, src) {
                    let members = collect_class_members(index, &r.ty.name, &r.ty.type_args);
                    if let Some(rf) = members.fields.iter().find(|f| f.field.name == fname) {
                        let mp = rf.field.modifiers.display_prefix();
                        let mut md = format!(
                            "```java\n{}{}{} {}\n```\n\nField of `{}`",
                            mp,
                            if mp.is_empty() { "" } else { " " },
                            rf.resolved_type.simple_display_name(),
                            rf.field.name,
                            rf.owner_fqn
                        );
                        if let MemberOrigin::Lombok(ann) = &rf.field.origin {
                            md.push_str(&format!("\n\n✨ *Synthesized by Lombok `{ann}`*"));
                        }
                        let doc_opt = rf.field.javadoc.clone().or_else(|| {
                            if matches!(rf.field.origin, MemberOrigin::Bytecode) {
                                index
                                    .get_class(&rf.owner_fqn)
                                    .and_then(|c| index.get_external_javadoc(&c).field_docs.get(fname).cloned())
                            } else {
                                None
                            }
                        });
                        if let Some(doc) = doc_opt {
                            md.push_str("\n\n---\n\n");
                            md.push_str(&doc);
                        }
                        return Some(HoverResult {
                            markdown: md,
                            range: Some(node_rng),
                        });
                    }
                }
            }
        }
    }

    let (ident, start_b, end_b) = identifier_at_offset(src, byte_offset)?;
    let ident_range = TextRange {
        start: line_idx.byte_to_line_col(src, start_b),
        end: line_idx.byte_to_line_col(src, end_b),
    };

    // 3. Local variable / parameter
    if let Some(lv) = ctx.locals.iter().rev().find(|l| l.name == ident) {
        let role = if lv.is_param { "Parameter" } else { "Local variable" };
        let md = format!("```java\n{} {}\n```\n\n{role}", lv.ty, lv.name);
        return Some(HoverResult {
            markdown: md,
            range: Some(ident_range),
        });
    }

    // 4. Field or method in enclosing class
    if let Some(cls) = ctx.enclosing_class {
        let members = collect_class_members(index, &cls.fqn, &[]);
        if let Some(rf) = members.fields.iter().find(|f| f.field.name == ident) {
            let mp = rf.field.modifiers.display_prefix();
            let mut md = format!(
                "```java\n{}{}{} {}\n```\n\nField of `{}`",
                mp,
                if mp.is_empty() { "" } else { " " },
                rf.resolved_type.simple_display_name(),
                rf.field.name,
                rf.owner_fqn
            );
            if let MemberOrigin::Lombok(ann) = &rf.field.origin {
                md.push_str(&format!("\n\n✨ *Synthesized by Lombok `{ann}`*"));
            }
            if let Some(doc) = &rf.field.javadoc {
                md.push_str("\n\n---\n\n");
                md.push_str(doc);
            }
            return Some(HoverResult {
                markdown: md,
                range: Some(ident_range),
            });
        }
        if let Some(rm) = members.methods.iter().find(|m| m.method.name == ident) {
            let mut md = format!(
                "```java\n{}\n```\n\nDeclared in `{}`",
                format_method_signature(rm),
                rm.owner_fqn
            );
            if let Some(doc) = &rm.method.javadoc {
                md.push_str("\n\n---\n\n");
                md.push_str(doc);
            }
            return Some(HoverResult {
                markdown: md,
                range: Some(ident_range),
            });
        }
    }

    // 4b. Statically imported field / method hover
    for imp in &file.imports {
        if !imp.is_static {
            continue;
        }
        let owner_fqn = if imp.is_wildcard {
            Some(imp.path.as_str())
        } else {
            imp.path
                .rsplit_once('.')
                .filter(|(_, m)| *m == ident)
                .map(|(o, _)| o)
        };
        if let Some(owner) = owner_fqn {
            let members = collect_class_members(index, owner, &[]);
            if let Some(rf) = members.fields.iter().find(|f| f.field.name == ident) {
                let mp = rf.field.modifiers.display_prefix();
                let md = format!(
                    "```java\n{}{}{} {}\n```\n\nStatic field of `{}`",
                    mp,
                    if mp.is_empty() { "" } else { " " },
                    rf.resolved_type.simple_display_name(),
                    rf.field.name,
                    rf.owner_fqn
                );
                return Some(HoverResult {
                    markdown: md,
                    range: Some(ident_range),
                });
            }
            if let Some(rm) = members.methods.iter().find(|m| m.method.name == ident) {
                let md = format!(
                    "```java\n{}\n```\n\nStatic method of `{}`",
                    format_method_signature(rm),
                    rm.owner_fqn
                );
                return Some(HoverResult {
                    markdown: md,
                    range: Some(ident_range),
                });
            }
        }
    }

    // 5. Type hover
    if let Some(fqn) = resolve_type_name(index, Some(file), ctx.enclosing_class, &ident) {
        if let Some(cls) = index.get_class(&fqn) {
            let ext_doc = if cls.javadoc.is_none() && matches!(cls.origin, MemberOrigin::Bytecode) {
                index.get_external_javadoc(&cls).class_doc.clone()
            } else {
                None
            };
            return Some(HoverResult {
                markdown: format_class_hover(&cls, ext_doc.as_deref()),
                range: Some(ident_range),
            });
        }
    }

    None
}

fn format_class_hover(cls: &ClassStub, external_javadoc: Option<&str>) -> String {
    let kw = match cls.kind {
        ClassKind::Class => "class",
        ClassKind::Interface => "interface",
        ClassKind::Enum => "enum",
        ClassKind::Annotation => "@interface",
        ClassKind::Record => "record",
    };
    let mods = cls.modifiers.display_prefix();
    let tps = if cls.type_params.is_empty() {
        String::new()
    } else {
        let names: Vec<_> = cls.type_params.iter().map(|t| t.name.as_str()).collect();
        format!("<{}>", names.join(", "))
    };
    let mut md = format!(
        "```java\n{}{}{} {}{}\n```\n\n`{}`",
        mods,
        if mods.is_empty() { "" } else { " " },
        kw,
        cls.simple_name,
        tps,
        cls.fqn
    );
    if let Some(doc) = cls.javadoc.as_deref().or(external_javadoc) {
        md.push_str("\n\n---\n\n");
        md.push_str(doc);
    }
    md
}

/// Compute Signature Help when the cursor is inside a method or constructor call's `(...)`.
pub fn compute_signature_help(
    index: &WorkspaceIndex,
    file: &FileStub,
    src: &str,
    tree: &Tree,
    pos: LineCol,
) -> Option<SignatureHelpResult> {
    let line_idx = LineIndex::new(src);
    let byte_offset = line_idx.line_col_to_byte(src, pos);
    let ctx = build_scope_at(index, file, src, tree, byte_offset);

    // Scan backward from cursor to find the enclosing unmatched '(' and count top-level commas
    let before = &src[..byte_offset.min(src.len())];
    let bytes = before.as_bytes();
    let mut depth = 0usize;
    let mut active_param = 0u32;
    let mut open_paren_idx = None;

    for i in (0..bytes.len()).rev() {
        match bytes[i] {
            b')' => depth += 1,
            b'(' => {
                if depth == 0 {
                    open_paren_idx = Some(i);
                    break;
                }
                depth -= 1;
            }
            b',' if depth == 0 => active_param += 1,
            b';' | b'{' | b'}' if depth == 0 => return None,
            _ => {}
        }
    }

    let open_idx = open_paren_idx?;
    let before_paren = before[..open_idx].trim_end();
    let mut name_start = before_paren.len();
    for (i, ch) in before_paren.char_indices().rev() {
        if ch.is_alphanumeric() || ch == '_' || ch == '$' {
            name_start = i;
        } else {
            break;
        }
    }
    let callee_name = &before_paren[name_start..];
    if callee_name.is_empty() {
        return None;
    }

    let before_name = before_paren[..name_start].trim_end();

    // Constructor `new Foo(` vs method `expr.foo(` vs local `foo(`
    let (owner_fqn, type_args, is_ctor) = if before_name.ends_with("new") {
        let fqn = resolve_type_name(index, Some(file), ctx.enclosing_class, callee_name)?;
        (fqn, Vec::new(), true)
    } else if before_name.ends_with('.') {
        let (recv_expr, _) = crate::scope::extract_dot_receiver(src, open_idx)?;
        let et = crate::scope::infer_expr_type(index, &ctx, &recv_expr)?;
        (et.ty.name, et.ty.type_args, false)
    } else {
        let cls = ctx.enclosing_class?;
        (cls.fqn.clone(), Vec::new(), false)
    };

    let members = collect_class_members(index, &owner_fqn, &type_args);
    let matching: Vec<_> = members
        .methods
        .iter()
        .filter(|m| {
            if is_ctor {
                m.method.is_constructor
            } else {
                !m.method.is_constructor && m.method.name == callee_name
            }
        })
        .collect();

    if matching.is_empty() {
        return None;
    }

    let mut active_sig = 0u32;
    let signatures: Vec<SignatureItem> = matching
        .iter()
        .enumerate()
        .map(|(idx_s, rm)| {
            if rm.resolved_params.len() > active_param as usize && active_sig == 0 {
                active_sig = idx_s as u32;
            }
            let params = rm
                .resolved_params
                .iter()
                .map(|(pn, pt, va)| {
                    if *va && pt.array_dims > 0 {
                        let mut el = pt.clone();
                        el.array_dims -= 1;
                        format!("{}... {pn}", el.simple_display_name())
                    } else {
                        format!("{} {pn}", pt.simple_display_name())
                    }
                })
                .collect();
            SignatureItem {
                label: format_method_signature(rm),
                documentation: rm.method.javadoc.clone(),
                params,
            }
        })
        .collect();

    Some(SignatureHelpResult {
        signatures,
        active_signature: active_sig,
        active_parameter: active_param,
    })
}
