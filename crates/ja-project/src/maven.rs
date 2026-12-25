//! Fast Maven multi-module discovery & disk-cached classpath extraction with pure-Rust `.m2` fallback.

use crate::ModuleInfo;
use sha2::{Digest, Sha256};
use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::process::Command;

/// Fast pure-Rust Maven module & source root discovery (ZERO `mvn` subprocesses, < 20ms even for 100+ modules).
/// Returns `(modules, cached_jars_if_hit, output_dirs, pom_paths)`.
pub fn discover_maven_fast(
    root: &Path,
) -> (Vec<ModuleInfo>, Option<Vec<PathBuf>>, Vec<PathBuf>, Vec<PathBuf>) {
    let mut modules = Vec::new();
    let mut pom_paths = Vec::new();
    collect_maven_modules(root, &mut modules, &mut pom_paths);

    let mut cp_dirs = Vec::new();
    for m in &modules {
        for out in &m.output_dirs {
            if out.is_dir() {
                cp_dirs.push(out.clone());
            }
        }
    }

    let fp = pom_fingerprint(root, &pom_paths);
    let cache_file = classpath_cache_path(&fp);
    let cached_jars = std::fs::read_to_string(&cache_file).ok().and_then(|text| {
        let jars: Vec<PathBuf> = text
            .lines()
            .filter(|l| !l.trim().is_empty())
            .map(PathBuf::from)
            .filter(|p| p.exists())
            .collect();
        if jars.is_empty() { None } else { Some(jars) }
    });

    (modules, cached_jars, cp_dirs, pom_paths)
}

/// Resolve full Maven dependency JARs (single reactor invocation or pure-Rust `.m2` fallback) and cache to disk.
pub fn resolve_maven_classpath_slow(root: &Path, poms: &[PathBuf]) -> Vec<PathBuf> {
    resolve_maven_classpath(root, poms)
}

/// Discover Maven modules, source roots, generated source roots, and dependency classpath.
pub fn discover_maven(root: &Path) -> (Vec<ModuleInfo>, Vec<PathBuf>, Vec<PathBuf>) {
    let (modules, cached, cp_dirs, pom_paths) = discover_maven_fast(root);
    let cp_jars = cached.unwrap_or_else(|| resolve_maven_classpath(root, &pom_paths));
    (modules, cp_jars, cp_dirs)
}

fn collect_maven_modules(
    module_dir: &Path,
    out_modules: &mut Vec<ModuleInfo>,
    out_poms: &mut Vec<PathBuf>,
) {
    let pom_path = module_dir.join("pom.xml");
    if !pom_path.exists() {
        return;
    }
    out_poms.push(pom_path.clone());

    let xml = match std::fs::read_to_string(&pom_path) {
        Ok(s) => s,
        Err(_) => return,
    };

    let mut child_modules = Vec::new();
    let mut artifact_id = module_dir
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("module")
        .to_string();

    if let Ok(doc) = roxmltree::Document::parse(&xml) {
        let root_el = doc.root_element();
        for ch in root_el.children().filter(|n| n.is_element()) {
            match ch.tag_name().name() {
                "artifactId" => {
                    if let Some(t) = ch.text() {
                        artifact_id = t.trim().to_string();
                    }
                }
                "modules" => {
                    for m in ch.children().filter(|n| n.is_element() && n.tag_name().name() == "module") {
                        if let Some(t) = m.text() {
                            let rel = t.trim();
                            if !rel.is_empty() {
                                child_modules.push(module_dir.join(rel));
                            }
                        }
                    }
                }
                _ => {}
            }
        }
    }

    let mut source_roots = Vec::new();
    for rel in ["src/main/java", "src/test/java"] {
        let sr = module_dir.join(rel);
        if sr.is_dir() {
            source_roots.push(sr);
        }
    }

    let mut generated_source_roots = Vec::new();
    for rel in [
        "target/generated-sources/annotations",
        "target/generated-sources/mapstruct",
        "target/generated-test-sources/test-annotations",
    ] {
        let gr = module_dir.join(rel);
        if gr.is_dir() {
            generated_source_roots.push(gr);
        }
    }

    let mut output_dirs = Vec::new();
    for rel in ["target/classes", "target/test-classes"] {
        let od = module_dir.join(rel);
        if od.is_dir() {
            output_dirs.push(od);
        }
    }

    if !source_roots.is_empty() || child_modules.is_empty() {
        out_modules.push(ModuleInfo {
            name: artifact_id,
            root: module_dir.to_path_buf(),
            source_roots,
            generated_source_roots,
            output_dirs,
        });
    }

    for child in child_modules {
        collect_maven_modules(&child, out_modules, out_poms);
    }
}

fn pom_fingerprint(root: &Path, poms: &[PathBuf]) -> String {
    let mut h = Sha256::new();
    h.update(root.to_string_lossy().as_bytes());
    for p in poms {
        if let Ok(bytes) = std::fs::read(p) {
            h.update(&bytes);
        }
    }
    let mut s = String::new();
    for b in h.finalize() {
        use std::fmt::Write;
        let _ = write!(s, "{b:02x}");
    }
    s
}

fn classpath_cache_path(fp: &str) -> PathBuf {
    dirs::cache_dir()
        .unwrap_or_else(std::env::temp_dir)
        .join("java-analyzer/classpath")
        .join(format!("mvn-{}.cp", &fp[..24]))
}

fn resolve_maven_classpath(root: &Path, poms: &[PathBuf]) -> Vec<PathBuf> {
    let fp = pom_fingerprint(root, poms);
    let cache_file = classpath_cache_path(&fp);

    if let Ok(cached) = std::fs::read_to_string(&cache_file) {
        let jars: Vec<PathBuf> = cached
            .lines()
            .filter(|l| !l.trim().is_empty())
            .map(PathBuf::from)
            .filter(|p| p.exists())
            .collect();
        if !jars.is_empty() {
            return jars;
        }
    }

    // Attempt `mvn dependency:build-classpath` (works cleanly for multi-module projects)
    let mut resolved = run_mvn_build_classpath(root, poms);

    // Fallback: parse POM dependencies directly against ~/.m2/repository
    if resolved.is_empty() {
        resolved = fallback_scan_m2(poms);
    }

    if !resolved.is_empty() {
        if let Some(parent) = cache_file.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let body: String = resolved
            .iter()
            .map(|p| p.to_string_lossy().into_owned())
            .collect::<Vec<_>>()
            .join("\n");
        let _ = std::fs::write(&cache_file, body);
    }

    resolved
}

fn run_mvn_build_classpath(root: &Path, poms: &[PathBuf]) -> Vec<PathBuf> {
    let mvn_bin = if cfg!(windows) {
        if root.join("mvnw.cmd").exists() {
            root.join("mvnw.cmd")
        } else {
            PathBuf::from("mvn.cmd")
        }
    } else if root.join("mvnw").exists() {
        root.join("mvnw")
    } else {
        PathBuf::from("mvn")
    };

    let mut jars = BTreeSet::new();
    let rel_out = "target/.ja-classpath.txt";

    // Run a SINGLE reactor invocation from the workspace root (instead of N separate JVM launches!)
    let output = Command::new(&mvn_bin)
        .current_dir(root)
        .args([
            "dependency:build-classpath",
            "-o",
            "-q",
            "-B",
            "-fae", // fail-at-end: keep resolving healthy modules even if one module fails
            &format!("-Dmdep.outputFile={rel_out}"),
        ])
        .output();

    if output.is_ok() {
        for pom in poms {
            if let Some(mod_dir) = pom.parent() {
                let cp_file = mod_dir.join(rel_out);
                if let Ok(content) = std::fs::read_to_string(&cp_file) {
                    for entry in std::env::split_paths(content.trim()) {
                        if entry.extension().is_some_and(|e| e == "jar") && entry.exists() {
                            jars.insert(entry);
                        }
                    }
                    let _ = std::fs::remove_file(&cp_file);
                }
            }
        }
    }

    jars.into_iter().collect()
}

/// Fast pure-Rust fallback: reads `<dependencies>` from POMs and resolves matching JARs in `~/.m2/repository`.
fn fallback_scan_m2(poms: &[PathBuf]) -> Vec<PathBuf> {
    let Some(m2_repo) = dirs::home_dir().map(|h| h.join(".m2/repository")) else {
        return Vec::new();
    };
    if !m2_repo.is_dir() {
        return Vec::new();
    }

    let mut props: HashMap<String, String> = HashMap::new();
    let mut deps: Vec<(String, String, Option<String>)> = Vec::new();

    for pom in poms {
        let Ok(xml) = std::fs::read_to_string(pom) else {
            continue;
        };
        let Ok(doc) = roxmltree::Document::parse(&xml) else {
            continue;
        };
        let root = doc.root_element();
        for ch in root.children().filter(|n| n.is_element()) {
            if ch.tag_name().name() == "properties" {
                for p in ch.children().filter(|n| n.is_element()) {
                    if let Some(v) = p.text() {
                        props.insert(p.tag_name().name().to_string(), v.trim().to_string());
                    }
                }
            } else if ch.tag_name().name() == "dependencies" {
                for dep in ch.children().filter(|n| n.is_element() && n.tag_name().name() == "dependency") {
                    let mut gid = None;
                    let mut aid = None;
                    let mut ver = None;
                    for f in dep.children().filter(|n| n.is_element()) {
                        match f.tag_name().name() {
                            "groupId" => gid = f.text().map(|s| s.trim().to_string()),
                            "artifactId" => aid = f.text().map(|s| s.trim().to_string()),
                            "version" => ver = f.text().map(|s| s.trim().to_string()),
                            _ => {}
                        }
                    }
                    if let (Some(g), Some(a)) = (gid, aid) {
                        deps.push((g, a, ver));
                    }
                }
            }
        }
    }

    let mut jars = BTreeSet::new();
    for (gid, aid, ver_opt) in deps {
        let resolved_ver = ver_opt.map(|v| expand_props(&v, &props));
        let artifact_dir = m2_repo.join(gid.replace('.', "/")).join(&aid);
        if !artifact_dir.is_dir() {
            continue;
        }
        if let Some(ver) = resolved_ver {
            let jar = artifact_dir.join(&ver).join(format!("{aid}-{ver}.jar"));
            if jar.is_file() {
                jars.insert(jar);
                continue;
            }
        }
        // Pick latest version directory present in local .m2
        if let Ok(entries) = std::fs::read_dir(&artifact_dir) {
            let mut versions: Vec<String> = entries
                .filter_map(|e| e.ok())
                .filter(|e| e.path().is_dir())
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .collect();
            versions.sort();
            if let Some(ver) = versions.last() {
                let jar = artifact_dir.join(ver).join(format!("{aid}-{ver}.jar"));
                if jar.is_file() {
                    jars.insert(jar);
                }
            }
        }
    }
    jars.into_iter().collect()
}

fn expand_props(val: &str, props: &HashMap<String, String>) -> String {
    let mut out = val.to_string();
    for (k, v) in props {
        let pat = format!("${{{k}}}");
        if out.contains(&pat) {
            out = out.replace(&pat, v);
        }
    }
    out
}
