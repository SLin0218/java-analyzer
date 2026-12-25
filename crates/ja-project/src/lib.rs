//! Decoupled project & build system discovery for `java-analyzer`.
//!
//! Discovers JDK (`jmods`, `src.zip`, `javac`), Maven multi-module workspaces,
//! Gradle workspaces, `java-analyzer.json` overrides, and standalone Java directories
//! without embedding heavy Eclipse m2e / Buildship runtimes.

pub mod config;
pub mod gradle;
pub mod jdk;
pub mod maven;

pub use config::AnalyzerConfig;
pub use jdk::{discover_jdk, JdkInfo};

use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use walkdir::WalkDir;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum BuildKind {
    Maven,
    Gradle,
    Custom,
    Standalone,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModuleInfo {
    pub name: String,
    pub root: PathBuf,
    pub source_roots: Vec<PathBuf>,
    pub generated_source_roots: Vec<PathBuf>,
    pub output_dirs: Vec<PathBuf>,
}

#[derive(Debug, Clone)]
pub struct ProjectModel {
    pub root: PathBuf,
    pub build_kind: BuildKind,
    pub jdk: Option<JdkInfo>,
    pub modules: Vec<ModuleInfo>,
    pub classpath_jars: Vec<PathBuf>,
    pub classpath_dirs: Vec<PathBuf>,
    pub config: AnalyzerConfig,
    /// True if dependency JAR resolution still needs to run in the background (cold cache).
    pub needs_dependency_resolution: bool,
    pub(crate) maven_poms: Vec<PathBuf>,
}

impl ProjectModel {
    /// Instant pure-Rust discovery (< 50ms, ZERO external `mvn`/`gradle` processes).
    /// Uses cached classpath if present; otherwise marks `needs_dependency_resolution = true`
    /// so workspace Java files & JDK can be indexed immediately before invoking Maven/Gradle!
    pub fn discover_fast(root: &Path, override_config: Option<AnalyzerConfig>) -> Self {
        let mut config = AnalyzerConfig::load_from_workspace(root).unwrap_or_default();
        if let Some(ov) = override_config {
            config.merge(ov);
        }

        let jdk = discover_jdk(config.java_home.as_deref());
        let mut needs_dep = false;
        let mut maven_poms = Vec::new();

        let (build_kind, mut modules, mut jars, mut dirs) = if !config.source_roots.is_empty() {
            let m = ModuleInfo {
                name: root
                    .file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or("root")
                    .to_string(),
                root: root.to_path_buf(),
                source_roots: config
                    .source_roots
                    .iter()
                    .map(|p| if p.is_absolute() { p.clone() } else { root.join(p) })
                    .collect(),
                generated_source_roots: Vec::new(),
                output_dirs: Vec::new(),
            };
            (BuildKind::Custom, vec![m], Vec::new(), Vec::new())
        } else if root.join("pom.xml").exists() {
            let (mods, cached_jars, cp_dirs, poms) = maven::discover_maven_fast(root);
            maven_poms = poms;
            let cp_jars = match cached_jars {
                Some(j) => j,
                None => {
                    needs_dep = true;
                    Vec::new()
                }
            };
            (BuildKind::Maven, mods, cp_jars, cp_dirs)
        } else if root.join("settings.gradle").exists()
            || root.join("settings.gradle.kts").exists()
            || root.join("build.gradle").exists()
            || root.join("build.gradle.kts").exists()
        {
            let (mods, cp_jars, cp_dirs) = gradle::discover_gradle_fast(root);
            if cp_jars.is_empty() {
                needs_dep = true;
            }
            (BuildKind::Gradle, mods, cp_jars, cp_dirs)
        } else {
            let mods = discover_standalone(root);
            (BuildKind::Standalone, mods, Vec::new(), Vec::new())
        };

        for entry in &config.extra_classpath {
            let full = if entry.is_absolute() {
                entry.clone()
            } else {
                root.join(entry)
            };
            if full.extension().is_some_and(|e| e == "jar") {
                jars.push(full);
            } else if full.is_dir() {
                dirs.push(full);
            }
        }

        let jar_set: BTreeSet<PathBuf> = jars.into_iter().filter(|p| p.exists()).collect();
        let dir_set: BTreeSet<PathBuf> = dirs.into_iter().filter(|p| p.exists()).collect();

        if modules.is_empty() {
            modules = discover_standalone(root);
        }

        Self {
            root: root.to_path_buf(),
            build_kind,
            jdk,
            modules,
            classpath_jars: jar_set.into_iter().collect(),
            classpath_dirs: dir_set.into_iter().collect(),
            config,
            needs_dependency_resolution: needs_dep,
            maven_poms,
        }
    }

    /// Resolve external Maven/Gradle dependencies if not yet cached, returning newly discovered JARs.
    pub fn resolve_dependencies(&mut self) -> Vec<PathBuf> {
        if !self.needs_dependency_resolution {
            return Vec::new();
        }
        self.needs_dependency_resolution = false;
        let resolved = match self.build_kind {
            BuildKind::Maven => maven::resolve_maven_classpath_slow(&self.root, &self.maven_poms),
            BuildKind::Gradle => {
                let (_, jars, _) = gradle::discover_gradle(&self.root);
                jars
            }
            _ => Vec::new(),
        };
        let mut merged: BTreeSet<PathBuf> = self.classpath_jars.iter().cloned().collect();
        let mut newly_added = Vec::new();
        for j in resolved {
            if j.exists() && merged.insert(j.clone()) {
                newly_added.push(j);
            }
        }
        self.classpath_jars = merged.into_iter().collect();
        newly_added
    }

    /// Discover the full project model synchronously (including dependency resolution).
    pub fn discover(root: &Path, override_config: Option<AnalyzerConfig>) -> Self {
        let mut model = Self::discover_fast(root, override_config);
        model.resolve_dependencies();
        model
    }

    /// Collect all `.java` source files across all modules (including APT generated sources).
    pub fn collect_java_files(&self) -> Vec<PathBuf> {
        let mut seen = BTreeSet::new();
        let excludes: Vec<&str> = self.config.exclude_dirs.iter().map(|s| s.as_str()).collect();

        for m in &self.modules {
            for sr in m.source_roots.iter().chain(m.generated_source_roots.iter()) {
                if !sr.exists() {
                    continue;
                }
                for entry in WalkDir::new(sr)
                    .into_iter()
                    .filter_entry(|e| {
                        if e.file_type().is_dir() {
                            let name = e.file_name().to_string_lossy();
                            !excludes.iter().any(|ex| name == *ex)
                        } else {
                            true
                        }
                    })
                    .filter_map(|e| e.ok())
                {
                    if entry.file_type().is_file()
                        && entry.path().extension().is_some_and(|ext| ext == "java")
                    {
                        seen.insert(entry.into_path());
                    }
                }
            }
        }
        seen.into_iter().collect()
    }

    /// Collect candidate MyBatis `*Mapper.xml` files across module `src/main/resources` and source roots.
    pub fn collect_mybatis_xml_files(&self) -> Vec<PathBuf> {
        let mut seen = BTreeSet::new();
        let excludes: Vec<&str> = self.config.exclude_dirs.iter().map(|s| s.as_str()).collect();

        for m in &self.modules {
            let mut xml_roots = vec![
                m.root.join("src/main/resources"),
                m.root.join("src/test/resources"),
            ];
            xml_roots.extend(m.source_roots.iter().cloned());

            for xr in xml_roots {
                if !xr.is_dir() {
                    continue;
                }
                for entry in WalkDir::new(&xr)
                    .into_iter()
                    .filter_entry(|e| {
                        if e.file_type().is_dir() {
                            let name = e.file_name().to_string_lossy();
                            !excludes.iter().any(|ex| name == *ex)
                        } else {
                            true
                        }
                    })
                    .filter_map(|e| e.ok())
                {
                    if entry.file_type().is_file()
                        && entry.path().extension().is_some_and(|ext| ext == "xml")
                    {
                        seen.insert(entry.into_path());
                    }
                }
            }
        }
        seen.into_iter().collect()
    }

    /// Collect all source root directories for `javac -sourcepath`.
    pub fn all_source_roots(&self) -> Vec<PathBuf> {
        let mut set = BTreeSet::new();
        for m in &self.modules {
            for sr in m.source_roots.iter().chain(m.generated_source_roots.iter()) {
                if sr.exists() {
                    set.insert(sr.clone());
                }
            }
        }
        set.into_iter().collect()
    }

    /// Build the combined classpath list (JARs + output dirs) for `javac`.
    pub fn full_classpath(&self) -> Vec<PathBuf> {
        let mut cp = Vec::with_capacity(self.classpath_jars.len() + self.classpath_dirs.len());
        cp.extend(self.classpath_dirs.iter().cloned());
        cp.extend(self.classpath_jars.iter().cloned());
        cp
    }
}

fn discover_standalone(root: &Path) -> Vec<ModuleInfo> {
    let mut source_roots = Vec::new();
    for rel in ["src/main/java", "src/test/java", "src"] {
        let cand = root.join(rel);
        if cand.is_dir() {
            source_roots.push(cand);
        }
    }
    if source_roots.is_empty() {
        source_roots.push(root.to_path_buf());
    }
    vec![ModuleInfo {
        name: root
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("workspace")
            .to_string(),
        root: root.to_path_buf(),
        source_roots,
        generated_source_roots: Vec::new(),
        output_dirs: Vec::new(),
    }]
}
