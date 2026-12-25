//! Context-aware Java completion engine with generic substitution, Lombok support,
//! package/import completion, snippet placeholders, and automatic import `TextEdit` generation.

use crate::scope::{build_scope_at, extract_dot_receiver, infer_expr_type};
use crate::types::{collect_class_members, format_method_signature};
use ja_bytecode::ClassKind;
use ja_index::WorkspaceIndex;
use ja_syntax::{FileStub, MemberOrigin};
use ja_vfs::{LineCol, LineIndex, TextRange};
use std::collections::HashSet;
use tree_sitter::Tree;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompletionItemKindSimple {
    Method,
    Constructor,
    Field,
    Variable,
    Class,
    Interface,
    Enum,
    Module,
    Keyword,
    Snippet,
}

#[derive(Debug, Clone)]
pub struct TextEditSimple {
    pub range: TextRange,
    pub new_text: String,
}

#[derive(Debug, Clone)]
pub struct CompletionResult {
    pub label: String,
    pub kind: CompletionItemKindSimple,
    pub detail: Option<String>,
    pub documentation: Option<String>,
    pub insert_text: String,
    pub is_snippet: bool,
    pub sort_text: String,
    pub filter_text: Option<String>,
    pub additional_edits: Vec<TextEditSimple>,
}

const JAVA_KEYWORDS: &[&str] = &[
    "public",
    "private",
    "protected",
    "static",
    "final",
    "abstract",
    "class",
    "interface",
    "enum",
    "record",
    "extends",
    "implements",
    "return",
    "new",
    "if",
    "else",
    "for",
    "while",
    "switch",
    "case",
    "break",
    "continue",
    "try",
    "catch",
    "finally",
    "throw",
    "throws",
    "import",
    "package",
    "void",
    "boolean",
    "int",
    "long",
    "double",
    "float",
    "var",
    "this",
    "super",
    "null",
    "true",
    "false",
    "instanceof",
    "synchronized",
];

/// Compute completions at `pos` inside `src`.
pub fn compute_completions(
    index: &WorkspaceIndex,
    file: &FileStub,
    src: &str,
    tree: &Tree,
    pos: LineCol,
) -> Vec<CompletionResult> {
    let line_idx = LineIndex::new(src);
    let byte_offset = line_idx.line_col_to_byte(src, pos);
    let line_text = line_idx.line_text(src, pos.line);
    let col_clamped = (pos.col as usize).min(line_text.len());
    let line_before = &line_text[..col_clamped];

    // 1. Import statement completion (`import java.util.|`)
    if let Some(trimmed) = line_before.trim_start().strip_prefix("import ") {
        let rest = trimmed.strip_prefix("static ").unwrap_or(trimmed).trim_start();
        return complete_import(index, rest);
    }

    let ctx = build_scope_at(index, file, src, tree, byte_offset);

    // 2. Member dot completion (`expr.|`)
    if let Some((receiver_expr, prefix)) = extract_dot_receiver(src, byte_offset) {
        if let Some(expr_ty) = infer_expr_type(index, &ctx, &receiver_expr) {
            return complete_members(index, &expr_ty.ty.name, &expr_ty.ty.type_args, expr_ty.ty.array_dims, expr_ty.is_static_class_ref, &prefix);
        }
        // Fallback: maybe user typed a package prefix like `java.util.|`
        let subpkgs = index.subpackages(&receiver_expr);
        let pkg_classes = index.classes_in_package(&receiver_expr);
        if !subpkgs.is_empty() || !pkg_classes.is_empty() {
            return complete_package_members(subpkgs, pkg_classes, &prefix);
        }
        return Vec::new();
    }

    // Extract current identifier prefix
    let (prefix, is_annotation) = extract_prefix_and_annotation(line_before);

    // 3. Annotation completion (`@Dat|`)
    if is_annotation {
        return complete_annotations(index, file, &prefix);
    }

    // 4. General identifier completion: locals -> fields -> methods -> types (with auto-import) -> keywords
    let mut items = Vec::new();
    let mut seen = HashSet::new();
    let prefix_lower = prefix.to_lowercase();

    // 4a. Local variables & parameters
    for lv in ctx.locals.iter().rev() {
        if !matches_prefix(&lv.name, &prefix_lower) || !seen.insert(format!("var:{}", lv.name)) {
            continue;
        }
        items.push(CompletionResult {
            label: lv.name.clone(),
            kind: CompletionItemKindSimple::Variable,
            detail: Some(lv.ty.simple_display_name()),
            documentation: Some(if lv.is_param {
                format!("Parameter `{}: {}`", lv.name, lv.ty)
            } else {
                format!("Local variable `{}: {}`", lv.name, lv.ty)
            }),
            insert_text: lv.name.clone(),
            is_snippet: false,
            sort_text: format!("00_{}", lv.name),
            filter_text: None,
            additional_edits: Vec::new(),
        });
    }

    // 4b. Enclosing class fields & methods
    if let Some(cls) = ctx.enclosing_class {
        let targs = cls
            .type_params
            .iter()
            .map(|tp| ja_bytecode::TypeRef::type_var(tp.name.clone()))
            .collect::<Vec<_>>();
        let members = collect_class_members(index, &cls.fqn, &targs);
        for f in members.fields {
            if !matches_prefix(&f.field.name, &prefix_lower)
                || !seen.insert(format!("field:{}", f.field.name))
            {
                continue;
            }
            items.push(CompletionResult {
                label: f.field.name.clone(),
                kind: CompletionItemKindSimple::Field,
                detail: Some(format!(
                    "{} ({})",
                    f.resolved_type.simple_display_name(),
                    short_owner(&f.owner_fqn)
                )),
                documentation: member_doc(f.field.javadoc.as_deref(), &f.field.origin),
                insert_text: f.field.name.clone(),
                is_snippet: false,
                sort_text: format!("01_{}", f.field.name),
                filter_text: None,
                additional_edits: Vec::new(),
            });
        }
        for m in members.methods {
            if m.method.is_constructor || !matches_prefix(&m.method.name, &prefix_lower) {
                continue;
            }
            let key = format!("method:{}/{}", m.method.name, m.resolved_params.len());
            if !seen.insert(key) {
                continue;
            }
            let (insert_text, is_snippet) = method_snippet(&m.method.name, &m.resolved_params);
            items.push(CompletionResult {
                label: method_label(&m.method.name, &m.resolved_params),
                kind: CompletionItemKindSimple::Method,
                detail: Some(m.resolved_return.simple_display_name()),
                documentation: Some(format!(
                    "```java\n{}\n```{}",
                    format_method_signature(&m),
                    origin_suffix(&m.method.origin, m.method.javadoc.as_deref())
                )),
                insert_text,
                is_snippet,
                sort_text: format!("02_{}", m.method.name),
                filter_text: Some(m.method.name.clone()),
                additional_edits: Vec::new(),
            });
        }
    }

    // 4b2. Statically imported fields & methods (`import static Foo.BAR;` / `import static Foo.*;`)
    for imp in &file.imports {
        if !imp.is_static {
            continue;
        }
        if imp.is_wildcard {
            let members = collect_class_members(index, &imp.path, &[]);
            for f in members.fields {
                if !f.field.modifiers.is_static
                    || !matches_prefix(&f.field.name, &prefix_lower)
                    || !seen.insert(format!("sfield:{}", f.field.name))
                {
                    continue;
                }
                items.push(CompletionResult {
                    label: f.field.name.clone(),
                    kind: CompletionItemKindSimple::Field,
                    detail: Some(format!(
                        "{} (static {})",
                        f.resolved_type.simple_display_name(),
                        short_owner(&f.owner_fqn)
                    )),
                    documentation: member_doc(f.field.javadoc.as_deref(), &f.field.origin),
                    insert_text: f.field.name.clone(),
                    is_snippet: false,
                    sort_text: format!("02a_{}", f.field.name),
                    filter_text: None,
                    additional_edits: Vec::new(),
                });
            }
            for m in members.methods {
                if !m.method.modifiers.is_static
                    || m.method.is_constructor
                    || !matches_prefix(&m.method.name, &prefix_lower)
                    || !seen.insert(format!("smethod:{}/{}", m.method.name, m.resolved_params.len()))
                {
                    continue;
                }
                let (insert_text, is_snippet) = method_snippet(&m.method.name, &m.resolved_params);
                items.push(CompletionResult {
                    label: method_label(&m.method.name, &m.resolved_params),
                    kind: CompletionItemKindSimple::Method,
                    detail: Some(format!(
                        "{} (static {})",
                        m.resolved_return.simple_display_name(),
                        short_owner(&m.owner_fqn)
                    )),
                    documentation: Some(format!(
                        "```java\n{}\n```",
                        format_method_signature(&m)
                    )),
                    insert_text,
                    is_snippet,
                    sort_text: format!("02b_{}", m.method.name),
                    filter_text: Some(m.method.name.clone()),
                    additional_edits: Vec::new(),
                });
            }
        } else if let Some((owner_fqn, member_name)) = imp.path.rsplit_once('.') {
            if !matches_prefix(member_name, &prefix_lower) {
                continue;
            }
            let members = collect_class_members(index, owner_fqn, &[]);
            for f in members.fields.into_iter().filter(|f| f.field.name == member_name) {
                if seen.insert(format!("sfield:{}", f.field.name)) {
                    items.push(CompletionResult {
                        label: f.field.name.clone(),
                        kind: CompletionItemKindSimple::Field,
                        detail: Some(format!(
                            "{} (static {})",
                            f.resolved_type.simple_display_name(),
                            short_owner(&f.owner_fqn)
                        )),
                        documentation: member_doc(f.field.javadoc.as_deref(), &f.field.origin),
                        insert_text: f.field.name.clone(),
                        is_snippet: false,
                        sort_text: format!("02a_{}", f.field.name),
                        filter_text: None,
                        additional_edits: Vec::new(),
                    });
                }
            }
            for m in members.methods.into_iter().filter(|m| m.method.name == member_name) {
                if seen.insert(format!("smethod:{}/{}", m.method.name, m.resolved_params.len())) {
                    let (insert_text, is_snippet) =
                        method_snippet(&m.method.name, &m.resolved_params);
                    items.push(CompletionResult {
                        label: method_label(&m.method.name, &m.resolved_params),
                        kind: CompletionItemKindSimple::Method,
                        detail: Some(format!(
                            "{} (static {})",
                            m.resolved_return.simple_display_name(),
                            short_owner(&m.owner_fqn)
                        )),
                        documentation: Some(format!(
                            "```java\n{}\n```",
                            format_method_signature(&m)
                        )),
                        insert_text,
                        is_snippet,
                        sort_text: format!("02b_{}", m.method.name),
                        filter_text: Some(m.method.name.clone()),
                        additional_edits: Vec::new(),
                    });
                }
            }
        }
    }

    // 4c. Types from workspace + JDK + JARs (with auto-import edits!)
    if !prefix.is_empty() {
        let classes = index.search_classes(&prefix, 40);
        for cls in classes {
            if !seen.insert(format!("class:{}", cls.fqn)) {
                continue;
            }
            let auto_import = compute_auto_import_edit(file, &cls.fqn);
            let kind = class_kind_to_completion(cls.kind);
            items.push(CompletionResult {
                label: cls.simple_name.clone(),
                kind,
                detail: Some(cls.fqn.clone()),
                documentation: cls.javadoc.clone(),
                insert_text: cls.simple_name.clone(),
                is_snippet: false,
                sort_text: format!(
                    "{}_{}",
                    if cls.source_path.is_some() { "03" } else { "04" },
                    cls.simple_name
                ),
                filter_text: Some(cls.simple_name.clone()),
                additional_edits: auto_import.into_iter().collect(),
            });
        }
    }

    // 4d. Java keywords
    for kw in JAVA_KEYWORDS {
        if matches_prefix(kw, &prefix_lower) {
            items.push(CompletionResult {
                label: (*kw).to_string(),
                kind: CompletionItemKindSimple::Keyword,
                detail: Some("keyword".to_string()),
                documentation: None,
                insert_text: (*kw).to_string(),
                is_snippet: false,
                sort_text: format!("09_{kw}"),
                filter_text: None,
                additional_edits: Vec::new(),
            });
        }
    }

    items
}

fn complete_members(
    index: &WorkspaceIndex,
    owner_fqn: &str,
    type_args: &[ja_bytecode::TypeRef],
    array_dims: u8,
    is_static_class_ref: bool,
    prefix: &str,
) -> Vec<CompletionResult> {
    let mut items = Vec::new();
    let prefix_lower = prefix.to_lowercase();

    if array_dims > 0 {
        if matches_prefix("length", &prefix_lower) {
            items.push(CompletionResult {
                label: "length".to_string(),
                kind: CompletionItemKindSimple::Field,
                detail: Some("int".to_string()),
                documentation: Some("Array length".to_string()),
                insert_text: "length".to_string(),
                is_snippet: false,
                sort_text: "00_length".to_string(),
                filter_text: None,
                additional_edits: Vec::new(),
            });
        }
        return items;
    }

    let members = collect_class_members(index, owner_fqn, type_args);
    let mut seen = HashSet::new();

    for f in members.fields {
        if is_static_class_ref && !f.field.modifiers.is_static {
            continue;
        }
        if !is_static_class_ref && f.field.modifiers.is_private && f.owner_fqn != owner_fqn {
            continue;
        }
        if !matches_prefix(&f.field.name, &prefix_lower) || !seen.insert(format!("f:{}", f.field.name)) {
            continue;
        }
        items.push(CompletionResult {
            label: f.field.name.clone(),
            kind: CompletionItemKindSimple::Field,
            detail: Some(f.resolved_type.simple_display_name()),
            documentation: member_doc(f.field.javadoc.as_deref(), &f.field.origin),
            insert_text: f.field.name.clone(),
            is_snippet: false,
            sort_text: format!(
                "{}_{}",
                if f.owner_fqn == owner_fqn { "00" } else { "02" },
                f.field.name
            ),
            filter_text: None,
            additional_edits: Vec::new(),
        });
    }

    for m in members.methods {
        if m.method.is_constructor {
            continue;
        }
        if is_static_class_ref && !m.method.modifiers.is_static {
            continue;
        }
        if !is_static_class_ref && m.method.modifiers.is_static {
            continue;
        }
        if !matches_prefix(&m.method.name, &prefix_lower) {
            continue;
        }
        let key = format!("m:{}/{}", m.method.name, m.resolved_params.len());
        if !seen.insert(key) {
            continue;
        }
        let (insert_text, is_snippet) = method_snippet(&m.method.name, &m.resolved_params);
        let tier = if m.owner_fqn == owner_fqn {
            "01"
        } else if m.owner_fqn == "java.lang.Object" {
            "05"
        } else {
            "03"
        };
        items.push(CompletionResult {
            label: method_label(&m.method.name, &m.resolved_params),
            kind: CompletionItemKindSimple::Method,
            detail: Some(m.resolved_return.simple_display_name()),
            documentation: Some(format!(
                "```java\n{}\n```\nDeclared in `{}`{}",
                format_method_signature(&m),
                m.owner_fqn,
                origin_suffix(&m.method.origin, m.method.javadoc.as_deref())
            )),
            insert_text,
            is_snippet,
            sort_text: format!("{tier}_{}", m.method.name),
            filter_text: Some(m.method.name.clone()),
            additional_edits: Vec::new(),
        });
    }

    if is_static_class_ref && matches_prefix("class", &prefix_lower) {
        items.push(CompletionResult {
            label: "class".to_string(),
            kind: CompletionItemKindSimple::Keyword,
            detail: Some(format!("Class<{}>", short_owner(owner_fqn))),
            documentation: None,
            insert_text: "class".to_string(),
            is_snippet: false,
            sort_text: "06_class".to_string(),
            filter_text: None,
            additional_edits: Vec::new(),
        });
    }

    items
}

fn complete_import(index: &WorkspaceIndex, typed: &str) -> Vec<CompletionResult> {
    let (pkg_prefix, filter) = match typed.rsplit_once('.') {
        Some((p, f)) => (p, f),
        None => ("", typed),
    };
    let subpkgs = index.subpackages(pkg_prefix);
    let classes = if pkg_prefix.is_empty() {
        Vec::new()
    } else {
        index.classes_in_package(pkg_prefix)
    };
    complete_package_members(subpkgs, classes, filter)
}

fn complete_package_members(
    subpkgs: Vec<String>,
    classes: Vec<std::sync::Arc<ja_syntax::ClassStub>>,
    filter: &str,
) -> Vec<CompletionResult> {
    let filter_lower = filter.to_lowercase();
    let mut items = Vec::new();
    for sp in subpkgs {
        if matches_prefix(&sp, &filter_lower) {
            items.push(CompletionResult {
                label: sp.clone(),
                kind: CompletionItemKindSimple::Module,
                detail: Some("package".to_string()),
                documentation: None,
                insert_text: sp.clone(),
                is_snippet: false,
                sort_text: format!("00_{sp}"),
                filter_text: None,
                additional_edits: Vec::new(),
            });
        }
    }
    for cls in classes {
        if cls.enclosing_fqn.is_some() {
            continue;
        }
        if matches_prefix(&cls.simple_name, &filter_lower) {
            items.push(CompletionResult {
                label: cls.simple_name.clone(),
                kind: class_kind_to_completion(cls.kind),
                detail: Some(cls.fqn.clone()),
                documentation: cls.javadoc.clone(),
                insert_text: cls.simple_name.clone(),
                is_snippet: false,
                sort_text: format!("01_{}", cls.simple_name),
                filter_text: None,
                additional_edits: Vec::new(),
            });
        }
    }
    items
}

fn complete_annotations(
    index: &WorkspaceIndex,
    file: &FileStub,
    prefix: &str,
) -> Vec<CompletionResult> {
    let mut items = Vec::new();
    let candidates = index.search_classes(prefix, 60);
    for cls in candidates {
        if cls.kind != ClassKind::Annotation {
            continue;
        }
        let auto_import = compute_auto_import_edit(file, &cls.fqn);
        items.push(CompletionResult {
            label: cls.simple_name.clone(),
            kind: CompletionItemKindSimple::Interface,
            detail: Some(cls.fqn.clone()),
            documentation: cls.javadoc.clone(),
            insert_text: cls.simple_name.clone(),
            is_snippet: false,
            sort_text: format!("00_{}", cls.simple_name),
            filter_text: None,
            additional_edits: auto_import.into_iter().collect(),
        });
    }
    items
}

/// Compute an auto-import `TextEditSimple` if `fqn` is not already imported, not in `java.lang`,
/// and not in the same package as `file`.
pub fn compute_auto_import_edit(file: &FileStub, fqn: &str) -> Option<TextEditSimple> {
    if !fqn.contains('.') {
        return None;
    }
    let (pkg, _) = fqn.rsplit_once('.')?;
    if pkg == "java.lang" {
        return None;
    }
    if file.package.as_deref() == Some(pkg) {
        return None;
    }
    if file.imports.iter().any(|imp| {
        !imp.is_static && (imp.path == fqn || (imp.is_wildcard && imp.path == pkg))
    }) {
        return None;
    }

    let insert_line = if let Some(last_imp) = file.imports.last() {
        last_imp.range.end.line + 1
    } else if let Some(pkg_range) = file.package_range {
        pkg_range.end.line + 1
    } else {
        0
    };

    let prefix_nl = if file.imports.is_empty() && file.package_range.is_some() {
        "\n"
    } else {
        ""
    };
    let new_text = format!("{prefix_nl}import {fqn};\n");
    let pos = LineCol {
        line: insert_line,
        col: 0,
    };
    Some(TextEditSimple {
        range: TextRange::new(pos, pos),
        new_text,
    })
}

fn extract_prefix_and_annotation(line_before: &str) -> (String, bool) {
    let mut start = line_before.len();
    for (i, ch) in line_before.char_indices().rev() {
        if ch.is_alphanumeric() || ch == '_' || ch == '$' {
            start = i;
        } else {
            break;
        }
    }
    let prefix = line_before[start..].to_string();
    let is_ann = start > 0 && line_before.as_bytes()[start - 1] == b'@';
    (prefix, is_ann)
}

fn matches_prefix(candidate: &str, prefix_lower: &str) -> bool {
    if prefix_lower.is_empty() {
        return true;
    }
    candidate.to_lowercase().contains(prefix_lower)
}

fn method_label(name: &str, params: &[(String, ja_bytecode::TypeRef, bool)]) -> String {
    let args: Vec<String> = params
        .iter()
        .map(|(pn, pt, _)| format!("{} {}", pt.simple_display_name(), pn))
        .collect();
    format!("{name}({})", args.join(", "))
}

fn method_snippet(name: &str, params: &[(String, ja_bytecode::TypeRef, bool)]) -> (String, bool) {
    if params.is_empty() {
        (format!("{name}()"), false)
    } else {
        let placeholders: Vec<String> = params
            .iter()
            .enumerate()
            .map(|(i, (pn, _, _))| format!("${{{}:{pn}}}", i + 1))
            .collect();
        (format!("{name}({})", placeholders.join(", ")), true)
    }
}

fn short_owner(fqn: &str) -> &str {
    fqn.rsplit('.').next().unwrap_or(fqn)
}

fn class_kind_to_completion(k: ClassKind) -> CompletionItemKindSimple {
    match k {
        ClassKind::Class | ClassKind::Record => CompletionItemKindSimple::Class,
        ClassKind::Interface | ClassKind::Annotation => CompletionItemKindSimple::Interface,
        ClassKind::Enum => CompletionItemKindSimple::Enum,
    }
}

fn member_doc(javadoc: Option<&str>, origin: &MemberOrigin) -> Option<String> {
    let mut parts = Vec::new();
    if let MemberOrigin::Lombok(ann) = origin {
        parts.push(format!("✨ Synthesized by Lombok `{ann}`"));
    }
    if let Some(doc) = javadoc {
        parts.push(doc.to_string());
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts.join("\n\n"))
    }
}

fn origin_suffix(origin: &MemberOrigin, javadoc: Option<&str>) -> String {
    let mut out = String::new();
    if let MemberOrigin::Lombok(ann) = origin {
        out.push_str(&format!("\n\n✨ *Synthesized by Lombok `{ann}`*"));
    }
    if let Some(doc) = javadoc {
        out.push_str("\n\n");
        out.push_str(doc);
    }
    out
}
