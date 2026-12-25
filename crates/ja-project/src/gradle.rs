//! Decoupled Gradle multi-project discovery & cached classpath export.

use crate::ModuleInfo;
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::Command;

/// Fast pure-Rust Gradle module discovery (reads cached classpath only; zero `gradle` process).
pub fn discover_gradle_fast(root: &Path) -> (Vec<ModuleInfo>, Vec<PathBuf>, Vec<PathBuf>) {
    let subproject_dirs = parse_gradle_subprojects(root);
    let (modules, cp_dirs) = collect_gradle_modules(&subproject_dirs);
    let fp = gradle_fingerprint(root, &subproject_dirs);
    let cache_file = dirs::cache_dir()
        .unwrap_or_else(std::env::temp_dir)
        .join("java-analyzer/classpath")
        .join(format!("gradle-{}.cp", &fp[..24]));
    let cached_jars = std::fs::read_to_string(&cache_file)
        .ok()
        .map(|text| {
            text.lines()
                .filter(|l| !l.trim().is_empty())
                .map(PathBuf::from)
                .filter(|p| p.exists())
                .collect()
        })
        .unwrap_or_default();
    (modules, cached_jars, cp_dirs)
}

pub fn discover_gradle(root: &Path) -> (Vec<ModuleInfo>, Vec<PathBuf>, Vec<PathBuf>) {
    let subproject_dirs = parse_gradle_subprojects(root);
    let (modules, cp_dirs) = collect_gradle_modules(&subproject_dirs);
    let cp_jars = resolve_gradle_classpath(root, &subproject_dirs);
    (modules, cp_jars, cp_dirs)
}

fn collect_gradle_modules(subproject_dirs: &[PathBuf]) -> (Vec<ModuleInfo>, Vec<PathBuf>) {
    let mut modules = Vec::new();
    let mut cp_dirs = Vec::new();

    for dir in subproject_dirs {
        let mut source_roots = Vec::new();
        for rel in ["src/main/java", "src/test/java"] {
            let p = dir.join(rel);
            if p.is_dir() {
                source_roots.push(p);
            }
        }
        let mut generated_source_roots = Vec::new();
        for rel in [
            "build/generated/sources/annotationProcessor/java/main",
            "build/generated/sources/annotationProcessor/java/test",
        ] {
            let p = dir.join(rel);
            if p.is_dir() {
                generated_source_roots.push(p);
            }
        }
        let mut output_dirs = Vec::new();
        for rel in ["build/classes/java/main", "build/classes/java/test"] {
            let p = dir.join(rel);
            if p.is_dir() {
                output_dirs.push(p.clone());
                cp_dirs.push(p);
            }
        }
        if !source_roots.is_empty() {
            modules.push(ModuleInfo {
                name: dir
                    .file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or("module")
                    .to_string(),
                root: dir.clone(),
                source_roots,
                generated_source_roots,
                output_dirs,
            });
        }
    }
    (modules, cp_dirs)
}

fn parse_gradle_subprojects(root: &Path) -> Vec<PathBuf> {
    let mut dirs = BTreeSet::new();
    dirs.insert(root.to_path_buf());

    for name in ["settings.gradle", "settings.gradle.kts"] {
        let p = root.join(name);
        if let Ok(text) = std::fs::read_to_string(&p) {
            for line in text.lines() {
                let t = line.trim();
                if t.starts_with("include") {
                    for part in t.split(['\'', '"']).skip(1).step_by(2) {
                        let rel = part.trim_start_matches(':').replace(':', "/");
                        if !rel.is_empty() {
                            let cand = root.join(rel);
                            if cand.is_dir() {
                                dirs.insert(cand);
                            }
                        }
                    }
                }
            }
        }
    }
    dirs.into_iter().collect()
}

fn gradle_fingerprint(root: &Path, subprojects: &[PathBuf]) -> String {
    let mut h = Sha256::new();
    h.update(root.to_string_lossy().as_bytes());
    for dir in subprojects {
        for f in [
            "settings.gradle",
            "settings.gradle.kts",
            "build.gradle",
            "build.gradle.kts",
        ] {
            if let Ok(bytes) = std::fs::read(dir.join(f)) {
                h.update(&bytes);
            }
        }
    }
    let mut s = String::new();
    for b in h.finalize() {
        use std::fmt::Write;
        let _ = write!(s, "{b:02x}");
    }
    s
}

fn resolve_gradle_classpath(root: &Path, subprojects: &[PathBuf]) -> Vec<PathBuf> {
    let fp = gradle_fingerprint(root, subprojects);
    let cache_file = dirs::cache_dir()
        .unwrap_or_else(std::env::temp_dir)
        .join("java-analyzer/classpath")
        .join(format!("gradle-{}.cp", &fp[..24]));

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

    let gradlew = root.join(if cfg!(windows) { "gradlew.bat" } else { "gradlew" });
    let gradle_cmd = if gradlew.exists() {
        gradlew
    } else {
        PathBuf::from(if cfg!(windows) { "gradle.bat" } else { "gradle" })
    };

    let init_script = std::env::temp_dir().join(format!("ja-gradle-init-{}.gradle", std::process::id()));
    let script_body = r#"
allprojects {
    tasks.register("jaPrintClasspath") {
        doLast {
            ["compileClasspath", "testCompileClasspath"].each { cfgName ->
                def cfg = configurations.findByName(cfgName)
                if (cfg != null && cfg.canBeResolved) {
                    try {
                        cfg.resolve().each { f ->
                            if (f.name.endsWith(".jar")) {
                                println "JA_CP:" + f.absolutePath
                            }
                        }
                    } catch (Exception ignored) {}
                }
            }
        }
    }
}
"#;
    if std::fs::write(&init_script, script_body).is_err() {
        return Vec::new();
    }

    let output = Command::new(&gradle_cmd)
        .current_dir(root)
        .args([
            "--offline",
            "--no-daemon",
            "-q",
            "-I",
            &init_script.to_string_lossy(),
            "jaPrintClasspath",
        ])
        .output();
    let _ = std::fs::remove_file(&init_script);

    let mut jars = BTreeSet::new();
    if let Ok(out) = output {
        let stdout = String::from_utf8_lossy(&out.stdout);
        for line in stdout.lines() {
            if let Some(path_str) = line.strip_prefix("JA_CP:") {
                let p = PathBuf::from(path_str.trim());
                if p.exists() {
                    jars.insert(p);
                }
            }
        }
    }

    let list: Vec<PathBuf> = jars.into_iter().collect();
    if !list.is_empty() {
        if let Some(parent) = cache_file.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let body = list
            .iter()
            .map(|p| p.to_string_lossy().into_owned())
            .collect::<Vec<_>>()
            .join("\n");
        let _ = std::fs::write(&cache_file, body);
    }
    list
}
