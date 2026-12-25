//! Materializes external JDK or Maven dependency `.java` sources (from `src.zip` / `*-sources.jar`)
//! or renders clean decompiled skeleton stubs to `~/.cache/java-analyzer/sources/` so Go-to-Definition
//! always opens a real readable file in Neovim / VS Code.

use crate::cache::cache_root_dir;
use ja_bytecode::{extract_source_from_archive, ClassKind};
use ja_syntax::{extract_file_stub, parse_java, ClassStub};
use ja_vfs::{LineCol, TextRange};
use std::collections::HashMap;
use std::fmt::Write;
use std::path::{Path, PathBuf};

/// Lazily extracted Javadoc comments for an external JDK or Maven dependency class.
#[derive(Debug, Clone, Default)]
pub struct ExternalJavadocBundle {
    pub class_doc: Option<String>,
    pub field_docs: HashMap<String, String>,
    pub method_docs: HashMap<String, String>,
}

/// Extract Javadoc comments for an external `ClassStub` on demand from its `*-sources.jar` or JDK `src.zip`.
pub fn extract_external_javadoc(
    cls: &ClassStub,
    jdk_src_zip: Option<&Path>,
) -> ExternalJavadocBundle {
    let src_text = cls
        .archive_path
        .as_deref()
        .and_then(find_adjacent_sources_jar)
        .and_then(|sjar| extract_source_from_archive(&sjar, &cls.fqn))
        .or_else(|| jdk_src_zip.and_then(|sz| extract_source_from_archive(sz, &cls.fqn)));

    let Some(src_text) = src_text else {
        return ExternalJavadocBundle::default();
    };
    let Some(tree) = parse_java(&src_text) else {
        return ExternalJavadocBundle::default();
    };
    let stub = extract_file_stub(Path::new("External.java"), &src_text, &tree, false);
    let target_cls = stub
        .classes
        .iter()
        .find(|c| c.fqn == cls.fqn || c.simple_name == cls.simple_name);

    let Some(tc) = target_cls else {
        return ExternalJavadocBundle::default();
    };

    let mut bundle = ExternalJavadocBundle {
        class_doc: tc.javadoc.clone(),
        field_docs: HashMap::new(),
        method_docs: HashMap::new(),
    };
    for f in &tc.fields {
        if let Some(doc) = &f.javadoc {
            bundle.field_docs.insert(f.name.clone(), doc.clone());
        }
    }
    for m in &tc.methods {
        if let Some(doc) = &m.javadoc {
            bundle.method_docs.entry(m.name.clone()).or_insert_with(|| doc.clone());
        }
    }
    bundle
}

#[derive(Debug, Clone)]
pub struct ExternalSourceTarget {
    pub path: PathBuf,
    pub range: TextRange,
}

/// Locate or materialize a `.java` file for an external `ClassStub` and optionally find a specific member line.
pub fn materialize_external_source(
    cls: &ClassStub,
    jdk_src_zip: Option<&Path>,
    member_name: Option<&str>,
) -> Option<ExternalSourceTarget> {
    // 1. Try Maven `*-sources.jar` adjacent to the dependency JAR
    if let Some(archive) = &cls.archive_path {
        if let Some(sources_jar) = find_adjacent_sources_jar(archive) {
            if let Some(src_text) = extract_source_from_archive(&sources_jar, &cls.fqn) {
                return save_and_locate(&cls.fqn, &src_text, "sources", &cls.simple_name, member_name);
            }
        }
    }

    // 2. Try JDK `lib/src.zip`
    if let Some(src_zip) = jdk_src_zip {
        if let Some(src_text) = extract_source_from_archive(src_zip, &cls.fqn) {
            return save_and_locate(&cls.fqn, &src_text, "jdk-sources", &cls.simple_name, member_name);
        }
    }

    // 3. Fallback: generate a clean readable skeleton stub directly from ClassStub
    let (stub_src, line) = render_stub_from_class_stub(cls, member_name);
    let out_path = cache_root_dir()
        .join("stubs")
        .join(format!("{}.java", cls.fqn.replace('.', "/")));
    if let Some(parent) = out_path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let _ = std::fs::write(&out_path, &stub_src);
    Some(ExternalSourceTarget {
        path: out_path,
        range: TextRange::new(LineCol { line, col: 0 }, LineCol { line, col: 0 }),
    })
}

fn find_adjacent_sources_jar(jar_path: &Path) -> Option<PathBuf> {
    let fname = jar_path.file_name()?.to_str()?;
    let stem = fname.strip_suffix(".jar")?;
    let candidate = jar_path.with_file_name(format!("{stem}-sources.jar"));
    if candidate.exists() {
        Some(candidate)
    } else {
        None
    }
}

fn save_and_locate(
    fqn: &str,
    src_text: &str,
    bucket: &str,
    simple_name: &str,
    member_name: Option<&str>,
) -> Option<ExternalSourceTarget> {
    let out_path = cache_root_dir()
        .join(bucket)
        .join(format!("{}.java", fqn.replace('.', "/")));
    if let Some(parent) = out_path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if !out_path.exists() {
        let _ = std::fs::write(&out_path, src_text);
    }
    let line = find_line_in_source(src_text, simple_name, member_name);
    Some(ExternalSourceTarget {
        path: out_path,
        range: TextRange::new(LineCol { line, col: 0 }, LineCol { line, col: 0 }),
    })
}

fn find_line_in_source(src: &str, simple_name: &str, member_name: Option<&str>) -> u32 {
    if let Some(member) = member_name {
        let call_pat = format!(" {member}(");
        for (i, line) in src.lines().enumerate() {
            let t = line.trim();
            if t.starts_with('*') || t.starts_with("//") {
                continue;
            }
            if t.contains(&call_pat) || t.contains(&format!(" {member};")) || t.contains(&format!(" {member} =")) {
                return i as u32;
            }
        }
    }
    let decl_pats = [
        format!("class {simple_name}"),
        format!("interface {simple_name}"),
        format!("enum {simple_name}"),
        format!("record {simple_name}"),
        format!("@interface {simple_name}"),
    ];
    for (i, line) in src.lines().enumerate() {
        let t = line.trim();
        if t.starts_with('*') || t.starts_with("//") {
            continue;
        }
        if decl_pats.iter().any(|p| t.contains(p.as_str())) {
            return i as u32;
        }
    }
    0
}

fn render_stub_from_class_stub(cls: &ClassStub, member_name: Option<&str>) -> (String, u32) {
    let mut out = String::with_capacity(2048);
    let mut line: u32 = 0;

    let _ = writeln!(out, "// Decompiled skeleton generated by java-analyzer (no -sources.jar found)");
    line += 1;
    if !cls.package.is_empty() {
        let _ = writeln!(out, "package {};\n", cls.package);
        line += 2;
    }

    let class_line = line;
    let kw = match cls.kind {
        ClassKind::Class => "class",
        ClassKind::Interface => "interface",
        ClassKind::Enum => "enum",
        ClassKind::Annotation => "@interface",
        ClassKind::Record => "record",
    };
    let prefix = cls.modifiers.display_prefix();
    let _ = write!(out, "{}{} {}", if prefix.is_empty() { "" } else { &prefix }, if prefix.is_empty() { "" } else { " " }, kw);
    let _ = write!(out, " {}", cls.simple_name);
    if !cls.type_params.is_empty() {
        out.push('<');
        for (i, tp) in cls.type_params.iter().enumerate() {
            if i > 0 {
                out.push_str(", ");
            }
            out.push_str(&tp.name);
        }
        out.push('>');
    }
    if let Some(sup) = &cls.super_class {
        if cls.kind == ClassKind::Class && sup.name != "java.lang.Object" {
            let _ = write!(out, " extends {}", sup.simple_display_name());
        }
    }
    if !cls.interfaces.is_empty() {
        let rel = if cls.kind == ClassKind::Interface { "extends" } else { "implements" };
        let _ = write!(out, " {rel} ");
        for (i, iface) in cls.interfaces.iter().enumerate() {
            if i > 0 {
                out.push_str(", ");
            }
            out.push_str(&iface.simple_display_name());
        }
    }
    let _ = writeln!(out, " {{\n");
    line += 2;

    let mut target_line = class_line;

    for f in &cls.fields {
        if f.modifiers.is_private {
            continue;
        }
        if member_name == Some(f.name.as_str()) {
            target_line = line;
        }
        let mp = f.modifiers.display_prefix();
        let _ = writeln!(
            out,
            "    {}{}{} {};",
            mp,
            if mp.is_empty() { "" } else { " " },
            f.ty.simple_display_name(),
            f.name
        );
        line += 1;
    }

    let _ = writeln!(out);
    line += 1;

    for m in &cls.methods {
        if m.modifiers.is_private {
            continue;
        }
        if member_name == Some(m.name.as_str()) && target_line == class_line {
            target_line = line;
        }
        let mp = m.modifiers.display_prefix();
        let _ = write!(out, "    {}{}", mp, if mp.is_empty() { "" } else { " " });
        if !m.type_params.is_empty() {
            out.push('<');
            for (i, tp) in m.type_params.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                out.push_str(&tp.name);
            }
            out.push_str("> ");
        }
        if !m.is_constructor {
            let _ = write!(out, "{} ", m.return_type.simple_display_name());
        }
        let _ = write!(out, "{}(", m.name);
        for (i, p) in m.params.iter().enumerate() {
            if i > 0 {
                out.push_str(", ");
            }
            let _ = write!(out, "{} {}", p.ty.simple_display_name(), p.name);
        }
        let _ = writeln!(out, ") {{ /* compiled code */ }}");
        line += 1;
    }

    let _ = writeln!(out, "}}");
    (out, target_line)
}
