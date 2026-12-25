//! Code Actions (Quick Fixes & Source Generation):
//! - Auto-import unresolved class names
//! - Organize & sort imports (removing unused imports)
//! - Generate Getters & Setters / Constructor / `toString()`
//! - Implement missing interface / abstract methods (`@Override`)

use crate::completion::compute_auto_import_edit;
use crate::scope::identifier_at_offset;
use crate::types::{collect_class_members, find_enclosing_class, resolve_type_name};
use ja_index::WorkspaceIndex;
use ja_syntax::{ClassStub, FileStub, MemberOrigin};
use ja_vfs::{LineCol, LineIndex, TextRange};
use std::collections::{BTreeSet, HashSet};

#[derive(Debug, Clone)]
pub struct ActionEdit {
    pub range: TextRange,
    pub new_text: String,
}

#[derive(Debug, Clone)]
pub struct CodeActionResult {
    pub title: String,
    pub kind: String,
    pub is_preferred: bool,
    pub edits: Vec<ActionEdit>,
}

/// Compute all applicable Quick Fixes and Source Actions at `range`.
pub fn compute_code_actions(
    index: &WorkspaceIndex,
    file: &FileStub,
    src: &str,
    range: TextRange,
) -> Vec<CodeActionResult> {
    let mut actions = Vec::new();
    let line_idx = LineIndex::new(src);
    let byte_offset = line_idx.line_col_to_byte(src, range.start);
    let enclosing = find_enclosing_class(file, range.start);

    // 1. Quick Fix: Import unresolved class at cursor
    if let Some((ident, _, _)) = identifier_at_offset(src, byte_offset) {
        if ident.chars().next().is_some_and(|c| c.is_uppercase())
            && resolve_type_name(index, Some(file), enclosing, &ident).is_none()
        {
            let fqns = index.find_fqns_by_simple_name(&ident);
            for (i, fqn) in fqns.into_iter().take(6).enumerate() {
                if let Some(edit) = compute_auto_import_edit(file, &fqn) {
                    actions.push(CodeActionResult {
                        title: format!("Import '{fqn}'"),
                        kind: "quickfix".to_string(),
                        is_preferred: i == 0,
                        edits: vec![ActionEdit {
                            range: edit.range,
                            new_text: edit.new_text,
                        }],
                    });
                }
            }
        }
    }

    // 2. Source Action: Organize Imports
    if let Some(org_action) = build_organize_imports_action(file, src) {
        actions.push(org_action);
    }

    // 3. Refactoring actions on selected range / enclosing method:
    //    Extract Local Variable, Extract Constant, Surround with try/catch, Add throws Exception
    if range.start != range.end {
        if let Some(act) = build_extract_variable_action(src, &line_idx, range) {
            actions.push(act);
        }
        if let Some(cls) = enclosing {
            if let Some(act) = build_extract_constant_action(src, &line_idx, cls, range) {
                actions.push(act);
            }
        }
        if let Some(act) = build_surround_try_catch_action(src, &line_idx, range) {
            actions.push(act);
        }
    }

    // 4. Source Actions inside a class: Add throws, Implement methods, Generate Getters/Setters, Constructor, toString, equals/hashCode
    if let Some(cls) = enclosing {
        if let Some(throws_act) = build_add_throws_action(src, &line_idx, cls, range.start) {
            actions.push(throws_act);
        }
        if let Some(impl_act) = build_implement_methods_action(index, file, cls) {
            actions.push(impl_act);
        }
        if let Some(gs_act) = build_generate_getters_setters_action(cls) {
            actions.push(gs_act);
        }
        if let Some(ctor_act) = build_generate_constructor_action(cls) {
            actions.push(ctor_act);
        }
        if let Some(ts_act) = build_generate_to_string_action(cls) {
            actions.push(ts_act);
        }
        if let Some(eq_act) = build_generate_equals_hashcode_action(cls) {
            actions.push(eq_act);
        }
    }

    actions
}

fn build_organize_imports_action(file: &FileStub, src: &str) -> Option<CodeActionResult> {
    if file.imports.is_empty() {
        return None;
    }

    let first_line = file.imports.first()?.range.start.line;
    let last_line = file.imports.last()?.range.end.line;

    // Collect identifiers used outside import statements
    let line_idx = LineIndex::new(src);
    let mut used_outside = HashSet::new();
    for (line_no, line_text) in src.lines().enumerate() {
        let ln = line_no as u32;
        if ln >= first_line && ln <= last_line {
            continue;
        }
        for tok in line_text.split(|c: char| !c.is_alphanumeric() && c != '_' && c != '$') {
            if !tok.is_empty() {
                used_outside.insert(tok);
            }
        }
    }

    let mut normal_imports = BTreeSet::new();
    let mut java_imports = BTreeSet::new();
    let mut static_imports = BTreeSet::new();

    for imp in &file.imports {
        let keep = if imp.is_wildcard {
            true
        } else {
            let simple = imp.path.rsplit('.').next().unwrap_or("");
            used_outside.contains(simple)
        };
        if !keep {
            continue;
        }
        let stmt = format!(
            "import {}{}{};",
            if imp.is_static { "static " } else { "" },
            imp.path,
            if imp.is_wildcard { ".*" } else { "" }
        );
        if imp.is_static {
            static_imports.insert(stmt);
        } else if imp.path.starts_with("java.") || imp.path.starts_with("javax.") {
            java_imports.insert(stmt);
        } else {
            normal_imports.insert(stmt);
        }
    }

    let mut groups: Vec<String> = Vec::new();
    if !normal_imports.is_empty() {
        groups.push(normal_imports.into_iter().collect::<Vec<_>>().join("\n"));
    }
    if !java_imports.is_empty() {
        groups.push(java_imports.into_iter().collect::<Vec<_>>().join("\n"));
    }
    if !static_imports.is_empty() {
        groups.push(static_imports.into_iter().collect::<Vec<_>>().join("\n"));
    }

    let new_block = groups.join("\n\n");
    let end_col = line_idx.line_text(src, last_line).encode_utf16().count() as u32;

    Some(CodeActionResult {
        title: "Organize Imports".to_string(),
        kind: "source.organizeImports".to_string(),
        is_preferred: false,
        edits: vec![ActionEdit {
            range: TextRange::new(
                LineCol {
                    line: first_line,
                    col: 0,
                },
                LineCol {
                    line: last_line,
                    col: end_col,
                },
            ),
            new_text: new_block,
        }],
    })
}

fn build_implement_methods_action(
    index: &WorkspaceIndex,
    file: &FileStub,
    cls: &ClassStub,
) -> Option<CodeActionResult> {
    if cls.interfaces.is_empty() && cls.super_class.is_none() {
        return None;
    }

    let own_methods: HashSet<(String, usize)> = cls
        .methods
        .iter()
        .map(|m| (m.name.clone(), m.params.len()))
        .collect();

    let mut missing = Vec::new();
    for iface in &cls.interfaces {
        let fqn = resolve_type_name(index, Some(file), Some(cls), &iface.name)
            .unwrap_or_else(|| iface.name.clone());
        let members = collect_class_members(index, &fqn, &iface.type_args);
        for rm in members.methods {
            if rm.owner_fqn == "java.lang.Object"
                || rm.method.is_constructor
                || rm.method.modifiers.is_static
                || rm.method.modifiers.is_default
            {
                continue;
            }
            if !own_methods.contains(&(rm.method.name.clone(), rm.resolved_params.len())) {
                missing.push(rm);
            }
        }
    }

    if missing.is_empty() {
        return None;
    }

    let mut code = String::from("\n");
    for rm in &missing {
        let params_str: Vec<String> = rm
            .resolved_params
            .iter()
            .map(|(pn, pt, _)| format!("{} {pn}", pt.simple_display_name()))
            .collect();
        let ret = rm.resolved_return.simple_display_name();
        let body = if ret == "void" {
            "// TODO: implement"
        } else if matches!(ret.as_str(), "int" | "long" | "short" | "byte" | "double" | "float") {
            "return 0;"
        } else if ret == "boolean" {
            "return false;"
        } else {
            "return null;"
        };
        code.push_str(&format!(
            "    @Override\n    public {ret} {}({}) {{\n        {body}\n    }}\n\n",
            rm.method.name,
            params_str.join(", ")
        ));
    }

    let insert_pos = LineCol {
        line: cls.full_range.end.line,
        col: 0,
    };
    Some(CodeActionResult {
        title: format!("Implement {} missing method(s)", missing.len()),
        kind: "quickfix".to_string(),
        is_preferred: true,
        edits: vec![ActionEdit {
            range: TextRange::new(insert_pos, insert_pos),
            new_text: code,
        }],
    })
}

fn build_generate_getters_setters_action(cls: &ClassStub) -> Option<CodeActionResult> {
    let instance_fields: Vec<_> = cls
        .fields
        .iter()
        .filter(|f| {
            !f.modifiers.is_static
                && !f.is_enum_constant
                && matches!(f.origin, MemberOrigin::Source)
        })
        .collect();
    if instance_fields.is_empty() {
        return None;
    }

    let mut code = String::from("\n");
    let mut count = 0;
    for f in instance_fields {
        let mut chars = f.name.chars();
        let cap = match chars.next() {
            Some(c) => format!("{}{}", c.to_uppercase(), chars.as_str()),
            None => continue,
        };
        let ty_str = f.ty.simple_display_name();
        let getter = if ty_str == "boolean" {
            format!("is{cap}")
        } else {
            format!("get{cap}")
        };
        if !cls.methods.iter().any(|m| m.name == getter && m.params.is_empty()) {
            code.push_str(&format!(
                "    public {ty_str} {getter}() {{\n        return this.{};\n    }}\n\n",
                f.name
            ));
            count += 1;
        }
        if !f.modifiers.is_final {
            let setter = format!("set{cap}");
            if !cls.methods.iter().any(|m| m.name == setter && m.params.len() == 1) {
                code.push_str(&format!(
                    "    public void {setter}({ty_str} {}) {{\n        this.{} = {};\n    }}\n\n",
                    f.name, f.name, f.name
                ));
                count += 1;
            }
        }
    }

    if count == 0 {
        return None;
    }
    let insert_pos = LineCol {
        line: cls.full_range.end.line,
        col: 0,
    };
    Some(CodeActionResult {
        title: "Generate Getters and Setters".to_string(),
        kind: "source.generate".to_string(),
        is_preferred: false,
        edits: vec![ActionEdit {
            range: TextRange::new(insert_pos, insert_pos),
            new_text: code,
        }],
    })
}

fn build_generate_constructor_action(cls: &ClassStub) -> Option<CodeActionResult> {
    let fields: Vec<_> = cls
        .fields
        .iter()
        .filter(|f| {
            !f.modifiers.is_static
                && !f.is_enum_constant
                && matches!(f.origin, MemberOrigin::Source)
        })
        .collect();
    if fields.is_empty()
        || cls
            .methods
            .iter()
            .any(|m| m.is_constructor && m.params.len() == fields.len())
    {
        return None;
    }

    let params: Vec<String> = fields
        .iter()
        .map(|f| format!("{} {}", f.ty.simple_display_name(), f.name))
        .collect();
    let assigns: Vec<String> = fields
        .iter()
        .map(|f| format!("        this.{} = {};", f.name, f.name))
        .collect();
    let code = format!(
        "\n    public {}({}) {{\n{}\n    }}\n\n",
        cls.simple_name,
        params.join(", "),
        assigns.join("\n")
    );
    let insert_pos = LineCol {
        line: cls.full_range.end.line,
        col: 0,
    };
    Some(CodeActionResult {
        title: "Generate All-Args Constructor".to_string(),
        kind: "source.generate".to_string(),
        is_preferred: false,
        edits: vec![ActionEdit {
            range: TextRange::new(insert_pos, insert_pos),
            new_text: code,
        }],
    })
}

fn leading_whitespace(line: &str) -> &str {
    let end = line
        .char_indices()
        .find(|(_, c)| !c.is_whitespace())
        .map(|(i, _)| i)
        .unwrap_or(line.len());
    &line[..end]
}

fn build_extract_variable_action(
    src: &str,
    idx: &LineIndex,
    range: TextRange,
) -> Option<CodeActionResult> {
    if range.start.line != range.end.line {
        return None;
    }
    let start_b = idx.line_col_to_byte(src, range.start);
    let end_b = idx.line_col_to_byte(src, range.end);
    if start_b >= end_b || end_b > src.len() {
        return None;
    }
    let selected = src[start_b..end_b].trim();
    if selected.is_empty() || selected.contains(';') || selected.contains('{') {
        return None;
    }
    let indent = leading_whitespace(idx.line_text(src, range.start.line));
    let insert_pos = LineCol {
        line: range.start.line,
        col: 0,
    };
    Some(CodeActionResult {
        title: "Extract local variable".to_string(),
        kind: "refactor.extract".to_string(),
        is_preferred: false,
        edits: vec![
            ActionEdit {
                range: TextRange::new(insert_pos, insert_pos),
                new_text: format!("{indent}var extracted = {selected};\n"),
            },
            ActionEdit {
                range,
                new_text: "extracted".to_string(),
            },
        ],
    })
}

fn build_extract_constant_action(
    src: &str,
    idx: &LineIndex,
    cls: &ClassStub,
    range: TextRange,
) -> Option<CodeActionResult> {
    if range.start.line != range.end.line {
        return None;
    }
    let start_b = idx.line_col_to_byte(src, range.start);
    let end_b = idx.line_col_to_byte(src, range.end);
    if start_b >= end_b || end_b > src.len() {
        return None;
    }
    let selected = src[start_b..end_b].trim();
    if selected.is_empty() || selected.contains(';') || selected.contains('{') {
        return None;
    }
    let const_ty = if selected.starts_with('"') && selected.ends_with('"') {
        "String"
    } else if selected == "true" || selected == "false" {
        "boolean"
    } else if selected.ends_with('L') || selected.ends_with('l') {
        "long"
    } else if selected.chars().all(|c| c.is_ascii_digit() || c == '_') {
        "int"
    } else if selected.contains('.') && selected.chars().all(|c| c.is_ascii_digit() || c == '.') {
        "double"
    } else {
        "Object"
    };
    let insert_line = cls.name_range.start.line + 1;
    let insert_pos = LineCol {
        line: insert_line,
        col: 0,
    };
    Some(CodeActionResult {
        title: "Extract constant".to_string(),
        kind: "refactor.extract".to_string(),
        is_preferred: false,
        edits: vec![
            ActionEdit {
                range: TextRange::new(insert_pos, insert_pos),
                new_text: format!("    private static final {const_ty} NEW_CONSTANT = {selected};\n"),
            },
            ActionEdit {
                range,
                new_text: "NEW_CONSTANT".to_string(),
            },
        ],
    })
}

fn build_surround_try_catch_action(
    src: &str,
    idx: &LineIndex,
    range: TextRange,
) -> Option<CodeActionResult> {
    let start_line = range.start.line;
    let end_line = range.end.line;
    let first_line_text = idx.line_text(src, start_line);
    let indent = leading_whitespace(first_line_text);
    let mut body_lines = Vec::new();
    for ln in start_line..=end_line {
        let t = idx.line_text(src, ln);
        if t.trim().is_empty() {
            body_lines.push(String::new());
        } else {
            body_lines.push(format!("    {t}"));
        }
    }
    let wrapped = format!(
        "{indent}try {{\n{}\n{indent}}} catch (Exception e) {{\n{indent}    throw new RuntimeException(e);\n{indent}}}",
        body_lines.join("\n")
    );
    let end_col = idx.line_text(src, end_line).encode_utf16().count() as u32;
    Some(CodeActionResult {
        title: "Surround with try/catch".to_string(),
        kind: "refactor.rewrite".to_string(),
        is_preferred: false,
        edits: vec![ActionEdit {
            range: TextRange::new(
                LineCol {
                    line: start_line,
                    col: 0,
                },
                LineCol {
                    line: end_line,
                    col: end_col,
                },
            ),
            new_text: wrapped,
        }],
    })
}

fn build_add_throws_action(
    src: &str,
    idx: &LineIndex,
    cls: &ClassStub,
    pos: LineCol,
) -> Option<CodeActionResult> {
    let m = cls
        .methods
        .iter()
        .find(|m| matches!(m.origin, MemberOrigin::Source) && m.full_range.contains(pos))?;
    if m.throws.iter().any(|t| t.name.ends_with("Exception")) {
        return None;
    }
    let header_line = m.name_range.start.line;
    let line_text = idx.line_text(src, header_line);
    let brace_col = line_text.rfind('{')?;
    let before = line_text[..brace_col].trim_end();
    let insert_text = if before.contains(" throws ") {
        ", Exception "
    } else {
        " throws Exception "
    };
    let pos_col = before.encode_utf16().count() as u32;
    Some(CodeActionResult {
        title: format!("Add 'throws Exception' to '{}'", m.name),
        kind: "quickfix".to_string(),
        is_preferred: false,
        edits: vec![ActionEdit {
            range: TextRange::new(
                LineCol {
                    line: header_line,
                    col: pos_col,
                },
                LineCol {
                    line: header_line,
                    col: brace_col as u32,
                },
            ),
            new_text: insert_text.to_string(),
        }],
    })
}

fn build_generate_to_string_action(cls: &ClassStub) -> Option<CodeActionResult> {
    if cls.methods.iter().any(|m| m.name == "toString" && m.params.is_empty()) {
        return None;
    }
    let fields: Vec<_> = cls
        .fields
        .iter()
        .filter(|f| !f.modifiers.is_static && !f.is_enum_constant && matches!(f.origin, MemberOrigin::Source))
        .collect();
    if fields.is_empty() {
        return None;
    }
    let parts: Vec<String> = fields
        .iter()
        .enumerate()
        .map(|(i, f)| {
            let prefix = if i == 0 { "" } else { ", " };
            format!("\"{prefix}{}=\" + {}", f.name, f.name)
        })
        .collect();
    let code = format!(
        "\n    @Override\n    public String toString() {{\n        return \"{}{{\" +\n                {} +\n                '}}';\n    }}\n\n",
        cls.simple_name,
        parts.join(" +\n                ")
    );
    let insert_pos = LineCol {
        line: cls.full_range.end.line,
        col: 0,
    };
    Some(CodeActionResult {
        title: "Generate toString()".to_string(),
        kind: "source.generate".to_string(),
        is_preferred: false,
        edits: vec![ActionEdit {
            range: TextRange::new(insert_pos, insert_pos),
            new_text: code,
        }],
    })
}

fn build_generate_equals_hashcode_action(cls: &ClassStub) -> Option<CodeActionResult> {
    if cls.methods.iter().any(|m| m.name == "equals" && m.params.len() == 1) {
        return None;
    }
    let fields: Vec<_> = cls
        .fields
        .iter()
        .filter(|f| !f.modifiers.is_static && !f.is_enum_constant && matches!(f.origin, MemberOrigin::Source))
        .collect();
    if fields.is_empty() {
        return None;
    }
    let eq_checks: Vec<String> = fields
        .iter()
        .map(|f| format!("java.util.Objects.equals({}, that.{})", f.name, f.name))
        .collect();
    let hash_args: Vec<&str> = fields.iter().map(|f| f.name.as_str()).collect();
    let code = format!(
        "\n    @Override\n    public boolean equals(Object o) {{\n        if (this == o) return true;\n        if (o == null || getClass() != o.getClass()) return false;\n        {} that = ({}) o;\n        return {};\n    }}\n\n    @Override\n    public int hashCode() {{\n        return java.util.Objects.hash({});\n    }}\n\n",
        cls.simple_name,
        cls.simple_name,
        eq_checks.join(" && "),
        hash_args.join(", ")
    );
    let insert_pos = LineCol {
        line: cls.full_range.end.line,
        col: 0,
    };
    Some(CodeActionResult {
        title: "Generate equals() and hashCode()".to_string(),
        kind: "source.generate".to_string(),
        is_preferred: false,
        edits: vec![ActionEdit {
            range: TextRange::new(insert_pos, insert_pos),
            new_text: code,
        }],
    })
}
