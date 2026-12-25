//! Parallel archive readers for `.jar`, `.jmod`, `.class` directories, and `-sources.jar` / `src.zip`.

use crate::classfile::{parse_class_bytes, ClassModel};
use anyhow::{Context, Result};
use rayon::prelude::*;
use std::fs::File;
use std::io::{Cursor, Read};
use std::path::Path;
use walkdir::WalkDir;
use zip::ZipArchive;

/// Parse all public/protected/package-private classes inside a `.jar` file.
pub fn parse_jar(jar_path: &Path) -> Result<Vec<ClassModel>> {
    let bytes = std::fs::read(jar_path)
        .with_context(|| format!("failed to read jar {}", jar_path.display()))?;
    parse_zip_bytes(&bytes, "")
}

/// Parse all classes inside a JDK `.jmod` file (strips the 4-byte `JM\x01\x00` header).
pub fn parse_jmod(jmod_path: &Path) -> Result<Vec<ClassModel>> {
    let bytes = std::fs::read(jmod_path)
        .with_context(|| format!("failed to read jmod {}", jmod_path.display()))?;
    let zip_slice = if bytes.len() > 4 && &bytes[0..2] == b"JM" {
        &bytes[4..]
    } else {
        &bytes[..]
    };
    parse_zip_bytes(zip_slice, "classes/")
}

/// Parse all `.jmod` files inside a JDK `jmods/` directory in parallel.
pub fn parse_jmods_dir(jmods_dir: &Path) -> Result<Vec<ClassModel>> {
    let jmods: Vec<_> = std::fs::read_dir(jmods_dir)
        .with_context(|| format!("failed to read jmods dir {}", jmods_dir.display()))?
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|ext| ext == "jmod"))
        .collect();

    let all: Vec<ClassModel> = jmods
        .par_iter()
        .flat_map(|p| parse_jmod(p).unwrap_or_default())
        .collect();
    Ok(all)
}

/// Parse all `.class` files recursively inside a compiled classes directory (e.g. `target/classes`).
pub fn parse_class_dir(dir: &Path) -> Result<Vec<ClassModel>> {
    let paths: Vec<_> = WalkDir::new(dir)
        .into_iter()
        .filter_map(|e| e.ok())
        .map(|e| e.into_path())
        .filter(|p| p.extension().is_some_and(|ext| ext == "class"))
        .collect();

    let classes: Vec<ClassModel> = paths
        .par_iter()
        .filter_map(|p| {
            let data = std::fs::read(p).ok()?;
            parse_class_bytes(&data).ok().flatten()
        })
        .collect();
    Ok(classes)
}

fn parse_zip_bytes(zip_bytes: &[u8], required_prefix: &str) -> Result<Vec<ClassModel>> {
    let mut archive = ZipArchive::new(Cursor::new(zip_bytes))?;
    let mut raw_entries: Vec<Vec<u8>> = Vec::new();

    for i in 0..archive.len() {
        let mut entry = match archive.by_index(i) {
            Ok(e) => e,
            Err(_) => continue,
        };
        let name = entry.name();
        if !name.ends_with(".class") {
            continue;
        }
        if !required_prefix.is_empty() && !name.starts_with(required_prefix) {
            continue;
        }
        // Skip internal/anonymous quickly before decompressing
        if name.ends_with("module-info.class")
            || name.ends_with("package-info.class")
            || has_anonymous_dollar(name)
        {
            continue;
        }
        let mut buf = Vec::with_capacity(entry.size() as usize);
        if entry.read_to_end(&mut buf).is_ok() {
            raw_entries.push(buf);
        }
    }

    let classes: Vec<ClassModel> = raw_entries
        .par_iter()
        .filter_map(|buf| parse_class_bytes(buf).ok().flatten())
        .collect();
    Ok(classes)
}

fn has_anonymous_dollar(entry_name: &str) -> bool {
    for seg in entry_name.split('$').skip(1) {
        if seg.bytes().next().is_some_and(|b| b.is_ascii_digit()) {
            return true;
        }
    }
    false
}

/// Extract a `.java` source file for a given FQN (e.g. `java.util.ArrayList`) from a
/// `src.zip` (JDK 9+ modular layout `<module>/java/util/ArrayList.java` or JDK 8 layout)
/// or Maven `*-sources.jar`.
pub fn extract_source_from_archive(archive_path: &Path, fqn: &str) -> Option<String> {
    let file = File::open(archive_path).ok()?;
    let mut archive = ZipArchive::new(file).ok()?;

    // Handle nested classes: `java.util.Map.Entry` -> top-level file `java/util/Map.java`
    let parts: Vec<&str> = fqn.split('.').collect();
    let mut candidate_paths = Vec::new();
    for end in (1..=parts.len()).rev() {
        // Only try capitalized segments as top-level class names
        let last = parts[end - 1];
        if last.chars().next().is_some_and(|c| c.is_uppercase()) {
            let rel = format!("{}.java", parts[..end].join("/"));
            candidate_paths.push(rel);
        } else {
            break;
        }
    }

    // Direct lookup (Maven -sources.jar and JDK 8 src.zip)
    for rel in &candidate_paths {
        if let Ok(mut entry) = archive.by_name(rel) {
            let mut s = String::new();
            if entry.read_to_string(&mut s).is_ok() {
                return Some(s);
            }
        }
    }

    // Modular JDK src.zip lookup: `<module>/java/util/ArrayList.java`
    for i in 0..archive.len() {
        let Ok(mut entry) = archive.by_index(i) else {
            continue;
        };
        let name = entry.name();
        if candidate_paths
            .iter()
            .any(|rel| name.ends_with(rel) && name.len() > rel.len() && name.as_bytes()[name.len() - rel.len() - 1] == b'/')
        {
            let mut s = String::new();
            if entry.read_to_string(&mut s).is_ok() {
                return Some(s);
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn test_parse_real_jdk_java_base_jmod_if_present() {
        let Some(java_home) = std::env::var_os("JAVA_HOME") else {
            return;
        };
        let jmod = PathBuf::from(java_home).join("jmods/java.base.jmod");
        if !jmod.exists() {
            return;
        }
        let classes = parse_jmod(&jmod).expect("parse java.base.jmod");
        assert!(classes.len() > 2000, "expected >2000 classes, got {}", classes.len());

        let array_list = classes
            .iter()
            .find(|c| c.fqn == "java.util.ArrayList")
            .expect("ArrayList must exist");
        assert_eq!(array_list.type_params.len(), 1);
        assert_eq!(array_list.type_params[0].name, "E");
        assert!(array_list.methods.iter().any(|m| m.name == "get"));
        assert!(array_list.methods.iter().any(|m| m.name == "add"));

        let string_cls = classes
            .iter()
            .find(|c| c.fqn == "java.lang.String")
            .expect("String must exist");
        assert!(string_cls.methods.iter().any(|m| m.name == "substring"));
    }
}
