//! Extracts `FileStub` (packages, imports, types, fields, methods, Javadoc, syntax errors,
//! identifiers, and Lombok synthetic members) from a `tree-sitter-java` CST.

use crate::lombok::apply_lombok;
use crate::model::{
    AnnotationStub, ClassStub, FieldStub, FileStub, ImportStub, MemberOrigin, MethodStub,
    Modifiers, ParamStub, SyntaxDiagnostic, TypeParamStub,
};
use ja_bytecode::{ClassKind, TypeRef, WildcardBound};
use ja_vfs::{LineIndex, TextRange};
use std::collections::HashSet;
use std::path::Path;
use tree_sitter::{Node, Tree};

fn node_text<'a>(node: Node<'_>, src: &'a str) -> &'a str {
    node.utf8_text(src.as_bytes()).unwrap_or("")
}

fn node_range(node: Node<'_>, src: &str, idx: &LineIndex) -> TextRange {
    TextRange {
        start: idx.byte_to_line_col(src, node.start_byte()),
        end: idx.byte_to_line_col(src, node.end_byte()),
    }
}

/// Extract a complete `FileStub` from Java source text and its parsed tree-sitter `Tree`.
pub fn extract_file_stub(path: &Path, src: &str, tree: &Tree, enable_lombok: bool) -> FileStub {
    let idx = LineIndex::new(src);
    let root = tree.root_node();

    let mut package: Option<String> = None;
    let mut package_range: Option<TextRange> = None;
    let mut imports = Vec::new();
    let mut classes = Vec::new();
    let mut syntax_errors = Vec::new();
    let mut identifiers = HashSet::new();

    // Collect top-level package, imports, and type declarations (descending into ERROR nodes for error tolerance!)
    visit_top_level(
        root,
        path,
        src,
        &idx,
        enable_lombok,
        &mut package,
        &mut package_range,
        &mut imports,
        &mut classes,
    );

    // Collect syntax errors and identifier set in a single iterative DFS traversal
    collect_errors_and_identifiers(root, src, &idx, &mut syntax_errors, &mut identifiers);

    FileStub {
        path: path.to_path_buf(),
        package,
        package_range,
        imports,
        classes,
        syntax_errors,
        identifiers,
    }
}

#[allow(clippy::too_many_arguments)]
fn visit_top_level(
    parent: Node<'_>,
    path: &Path,
    src: &str,
    idx: &LineIndex,
    enable_lombok: bool,
    package: &mut Option<String>,
    package_range: &mut Option<TextRange>,
    imports: &mut Vec<ImportStub>,
    classes: &mut Vec<ClassStub>,
) {
    let mut cursor = parent.walk();
    let children: Vec<Node<'_>> = parent.children(&mut cursor).collect();
    let mut i = 0;
    while i < children.len() {
        let child = children[i];
        match child.kind() {
            "package_declaration" => {
                let mut c2 = child.walk();
                for sub in child.children(&mut c2) {
                    if matches!(sub.kind(), "scoped_identifier" | "identifier") {
                        *package = Some(node_text(sub, src).to_string());
                        *package_range = Some(node_range(sub, src, idx));
                    }
                }
            }
            "import_declaration" => {
                if let Some(imp) = extract_import(child, src, idx) {
                    imports.push(imp);
                }
            }
            "class_declaration"
            | "interface_declaration"
            | "enum_declaration"
            | "annotation_type_declaration"
            | "record_declaration" => {
                extract_type_decl(
                    child,
                    path,
                    src,
                    idx,
                    package.as_deref().unwrap_or(""),
                    None,
                    enable_lombok,
                    classes,
                );
            }
            "ERROR" => {
                let before_len = classes.len();
                visit_top_level(
                    child,
                    path,
                    src,
                    idx,
                    enable_lombok,
                    package,
                    package_range,
                    imports,
                    classes,
                );
                // If tree-sitter flattened an incomplete class declaration directly inside ERROR,
                // recover the class header + any parsed field/method declarations!
                if classes.len() == before_len {
                    if let Some(recovered) = recover_class_from_error_node(
                        child,
                        path,
                        src,
                        idx,
                        package.as_deref().unwrap_or(""),
                        enable_lombok,
                    ) {
                        classes.extend(recovered);
                    }
                }
            }
            _ => {}
        }
        i += 1;
    }
}

/// Recover a `ClassStub` when an incomplete expression inside a method causes tree-sitter
/// to wrap the enclosing `class Foo { ... }` into an `ERROR` node.
fn recover_class_from_error_node(
    err_node: Node<'_>,
    path: &Path,
    src: &str,
    idx: &LineIndex,
    package: &str,
    enable_lombok: bool,
) -> Option<Vec<ClassStub>> {
    let mut c = err_node.walk();
    let children: Vec<Node<'_>> = err_node.children(&mut c).collect();

    let mut kind_opt: Option<ClassKind> = None;
    let mut name_node_opt: Option<Node<'_>> = None;

    for (i, ch) in children.iter().enumerate() {
        let k = match ch.kind() {
            "class" => Some(ClassKind::Class),
            "interface" => Some(ClassKind::Interface),
            "enum" => Some(ClassKind::Enum),
            "record" => Some(ClassKind::Record),
            _ => None,
        };
        if let Some(ck) = k {
            kind_opt = Some(ck);
            if let Some(next) = children.get(i + 1) {
                if next.kind() == "identifier" {
                    name_node_opt = Some(*next);
                }
            }
            break;
        }
    }

    let (kind, name_node) = (kind_opt?, name_node_opt?);
    let simple_name = node_text(name_node, src).to_string();
    let fqn = if !package.is_empty() {
        format!("{package}.{simple_name}")
    } else {
        simple_name.clone()
    };

    let (modifiers, annotations) = extract_modifiers_and_annotations(err_node, src, idx);
    let mut fields = Vec::new();
    let mut methods = Vec::new();
    let mut stack: Vec<Node<'_>> = children;
    while let Some(n) = stack.pop() {
        match n.kind() {
            "field_declaration" | "constant_declaration" => {
                extract_field_decl(n, src, idx, kind == ClassKind::Interface, &mut fields);
            }
            "method_declaration" | "constructor_declaration" => {
                if let Some(m) = extract_method_or_ctor(
                    n,
                    src,
                    idx,
                    &simple_name,
                    &fqn,
                    kind == ClassKind::Interface,
                ) {
                    methods.push(m);
                }
            }
            "class_body" | "interface_body" | "ERROR" => {
                let mut sc = n.walk();
                for sub in n.children(&mut sc) {
                    stack.push(sub);
                }
            }
            _ => {}
        }
    }

    let mut cls = ClassStub {
        fqn,
        package: package.to_string(),
        simple_name,
        enclosing_fqn: None,
        kind,
        modifiers,
        annotations,
        type_params: Vec::new(),
        super_class: if kind == ClassKind::Class {
            Some(TypeRef::object())
        } else {
            None
        },
        interfaces: Vec::new(),
        fields,
        methods,
        javadoc: extract_preceding_javadoc(err_node, src),
        name_range: node_range(name_node, src, idx),
        full_range: node_range(err_node, src, idx),
        source_path: Some(path.to_path_buf()),
        archive_path: None,
        origin: MemberOrigin::Source,
    };

    let extra = if enable_lombok {
        apply_lombok(&mut cls)
    } else {
        Vec::new()
    };
    let mut out = vec![cls];
    out.extend(extra);
    Some(out)
}

fn collect_errors_and_identifiers(
    root: Node<'_>,
    src: &str,
    idx: &LineIndex,
    errors: &mut Vec<SyntaxDiagnostic>,
    identifiers: &mut HashSet<String>,
) {
    let mut stack = vec![root];
    while let Some(node) = stack.pop() {
        if node.is_missing() {
            errors.push(SyntaxDiagnostic {
                message: format!("Missing expected syntax: {}", node.kind()),
                range: node_range(node, src, idx),
            });
        } else if node.is_error() {
            // If this ERROR node wraps nested ERROR/MISSING nodes, skip the giant outer wrapper
            // so we only highlight the innermost precise syntax error.
            let has_inner_error = has_nested_error_child(node);
            if !has_inner_error {
                let snippet = node_text(node, src);
                let mut preview: String = snippet.chars().take(32).collect();
                if snippet.chars().count() > 32 {
                    preview.push_str("...");
                }
                let mut range = node_range(node, src, idx);
                // Narrow oversized multi-line ERROR spans (e.g. incomplete `obj.` swallowing a whole class)
                // to the first line so the editor doesn't underline hundreds of valid lines.
                if range.end.line > range.start.line {
                    let line_text = idx.line_text(src, range.start.line);
                    let line_end_col = line_text.encode_utf16().count() as u32;
                    range.end = ja_vfs::LineCol {
                        line: range.start.line,
                        col: line_end_col.max(range.start.col.saturating_add(1)),
                    };
                }
                errors.push(SyntaxDiagnostic {
                    message: format!("Syntax error near `{}`", preview.replace('\n', " ")),
                    range,
                });
            }
        }

        if matches!(node.kind(), "identifier" | "type_identifier") {
            let text = node_text(node, src);
            if !text.is_empty() {
                identifiers.insert(text.to_string());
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

fn has_nested_error_child(node: Node<'_>) -> bool {
    let mut stack = Vec::new();
    for i in 0..node.child_count() {
        if let Some(ch) = node.child(i) {
            stack.push(ch);
        }
    }
    while let Some(cur) = stack.pop() {
        if cur.is_error() || cur.is_missing() {
            return true;
        }
        if cur.has_error() {
            for i in 0..cur.child_count() {
                if let Some(ch) = cur.child(i) {
                    stack.push(ch);
                }
            }
        }
    }
    false
}

fn extract_import(node: Node<'_>, src: &str, idx: &LineIndex) -> Option<ImportStub> {
    let raw = node_text(node, src).trim();
    let is_static = raw.starts_with("import static ") || raw.contains(" static ");
    let is_wildcard = raw.contains(".*");

    let mut path_str = String::new();
    let mut cursor = node.walk();
    for ch in node.children(&mut cursor) {
        if matches!(ch.kind(), "scoped_identifier" | "identifier") {
            path_str = node_text(ch, src).to_string();
        }
    }
    if path_str.is_empty() {
        return None;
    }
    Some(ImportStub {
        path: path_str,
        is_static,
        is_wildcard,
        range: node_range(node, src, idx),
    })
}

#[allow(clippy::too_many_arguments)]
fn extract_type_decl(
    node: Node<'_>,
    path: &Path,
    src: &str,
    idx: &LineIndex,
    package: &str,
    enclosing_fqn: Option<&str>,
    enable_lombok: bool,
    out_classes: &mut Vec<ClassStub>,
) {
    let kind = match node.kind() {
        "class_declaration" => ClassKind::Class,
        "interface_declaration" => ClassKind::Interface,
        "enum_declaration" => ClassKind::Enum,
        "annotation_type_declaration" => ClassKind::Annotation,
        "record_declaration" => ClassKind::Record,
        _ => return,
    };

    let name_node = match node.child_by_field_name("name") {
        Some(n) => n,
        None => return,
    };
    let simple_name = node_text(name_node, src).to_string();
    let fqn = if let Some(enc) = enclosing_fqn {
        format!("{enc}.{simple_name}")
    } else if !package.is_empty() {
        format!("{package}.{simple_name}")
    } else {
        simple_name.clone()
    };

    let (modifiers, annotations) = extract_modifiers_and_annotations(node, src, idx);
    let javadoc = extract_preceding_javadoc(node, src);
    let type_params = node
        .child_by_field_name("type_parameters")
        .map(|tp| extract_type_params(tp, src))
        .unwrap_or_default();

    let mut super_class = node
        .child_by_field_name("superclass")
        .and_then(|sc| extract_first_type_child(sc, src));

    if super_class.is_none() {
        match kind {
            ClassKind::Class => super_class = Some(TypeRef::object()),
            ClassKind::Enum => {
                super_class = Some(TypeRef::with_args(
                    "java.lang.Enum",
                    vec![TypeRef::simple(fqn.clone())],
                ));
            }
            ClassKind::Record => super_class = Some(TypeRef::simple("java.lang.Record")),
            _ => {}
        }
    }

    let mut interfaces = Vec::new();
    if let Some(ifaces) = node.child_by_field_name("interfaces") {
        extract_type_list(ifaces, src, &mut interfaces);
    }
    // Interface `extends A, B`
    if kind == ClassKind::Interface {
        let mut c = node.walk();
        for ch in node.children(&mut c) {
            if ch.kind() == "extends_interfaces" {
                extract_type_list(ch, src, &mut interfaces);
            }
        }
    }

    let mut fields = Vec::new();
    let mut methods = Vec::new();

    // Java 16+ record components -> private final fields + public accessor methods + canonical constructor
    if kind == ClassKind::Record {
        if let Some(params_node) = node.child_by_field_name("parameters") {
            let record_params = extract_formal_params(params_node, src, idx);
            for rp in &record_params {
                fields.push(FieldStub {
                    name: rp.name.clone(),
                    ty: rp.ty.clone(),
                    modifiers: Modifiers {
                        is_private: true,
                        is_final: true,
                        ..Default::default()
                    },
                    annotations: rp.annotations.clone(),
                    javadoc: None,
                    name_range: rp.range,
                    full_range: rp.range,
                    origin: MemberOrigin::RecordComponent,
                    is_enum_constant: false,
                    has_initializer: true,
                });
                methods.push(MethodStub {
                    name: rp.name.clone(),
                    type_params: Vec::new(),
                    params: Vec::new(),
                    return_type: rp.ty.clone(),
                    throws: Vec::new(),
                    modifiers: Modifiers {
                        is_public: true,
                        ..Default::default()
                    },
                    annotations: Vec::new(),
                    javadoc: None,
                    name_range: rp.range,
                    full_range: rp.range,
                    is_constructor: false,
                    origin: MemberOrigin::RecordComponent,
                });
            }
            methods.push(MethodStub {
                name: simple_name.clone(),
                type_params: Vec::new(),
                params: record_params,
                return_type: TypeRef::simple(fqn.clone()),
                throws: Vec::new(),
                modifiers: Modifiers {
                    is_public: true,
                    ..Default::default()
                },
                annotations: Vec::new(),
                javadoc: None,
                name_range: node_range(name_node, src, idx),
                full_range: node_range(params_node, src, idx),
                is_constructor: true,
                origin: MemberOrigin::RecordComponent,
            });
        }
    }

    // Body members & nested types
    let mut nested_nodes = Vec::new();
    if let Some(body) = node.child_by_field_name("body") {
        let mut bc = body.walk();
        for member in body.children(&mut bc) {
            match member.kind() {
                "field_declaration" | "constant_declaration" => {
                    extract_field_decl(member, src, idx, kind == ClassKind::Interface, &mut fields);
                }
                "enum_body_declarations" => {
                    let mut ec = member.walk();
                    for em in member.children(&mut ec) {
                        match em.kind() {
                            "field_declaration" => {
                                extract_field_decl(em, src, idx, false, &mut fields);
                            }
                            "method_declaration" | "constructor_declaration" => {
                                if let Some(m) =
                                    extract_method_or_ctor(em, src, idx, &simple_name, &fqn, false)
                                {
                                    methods.push(m);
                                }
                            }
                            "class_declaration"
                            | "interface_declaration"
                            | "enum_declaration"
                            | "annotation_type_declaration"
                            | "record_declaration" => nested_nodes.push(em),
                            _ => {}
                        }
                    }
                }
                "enum_constant" => {
                    if let Some(en) = member.child_by_field_name("name") {
                        fields.push(FieldStub {
                            name: node_text(en, src).to_string(),
                            ty: TypeRef::simple(fqn.clone()),
                            modifiers: Modifiers {
                                is_public: true,
                                is_static: true,
                                is_final: true,
                                ..Default::default()
                            },
                            annotations: Vec::new(),
                            javadoc: extract_preceding_javadoc(member, src),
                            name_range: node_range(en, src, idx),
                            full_range: node_range(member, src, idx),
                            origin: MemberOrigin::Source,
                            is_enum_constant: true,
                            has_initializer: true,
                        });
                    }
                }
                "method_declaration"
                | "constructor_declaration"
                | "compact_constructor_declaration"
                | "annotation_type_element_declaration" => {
                    if let Some(m) = extract_method_or_ctor(
                        member,
                        src,
                        idx,
                        &simple_name,
                        &fqn,
                        matches!(kind, ClassKind::Interface | ClassKind::Annotation),
                    ) {
                        methods.push(m);
                    }
                }
                "class_declaration"
                | "interface_declaration"
                | "enum_declaration"
                | "annotation_type_declaration"
                | "record_declaration" => {
                    nested_nodes.push(member);
                }
                _ => {}
            }
        }
    }

    // Enum built-in static methods: values(), valueOf(String)
    if kind == ClassKind::Enum {
        let nr = node_range(name_node, src, idx);
        methods.push(MethodStub {
            name: "values".to_string(),
            type_params: Vec::new(),
            params: Vec::new(),
            return_type: TypeRef::simple(fqn.clone()).with_array_dims(1),
            throws: Vec::new(),
            modifiers: Modifiers {
                is_public: true,
                is_static: true,
                ..Default::default()
            },
            annotations: Vec::new(),
            javadoc: None,
            name_range: nr,
            full_range: nr,
            is_constructor: false,
            origin: MemberOrigin::Source,
        });
        methods.push(MethodStub {
            name: "valueOf".to_string(),
            type_params: Vec::new(),
            params: vec![ParamStub {
                name: "name".to_string(),
                ty: TypeRef::simple("java.lang.String"),
                is_varargs: false,
                annotations: Vec::new(),
                range: nr,
            }],
            return_type: TypeRef::simple(fqn.clone()),
            throws: Vec::new(),
            modifiers: Modifiers {
                is_public: true,
                is_static: true,
                ..Default::default()
            },
            annotations: Vec::new(),
            javadoc: None,
            name_range: nr,
            full_range: nr,
            is_constructor: false,
            origin: MemberOrigin::Source,
        });
    }

    let mut cls = ClassStub {
        fqn: fqn.clone(),
        package: package.to_string(),
        simple_name,
        enclosing_fqn: enclosing_fqn.map(|s| s.to_string()),
        kind,
        modifiers,
        annotations,
        type_params,
        super_class,
        interfaces,
        fields,
        methods,
        javadoc,
        name_range: node_range(name_node, src, idx),
        full_range: node_range(node, src, idx),
        source_path: Some(path.to_path_buf()),
        archive_path: None,
        origin: MemberOrigin::Source,
    };

    let extra_lombok_classes = if enable_lombok {
        apply_lombok(&mut cls)
    } else {
        Vec::new()
    };

    out_classes.push(cls);
    out_classes.extend(extra_lombok_classes);

    for nested in nested_nodes {
        extract_type_decl(
            nested,
            path,
            src,
            idx,
            package,
            Some(&fqn),
            enable_lombok,
            out_classes,
        );
    }
}

fn extract_field_decl(
    node: Node<'_>,
    src: &str,
    idx: &LineIndex,
    in_interface: bool,
    out: &mut Vec<FieldStub>,
) {
    let (mut modifiers, annotations) = extract_modifiers_and_annotations(node, src, idx);
    if in_interface {
        modifiers.is_public = true;
        modifiers.is_static = true;
        modifiers.is_final = true;
    }
    let javadoc = extract_preceding_javadoc(node, src);
    let base_ty = node
        .child_by_field_name("type")
        .map(|t| parse_type_ref_from_node(t, src))
        .unwrap_or_else(TypeRef::object);

    let full_range = node_range(node, src, idx);
    let mut c = node.walk();
    for ch in node.children(&mut c) {
        if ch.kind() == "variable_declarator" {
            if let Some(name_node) = ch.child_by_field_name("name") {
                let mut ty = base_ty.clone();
                if let Some(dims) = ch.child_by_field_name("dimensions") {
                    let extra = node_text(dims, src).matches('[').count() as u8;
                    ty.array_dims = ty.array_dims.saturating_add(extra);
                }
                let has_initializer = ch.child_by_field_name("value").is_some();
                out.push(FieldStub {
                    name: node_text(name_node, src).to_string(),
                    ty,
                    modifiers,
                    annotations: annotations.clone(),
                    javadoc: javadoc.clone(),
                    name_range: node_range(name_node, src, idx),
                    full_range,
                    origin: MemberOrigin::Source,
                    is_enum_constant: false,
                    has_initializer,
                });
            }
        }
    }
}

fn extract_method_or_ctor(
    node: Node<'_>,
    src: &str,
    idx: &LineIndex,
    class_simple_name: &str,
    class_fqn: &str,
    in_interface: bool,
) -> Option<MethodStub> {
    let is_constructor = matches!(
        node.kind(),
        "constructor_declaration" | "compact_constructor_declaration"
    );
    let (mut modifiers, annotations) = extract_modifiers_and_annotations(node, src, idx);
    if in_interface && !modifiers.is_private {
        modifiers.is_public = true;
    }
    let javadoc = extract_preceding_javadoc(node, src);

    let name_node = node.child_by_field_name("name")?;
    let name = if is_constructor {
        class_simple_name.to_string()
    } else {
        node_text(name_node, src).to_string()
    };

    let type_params = node
        .child_by_field_name("type_parameters")
        .map(|tp| extract_type_params(tp, src))
        .unwrap_or_default();

    let return_type = if is_constructor {
        TypeRef::simple(class_fqn)
    } else {
        node.child_by_field_name("type")
            .map(|t| parse_type_ref_from_node(t, src))
            .unwrap_or_else(TypeRef::void)
    };

    let params = node
        .child_by_field_name("parameters")
        .map(|p| extract_formal_params(p, src, idx))
        .unwrap_or_default();

    let mut throws = Vec::new();
    let mut c = node.walk();
    for ch in node.children(&mut c) {
        if ch.kind() == "throws" {
            extract_type_list(ch, src, &mut throws);
        }
    }

    Some(MethodStub {
        name,
        type_params,
        params,
        return_type,
        throws,
        modifiers,
        annotations,
        javadoc,
        name_range: node_range(name_node, src, idx),
        full_range: node_range(node, src, idx),
        is_constructor,
        origin: MemberOrigin::Source,
    })
}

fn extract_formal_params(params_node: Node<'_>, src: &str, idx: &LineIndex) -> Vec<ParamStub> {
    let mut out = Vec::new();
    let mut c = params_node.walk();
    for ch in params_node.children(&mut c) {
        match ch.kind() {
            "formal_parameter" => {
                let (_, annotations) = extract_modifiers_and_annotations(ch, src, idx);
                let mut ty = ch
                    .child_by_field_name("type")
                    .map(|t| parse_type_ref_from_node(t, src))
                    .unwrap_or_else(TypeRef::object);
                if let Some(dims) = ch.child_by_field_name("dimensions") {
                    let extra = node_text(dims, src).matches('[').count() as u8;
                    ty.array_dims = ty.array_dims.saturating_add(extra);
                }
                let name = ch
                    .child_by_field_name("name")
                    .map(|n| node_text(n, src).to_string())
                    .unwrap_or_default();
                if !name.is_empty() {
                    out.push(ParamStub {
                        name,
                        ty,
                        is_varargs: false,
                        annotations,
                        range: node_range(ch, src, idx),
                    });
                }
            }
            "spread_parameter" => {
                let (_, annotations) = extract_modifiers_and_annotations(ch, src, idx);
                let mut ty = TypeRef::object();
                let mut name = String::new();
                let mut sc = ch.walk();
                for sub in ch.children(&mut sc) {
                    if sub.kind() == "variable_declarator" {
                        if let Some(n) = sub.child_by_field_name("name") {
                            name = node_text(n, src).to_string();
                        }
                    } else if is_type_node(sub.kind()) {
                        ty = parse_type_ref_from_node(sub, src);
                        ty.array_dims = ty.array_dims.saturating_add(1);
                    }
                }
                if !name.is_empty() {
                    out.push(ParamStub {
                        name,
                        ty,
                        is_varargs: true,
                        annotations,
                        range: node_range(ch, src, idx),
                    });
                }
            }
            _ => {}
        }
    }
    out
}

fn extract_modifiers_and_annotations(
    node: Node<'_>,
    src: &str,
    idx: &LineIndex,
) -> (Modifiers, Vec<AnnotationStub>) {
    let mut mods = Modifiers::default();
    let mut anns = Vec::new();
    let mut c = node.walk();
    for ch in node.children(&mut c) {
        if ch.kind() == "modifiers" {
            let mut mc = ch.walk();
            for m in ch.children(&mut mc) {
                match m.kind() {
                    "marker_annotation" | "annotation" => {
                        if let Some(name_node) = m.child_by_field_name("name") {
                            let full_name = node_text(name_node, src).to_string();
                            let simple_name = full_name
                                .rsplit('.')
                                .next()
                                .unwrap_or(&full_name)
                                .to_string();
                            let raw_args = m
                                .child_by_field_name("arguments")
                                .map(|a| node_text(a, src).to_string());
                            anns.push(AnnotationStub {
                                name: full_name,
                                simple_name,
                                raw_args,
                                range: node_range(m, src, idx),
                            });
                        }
                    }
                    _ => match node_text(m, src) {
                        "public" => mods.is_public = true,
                        "protected" => mods.is_protected = true,
                        "private" => mods.is_private = true,
                        "static" => mods.is_static = true,
                        "final" => mods.is_final = true,
                        "abstract" => mods.is_abstract = true,
                        "default" => mods.is_default = true,
                        "synchronized" => mods.is_synchronized = true,
                        "sealed" => mods.is_sealed = true,
                        _ => {}
                    },
                }
            }
        }
    }
    (mods, anns)
}

fn extract_preceding_javadoc(node: Node<'_>, src: &str) -> Option<String> {
    let mut prev = node.prev_sibling();
    while let Some(p) = prev {
        match p.kind() {
            "block_comment" => {
                let text = node_text(p, src);
                if text.starts_with("/**") {
                    return Some(clean_javadoc(text));
                }
                return None;
            }
            "line_comment" => {
                prev = p.prev_sibling();
            }
            _ => break,
        }
    }
    None
}

fn clean_javadoc(raw: &str) -> String {
    let stripped = raw
        .trim()
        .strip_prefix("/**")
        .unwrap_or(raw)
        .strip_suffix("*/")
        .unwrap_or(raw);
    let mut lines = Vec::new();
    for line in stripped.lines() {
        let t = line.trim().trim_start_matches('*').trim();
        lines.push(t);
    }
    while lines.first().is_some_and(|l| l.is_empty()) {
        lines.remove(0);
    }
    while lines.last().is_some_and(|l| l.is_empty()) {
        lines.pop();
    }
    lines.join("\n")
}

fn extract_type_params(tp_node: Node<'_>, src: &str) -> Vec<TypeParamStub> {
    let mut out = Vec::new();
    let mut c = tp_node.walk();
    for ch in tp_node.children(&mut c) {
        if ch.kind() == "type_parameter" {
            let mut name = String::new();
            let mut bounds = Vec::new();
            let mut tc = ch.walk();
            for sub in ch.children(&mut tc) {
                match sub.kind() {
                    "type_identifier" | "identifier" => {
                        if name.is_empty() {
                            name = node_text(sub, src).to_string();
                        }
                    }
                    "type_bound" => {
                        let mut bc = sub.walk();
                        for b in sub.children(&mut bc) {
                            if is_type_node(b.kind()) {
                                bounds.push(parse_type_ref_from_node(b, src));
                            }
                        }
                    }
                    _ => {}
                }
            }
            if !name.is_empty() {
                out.push(TypeParamStub { name, bounds });
            }
        }
    }
    out
}

fn extract_first_type_child(node: Node<'_>, src: &str) -> Option<TypeRef> {
    let mut c = node.walk();
    for ch in node.children(&mut c) {
        if is_type_node(ch.kind()) {
            return Some(parse_type_ref_from_node(ch, src));
        }
    }
    None
}

fn extract_type_list(node: Node<'_>, src: &str, out: &mut Vec<TypeRef>) {
    let mut c = node.walk();
    for ch in node.children(&mut c) {
        if ch.kind() == "type_list" {
            extract_type_list(ch, src, out);
        } else if is_type_node(ch.kind()) {
            out.push(parse_type_ref_from_node(ch, src));
        }
    }
}

fn is_type_node(kind: &str) -> bool {
    matches!(
        kind,
        "type_identifier"
            | "scoped_type_identifier"
            | "generic_type"
            | "array_type"
            | "integral_type"
            | "floating_point_type"
            | "boolean_type"
            | "void_type"
            | "wildcard"
    )
}

/// Convert a tree-sitter type CST node into a structured `TypeRef`.
pub fn parse_type_ref_from_node(node: Node<'_>, src: &str) -> TypeRef {
    match node.kind() {
        "void_type" => TypeRef::void(),
        "integral_type" | "floating_point_type" | "boolean_type" | "type_identifier" => {
            TypeRef::simple(node_text(node, src))
        }
        "scoped_type_identifier" => TypeRef::simple(node_text(node, src).replace(' ', "")),
        "array_type" => {
            let mut base = node
                .child_by_field_name("element")
                .map(|e| parse_type_ref_from_node(e, src))
                .unwrap_or_else(TypeRef::object);
            let dims = node
                .child_by_field_name("dimensions")
                .map(|d| node_text(d, src).matches('[').count() as u8)
                .unwrap_or(1);
            base.array_dims = base.array_dims.saturating_add(dims);
            base
        }
        "generic_type" => {
            let mut base_name = String::new();
            let mut type_args = Vec::new();
            let mut c = node.walk();
            for ch in node.children(&mut c) {
                match ch.kind() {
                    "type_identifier" | "scoped_type_identifier" => {
                        base_name = node_text(ch, src).replace(' ', "");
                    }
                    "type_arguments" => {
                        let mut ac = ch.walk();
                        for arg in ch.children(&mut ac) {
                            if is_type_node(arg.kind()) {
                                type_args.push(parse_type_ref_from_node(arg, src));
                            }
                        }
                    }
                    _ => {}
                }
            }
            TypeRef::with_args(base_name, type_args)
        }
        "wildcard" => {
            let raw = node_text(node, src);
            let inner = extract_first_type_child(node, src);
            if raw.contains("extends") {
                if let Some(t) = inner {
                    return TypeRef::wildcard(WildcardBound::Extends(Box::new(t)));
                }
            } else if raw.contains("super") {
                if let Some(t) = inner {
                    return TypeRef::wildcard(WildcardBound::Super(Box::new(t)));
                }
            }
            TypeRef::wildcard(WildcardBound::Unbounded)
        }
        _ => parse_type_ref_str(node_text(node, src)),
    }
}

/// Parse a Java type string (e.g. `Map<String, List<User>>[]`) into a `TypeRef`.
pub fn parse_type_ref_str(raw: &str) -> TypeRef {
    let mut s = raw.trim();
    let mut array_dims = 0u8;
    while let Some(stripped) = s.strip_suffix("[]") {
        array_dims = array_dims.saturating_add(1);
        s = stripped.trim();
    }
    if let Some(lt) = s.find('<') {
        if let Some(gt) = s.rfind('>') {
            let base = s[..lt].trim();
            let args_str = &s[lt + 1..gt];
            let args = split_top_level_commas(args_str)
                .into_iter()
                .filter(|a| !a.is_empty())
                .map(parse_type_ref_str)
                .collect();
            return TypeRef::with_args(base, args).with_array_dims(array_dims);
        }
    }
    if s == "?" {
        return TypeRef::wildcard(WildcardBound::Unbounded);
    }
    if let Some(rest) = s.strip_prefix("? extends ") {
        return TypeRef::wildcard(WildcardBound::Extends(Box::new(parse_type_ref_str(rest))));
    }
    if let Some(rest) = s.strip_prefix("? super ") {
        return TypeRef::wildcard(WildcardBound::Super(Box::new(parse_type_ref_str(rest))));
    }
    TypeRef::simple(s).with_array_dims(array_dims)
}

fn split_top_level_commas(s: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut depth = 0usize;
    let mut start = 0usize;
    for (i, ch) in s.char_indices() {
        match ch {
            '<' => depth += 1,
            '>' => depth = depth.saturating_sub(1),
            ',' if depth == 0 => {
                out.push(s[start..i].trim());
                start = i + 1;
            }
            _ => {}
        }
    }
    if start <= s.len() {
        out.push(s[start..].trim());
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parser::parse_java;
    use std::path::PathBuf;

    #[test]
    fn test_extract_lombok_and_record() {
        let code = r#"
package com.example;

import lombok.Data;
import lombok.Builder;
import lombok.extern.slf4j.Slf4j;

/**
 * User domain model.
 */
@Slf4j
@Data
@Builder
public class User {
    /** User display name */
    private String name;
    private boolean active;
    private final Long id;
}
"#;
        let tree = parse_java(code).unwrap();
        let stub = extract_file_stub(&PathBuf::from("User.java"), code, &tree, true);
        assert_eq!(stub.package.as_deref(), Some("com.example"));
        assert_eq!(stub.classes.len(), 2); // User + UserBuilder

        let user = &stub.classes[0];
        assert_eq!(user.fqn, "com.example.User");
        assert!(user.javadoc.as_deref().unwrap().contains("User domain model"));
        // Logger field synthesized
        assert!(user.fields.iter().any(|f| f.name == "log" && f.ty.name == "org.slf4j.Logger"));
        // Getters / Setters / Builder
        assert!(user.methods.iter().any(|m| m.name == "getName"));
        assert!(user.methods.iter().any(|m| m.name == "setName"));
        assert!(user.methods.iter().any(|m| m.name == "isActive"));
        assert!(user.methods.iter().any(|m| m.name == "getId"));
        assert!(!user.methods.iter().any(|m| m.name == "setId")); // final field -> no setter
        assert!(user.methods.iter().any(|m| m.name == "builder"));

        let builder = &stub.classes[1];
        assert_eq!(builder.fqn, "com.example.User.UserBuilder");
        assert!(builder.methods.iter().any(|m| m.name == "name"));
        assert!(builder.methods.iter().any(|m| m.name == "build"));
    }

    #[test]
    fn test_syntax_error_with_chinese_utf8_and_multiline_narrowing() {
        let code = r#"package com.example;
public class Demo {
    void f() {
        String msg = "这是一段很长的中文异常提示信息用于测试字节切片不会崩溃"
        int x = (1 + ;
        int y = 2;
    }
}
"#;
        let tree = parse_java(code).unwrap();
        let stub = extract_file_stub(&PathBuf::from("Demo.java"), code, &tree, true);
        assert!(!stub.syntax_errors.is_empty());
        for err in &stub.syntax_errors {
            assert_eq!(
                err.range.start.line, err.range.end.line,
                "multi-line ERROR span should be narrowed to a single line: {err:?}"
            );
        }
    }
}
