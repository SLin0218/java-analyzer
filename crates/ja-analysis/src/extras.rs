//! Fast native diagnostics, Inlay Hints (`var` type + parameter names),
//! Semantic Tokens, Type Hierarchy, and Call Hierarchy.

use crate::navigation::{class_to_location, NavLocation};
use crate::scope::{build_scope_at, count_arguments, identifier_at_offset, infer_expr_node};
use crate::types::{collect_class_members, find_enclosing_class, resolve_type_name};
use ja_bytecode::ClassKind;
use ja_index::WorkspaceIndex;
use ja_syntax::{parse_java, ClassStub, FileStub};
use ja_vfs::{LineCol, LineIndex, TextRange, Vfs};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use tree_sitter::{Node, Tree};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NativeSeverity {
    Error,
    Warning,
    Hint,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NativeDiagnosticTag {
    Unnecessary,
    Deprecated,
}

#[derive(Debug, Clone)]
pub struct NativeDiagnostic {
    pub range: TextRange,
    pub severity: NativeSeverity,
    pub message: String,
    pub source: &'static str,
    pub tags: Vec<NativeDiagnosticTag>,
}

/// Fast (< 5ms) native diagnostics: syntax errors + unused/duplicate imports.
pub fn compute_native_diagnostics(file: &FileStub, src: &str) -> Vec<NativeDiagnostic> {
    compute_native_diagnostics_with_index(None, file, src, None)
}

fn has_deprecated_annotation(anns: &[ja_syntax::AnnotationStub], javadoc: Option<&str>) -> bool {
    if anns
        .iter()
        .any(|a| a.simple_name == "Deprecated" || a.name == "java.lang.Deprecated")
    {
        return true;
    }
    javadoc.is_some_and(|doc| doc.contains("@deprecated"))
}

fn is_deprecated_class(cls: &ClassStub) -> bool {
    has_deprecated_annotation(&cls.annotations, cls.javadoc.as_deref())
}

/// Fast (< 5ms) native diagnostics: syntax errors, unused/duplicate imports (`Unnecessary`),
/// and `@Deprecated` class / method / field usages (`Deprecated`) when `index` is provided.
pub fn compute_native_diagnostics_with_index(
    index: Option<&WorkspaceIndex>,
    file: &FileStub,
    src: &str,
    tree: Option<&Tree>,
) -> Vec<NativeDiagnostic> {
    let mut diags = Vec::new();

    // 1. Tree-sitter syntax errors
    for err in &file.syntax_errors {
        diags.push(NativeDiagnostic {
            range: err.range,
            severity: NativeSeverity::Error,
            message: err.message.clone(),
            source: "java-analyzer",
            tags: Vec::new(),
        });
    }

    let owned_tree;
    let tree_ref = match tree {
        Some(t) => Some(t),
        None => {
            owned_tree = parse_java(src);
            owned_tree.as_ref()
        }
    };

    // 2. Unused, duplicate & redundant explicit imports (tagged `Unnecessary` so editors dim/fade them)
    if !file.imports.is_empty() {
        let used = collect_used_import_identifiers(src, file, tree_ref);
        let mut seen_imports: HashSet<(&str, bool, bool)> = HashSet::new();
        for imp in &file.imports {
            let key = (imp.path.as_str(), imp.is_static, imp.is_wildcard);
            if !seen_imports.insert(key) {
                diags.push(NativeDiagnostic {
                    range: imp.range,
                    severity: NativeSeverity::Warning,
                    message: format!("Duplicate import `{}`", imp.path),
                    source: "java-analyzer",
                    tags: vec![NativeDiagnosticTag::Unnecessary],
                });
                continue;
            }
            if !imp.is_static && !imp.is_wildcard {
                if let Some((pkg_part, _simple)) = imp.path.rsplit_once('.') {
                    if pkg_part == "java.lang" {
                        diags.push(NativeDiagnostic {
                            range: imp.range,
                            severity: NativeSeverity::Warning,
                            message: format!("Redundant import `{}` (already in java.lang)", imp.path),
                            source: "java-analyzer",
                            tags: vec![NativeDiagnosticTag::Unnecessary],
                        });
                        continue;
                    }
                    if file.package.as_deref() == Some(pkg_part) {
                        diags.push(NativeDiagnostic {
                            range: imp.range,
                            severity: NativeSeverity::Warning,
                            message: format!("Redundant import `{}` (same package)", imp.path),
                            source: "java-analyzer",
                            tags: vec![NativeDiagnosticTag::Unnecessary],
                        });
                        continue;
                    }
                }
            }
            if !imp.is_wildcard {
                if let Some(simple) = imp.path.rsplit('.').next() {
                    if !used.contains(simple) {
                        diags.push(NativeDiagnostic {
                            range: imp.range,
                            severity: NativeSeverity::Warning,
                            message: format!("Unused import `{}`", imp.path),
                            source: "java-analyzer",
                            tags: vec![NativeDiagnosticTag::Unnecessary],
                        });
                    }
                }
            }
        }
    }

    // 3. Instant native `@Deprecated` type / method / field usage checks (tagged `Deprecated`)
    if let Some(index) = index {
        if let Some(t) = tree_ref {
            collect_deprecation_diagnostics(index, file, src, t, &mut diags);
        }
    }

    diags
}

/// Collect identifiers referenced in code & Javadoc `@link`/`@see`/`@throws` tags,
/// ignoring normal comments, string literals, `package`, and `import` declarations.
fn collect_used_import_identifiers(
    src: &str,
    file: &FileStub,
    tree: Option<&Tree>,
) -> HashSet<String> {
    let mut used = HashSet::new();
    let Some(tree) = tree else {
        // Fallback when no CST is available
        let first_imp = file.imports.first().map(|i| i.range.start.line).unwrap_or(0);
        let last_imp = file.imports.last().map(|i| i.range.end.line).unwrap_or(0);
        for (idx_line, line_text) in src.lines().enumerate() {
            let ln = idx_line as u32;
            if ln >= first_imp && ln <= last_imp {
                continue;
            }
            for tok in line_text.split(|c: char| !c.is_alphanumeric() && c != '_' && c != '$') {
                if !tok.is_empty() {
                    used.insert(tok.to_string());
                }
            }
        }
        return used;
    };

    let mut stack = vec![tree.root_node()];
    while let Some(node) = stack.pop() {
        match node.kind() {
            "import_declaration"
            | "package_declaration"
            | "line_comment"
            | "string_literal"
            | "text_block"
            | "character_literal" => continue,
            "block_comment" => {
                if let Ok(text) = node.utf8_text(src.as_bytes()) {
                    if text.starts_with("/**") {
                        extract_javadoc_referenced_types(text, &mut used);
                    }
                }
                continue;
            }
            "identifier" | "type_identifier" => {
                if let Ok(tok) = node.utf8_text(src.as_bytes()) {
                    if !tok.is_empty() {
                        used.insert(tok.to_string());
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
    used
}

fn extract_javadoc_referenced_types(javadoc: &str, out: &mut HashSet<String>) {
    // Capture type names referenced in `@see Type`, `@throws Type`, `@exception Type`,
    // `{@link Type#member}`, `{@linkplain Type}`, `{@value Type#CONST}`
    for tag in ["@linkplain", "@link", "@see", "@throws", "@exception", "@value"] {
        let mut rest = javadoc;
        while let Some(pos) = rest.find(tag) {
            let after = &rest[pos + tag.len()..];
            // Ensure tag boundary (followed by whitespace)
            if after.chars().next().is_some_and(|c| c.is_whitespace()) {
                let trimmed = after.trim_start();
                let target: String = trimmed
                    .chars()
                    .take_while(|c| c.is_alphanumeric() || matches!(c, '_' | '$' | '.'))
                    .collect();
                if let Some(simple) = target.rsplit('.').next() {
                    if !simple.is_empty() {
                        out.insert(simple.to_string());
                    }
                }
            }
            rest = after;
        }
    }
}

fn node_suppresses_deprecation(node: Node<'_>, src: &str) -> bool {
    let mut c = node.walk();
    for ch in node.children(&mut c) {
        if ch.kind() == "modifiers" {
            if let Ok(text) = ch.utf8_text(src.as_bytes()) {
                if text.contains("SuppressWarnings")
                    && (text.contains("\"deprecation\"") || text.contains("\"all\""))
                {
                    return true;
                }
            }
        }
    }
    false
}

fn collect_method_local_types<F>(
    method_node: Node<'_>,
    src: &str,
    enclosing: Option<&ClassStub>,
    resolve_cached: &mut F,
) -> HashMap<String, Arc<ClassStub>>
where
    F: FnMut(&str, Option<&ClassStub>) -> Option<Arc<ClassStub>>,
{
    let mut locals = HashMap::new();
    let mut stack = vec![method_node];
    while let Some(n) = stack.pop() {
        match n.kind() {
            "formal_parameter" | "spread_parameter" => {
                if let (Some(ty_n), Some(name_n)) = (
                    n.child_by_field_name("type"),
                    n.child_by_field_name("name"),
                ) {
                    if let (Ok(ty_txt), Ok(name_txt)) = (
                        ty_n.utf8_text(src.as_bytes()),
                        name_n.utf8_text(src.as_bytes()),
                    ) {
                        let base = ty_txt.split('<').next().unwrap_or(ty_txt).trim().trim_end_matches("[]").trim();
                        if let Some(cls) = resolve_cached(base, enclosing) {
                            locals.insert(name_txt.to_string(), cls);
                        }
                    }
                }
            }
            "local_variable_declaration" => {
                if let Some(ty_n) = n.child_by_field_name("type") {
                    if let Ok(ty_txt) = ty_n.utf8_text(src.as_bytes()) {
                        let base = ty_txt.split('<').next().unwrap_or(ty_txt).trim().trim_end_matches("[]").trim();
                        if base != "var" {
                            if let Some(cls) = resolve_cached(base, enclosing) {
                                let mut c = n.walk();
                                for ch in n.children(&mut c) {
                                    if ch.kind() == "variable_declarator" {
                                        if let Some(name_n) = ch.child_by_field_name("name") {
                                            if let Ok(name_txt) = name_n.utf8_text(src.as_bytes()) {
                                                locals.insert(name_txt.to_string(), cls.clone());
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
            _ => {}
        }
        for i in (0..n.child_count()).rev() {
            if let Some(ch) = n.child(i) {
                stack.push(ch);
            }
        }
    }
    locals
}

fn collect_deprecation_diagnostics(
    index: &WorkspaceIndex,
    file: &FileStub,
    src: &str,
    tree: &Tree,
    out: &mut Vec<NativeDiagnostic>,
) {
    let idx = LineIndex::new(src);
    let primary_cls = file.classes.first();
    let mut type_cache: HashMap<String, Option<Arc<ClassStub>>> = HashMap::new();
    let mut resolve_cached = |name: &str, enclosing: Option<&ClassStub>| -> Option<Arc<ClassStub>> {
        if let Some(cached) = type_cache.get(name) {
            return cached.clone();
        }
        let fqn = resolve_type_name(index, Some(file), enclosing, name);
        let cls = fqn.and_then(|f| index.get_class(&f));
        type_cache.insert(name.to_string(), cls.clone());
        cls
    };

    // Build quick field-name -> receiver ClassStub map for enclosing classes
    let mut field_type_map: HashMap<String, Arc<ClassStub>> = HashMap::new();
    for c in &file.classes {
        for f in &c.fields {
            if let Some(fc) = resolve_cached(&f.ty.name, Some(c)) {
                field_type_map.insert(f.name.clone(), fc);
            }
        }
    }

    // Walk with a recursive helper so `@SuppressWarnings("deprecation")` and method-scoped locals
    // naturally apply to the exact enclosing subtree.
    #[allow(clippy::too_many_arguments)]
    fn visit<F>(
        node: Node<'_>,
        index: &WorkspaceIndex,
        file: &FileStub,
        primary_cls: Option<&ClassStub>,
        src: &str,
        idx: &LineIndex,
        field_type_map: &HashMap<String, Arc<ClassStub>>,
        local_types: &HashMap<String, Arc<ClassStub>>,
        resolve_cached: &mut F,
        out: &mut Vec<NativeDiagnostic>,
    ) where
        F: FnMut(&str, Option<&ClassStub>) -> Option<Arc<ClassStub>>,
    {
        match node.kind() {
            "import_declaration" | "package_declaration" => return,
            "class_declaration"
            | "interface_declaration"
            | "enum_declaration"
            | "annotation_type_declaration"
            | "record_declaration"
            | "field_declaration"
            | "local_variable_declaration" => {
                if node_suppresses_deprecation(node, src) {
                    return;
                }
            }
            "method_declaration" | "constructor_declaration" => {
                if node_suppresses_deprecation(node, src) {
                    return;
                }
                let start = idx.byte_to_line_col(src, node.start_byte());
                let enclosing = find_enclosing_class(file, start).or(primary_cls);
                let mut merged_locals = local_types.clone();
                merged_locals.extend(collect_method_local_types(
                    node,
                    src,
                    enclosing,
                    resolve_cached,
                ));
                for i in 0..node.child_count() {
                    if let Some(ch) = node.child(i) {
                        visit(
                            ch,
                            index,
                            file,
                            primary_cls,
                            src,
                            idx,
                            field_type_map,
                            &merged_locals,
                            resolve_cached,
                            out,
                        );
                    }
                }
                return;
            }
            "type_identifier" => {
                let parent_kind = node.parent().map(|p| p.kind()).unwrap_or("");
                if matches!(
                    parent_kind,
                    "class_declaration"
                        | "interface_declaration"
                        | "enum_declaration"
                        | "annotation_type_declaration"
                        | "record_declaration"
                        | "type_parameter"
                ) {
                    return;
                }
                if let Ok(name) = node.utf8_text(src.as_bytes()) {
                    if name.len() <= 1 || name == "var" {
                        return;
                    }
                    let start = idx.byte_to_line_col(src, node.start_byte());
                    let enclosing = find_enclosing_class(file, start).or(primary_cls);
                    if let Some(target) = resolve_cached(name, enclosing) {
                        if enclosing.is_some_and(|e| e.fqn == target.fqn) {
                            return;
                        }
                        if is_deprecated_class(&target) {
                            let end = idx.byte_to_line_col(src, node.end_byte());
                            out.push(NativeDiagnostic {
                                range: TextRange::new(start, end),
                                severity: NativeSeverity::Warning,
                                message: format!("`{}` is deprecated", target.simple_name),
                                source: "java-analyzer",
                                tags: vec![NativeDiagnosticTag::Deprecated],
                            });
                        }
                    }
                }
            }
            "method_invocation" => {
                if let Some(name_n) = node.child_by_field_name("name") {
                    if let Ok(mname) = name_n.utf8_text(src.as_bytes()) {
                        let start = idx.byte_to_line_col(src, node.start_byte());
                        let enclosing = find_enclosing_class(file, start).or(primary_cls);
                        let recv_cls = if let Some(obj) = node.child_by_field_name("object") {
                            let obj_text = obj.utf8_text(src.as_bytes()).unwrap_or("").trim();
                            if obj_text == "this" {
                                enclosing.and_then(|c| index.get_class(&c.fqn))
                            } else if let Some(lc) = local_types.get(obj_text) {
                                Some(lc.clone())
                            } else if let Some(fc) = field_type_map.get(obj_text) {
                                Some(fc.clone())
                            } else if obj.kind() == "identifier"
                                && obj_text.chars().next().is_some_and(|c| c.is_uppercase())
                            {
                                resolve_cached(obj_text, enclosing)
                            } else {
                                None
                            }
                        } else {
                            enclosing.and_then(|c| index.get_class(&c.fqn))
                        };

                        if let Some(rc) = recv_cls {
                            let deprecated_method = rc.methods.iter().any(|m| {
                                m.name == mname
                                    && has_deprecated_annotation(
                                        &m.annotations,
                                        m.javadoc.as_deref(),
                                    )
                            });
                            if deprecated_method {
                                let mstart = idx.byte_to_line_col(src, name_n.start_byte());
                                let mend = idx.byte_to_line_col(src, name_n.end_byte());
                                out.push(NativeDiagnostic {
                                    range: TextRange::new(mstart, mend),
                                    severity: NativeSeverity::Warning,
                                    message: format!(
                                        "`{}.{mname}()` is deprecated",
                                        rc.simple_name
                                    ),
                                    source: "java-analyzer",
                                    tags: vec![NativeDiagnosticTag::Deprecated],
                                });
                            }
                        }
                    }
                }
            }
            "field_access" => {
                if let (Some(obj), Some(field_n)) = (
                    node.child_by_field_name("object"),
                    node.child_by_field_name("field"),
                ) {
                    if let Ok(fname) = field_n.utf8_text(src.as_bytes()) {
                        let start = idx.byte_to_line_col(src, node.start_byte());
                        let enclosing = find_enclosing_class(file, start).or(primary_cls);
                        let obj_text = obj.utf8_text(src.as_bytes()).unwrap_or("").trim();
                        let recv_cls = if obj_text == "this" {
                            enclosing.and_then(|c| index.get_class(&c.fqn))
                        } else if let Some(lc) = local_types.get(obj_text) {
                            Some(lc.clone())
                        } else if let Some(fc) = field_type_map.get(obj_text) {
                            Some(fc.clone())
                        } else if obj.kind() == "identifier"
                            && obj_text.chars().next().is_some_and(|c| c.is_uppercase())
                        {
                            resolve_cached(obj_text, enclosing)
                        } else {
                            None
                        };

                        if let Some(rc) = recv_cls {
                            let deprecated_field = rc.fields.iter().any(|f| {
                                f.name == fname
                                    && has_deprecated_annotation(
                                        &f.annotations,
                                        f.javadoc.as_deref(),
                                    )
                            });
                            if deprecated_field {
                                let fstart = idx.byte_to_line_col(src, field_n.start_byte());
                                let fend = idx.byte_to_line_col(src, field_n.end_byte());
                                out.push(NativeDiagnostic {
                                    range: TextRange::new(fstart, fend),
                                    severity: NativeSeverity::Warning,
                                    message: format!("`{}.{fname}` is deprecated", rc.simple_name),
                                    source: "java-analyzer",
                                    tags: vec![NativeDiagnosticTag::Deprecated],
                                });
                            }
                        }
                    }
                }
            }
            _ => {}
        }

        for i in 0..node.child_count() {
            if let Some(ch) = node.child(i) {
                visit(
                    ch,
                    index,
                    file,
                    primary_cls,
                    src,
                    idx,
                    field_type_map,
                    local_types,
                    resolve_cached,
                    out,
                );
            }
        }
    }

    let empty_locals = HashMap::new();
    visit(
        tree.root_node(),
        index,
        file,
        primary_cls,
        src,
        &idx,
        &field_type_map,
        &empty_locals,
        &mut resolve_cached,
        out,
    );
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InlayHintKindSimple {
    Type,
    Parameter,
}

#[derive(Debug, Clone)]
pub struct InlayHintItem {
    pub position: LineCol,
    pub label: String,
    pub kind: InlayHintKindSimple,
}

/// Compute Inlay Hints (`var` inferred types & method call parameter names) within `range`.
pub fn compute_inlay_hints(
    index: &WorkspaceIndex,
    file: &FileStub,
    src: &str,
    tree: &Tree,
    range: TextRange,
) -> Vec<InlayHintItem> {
    let idx = LineIndex::new(src);
    let mut hints = Vec::new();
    let mut stack = vec![tree.root_node()];

    while let Some(node) = stack.pop() {
        let start_lc = idx.byte_to_line_col(src, node.start_byte());
        let end_lc = idx.byte_to_line_col(src, node.end_byte());
        if end_lc < range.start || start_lc > range.end {
            continue;
        }

        match node.kind() {
            "local_variable_declaration" => {
                if let Some(ty_node) = node.child_by_field_name("type") {
                    if ty_node.utf8_text(src.as_bytes()).ok() == Some("var") {
                        let ctx = build_scope_at(index, file, src, tree, node.start_byte());
                        let mut c = node.walk();
                        for ch in node.children(&mut c) {
                            if ch.kind() == "variable_declarator" {
                                if let (Some(name_n), Some(val_n)) = (
                                    ch.child_by_field_name("name"),
                                    ch.child_by_field_name("value"),
                                ) {
                                    if let Some(inferred) = infer_expr_node(index, &ctx, val_n, src) {
                                        hints.push(InlayHintItem {
                                            position: idx.byte_to_line_col(src, name_n.end_byte()),
                                            label: format!(": {}", inferred.ty.simple_display_name()),
                                            kind: InlayHintKindSimple::Type,
                                        });
                                    }
                                }
                            }
                        }
                    }
                }
            }
            "method_invocation" => {
                if let (Some(name_n), Some(args_n)) = (
                    node.child_by_field_name("name"),
                    node.child_by_field_name("arguments"),
                ) {
                    let arg_nodes: Vec<Node<'_>> = {
                        let mut v = Vec::new();
                        let mut c = args_n.walk();
                        for ch in args_n.children(&mut c) {
                            if ch.is_named() {
                                v.push(ch);
                            }
                        }
                        v
                    };
                    if !arg_nodes.is_empty() {
                        let ctx = build_scope_at(index, file, src, tree, node.start_byte());
                        let owner_fqn = if let Some(obj) = node.child_by_field_name("object") {
                            infer_expr_node(index, &ctx, obj, src).map(|e| (e.ty.name, e.ty.type_args))
                        } else {
                            ctx.enclosing_class.map(|c| (c.fqn.clone(), Vec::new()))
                        };
                        if let Some((fqn, targs)) = owner_fqn {
                            let mname = name_n.utf8_text(src.as_bytes()).unwrap_or("");
                            let members = collect_class_members(index, &fqn, &targs);
                            if let Some(rm) = members.methods.iter().find(|m| {
                                m.method.name == mname
                                    && m.resolved_params.len() == count_arguments(args_n)
                            }) {
                                for (arg_n, (pname, _, _)) in
                                    arg_nodes.iter().zip(rm.resolved_params.iter())
                                {
                                    let arg_txt = arg_n.utf8_text(src.as_bytes()).unwrap_or("");
                                    // Skip noisy hints when argument already matches param name or param is synthetic `arg0`
                                    if arg_txt == pname || pname.starts_with("arg") {
                                        continue;
                                    }
                                    hints.push(InlayHintItem {
                                        position: idx.byte_to_line_col(src, arg_n.start_byte()),
                                        label: format!("{pname}:"),
                                        kind: InlayHintKindSimple::Parameter,
                                    });
                                }
                            }
                        }
                    }
                }
            }
            _ => {}
        }

        let count = node.child_count();
        for i in (0..count).rev() {
            if let Some(ch) = node.child(i) {
                stack.push(ch);
            }
        }
    }

    hints
}

/// Raw semantic token before LSP delta encoding.
/// Token type indices match the legend registered in `ja-lsp`:
/// 0=namespace, 1=type, 2=class, 3=interface, 4=enum, 5=typeParameter,
/// 6=parameter, 7=variable, 8=property, 9=enumMember, 10=method, 11=decorator
#[derive(Debug, Clone)]
pub struct SemanticTokenRaw {
    pub line: u32,
    pub col: u32,
    pub length: u32,
    pub token_type: u32,
    pub modifiers_bitset: u32,
}

pub fn compute_semantic_tokens(
    index: &WorkspaceIndex,
    file: &FileStub,
    src: &str,
    tree: &Tree,
) -> Vec<SemanticTokenRaw> {
    let idx = LineIndex::new(src);
    let mut tokens = Vec::new();
    let mut stack = vec![tree.root_node()];

    // Quick lookup sets for fast highlighting
    let mut type_param_names = HashSet::new();
    for cls in &file.classes {
        for tp in &cls.type_params {
            type_param_names.insert(tp.name.as_str());
        }
    }

    while let Some(node) = stack.pop() {
        let kind = node.kind();
        let tok_type: Option<(u32, u32)> = match kind {
            "type_identifier" => {
                let txt = node.utf8_text(src.as_bytes()).unwrap_or("");
                if type_param_names.contains(txt) {
                    Some((5, 0)) // typeParameter
                } else if let Some(fqn) = resolve_type_name(index, Some(file), None, txt) {
                    match index.get_class(&fqn).map(|c| c.kind) {
                        Some(ClassKind::Interface) => Some((3, 0)),
                        Some(ClassKind::Enum) => Some((4, 0)),
                        Some(ClassKind::Annotation) => Some((11, 0)),
                        _ => Some((2, 0)),
                    }
                } else {
                    Some((1, 0))
                }
            }
            "identifier" => {
                if let Some(p) = node.parent() {
                    match p.kind() {
                        "class_declaration" | "record_declaration" if p.child_by_field_name("name") == Some(node) => Some((2, 1)),
                        "interface_declaration" if p.child_by_field_name("name") == Some(node) => Some((3, 1)),
                        "enum_declaration" if p.child_by_field_name("name") == Some(node) => Some((4, 1)),
                        "method_declaration" | "method_invocation" if p.child_by_field_name("name") == Some(node) => Some((10, 0)),
                        "formal_parameter" if p.child_by_field_name("name") == Some(node) => Some((6, 0)),
                        "enum_constant" if p.child_by_field_name("name") == Some(node) => Some((9, 2)),
                        "marker_annotation" | "annotation" if p.child_by_field_name("name") == Some(node) => Some((11, 0)),
                        "field_access" if p.child_by_field_name("field") == Some(node) => Some((8, 0)),
                        _ => None,
                    }
                } else {
                    None
                }
            }
            _ => None,
        };

        if let Some((tt, mods)) = tok_type {
            let start = idx.byte_to_line_col(src, node.start_byte());
            let end = idx.byte_to_line_col(src, node.end_byte());
            if start.line == end.line && end.col > start.col {
                tokens.push(SemanticTokenRaw {
                    line: start.line,
                    col: start.col,
                    length: end.col - start.col,
                    token_type: tt,
                    modifiers_bitset: mods,
                });
            }
        }

        let count = node.child_count();
        for i in (0..count).rev() {
            if let Some(ch) = node.child(i) {
                stack.push(ch);
            }
        }
    }

    tokens.sort_by_key(|t| (t.line, t.col));
    tokens
}

#[derive(Debug, Clone)]
pub struct TypeHierarchyNode {
    pub fqn: String,
    pub simple_name: String,
    pub kind: ClassKind,
    pub location: NavLocation,
}

pub fn type_hierarchy_supertypes(index: &WorkspaceIndex, fqn: &str) -> Vec<TypeHierarchyNode> {
    let Some(cls) = index.get_class(fqn) else {
        return Vec::new();
    };
    let owner_file = cls.source_path.as_deref().and_then(|p| index.get_file(p));
    let mut parents = Vec::new();
    if let Some(sup) = &cls.super_class {
        let rfqn = resolve_type_name(index, owner_file.as_deref(), Some(&cls), &sup.name)
            .unwrap_or_else(|| sup.name.clone());
        if let Some(pcls) = index.get_class(&rfqn) {
            if let Some(loc) = class_to_location(index, &pcls, None) {
                parents.push(class_to_hierarchy_node(&pcls, loc));
            }
        }
    }
    for iface in &cls.interfaces {
        let rfqn = resolve_type_name(index, owner_file.as_deref(), Some(&cls), &iface.name)
            .unwrap_or_else(|| iface.name.clone());
        if let Some(pcls) = index.get_class(&rfqn) {
            if let Some(loc) = class_to_location(index, &pcls, None) {
                parents.push(class_to_hierarchy_node(&pcls, loc));
            }
        }
    }
    parents
}

pub fn type_hierarchy_subtypes(index: &WorkspaceIndex, fqn: &str) -> Vec<TypeHierarchyNode> {
    index
        .direct_subtypes(fqn)
        .into_iter()
        .filter_map(|sub| {
            let loc = class_to_location(index, &sub, None)?;
            Some(class_to_hierarchy_node(&sub, loc))
        })
        .collect()
}

fn class_to_hierarchy_node(cls: &ClassStub, loc: NavLocation) -> TypeHierarchyNode {
    TypeHierarchyNode {
        fqn: cls.fqn.clone(),
        simple_name: cls.simple_name.clone(),
        kind: cls.kind,
        location: loc,
    }
}

#[derive(Debug, Clone)]
pub struct CallHierarchyEdge {
    pub caller_name: String,
    pub owner_fqn: String,
    pub path: PathBuf,
    pub declaration_range: TextRange,
    pub call_ranges: Vec<TextRange>,
}

/// Find incoming callers of `method_name` across workspace files using the identifier inverted index.
pub fn call_hierarchy_incoming(
    vfs: &Vfs,
    index: &WorkspaceIndex,
    method_name: &str,
) -> Vec<CallHierarchyEdge> {
    let candidates = index.candidate_files_for_identifier(method_name);
    let mut edges = Vec::new();

    for path in candidates {
        let Some(doc) = vfs.get_or_read(&path) else {
            continue;
        };
        let Some(fstub) = index.get_file(&path) else {
            continue;
        };
        let Some(tree) = parse_java(&doc.text) else {
            continue;
        };

        let mut stack = vec![tree.root_node()];
        while let Some(node) = stack.pop() {
            if node.kind() == "method_invocation" {
                if let Some(n) = node.child_by_field_name("name") {
                    if n.utf8_text(doc.text.as_bytes()).ok() == Some(method_name) {
                        let call_rng = doc.byte_range_to_text_range(n.start_byte(), n.end_byte());
                        if let Some((caller_name, decl_rng, owner_fqn)) =
                            find_enclosing_method_stub(&fstub, call_rng.start)
                        {
                            edges.push(CallHierarchyEdge {
                                caller_name,
                                owner_fqn,
                                path: path.clone(),
                                declaration_range: decl_rng,
                                call_ranges: vec![call_rng],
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
    edges
}

/// Find outgoing method calls inside the method declared at `decl_pos`.
pub fn call_hierarchy_outgoing(
    index: &WorkspaceIndex,
    file: &FileStub,
    src: &str,
    tree: &Tree,
    decl_pos: LineCol,
) -> Vec<CallHierarchyEdge> {
    let idx = LineIndex::new(src);
    let byte = idx.line_col_to_byte(src, decl_pos);
    let Some(mut cur) = tree.root_node().descendant_for_byte_range(byte, byte) else {
        return Vec::new();
    };
    while !matches!(cur.kind(), "method_declaration" | "constructor_declaration") {
        let Some(p) = cur.parent() else {
            return Vec::new();
        };
        cur = p;
    }

    let mut edges = Vec::new();
    let mut stack = vec![cur];
    while let Some(node) = stack.pop() {
        if node.kind() == "method_invocation" {
            if let Some(n) = node.child_by_field_name("name") {
                if let Ok(mname) = n.utf8_text(src.as_bytes()) {
                    let call_rng = TextRange {
                        start: idx.byte_to_line_col(src, n.start_byte()),
                        end: idx.byte_to_line_col(src, n.end_byte()),
                    };
                    if let Some(loc) =
                        crate::navigation::goto_definition(index, file, src, tree, call_rng.start)
                    {
                        edges.push(CallHierarchyEdge {
                            caller_name: mname.to_string(),
                            owner_fqn: String::new(),
                            path: loc.path,
                            declaration_range: loc.range,
                            call_ranges: vec![call_rng],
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
    edges
}

fn find_enclosing_method_stub(
    file: &FileStub,
    pos: LineCol,
) -> Option<(String, TextRange, String)> {
    let cls = find_enclosing_class(file, pos)?;
    for m in &cls.methods {
        if m.full_range.contains(pos) {
            return Some((m.name.clone(), m.name_range, cls.fqn.clone()));
        }
    }
    None
}

/// Resolve the FQN of a class under cursor (used by `prepareTypeHierarchy`).
pub fn resolve_class_at_pos(
    index: &WorkspaceIndex,
    file: &FileStub,
    src: &str,
    pos: LineCol,
) -> Option<TypeHierarchyNode> {
    let idx = LineIndex::new(src);
    let byte = idx.line_col_to_byte(src, pos);
    let (ident, _, _) = identifier_at_offset(src, byte)?;
    let enclosing = find_enclosing_class(file, pos);
    let fqn = resolve_type_name(index, Some(file), enclosing, &ident)?;
    let cls = index.get_class(&fqn)?;
    let loc = class_to_location(index, &cls, None)?;
    Some(class_to_hierarchy_node(&cls, loc))
}
