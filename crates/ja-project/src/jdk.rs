//! Automatic JDK installation discovery (`jmods`, `rt.jar`, `src.zip`, `java`, `javac`).

use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JdkInfo {
    pub home: PathBuf,
    pub java_bin: PathBuf,
    pub javac_bin: PathBuf,
    pub jmods_dir: Option<PathBuf>,
    pub rt_jar: Option<PathBuf>,
    pub src_zip: Option<PathBuf>,
}

/// Discover a usable JDK installation from explicit override, environment variables, or standard paths.
pub fn discover_jdk(explicit_home: Option<&Path>) -> Option<JdkInfo> {
    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Some(h) = explicit_home {
        candidates.push(h.to_path_buf());
    }
    for env_key in ["JAVA_HOME", "JAVA21_HOME", "JDK_HOME"] {
        if let Ok(val) = std::env::var(env_key) {
            if !val.is_empty() {
                candidates.push(PathBuf::from(val));
            }
        }
    }

    let javac_exe = if cfg!(windows) { "javac.exe" } else { "javac" };

    // Resolve `javac` on PATH
    if let Ok(path_var) = std::env::var("PATH") {
        for dir in std::env::split_paths(&path_var) {
            let javac = dir.join(javac_exe);
            if javac.exists() {
                if let Ok(real) = std::fs::canonicalize(&javac) {
                    if let Some(home) = real.parent().and_then(|p| p.parent()) {
                        candidates.push(home.to_path_buf());
                    }
                }
            }
        }
    }

    // Common Linux / macOS / SDKMAN locations
    if let Some(home_dir) = dirs::home_dir() {
        candidates.push(home_dir.join(".sdkman/candidates/java/current"));
    }
    if let Ok(entries) = std::fs::read_dir("/usr/lib/jvm") {
        for e in entries.filter_map(|e| e.ok()) {
            candidates.push(e.path());
        }
    }

    for cand in candidates {
        if let Some(info) = inspect_jdk_home(&cand) {
            return Some(info);
        }
    }
    None
}

fn inspect_jdk_home(home: &Path) -> Option<JdkInfo> {
    if !home.is_dir() {
        return None;
    }
    let java_bin = home.join(if cfg!(windows) { "bin/java.exe" } else { "bin/java" });
    let javac_bin = home.join(if cfg!(windows) { "bin/javac.exe" } else { "bin/javac" });
    if !java_bin.exists() && !javac_bin.exists() {
        return None;
    }

    let jmods_dir = {
        let p = home.join("jmods");
        if p.is_dir() { Some(p) } else { None }
    };
    let rt_jar = {
        let p = home.join("jre/lib/rt.jar");
        if p.is_file() {
            Some(p)
        } else {
            let p2 = home.join("lib/rt.jar");
            if p2.is_file() { Some(p2) } else { None }
        }
    };
    let src_zip = [home.join("lib/src.zip"), home.join("src.zip")]
        .into_iter()
        .find(|p| p.is_file());

    if jmods_dir.is_none() && rt_jar.is_none() {
        return None;
    }

    Some(JdkInfo {
        home: home.to_path_buf(),
        java_bin,
        javac_bin,
        jmods_dir,
        rt_jar,
        src_zip,
    })
}
