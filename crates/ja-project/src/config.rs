//! Configuration schema for `java-analyzer` (loaded from `java-analyzer.json` or LSP `initializationOptions`).

use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AnalyzerConfig {
    /// Explicit JDK home directory override.
    #[serde(default)]
    pub java_home: Option<PathBuf>,
    /// Explicit source root directories (bypasses Maven/Gradle auto-discovery if non-empty).
    #[serde(default)]
    pub source_roots: Vec<PathBuf>,
    /// Additional JARs or compiled class directories to include in classpath.
    #[serde(default)]
    pub extra_classpath: Vec<PathBuf>,
    /// Enable zero-JVM Lombok synthetic member generation (default: true).
    #[serde(default = "default_true")]
    pub enable_lombok: bool,
    /// Enable hybrid lightweight `javac` background diagnostics on save (default: true).
    #[serde(default = "default_true")]
    pub enable_javac_diagnostics: bool,
    /// Enable debounced in-memory `javac` diagnostics while typing before save (default: true).
    #[serde(default = "default_true")]
    pub enable_live_javac: bool,
    /// Automatically shut down idle `JaJavacWorker` JVM after N seconds of inactivity (default: 300s).
    #[serde(default = "default_javac_idle_secs")]
    pub javac_idle_timeout_secs: u64,
    /// Enable inlay hints for parameter names and inferred `var` types (default: true).
    #[serde(default = "default_true")]
    pub enable_inlay_hints: bool,
    /// Maximum heap size in MB for the lazy `javac` worker JVM (default: 256).
    #[serde(default = "default_javac_heap")]
    pub max_javac_heap_mb: u32,
    /// Right margin / hard wrap column for the IDEA-style Java formatter (default: 120).
    #[serde(default = "default_max_line_length")]
    pub format_max_line_length: u32,
    /// Directory names excluded during workspace scanning.
    #[serde(default = "default_excludes")]
    pub exclude_dirs: Vec<String>,
}

fn default_true() -> bool {
    true
}

fn default_javac_heap() -> u32 {
    256
}

fn default_javac_idle_secs() -> u64 {
    300
}

fn default_max_line_length() -> u32 {
    120
}

fn default_excludes() -> Vec<String> {
    vec![
        ".git".to_string(),
        ".idea".to_string(),
        ".gradle".to_string(),
        "node_modules".to_string(),
        "target".to_string(),
        "build".to_string(),
        "out".to_string(),
    ]
}

impl Default for AnalyzerConfig {
    fn default() -> Self {
        Self {
            java_home: None,
            source_roots: Vec::new(),
            extra_classpath: Vec::new(),
            enable_lombok: true,
            enable_javac_diagnostics: true,
            enable_live_javac: true,
            javac_idle_timeout_secs: default_javac_idle_secs(),
            enable_inlay_hints: true,
            max_javac_heap_mb: default_javac_heap(),
            format_max_line_length: default_max_line_length(),
            exclude_dirs: default_excludes(),
        }
    }
}

impl AnalyzerConfig {
    pub fn load_from_workspace(root: &Path) -> Option<Self> {
        let cfg_path = root.join("java-analyzer.json");
        let text = std::fs::read_to_string(cfg_path).ok()?;
        serde_json::from_str(&text).ok()
    }

    pub fn merge(&mut self, other: AnalyzerConfig) {
        if other.java_home.is_some() {
            self.java_home = other.java_home;
        }
        if !other.source_roots.is_empty() {
            self.source_roots = other.source_roots;
        }
        if !other.extra_classpath.is_empty() {
            self.extra_classpath.extend(other.extra_classpath);
        }
        self.enable_lombok = other.enable_lombok;
        self.enable_javac_diagnostics = other.enable_javac_diagnostics;
        self.enable_live_javac = other.enable_live_javac;
        if other.javac_idle_timeout_secs > 0 {
            self.javac_idle_timeout_secs = other.javac_idle_timeout_secs;
        }
        self.enable_inlay_hints = other.enable_inlay_hints;
        if other.max_javac_heap_mb > 0 {
            self.max_javac_heap_mb = other.max_javac_heap_mb;
        }
        if other.format_max_line_length > 0 {
            self.format_max_line_length = other.format_max_line_length;
        }
        if !other.exclude_dirs.is_empty() {
            self.exclude_dirs = other.exclude_dirs;
        }
    }
}
