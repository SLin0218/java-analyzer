//! Core `tower_lsp::LanguageServer` implementation for `java-analyzer`.
//!
//! Non-blocking initialization with `$/progress` updates, sub-millisecond incremental
//! document indexing, full LSP feature suite, and lazy hybrid `javac` verification on save.

use crate::convert::*;
use ja_analysis::{
    call_hierarchy_incoming, call_hierarchy_outgoing, compute_code_actions, compute_completions,
    compute_hover, compute_inlay_hints, compute_native_diagnostics_with_index,
    compute_semantic_tokens, compute_signature_help, find_references, format_java_document,
    format_java_range, goto_declaration, goto_definition, goto_implementation,
    goto_mybatis_java_from_xml, goto_type_definition, prepare_rename, rename_symbol,
    type_hierarchy_subtypes, type_hierarchy_supertypes, FormatOptions,
};
use ja_bytecode::parse_class_dir;
use ja_index::{load_or_index_archive, load_or_index_jmods, parse_mybatis_xml, WorkspaceIndex};
use ja_javac::JavacService;
use ja_project::{AnalyzerConfig, ProjectModel};
use ja_syntax::{extract_file_stub, parse_java, ClassStub, FileStub};
use ja_vfs::{path_to_uri, uri_to_path, Vfs};
use parking_lot::RwLock;
use rayon::prelude::*;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;
use tower_lsp::jsonrpc::Result as LspResult;
use tower_lsp::lsp_types::*;
use tower_lsp::{Client, LanguageServer};
use tracing::{info, warn};

fn merge_native_and_javac_diagnostics(
    native: Vec<Diagnostic>,
    javac: &[Diagnostic],
    max_line: u32,
    keep_native_errors: bool,
) -> Vec<Diagnostic> {
    let mut combined = Vec::new();
    let mut deprecated_lines = std::collections::HashSet::new();
    let mut native_error_lines = std::collections::HashSet::new();

    for d in native {
        let is_err = d.severity == Some(DiagnosticSeverity::ERROR);
        if is_err && !keep_native_errors {
            continue;
        }
        if is_err {
            native_error_lines.insert(d.range.start.line);
        }
        if d.tags
            .as_ref()
            .is_some_and(|t| t.contains(&DiagnosticTag::DEPRECATED))
        {
            deprecated_lines.insert(d.range.start.line);
        }
        combined.push(d);
    }

    for jd in javac {
        if jd.range.start.line >= max_line {
            continue;
        }
        let is_dep = jd
            .tags
            .as_ref()
            .is_some_and(|t| t.contains(&DiagnosticTag::DEPRECATED));
        if is_dep && deprecated_lines.contains(&jd.range.start.line) {
            continue;
        }
        if keep_native_errors && native_error_lines.contains(&jd.range.start.line) {
            continue;
        }
        combined.push(jd.clone());
    }

    combined
}

pub struct JavaAnalyzerServer {
    client: Client,
    vfs: Arc<Vfs>,
    index: Arc<WorkspaceIndex>,
    project: Arc<RwLock<Option<ProjectModel>>>,
    workspace_root: Arc<RwLock<Option<PathBuf>>>,
    init_config: Arc<RwLock<Option<AnalyzerConfig>>>,
    javac: Arc<RwLock<Option<Arc<JavacService>>>>,
    client_supports_progress: Arc<std::sync::atomic::AtomicBool>,
    file_mtimes: Arc<RwLock<HashMap<PathBuf, std::time::SystemTime>>>,
    last_javac_diags: Arc<RwLock<HashMap<PathBuf, Vec<Diagnostic>>>>,
}

impl JavaAnalyzerServer {
    pub fn new(client: Client) -> Self {
        Self {
            client,
            vfs: Arc::new(Vfs::new()),
            index: Arc::new(WorkspaceIndex::new()),
            project: Arc::new(RwLock::new(None)),
            workspace_root: Arc::new(RwLock::new(None)),
            init_config: Arc::new(RwLock::new(None)),
            javac: Arc::new(RwLock::new(None)),
            client_supports_progress: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            file_mtimes: Arc::new(RwLock::new(HashMap::new())),
            last_javac_diags: Arc::new(RwLock::new(HashMap::new())),
        }
    }

    fn enable_lombok(&self) -> bool {
        self.project
            .read()
            .as_ref()
            .map(|p| p.config.enable_lombok)
            .unwrap_or(true)
    }

    fn enable_inlay_hints(&self) -> bool {
        self.project
            .read()
            .as_ref()
            .map(|p| p.config.enable_inlay_hints)
            .unwrap_or(true)
    }

    /// Parse & index a single document immediately (< 2ms), returning its updated `FileStub`.
    fn reindex_document(&self, path: &Path, text: &str) -> Option<FileStub> {
        let tree = parse_java(text)?;
        let stub = extract_file_stub(path, text, &tree, self.enable_lombok());
        self.index.update_file(stub.clone());
        Some(stub)
    }

    async fn publish_native_diagnostics(&self, uri: Url, path: &Path, text: &str, stub: &FileStub) {
        let tree = parse_java(text);
        let native: Vec<Diagnostic> =
            compute_native_diagnostics_with_index(Some(&self.index), stub, text, tree.as_ref())
                .into_iter()
                .map(to_lsp_native_diag)
                .collect();
        // Preserve in-bounds cached `javac` diagnostics during the 400ms edit debounce window
        // so compiler errors/warnings do not flicker on every keystroke.
        let cached_javac = self
            .last_javac_diags
            .read()
            .get(path)
            .cloned()
            .unwrap_or_default();
        let max_line = text.lines().count().max(1) as u32;
        let combined = merge_native_and_javac_diagnostics(native, &cached_javac, max_line, true);
        let version = self.vfs.get(path).map(|d| d.version);
        self.client.publish_diagnostics(uri, combined, version).await;
    }

    async fn run_javac_diagnostics_for_file(&self, uri: Url, path: PathBuf, use_overlays: bool) {
        let project = match self.project.read().clone() {
            Some(p) if p.config.enable_javac_diagnostics => p,
            _ => return,
        };
        let javac = self.javac.read().clone();
        let Some(javac) = javac else {
            return;
        };
        let rev_before = self.vfs.revision();
        let overlays = if use_overlays {
            let mut map = HashMap::new();
            for open_p in self.vfs.open_paths() {
                if open_p.extension().is_some_and(|e| e == "java") {
                    if let Some(doc) = self.vfs.get(&open_p) {
                        map.insert(open_p, (*doc.text).clone());
                    }
                }
            }
            map
        } else {
            HashMap::new()
        };

        let Ok(map) = javac
            .check_files_with_overlays(&project, &[path.clone()], &overlays)
            .await
        else {
            return;
        };
        // Cooperative cancellation: drop stale results if user edited the file while javac ran
        if self.vfs.revision() != rev_before {
            return;
        }

        let fresh_javac: Vec<Diagnostic> = map
            .get(&path)
            .map(|v| v.iter().cloned().map(to_lsp_javac_diag).collect())
            .unwrap_or_default();
        self.last_javac_diags
            .write()
            .insert(path.clone(), fresh_javac.clone());

        let (native, max_line) =
            if let (Some(doc), Some(stub)) = (self.vfs.get_or_read(&path), self.index.get_file(&path)) {
                let tree = parse_java(&doc.text);
                let n = compute_native_diagnostics_with_index(
                    Some(&self.index),
                    &stub,
                    &doc.text,
                    tree.as_ref(),
                )
                .into_iter()
                .map(to_lsp_native_diag)
                .collect();
                (n, doc.text.lines().count().max(1) as u32)
            } else {
                (Vec::new(), u32::MAX)
            };

        let combined = merge_native_and_javac_diagnostics(native, &fresh_javac, max_line, false);
        let version = self.vfs.get(&path).map(|d| d.version);
        self.client.publish_diagnostics(uri, combined, version).await;
    }

    /// Schedule debounced (400ms) live in-memory `javac` diagnostics on edits so the user
    /// gets exact compiler type errors while typing without saving or blocking completions.
    fn schedule_live_javac_diagnostics(&self, uri: Url, path: PathBuf) {
        let project = match self.project.read().clone() {
            Some(p) if p.config.enable_javac_diagnostics && p.config.enable_live_javac => p,
            _ => return,
        };
        let javac = match self.javac.read().clone() {
            Some(j) => j,
            None => return,
        };
        let target_rev = self.vfs.revision();
        let vfs = self.vfs.clone();
        let index = self.index.clone();
        let client = self.client.clone();
        let last_javac_diags = self.last_javac_diags.clone();

        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(400)).await;
            if vfs.revision() != target_rev {
                return; // Newer edit arrived; cancel cleanly!
            }
            let mut overlays = HashMap::new();
            for open_p in vfs.open_paths() {
                if open_p.extension().is_some_and(|e| e == "java") {
                    if let Some(doc) = vfs.get(&open_p) {
                        overlays.insert(open_p, (*doc.text).clone());
                    }
                }
            }
            let Ok(map) = javac
                .check_files_with_overlays(&project, &[path.clone()], &overlays)
                .await
            else {
                return;
            };
            if vfs.revision() != target_rev {
                return;
            }
            let fresh_javac: Vec<Diagnostic> = map
                .get(&path)
                .map(|v| v.iter().cloned().map(to_lsp_javac_diag).collect())
                .unwrap_or_default();
            last_javac_diags
                .write()
                .insert(path.clone(), fresh_javac.clone());

            let (native, max_line) =
                if let (Some(doc), Some(stub)) = (vfs.get_or_read(&path), index.get_file(&path)) {
                    let tree = parse_java(&doc.text);
                    let n = compute_native_diagnostics_with_index(
                        Some(&index),
                        &stub,
                        &doc.text,
                        tree.as_ref(),
                    )
                    .into_iter()
                    .map(to_lsp_native_diag)
                    .collect();
                    (n, doc.text.lines().count().max(1) as u32)
                } else {
                    (Vec::new(), u32::MAX)
                };

            let combined =
                merge_native_and_javac_diagnostics(native, &fresh_javac, max_line, false);
            let version = vfs.get(&path).map(|d| d.version);
            client.publish_diagnostics(uri, combined, version).await;
        });
    }

    /// Background reaper that shuts down an idle `JaJavacWorker` JVM after `javac_idle_timeout_secs`
    /// so JVM memory returns to 0 MB when reading or idle.
    fn start_javac_idle_reaper(&self) {
        let project_slot = self.project.clone();
        let javac_slot = self.javac.clone();
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(std::time::Duration::from_secs(60));
            interval.tick().await;
            loop {
                interval.tick().await;
                let timeout_secs = project_slot
                    .read()
                    .as_ref()
                    .map(|p| p.config.javac_idle_timeout_secs)
                    .unwrap_or(300);
                let javac_opt = javac_slot.read().clone();
                if let Some(javac) = javac_opt {
                    javac.reap_if_idle(timeout_secs).await;
                }
            }
        });
    }

    fn background_index_workspace(&self, root: PathBuf) {
        let client = self.client.clone();
        let vfs = self.vfs.clone();
        let index = self.index.clone();
        let last_javac_diags = self.last_javac_diags.clone();
        let project_slot = self.project.clone();
        let init_cfg = self.init_config.read().clone();
        let javac_slot = self.javac.clone();
        let file_mtimes = self.file_mtimes.clone();
        let supports_progress = self
            .client_supports_progress
            .load(std::sync::atomic::Ordering::Acquire);

        tokio::spawn(async move {
            let t0 = Instant::now();
            let token = "java-analyzer-init";

            if supports_progress {
                let _ = tokio::time::timeout(
                    std::time::Duration::from_secs(2),
                    client.send_request::<request::WorkDoneProgressCreate>(
                        WorkDoneProgressCreateParams {
                            token: NumberOrString::String(token.to_string()),
                        },
                    ),
                )
                .await;
                client
                    .send_notification::<notification::Progress>(ProgressParams {
                        token: NumberOrString::String(token.to_string()),
                        value: ProgressParamsValue::WorkDone(WorkDoneProgress::Begin(
                            WorkDoneProgressBegin {
                                title: "java-analyzer".to_string(),
                                cancellable: Some(false),
                                message: Some("Discovering project & JDK...".to_string()),
                                percentage: Some(5),
                            },
                        )),
                    })
                    .await;
            }

            // 1. Instant pure-Rust project & module discovery (< 50ms, ZERO mvn/gradle processes!)
            let root_clone = root.clone();
            let mut model = tokio::task::spawn_blocking(move || ProjectModel::discover_fast(&root_clone, init_cfg))
                .await
                .unwrap_or_else(|_| ProjectModel::discover_fast(&root, None));

            let enable_lombok = model.config.enable_lombok;
            if let Some(jdk) = &model.jdk {
                index.set_jdk_src_zip(jdk.src_zip.clone());
            }
            *project_slot.write() = Some(model.clone());
            *javac_slot.write() = Some(Arc::new(JavacService::new(&root)));

            // 2. Index workspace Java files & MyBatis `*Mapper.xml` files first!
            let java_files = model.collect_java_files();
            let xml_files = model.collect_mybatis_xml_files();
            if supports_progress {
                client
                    .send_notification::<notification::Progress>(ProgressParams {
                        token: NumberOrString::String(token.to_string()),
                        value: ProgressParamsValue::WorkDone(WorkDoneProgress::Report(
                            WorkDoneProgressReport {
                                cancellable: Some(false),
                                message: Some(format!("Indexing {} source files...", java_files.len())),
                                percentage: Some(25),
                            },
                        )),
                    })
                    .await;
            }

            let vfs_c = vfs.clone();
            let index_c = index.clone();
            let mtimes_c = file_mtimes.clone();
            tokio::task::spawn_blocking(move || {
                let mut mtime_map = HashMap::with_capacity(java_files.len());
                for p in &java_files {
                    if let Ok(mt) = std::fs::metadata(p).and_then(|m| m.modified()) {
                        mtime_map.insert(p.clone(), mt);
                    }
                }
                *mtimes_c.write() = mtime_map;

                let stubs: Vec<FileStub> = java_files
                    .par_iter()
                    .filter_map(|p| {
                        let doc = vfs_c.get_or_read(p)?;
                        let tree = parse_java(&doc.text)?;
                        Some(extract_file_stub(p, &doc.text, &tree, enable_lombok))
                    })
                    .collect();
                index_c.update_files_batch(stubs);

                // Parallel lightweight MyBatis `*Mapper.xml` indexing (< 30ms)
                let mybatis_stubs: Vec<_> = xml_files
                    .par_iter()
                    .filter_map(|p| {
                        let text = std::fs::read_to_string(p).ok()?;
                        parse_mybatis_xml(p, &text)
                    })
                    .collect();
                if !mybatis_stubs.is_empty() {
                    index_c.update_mybatis_xmls_batch(mybatis_stubs);
                }
            })
            .await
            .ok();

            // 3. Index JDK (from disk cache or parallel jmods parser)
            if let Some(jdk) = model.jdk.clone() {
                if supports_progress {
                    client
                        .send_notification::<notification::Progress>(ProgressParams {
                            token: NumberOrString::String(token.to_string()),
                            value: ProgressParamsValue::WorkDone(WorkDoneProgress::Report(
                                WorkDoneProgressReport {
                                    cancellable: Some(false),
                                    message: Some("Indexing JDK classes...".to_string()),
                                    percentage: Some(55),
                                },
                            )),
                        })
                        .await;
                }

                let index_c = index.clone();
                tokio::task::spawn_blocking(move || {
                    if let Some(jmods) = &jdk.jmods_dir {
                        match load_or_index_jmods(jmods) {
                            Ok(bundle) => index_c.add_external_archive_headers(vec![bundle]),
                            Err(e) => warn!("Failed to index JDK jmods: {e}"),
                        }
                    } else if let Some(rt) = &jdk.rt_jar {
                        if let Ok(bundle) = load_or_index_archive(rt) {
                            index_c.add_external_archive_headers(vec![bundle]);
                        }
                    }
                })
                .await
                .ok();
            }

            // 4. Resolve Maven/Gradle dependency JARs (if not already cached) & index JAR headers in background
            //    Workspace source navigation & JDK types are ALREADY 100% live at this point!
            if model.needs_dependency_resolution {
                if supports_progress {
                    client
                        .send_notification::<notification::Progress>(ProgressParams {
                            token: NumberOrString::String(token.to_string()),
                            value: ProgressParamsValue::WorkDone(WorkDoneProgress::Report(
                                WorkDoneProgressReport {
                                    cancellable: Some(false),
                                    message: Some("Resolving Maven/Gradle dependencies...".to_string()),
                                    percentage: Some(70),
                                },
                            )),
                        })
                        .await;
                }
                let mut m_clone = model.clone();
                let updated_model = tokio::task::spawn_blocking(move || {
                    m_clone.resolve_dependencies();
                    m_clone
                })
                .await
                .unwrap_or(model);
                model = updated_model;
                *project_slot.write() = Some(model.clone());
            }

            let jars = model.classpath_jars.clone();
            let dirs = model.classpath_dirs.clone();
            if !jars.is_empty() || !dirs.is_empty() {
                if supports_progress {
                    client
                        .send_notification::<notification::Progress>(ProgressParams {
                            token: NumberOrString::String(token.to_string()),
                            value: ProgressParamsValue::WorkDone(WorkDoneProgress::Report(
                                WorkDoneProgressReport {
                                    cancellable: Some(false),
                                    message: Some(format!("Indexing {} dependency JARs...", jars.len())),
                                    percentage: Some(80),
                                },
                            )),
                        })
                        .await;
                }

                let index_c = index.clone();
                tokio::task::spawn_blocking(move || {
                    let bundles: Vec<_> = jars
                        .par_iter()
                        .filter_map(|j| load_or_index_archive(j).ok())
                        .collect();
                    index_c.add_external_archive_headers(bundles);

                    let dir_classes: Vec<ClassStub> = dirs
                        .par_iter()
                        .flat_map(|d| {
                            parse_class_dir(d)
                                .unwrap_or_default()
                                .into_iter()
                                .map(|m| ClassStub::from_bytecode(m, Some(d.clone())))
                                .collect::<Vec<_>>()
                        })
                        .collect();
                    index_c.add_external_classes(dir_classes);
                })
                .await
                .ok();
            }

            let stats = index.stats();
            let elapsed = t0.elapsed();
            let summary = format!(
                "Ready in {:.0}ms ({} files, {} workspace + {} external classes)",
                elapsed.as_secs_f64() * 1000.0,
                stats.workspace_files,
                stats.workspace_classes,
                stats.external_classes
            );
            info!("{summary}");
            if supports_progress {
                client
                    .send_notification::<notification::Progress>(ProgressParams {
                        token: NumberOrString::String(token.to_string()),
                        value: ProgressParamsValue::WorkDone(WorkDoneProgress::End(
                            WorkDoneProgressEnd {
                                message: Some(summary),
                            },
                        )),
                    })
                    .await;
            }

            // Refresh native + javac diagnostics for documents opened before background indexing completed.
            let open_java_paths: Vec<PathBuf> = vfs
                .open_paths()
                .into_iter()
                .filter(|p| p.extension().is_some_and(|e| e == "java"))
                .collect();

            for open_path in &open_java_paths {
                if let (Some(uri), Some(doc), Some(stub)) = (
                    path_to_uri(open_path),
                    vfs.get(open_path),
                    index.get_file(open_path),
                ) {
                    let tree = parse_java(&doc.text);
                    let diags: Vec<Diagnostic> = compute_native_diagnostics_with_index(
                        Some(&index),
                        &stub,
                        &doc.text,
                        tree.as_ref(),
                    )
                    .into_iter()
                    .map(to_lsp_native_diag)
                    .collect();
                    client
                        .publish_diagnostics(uri, diags, Some(doc.version))
                        .await;
                }
            }

            if !open_java_paths.is_empty()
                && model.config.enable_javac_diagnostics
                && model.config.enable_live_javac
            {
                let javac_opt = javac_slot.read().clone();
                if let Some(javac) = javac_opt {
                    let mut overlays = HashMap::new();
                    for p in &open_java_paths {
                        if let Some(doc) = vfs.get(p) {
                            overlays.insert(p.clone(), (*doc.text).clone());
                        }
                    }
                    if let Ok(map) = javac
                        .check_files_with_overlays(&model, &open_java_paths, &overlays)
                        .await
                    {
                        for open_path in &open_java_paths {
                            let Some(uri) = path_to_uri(open_path) else {
                                continue;
                            };
                            let fresh_javac: Vec<Diagnostic> = map
                                .get(open_path)
                                .map(|v| v.iter().cloned().map(to_lsp_javac_diag).collect())
                                .unwrap_or_default();
                            last_javac_diags
                                .write()
                                .insert(open_path.clone(), fresh_javac.clone());
                            if let (Some(doc), Some(stub)) =
                                (vfs.get(open_path), index.get_file(open_path))
                            {
                                let tree = parse_java(&doc.text);
                                let native: Vec<Diagnostic> =
                                    compute_native_diagnostics_with_index(
                                        Some(&index),
                                        &stub,
                                        &doc.text,
                                        tree.as_ref(),
                                    )
                                    .into_iter()
                                    .map(to_lsp_native_diag)
                                    .collect();
                                let max_line = doc.text.lines().count().max(1) as u32;
                                let combined = merge_native_and_javac_diagnostics(
                                    native,
                                    &fresh_javac,
                                    max_line,
                                    false,
                                );
                                client
                                    .publish_diagnostics(uri, combined, Some(doc.version))
                                    .await;
                            }
                        }
                    }
                }
            }
        });
    }

    /// Ultra-lightweight background watcher (~2 stat() calls every 3s, 0 extra file descriptors).
    /// Detects `git checkout` / `git pull` (via `.git/HEAD` & `.git/index` mtime) and build file
    /// changes (`pom.xml` / `build.gradle` / `java-analyzer.json`), syncing only changed `.java` files!
    fn start_lightweight_git_watcher(&self, root: PathBuf) {
        let vfs = self.vfs.clone();
        let index = self.index.clone();
        let project_slot = self.project.clone();
        let file_mtimes = self.file_mtimes.clone();

        tokio::spawn(async move {
            let watch_targets = [
                root.join(".git/HEAD"),
                root.join(".git/index"),
                root.join("pom.xml"),
                root.join("build.gradle"),
                root.join("build.gradle.kts"),
                root.join("java-analyzer.json"),
            ];
            let snapshot_mtimes = || -> Vec<Option<std::time::SystemTime>> {
                watch_targets
                    .iter()
                    .map(|p| std::fs::metadata(p).and_then(|m| m.modified()).ok())
                    .collect()
            };

            let mut prev = snapshot_mtimes();
            let mut interval = tokio::time::interval(std::time::Duration::from_secs(3));
            interval.tick().await; // skip immediate first tick

            loop {
                interval.tick().await;
                let curr = snapshot_mtimes();
                if curr == prev {
                    continue;
                }
                let build_changed = curr[2..] != prev[2..];
                prev = curr;

                let model_opt = project_slot.read().clone();
                let Some(mut model) = model_opt else {
                    continue;
                };
                let enable_lombok = model.config.enable_lombok;

                if build_changed {
                    let root_c = root.clone();
                    let cfg_c = model.config.clone();
                    let index_c = index.clone();
                    let project_c = project_slot.clone();
                    let _ = tokio::task::spawn_blocking(move || {
                        let mut new_model = ProjectModel::discover_fast(&root_c, Some(cfg_c));
                        let newly_added = new_model.resolve_dependencies();
                        let bundles: Vec<_> = newly_added
                            .par_iter()
                            .filter_map(|j| load_or_index_archive(j).ok())
                            .collect();
                        if !bundles.is_empty() {
                            index_c.add_external_archive_headers(bundles);
                        }
                        *project_c.write() = Some(new_model);
                    })
                    .await;
                    model = match project_slot.read().clone() {
                        Some(m) => m,
                        None => continue,
                    };
                }

                // Incrementally sync created / modified / deleted `.java` files by mtime diff
                let vfs_c = vfs.clone();
                let index_c = index.clone();
                let mtimes_c = file_mtimes.clone();
                let _ = tokio::task::spawn_blocking(move || {
                    let disk_files = model.collect_java_files();
                    let disk_set: std::collections::HashSet<PathBuf> =
                        disk_files.iter().cloned().collect();

                    let old_mtimes = mtimes_c.read().clone();
                    let mut removed = Vec::new();
                    for old_p in old_mtimes.keys() {
                        if !disk_set.contains(old_p) {
                            removed.push(old_p.clone());
                        }
                    }

                    let mut changed = Vec::new();
                    let mut new_mtimes = HashMap::with_capacity(disk_files.len());
                    for p in disk_files {
                        if let Ok(mt) = std::fs::metadata(&p).and_then(|m| m.modified()) {
                            if old_mtimes.get(&p) != Some(&mt) {
                                changed.push(p.clone());
                            }
                            new_mtimes.insert(p, mt);
                        }
                    }

                    if !removed.is_empty() || !changed.is_empty() {
                        for r in &removed {
                            vfs_c.remove(r);
                            index_c.remove_file(r);
                        }
                        let stubs: Vec<FileStub> = changed
                            .par_iter()
                            .filter_map(|p| {
                                let doc = vfs_c.load_from_disk(p).ok()?;
                                let tree = parse_java(&doc.text)?;
                                Some(extract_file_stub(p, &doc.text, &tree, enable_lombok))
                            })
                            .collect();
                        index_c.update_files_batch(stubs);
                        *mtimes_c.write() = new_mtimes;
                        info!(
                            "Auto-synced workspace: {} updated, {} removed",
                            changed.len(),
                            removed.len()
                        );
                    }
                })
                .await;
            }
        });
    }
}

#[tower_lsp::async_trait]
impl LanguageServer for JavaAnalyzerServer {
    async fn initialize(&self, params: InitializeParams) -> LspResult<InitializeResult> {
        let root = params
            .workspace_folders
            .as_ref()
            .and_then(|wf| wf.first())
            .and_then(|f| uri_to_path(&f.uri))
            .or_else(|| {
                #[allow(deprecated)]
                params.root_uri.as_ref().and_then(uri_to_path)
            });

        if let Some(r) = root {
            *self.workspace_root.write() = Some(r);
        }

        if let Some(opts) = params.initialization_options {
            if let Ok(cfg) = serde_json::from_value::<AnalyzerConfig>(opts) {
                *self.init_config.write() = Some(cfg);
            }
        }

        let supports_progress = params
            .capabilities
            .window
            .as_ref()
            .and_then(|w| w.work_done_progress)
            .unwrap_or(false);
        self.client_supports_progress
            .store(supports_progress, std::sync::atomic::Ordering::Release);

        Ok(InitializeResult {
            server_info: Some(ServerInfo {
                name: "java-analyzer".to_string(),
                version: Some(env!("CARGO_PKG_VERSION").to_string()),
            }),
            capabilities: ServerCapabilities {
                position_encoding: Some(PositionEncodingKind::UTF16),
                text_document_sync: Some(TextDocumentSyncCapability::Options(
                    TextDocumentSyncOptions {
                        open_close: Some(true),
                        change: Some(TextDocumentSyncKind::INCREMENTAL),
                        save: Some(TextDocumentSyncSaveOptions::SaveOptions(SaveOptions {
                            include_text: Some(false),
                        })),
                        ..Default::default()
                    },
                )),
                completion_provider: Some(CompletionOptions {
                    trigger_characters: Some(vec![".".to_string(), "@".to_string()]),
                    resolve_provider: Some(false),
                    ..Default::default()
                }),
                hover_provider: Some(HoverProviderCapability::Simple(true)),
                signature_help_provider: Some(SignatureHelpOptions {
                    trigger_characters: Some(vec!["(".to_string(), ",".to_string()]),
                    retrigger_characters: Some(vec![",".to_string()]),
                    ..Default::default()
                }),
                definition_provider: Some(OneOf::Left(true)),
                declaration_provider: Some(DeclarationCapability::Simple(true)),
                type_definition_provider: Some(TypeDefinitionProviderCapability::Simple(true)),
                implementation_provider: Some(ImplementationProviderCapability::Simple(true)),
                references_provider: Some(OneOf::Left(true)),
                document_symbol_provider: Some(OneOf::Left(true)),
                workspace_symbol_provider: Some(OneOf::Left(true)),
                code_action_provider: Some(CodeActionProviderCapability::Options(
                    CodeActionOptions {
                        code_action_kinds: Some(vec![
                            CodeActionKind::QUICKFIX,
                            CodeActionKind::REFACTOR_EXTRACT,
                            CodeActionKind::REFACTOR_REWRITE,
                            CodeActionKind::SOURCE_ORGANIZE_IMPORTS,
                            CodeActionKind::SOURCE,
                        ]),
                        ..Default::default()
                    },
                )),
                rename_provider: Some(OneOf::Right(RenameOptions {
                    prepare_provider: Some(true),
                    work_done_progress_options: Default::default(),
                })),
                document_formatting_provider: Some(OneOf::Left(true)),
                document_range_formatting_provider: Some(OneOf::Left(true)),
                execute_command_provider: Some(ExecuteCommandOptions {
                    commands: vec![
                        "java-analyzer.reloadProject".to_string(),
                        "java-analyzer.mybatisJump".to_string(),
                    ],
                    work_done_progress_options: Default::default(),
                }),
                inlay_hint_provider: Some(OneOf::Left(true)),
                semantic_tokens_provider: Some(
                    SemanticTokensServerCapabilities::SemanticTokensOptions(
                        SemanticTokensOptions {
                            legend: semantic_tokens_legend(),
                            full: Some(SemanticTokensFullOptions::Bool(true)),
                            range: Some(false),
                            ..Default::default()
                        },
                    ),
                ),
                call_hierarchy_provider: Some(CallHierarchyServerCapability::Simple(true)),
                experimental: Some(serde_json::json!({
                    "typeHierarchyProvider": true
                })),
                ..Default::default()
            },
        })
    }

    async fn initialized(&self, _: InitializedParams) {
        if let Some(root) = self.workspace_root.read().clone() {
            self.background_index_workspace(root.clone());
            self.start_lightweight_git_watcher(root);
            self.start_javac_idle_reaper();
        }
    }

    async fn did_change_configuration(&self, _: DidChangeConfigurationParams) {}

    async fn did_change_watched_files(&self, params: DidChangeWatchedFilesParams) {
        let mut reload_project = false;
        let enable_lombok = self.enable_lombok();

        for change in params.changes {
            let Some(path) = uri_to_path(&change.uri) else {
                continue;
            };
            let fname = path.file_name().and_then(|s| s.to_str()).unwrap_or("");
            if matches!(
                fname,
                "pom.xml"
                    | "build.gradle"
                    | "build.gradle.kts"
                    | "settings.gradle"
                    | "settings.gradle.kts"
                    | "java-analyzer.json"
            ) {
                reload_project = true;
                continue;
            }
            if path.extension().is_some_and(|e| e == "xml") {
                match change.typ {
                    FileChangeType::DELETED => self.index.remove_mybatis_xml(&path),
                    FileChangeType::CREATED | FileChangeType::CHANGED => {
                        if let Ok(text) = std::fs::read_to_string(&path) {
                            if let Some(stub) = parse_mybatis_xml(&path, &text) {
                                self.index.update_mybatis_xml(stub);
                            }
                        }
                    }
                    _ => {}
                }
            }
            if path.extension().is_some_and(|e| e == "java") {
                match change.typ {
                    FileChangeType::DELETED => {
                        self.vfs.remove(&path);
                        self.index.remove_file(&path);
                        self.file_mtimes.write().remove(&path);
                    }
                    FileChangeType::CREATED | FileChangeType::CHANGED => {
                        if let Ok(doc) = self.vfs.load_from_disk(&path) {
                            if let Some(tree) = parse_java(&doc.text) {
                                let stub = extract_file_stub(&path, &doc.text, &tree, enable_lombok);
                                self.index.update_file(stub);
                            }
                        }
                        if let Ok(mt) = std::fs::metadata(&path).and_then(|m| m.modified()) {
                            self.file_mtimes.write().insert(path, mt);
                        }
                    }
                    _ => {}
                }
            }
        }

        if reload_project {
            if let Some(root) = self.workspace_root.read().clone() {
                info!("Build file changed; reloading project model...");
                self.background_index_workspace(root);
            }
        }
    }

    async fn execute_command(
        &self,
        params: ExecuteCommandParams,
    ) -> LspResult<Option<serde_json::Value>> {
        match params.command.as_str() {
            "java-analyzer.reloadProject" => {
                if let Some(root) = self.workspace_root.read().clone() {
                    self.background_index_workspace(root);
                }
                Ok(None)
            }
            "java-analyzer.mybatisJump" => {
                // Arguments: [uri_string, zero_based_line]
                let uri_str = params.arguments.first().and_then(|v| v.as_str());
                let line = params
                    .arguments
                    .get(1)
                    .and_then(|v| v.as_u64())
                    .unwrap_or(0) as u32;
                let Some(uri) = uri_str.and_then(|s| Url::parse(s).ok()) else {
                    return Ok(None);
                };
                let Some(path) = uri_to_path(&uri) else {
                    return Ok(None);
                };
                let loc_opt = if path.extension().is_some_and(|e| e == "xml") {
                    goto_mybatis_java_from_xml(&self.index, &path, line)
                } else {
                    let doc = self.vfs.get_or_read(&path);
                    doc.and_then(|d| {
                        let tree = parse_java(&d.text)?;
                        let stub = self.index.get_file(&path)?;
                        let pos = ja_vfs::LineCol { line, col: 0 };
                        goto_implementation(&self.index, &stub, &d.text, &tree, pos)
                            .into_iter()
                            .find(|l| l.path.extension().is_some_and(|e| e == "xml"))
                    })
                };
                Ok(loc_opt.and_then(|loc| {
                    let target_uri = path_to_uri(&loc.path)?;
                    Some(serde_json::json!({
                        "uri": target_uri.to_string(),
                        "path": loc.path.to_string_lossy(),
                        "line": loc.range.start.line,
                        "character": loc.range.start.col
                    }))
                }))
            }
            _ => Ok(None),
        }
    }

    async fn shutdown(&self) -> LspResult<()> {
        let javac = self.javac.read().clone();
        if let Some(javac) = javac {
            javac.shutdown().await;
        }
        Ok(())
    }

    async fn did_open(&self, params: DidOpenTextDocumentParams) {
        let uri = params.text_document.uri;
        let Some(path) = uri_to_path(&uri) else {
            return;
        };
        let doc = self
            .vfs
            .open_document(path.clone(), params.text_document.text, params.text_document.version);
        if let Some(stub) = self.reindex_document(&path, &doc.text) {
            self.publish_native_diagnostics(uri.clone(), &path, &doc.text, &stub)
                .await;
            self.schedule_live_javac_diagnostics(uri, path);
        }
    }

    async fn did_change(&self, params: DidChangeTextDocumentParams) {
        let uri = params.text_document.uri;
        let Some(path) = uri_to_path(&uri) else {
            return;
        };
        let version = params.text_document.version;

        for change in params.content_changes {
            if let Some(range) = change.range {
                let _ = self
                    .vfs
                    .apply_incremental_edit(&path, from_lsp_range(range), &change.text, version);
            } else {
                self.vfs.update_document(&path, change.text, version);
            }
        }

        if let Some(doc) = self.vfs.get(&path) {
            if let Some(stub) = self.reindex_document(&path, &doc.text) {
                self.publish_native_diagnostics(uri.clone(), &path, &doc.text, &stub)
                    .await;
                self.schedule_live_javac_diagnostics(uri, path);
            }
        }
    }

    async fn did_save(&self, params: DidSaveTextDocumentParams) {
        let uri = params.text_document.uri;
        let Some(path) = uri_to_path(&uri) else {
            return;
        };
        let fname = path.file_name().and_then(|s| s.to_str()).unwrap_or("");
        if matches!(
            fname,
            "pom.xml" | "build.gradle" | "build.gradle.kts" | "java-analyzer.json"
        ) {
            if let Some(root) = self.workspace_root.read().clone() {
                self.background_index_workspace(root);
            }
            return;
        }
        if path.extension().is_some_and(|e| e == "xml") {
            if let Ok(text) = std::fs::read_to_string(&path) {
                if let Some(stub) = parse_mybatis_xml(&path, &text) {
                    self.index.update_mybatis_xml(stub);
                }
            }
            return;
        }
        if let Ok(mt) = std::fs::metadata(&path).and_then(|m| m.modified()) {
            self.file_mtimes.write().insert(path.clone(), mt);
        }
        self.run_javac_diagnostics_for_file(uri, path, false).await;
    }

    async fn did_close(&self, params: DidCloseTextDocumentParams) {
        let uri = params.text_document.uri;
        if let Some(path) = uri_to_path(&uri) {
            self.vfs.close_document(&path);
            self.last_javac_diags.write().remove(&path);
            self.client.publish_diagnostics(uri, Vec::new(), None).await;
        }
    }

    async fn completion(&self, params: CompletionParams) -> LspResult<Option<CompletionResponse>> {
        let uri = params.text_document_position.text_document.uri;
        let pos = from_lsp_pos(params.text_document_position.position);
        let Some(path) = uri_to_path(&uri) else {
            return Ok(None);
        };
        let Some(doc) = self.vfs.get_or_read(&path) else {
            return Ok(None);
        };
        let index = self.index.clone();
        let enable_lombok = self.enable_lombok();

        let items = tokio::task::spawn_blocking(move || {
            let tree = parse_java(&doc.text)?;
            let stub = index
                .get_file(&path)
                .unwrap_or_else(|| Arc::new(extract_file_stub(&path, &doc.text, &tree, enable_lombok)));
            let list = compute_completions(&index, &stub, &doc.text, &tree, pos);
            Some(list.into_iter().map(to_lsp_completion).collect::<Vec<_>>())
        })
        .await
        .ok()
        .flatten();

        Ok(items.map(CompletionResponse::Array))
    }

    async fn hover(&self, params: HoverParams) -> LspResult<Option<Hover>> {
        let uri = params.text_document_position_params.text_document.uri;
        let pos = from_lsp_pos(params.text_document_position_params.position);
        let Some(path) = uri_to_path(&uri) else {
            return Ok(None);
        };
        let Some(doc) = self.vfs.get_or_read(&path) else {
            return Ok(None);
        };
        let index = self.index.clone();
        let enable_lombok = self.enable_lombok();

        let res = tokio::task::spawn_blocking(move || {
            let tree = parse_java(&doc.text)?;
            let stub = index
                .get_file(&path)
                .unwrap_or_else(|| Arc::new(extract_file_stub(&path, &doc.text, &tree, enable_lombok)));
            compute_hover(&index, &stub, &doc.text, &tree, pos)
        })
        .await
        .ok()
        .flatten();

        Ok(res.map(|h| Hover {
            contents: HoverContents::Markup(MarkupContent {
                kind: MarkupKind::Markdown,
                value: h.markdown,
            }),
            range: h.range.map(to_lsp_range),
        }))
    }

    async fn signature_help(&self, params: SignatureHelpParams) -> LspResult<Option<SignatureHelp>> {
        let uri = params.text_document_position_params.text_document.uri;
        let pos = from_lsp_pos(params.text_document_position_params.position);
        let Some(path) = uri_to_path(&uri) else {
            return Ok(None);
        };
        let Some(doc) = self.vfs.get_or_read(&path) else {
            return Ok(None);
        };
        let index = self.index.clone();
        let enable_lombok = self.enable_lombok();

        let res = tokio::task::spawn_blocking(move || {
            let tree = parse_java(&doc.text)?;
            let stub = index
                .get_file(&path)
                .unwrap_or_else(|| Arc::new(extract_file_stub(&path, &doc.text, &tree, enable_lombok)));
            compute_signature_help(&index, &stub, &doc.text, &tree, pos)
        })
        .await
        .ok()
        .flatten();

        Ok(res.map(|sh| SignatureHelp {
            signatures: sh
                .signatures
                .into_iter()
                .map(|s| SignatureInformation {
                    label: s.label,
                    documentation: s.documentation.map(Documentation::String),
                    parameters: Some(
                        s.params
                            .into_iter()
                            .map(|p| ParameterInformation {
                                label: ParameterLabel::Simple(p),
                                documentation: None,
                            })
                            .collect(),
                    ),
                    active_parameter: None,
                })
                .collect(),
            active_signature: Some(sh.active_signature),
            active_parameter: Some(sh.active_parameter),
        }))
    }

    async fn goto_declaration(
        &self,
        params: request::GotoDeclarationParams,
    ) -> LspResult<Option<request::GotoDeclarationResponse>> {
        let uri = params.text_document_position_params.text_document.uri;
        let pos = from_lsp_pos(params.text_document_position_params.position);
        let Some(path) = uri_to_path(&uri) else {
            return Ok(None);
        };
        let Some(doc) = self.vfs.get_or_read(&path) else {
            return Ok(None);
        };
        let index = self.index.clone();
        let enable_lombok = self.enable_lombok();

        let loc = tokio::task::spawn_blocking(move || {
            let tree = parse_java(&doc.text)?;
            let stub = index
                .get_file(&path)
                .unwrap_or_else(|| Arc::new(extract_file_stub(&path, &doc.text, &tree, enable_lombok)));
            goto_declaration(&index, &stub, &doc.text, &tree, pos)
        })
        .await
        .ok()
        .flatten();

        Ok(loc
            .and_then(|l| to_lsp_location(&l))
            .map(request::GotoDeclarationResponse::Scalar))
    }

    async fn goto_definition(
        &self,
        params: GotoDefinitionParams,
    ) -> LspResult<Option<GotoDefinitionResponse>> {
        let uri = params.text_document_position_params.text_document.uri;
        let pos = from_lsp_pos(params.text_document_position_params.position);
        let Some(path) = uri_to_path(&uri) else {
            return Ok(None);
        };
        let Some(doc) = self.vfs.get_or_read(&path) else {
            return Ok(None);
        };
        let index = self.index.clone();
        let enable_lombok = self.enable_lombok();

        let loc = tokio::task::spawn_blocking(move || {
            let tree = parse_java(&doc.text)?;
            let stub = index
                .get_file(&path)
                .unwrap_or_else(|| Arc::new(extract_file_stub(&path, &doc.text, &tree, enable_lombok)));
            goto_definition(&index, &stub, &doc.text, &tree, pos)
        })
        .await
        .ok()
        .flatten();

        Ok(loc
            .and_then(|l| to_lsp_location(&l))
            .map(GotoDefinitionResponse::Scalar))
    }

    async fn goto_type_definition(
        &self,
        params: request::GotoTypeDefinitionParams,
    ) -> LspResult<Option<request::GotoTypeDefinitionResponse>> {
        let uri = params.text_document_position_params.text_document.uri;
        let pos = from_lsp_pos(params.text_document_position_params.position);
        let Some(path) = uri_to_path(&uri) else {
            return Ok(None);
        };
        let Some(doc) = self.vfs.get_or_read(&path) else {
            return Ok(None);
        };
        let index = self.index.clone();
        let enable_lombok = self.enable_lombok();

        let loc = tokio::task::spawn_blocking(move || {
            let tree = parse_java(&doc.text)?;
            let stub = index
                .get_file(&path)
                .unwrap_or_else(|| Arc::new(extract_file_stub(&path, &doc.text, &tree, enable_lombok)));
            goto_type_definition(&index, &stub, &doc.text, &tree, pos)
        })
        .await
        .ok()
        .flatten();

        Ok(loc
            .and_then(|l| to_lsp_location(&l))
            .map(request::GotoTypeDefinitionResponse::Scalar))
    }

    async fn goto_implementation(
        &self,
        params: request::GotoImplementationParams,
    ) -> LspResult<Option<request::GotoImplementationResponse>> {
        let uri = params.text_document_position_params.text_document.uri;
        let pos = from_lsp_pos(params.text_document_position_params.position);
        let Some(path) = uri_to_path(&uri) else {
            return Ok(None);
        };
        let Some(doc) = self.vfs.get_or_read(&path) else {
            return Ok(None);
        };
        let index = self.index.clone();
        let enable_lombok = self.enable_lombok();

        let locs = tokio::task::spawn_blocking(move || {
            let tree = parse_java(&doc.text)?;
            let stub = index
                .get_file(&path)
                .unwrap_or_else(|| Arc::new(extract_file_stub(&path, &doc.text, &tree, enable_lombok)));
            Some(goto_implementation(&index, &stub, &doc.text, &tree, pos))
        })
        .await
        .ok()
        .flatten()
        .unwrap_or_default();

        let lsp_locs: Vec<Location> = locs.iter().filter_map(to_lsp_location).collect();
        if lsp_locs.is_empty() {
            Ok(None)
        } else {
            Ok(Some(request::GotoImplementationResponse::Array(lsp_locs)))
        }
    }

    async fn references(&self, params: ReferenceParams) -> LspResult<Option<Vec<Location>>> {
        let uri = params.text_document_position.text_document.uri;
        let pos = from_lsp_pos(params.text_document_position.position);
        let include_decl = params.context.include_declaration;
        let Some(path) = uri_to_path(&uri) else {
            return Ok(None);
        };
        let Some(doc) = self.vfs.get_or_read(&path) else {
            return Ok(None);
        };
        let vfs = self.vfs.clone();
        let index = self.index.clone();
        let enable_lombok = self.enable_lombok();

        let locs = tokio::task::spawn_blocking(move || {
            let tree = parse_java(&doc.text)?;
            let stub = index
                .get_file(&path)
                .unwrap_or_else(|| Arc::new(extract_file_stub(&path, &doc.text, &tree, enable_lombok)));
            Some(find_references(&vfs, &index, &stub, &doc.text, &tree, pos, include_decl))
        })
        .await
        .ok()
        .flatten()
        .unwrap_or_default();

        Ok(Some(locs.iter().filter_map(to_lsp_location).collect()))
    }

    async fn prepare_rename(
        &self,
        params: TextDocumentPositionParams,
    ) -> LspResult<Option<PrepareRenameResponse>> {
        let Some(path) = uri_to_path(&params.text_document.uri) else {
            return Ok(None);
        };
        let Some(doc) = self.vfs.get_or_read(&path) else {
            return Ok(None);
        };
        let pos = from_lsp_pos(params.position);
        Ok(prepare_rename(&doc.text, pos).map(|(rng, placeholder)| {
            PrepareRenameResponse::RangeWithPlaceholder {
                range: to_lsp_range(rng),
                placeholder,
            }
        }))
    }

    async fn rename(&self, params: RenameParams) -> LspResult<Option<WorkspaceEdit>> {
        let uri = params.text_document_position.text_document.uri;
        let pos = from_lsp_pos(params.text_document_position.position);
        let new_name = params.new_name;
        let Some(path) = uri_to_path(&uri) else {
            return Ok(None);
        };
        let Some(doc) = self.vfs.get_or_read(&path) else {
            return Ok(None);
        };
        let vfs = self.vfs.clone();
        let index = self.index.clone();
        let enable_lombok = self.enable_lombok();

        let edit_map = tokio::task::spawn_blocking(move || {
            let tree = parse_java(&doc.text)?;
            let stub = index
                .get_file(&path)
                .unwrap_or_else(|| Arc::new(extract_file_stub(&path, &doc.text, &tree, enable_lombok)));
            rename_symbol(&vfs, &index, &stub, &doc.text, &tree, pos, &new_name)
        })
        .await
        .ok()
        .flatten();

        let Some(map) = edit_map else {
            return Ok(None);
        };
        let mut changes = HashMap::new();
        for (p, edits) in map {
            if let Some(u) = path_to_uri(&p) {
                changes.insert(
                    u,
                    edits
                        .into_iter()
                        .map(|(r, t)| TextEdit {
                            range: to_lsp_range(r),
                            new_text: t,
                        })
                        .collect(),
                );
            }
        }
        Ok(Some(WorkspaceEdit {
            changes: Some(changes),
            ..Default::default()
        }))
    }

    async fn formatting(
        &self,
        params: DocumentFormattingParams,
    ) -> LspResult<Option<Vec<TextEdit>>> {
        let Some(path) = uri_to_path(&params.text_document.uri) else {
            return Ok(None);
        };
        let Some(doc) = self.vfs.get_or_read(&path) else {
            return Ok(None);
        };
        let max_len = self
            .project
            .read()
            .as_ref()
            .map(|p| p.config.format_max_line_length as usize)
            .unwrap_or(120);
        let opts = FormatOptions {
            tab_size: params.options.tab_size,
            insert_spaces: params.options.insert_spaces,
            max_line_length: max_len,
        };
        Ok(format_java_document(&doc.text, opts).map(|(rng, new_text)| {
            vec![TextEdit {
                range: to_lsp_range(rng),
                new_text,
            }]
        }))
    }

    async fn range_formatting(
        &self,
        params: DocumentRangeFormattingParams,
    ) -> LspResult<Option<Vec<TextEdit>>> {
        let Some(path) = uri_to_path(&params.text_document.uri) else {
            return Ok(None);
        };
        let Some(doc) = self.vfs.get_or_read(&path) else {
            return Ok(None);
        };
        let max_len = self
            .project
            .read()
            .as_ref()
            .map(|p| p.config.format_max_line_length as usize)
            .unwrap_or(120);
        let opts = FormatOptions {
            tab_size: params.options.tab_size,
            insert_spaces: params.options.insert_spaces,
            max_line_length: max_len,
        };
        let range = from_lsp_range(params.range);
        Ok(format_java_range(&doc.text, range, opts).map(|(rng, new_text)| {
            vec![TextEdit {
                range: to_lsp_range(rng),
                new_text,
            }]
        }))
    }

    async fn document_symbol(
        &self,
        params: DocumentSymbolParams,
    ) -> LspResult<Option<DocumentSymbolResponse>> {
        let Some(path) = uri_to_path(&params.text_document.uri) else {
            return Ok(None);
        };
        let stub = if let Some(s) = self.index.get_file(&path) {
            s
        } else if let Some(doc) = self.vfs.get_or_read(&path) {
            match self.reindex_document(&path, &doc.text) {
                Some(s) => Arc::new(s),
                None => return Ok(None),
            }
        } else {
            return Ok(None);
        };

        Ok(Some(DocumentSymbolResponse::Nested(
            file_to_document_symbols(&stub),
        )))
    }

    #[allow(deprecated)]
    async fn symbol(
        &self,
        params: WorkspaceSymbolParams,
    ) -> LspResult<Option<Vec<SymbolInformation>>> {
        let query = params.query;
        let index = self.index.clone();
        let classes = tokio::task::spawn_blocking(move || index.search_classes(&query, 60))
            .await
            .unwrap_or_default();

        let mut out = Vec::new();
        for cls in classes {
            let Some(sp) = &cls.source_path else {
                continue;
            };
            let Some(uri) = path_to_uri(sp) else {
                continue;
            };
            out.push(SymbolInformation {
                name: cls.simple_name.clone(),
                kind: class_kind_to_symbol_kind(cls.kind),
                tags: None,
                deprecated: None,
                location: Location {
                    uri,
                    range: to_lsp_range(cls.name_range),
                },
                container_name: if cls.package.is_empty() {
                    None
                } else {
                    Some(cls.package.clone())
                },
            });
        }
        Ok(Some(out))
    }

    async fn code_action(&self, params: CodeActionParams) -> LspResult<Option<CodeActionResponse>> {
        let uri = params.text_document.uri;
        let range = from_lsp_range(params.range);
        let Some(path) = uri_to_path(&uri) else {
            return Ok(None);
        };
        let Some(doc) = self.vfs.get_or_read(&path) else {
            return Ok(None);
        };
        let index = self.index.clone();
        let enable_lombok = self.enable_lombok();

        let actions = tokio::task::spawn_blocking(move || {
            let stub = index.get_file(&path).or_else(|| {
                let tree = parse_java(&doc.text)?;
                Some(Arc::new(extract_file_stub(&path, &doc.text, &tree, enable_lombok)))
            })?;
            Some(compute_code_actions(&index, &stub, &doc.text, range))
        })
        .await
        .ok()
        .flatten()
        .unwrap_or_default();

        let resp: Vec<CodeActionOrCommand> = actions
            .into_iter()
            .map(|a| {
                CodeActionOrCommand::CodeAction(CodeAction {
                    title: a.title,
                    kind: Some(CodeActionKind::from(a.kind)),
                    is_preferred: Some(a.is_preferred),
                    edit: Some(action_edits_to_workspace_edit(uri.clone(), a.edits)),
                    ..Default::default()
                })
            })
            .collect();

        Ok(Some(resp))
    }

    async fn inlay_hint(&self, params: InlayHintParams) -> LspResult<Option<Vec<InlayHint>>> {
        if !self.enable_inlay_hints() {
            return Ok(None);
        }
        let uri = params.text_document.uri;
        let range = from_lsp_range(params.range);
        let Some(path) = uri_to_path(&uri) else {
            return Ok(None);
        };
        let Some(doc) = self.vfs.get_or_read(&path) else {
            return Ok(None);
        };
        let index = self.index.clone();
        let enable_lombok = self.enable_lombok();

        let hints = tokio::task::spawn_blocking(move || {
            let tree = parse_java(&doc.text)?;
            let stub = index
                .get_file(&path)
                .unwrap_or_else(|| Arc::new(extract_file_stub(&path, &doc.text, &tree, enable_lombok)));
            Some(compute_inlay_hints(&index, &stub, &doc.text, &tree, range))
        })
        .await
        .ok()
        .flatten()
        .unwrap_or_default();

        Ok(Some(hints.into_iter().map(to_lsp_inlay_hint).collect()))
    }

    async fn semantic_tokens_full(
        &self,
        params: SemanticTokensParams,
    ) -> LspResult<Option<SemanticTokensResult>> {
        let Some(path) = uri_to_path(&params.text_document.uri) else {
            return Ok(None);
        };
        let Some(doc) = self.vfs.get_or_read(&path) else {
            return Ok(None);
        };
        let index = self.index.clone();
        let enable_lombok = self.enable_lombok();

        let raw = tokio::task::spawn_blocking(move || {
            let tree = parse_java(&doc.text)?;
            let stub = index
                .get_file(&path)
                .unwrap_or_else(|| Arc::new(extract_file_stub(&path, &doc.text, &tree, enable_lombok)));
            Some(compute_semantic_tokens(&index, &stub, &doc.text, &tree))
        })
        .await
        .ok()
        .flatten()
        .unwrap_or_default();

        Ok(Some(SemanticTokensResult::Tokens(SemanticTokens {
            result_id: None,
            data: encode_semantic_tokens(&raw),
        })))
    }

    async fn prepare_type_hierarchy(
        &self,
        params: TypeHierarchyPrepareParams,
    ) -> LspResult<Option<Vec<TypeHierarchyItem>>> {
        let uri = params.text_document_position_params.text_document.uri;
        let pos = from_lsp_pos(params.text_document_position_params.position);
        let Some(path) = uri_to_path(&uri) else {
            return Ok(None);
        };
        let Some(doc) = self.vfs.get_or_read(&path) else {
            return Ok(None);
        };
        let Some(stub) = self.index.get_file(&path) else {
            return Ok(None);
        };
        let Some(node) = ja_analysis::extras::resolve_class_at_pos(&self.index, &stub, &doc.text, pos) else {
            return Ok(None);
        };
        let Some(target_uri) = path_to_uri(&node.location.path) else {
            return Ok(None);
        };
        Ok(Some(vec![TypeHierarchyItem {
            name: node.simple_name,
            kind: class_kind_to_symbol_kind(node.kind),
            tags: None,
            detail: Some(node.fqn.clone()),
            uri: target_uri,
            range: to_lsp_range(node.location.range),
            selection_range: to_lsp_range(node.location.range),
            data: Some(serde_json::Value::String(node.fqn)),
        }]))
    }

    async fn supertypes(
        &self,
        params: TypeHierarchySupertypesParams,
    ) -> LspResult<Option<Vec<TypeHierarchyItem>>> {
        let Some(fqn) = params.item.data.and_then(|v| v.as_str().map(|s| s.to_string())) else {
            return Ok(None);
        };
        let nodes = type_hierarchy_supertypes(&self.index, &fqn);
        let items = nodes
            .into_iter()
            .filter_map(|n| {
                let u = path_to_uri(&n.location.path)?;
                Some(TypeHierarchyItem {
                    name: n.simple_name,
                    kind: class_kind_to_symbol_kind(n.kind),
                    tags: None,
                    detail: Some(n.fqn.clone()),
                    uri: u,
                    range: to_lsp_range(n.location.range),
                    selection_range: to_lsp_range(n.location.range),
                    data: Some(serde_json::Value::String(n.fqn)),
                })
            })
            .collect();
        Ok(Some(items))
    }

    async fn subtypes(
        &self,
        params: TypeHierarchySubtypesParams,
    ) -> LspResult<Option<Vec<TypeHierarchyItem>>> {
        let Some(fqn) = params.item.data.and_then(|v| v.as_str().map(|s| s.to_string())) else {
            return Ok(None);
        };
        let nodes = type_hierarchy_subtypes(&self.index, &fqn);
        let items = nodes
            .into_iter()
            .filter_map(|n| {
                let u = path_to_uri(&n.location.path)?;
                Some(TypeHierarchyItem {
                    name: n.simple_name,
                    kind: class_kind_to_symbol_kind(n.kind),
                    tags: None,
                    detail: Some(n.fqn.clone()),
                    uri: u,
                    range: to_lsp_range(n.location.range),
                    selection_range: to_lsp_range(n.location.range),
                    data: Some(serde_json::Value::String(n.fqn)),
                })
            })
            .collect();
        Ok(Some(items))
    }

    async fn prepare_call_hierarchy(
        &self,
        params: CallHierarchyPrepareParams,
    ) -> LspResult<Option<Vec<CallHierarchyItem>>> {
        let uri = params.text_document_position_params.text_document.uri;
        let pos = from_lsp_pos(params.text_document_position_params.position);
        let Some(path) = uri_to_path(&uri) else {
            return Ok(None);
        };
        let Some(doc) = self.vfs.get_or_read(&path) else {
            return Ok(None);
        };
        let byte = doc.line_col_to_byte(pos);
        let Some((ident, s, e)) = ja_analysis::scope::identifier_at_offset(&doc.text, byte) else {
            return Ok(None);
        };
        let rng = doc.byte_range_to_text_range(s, e);
        Ok(Some(vec![CallHierarchyItem {
            name: ident.clone(),
            kind: SymbolKind::METHOD,
            tags: None,
            detail: None,
            uri,
            range: to_lsp_range(rng),
            selection_range: to_lsp_range(rng),
            data: Some(serde_json::Value::String(ident)),
        }]))
    }

    async fn incoming_calls(
        &self,
        params: CallHierarchyIncomingCallsParams,
    ) -> LspResult<Option<Vec<CallHierarchyIncomingCall>>> {
        let method_name = params.item.name;
        let vfs = self.vfs.clone();
        let index = self.index.clone();
        let edges = tokio::task::spawn_blocking(move || {
            call_hierarchy_incoming(&vfs, &index, &method_name)
        })
        .await
        .unwrap_or_default();

        let items = edges
            .into_iter()
            .filter_map(|e| {
                let u = path_to_uri(&e.path)?;
                Some(CallHierarchyIncomingCall {
                    from: CallHierarchyItem {
                        name: e.caller_name,
                        kind: SymbolKind::METHOD,
                        tags: None,
                        detail: Some(e.owner_fqn),
                        uri: u,
                        range: to_lsp_range(e.declaration_range),
                        selection_range: to_lsp_range(e.declaration_range),
                        data: None,
                    },
                    from_ranges: e.call_ranges.into_iter().map(to_lsp_range).collect(),
                })
            })
            .collect();
        Ok(Some(items))
    }

    async fn outgoing_calls(
        &self,
        params: CallHierarchyOutgoingCallsParams,
    ) -> LspResult<Option<Vec<CallHierarchyOutgoingCall>>> {
        let Some(path) = uri_to_path(&params.item.uri) else {
            return Ok(None);
        };
        let Some(doc) = self.vfs.get_or_read(&path) else {
            return Ok(None);
        };
        let decl_pos = from_lsp_pos(params.item.selection_range.start);
        let index = self.index.clone();
        let enable_lombok = self.enable_lombok();

        let edges = tokio::task::spawn_blocking(move || {
            let tree = parse_java(&doc.text)?;
            let stub = index
                .get_file(&path)
                .unwrap_or_else(|| Arc::new(extract_file_stub(&path, &doc.text, &tree, enable_lombok)));
            Some(call_hierarchy_outgoing(&index, &stub, &doc.text, &tree, decl_pos))
        })
        .await
        .ok()
        .flatten()
        .unwrap_or_default();

        let items = edges
            .into_iter()
            .filter_map(|e| {
                let u = path_to_uri(&e.path)?;
                Some(CallHierarchyOutgoingCall {
                    to: CallHierarchyItem {
                        name: e.caller_name,
                        kind: SymbolKind::METHOD,
                        tags: None,
                        detail: None,
                        uri: u,
                        range: to_lsp_range(e.declaration_range),
                        selection_range: to_lsp_range(e.declaration_range),
                        data: None,
                    },
                    from_ranges: e.call_ranges.into_iter().map(to_lsp_range).collect(),
                })
            })
            .collect();
        Ok(Some(items))
    }
}
