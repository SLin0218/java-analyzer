//! `java-analyzer` CLI and LSP server entrypoint.
//!
//! Usage:
//!   java-analyzer                 Start LSP server over stdio
//!   java-analyzer lsp             Start LSP server over stdio
//!   java-analyzer bench <dir>     Benchmark indexing latency, completion latency, and RSS memory
//!   java-analyzer check <dir>     Run native + javac diagnostics check on a workspace

mod convert;
mod server;

use crate::server::JavaAnalyzerServer;
use ja_analysis::{compute_completions, compute_native_diagnostics};
use ja_bytecode::parse_class_dir;
use ja_index::{load_or_index_archive, load_or_index_jmods, WorkspaceIndex};
use ja_javac::JavacService;
use ja_project::ProjectModel;
use ja_syntax::{extract_file_stub, parse_java, ClassStub, FileStub};
use ja_vfs::{LineCol, Vfs};
use rayon::prelude::*;
use std::path::{Path, PathBuf};
use std::time::Instant;
use tower_lsp::{LspService, Server};
use tracing_subscriber::EnvFilter;

#[tokio::main]
async fn main() {
    let args: Vec<String> = std::env::args().collect();

    match args.get(1).map(|s| s.as_str()) {
        Some("--version") | Some("-V") => {
            println!("java-analyzer {}", env!("CARGO_PKG_VERSION"));
        }
        Some("--help") | Some("-h") => {
            println!(
                "java-analyzer {} - Modern, fast, low-memory Java Language Server\n\n\
                 USAGE:\n  \
                   java-analyzer                 Start LSP server over stdio\n  \
                   java-analyzer lsp             Start LSP server over stdio\n  \
                   java-analyzer bench [dir]     Benchmark indexing speed, completion latency, and RAM\n  \
                   java-analyzer check [dir]     Run native + javac diagnostics check",
                env!("CARGO_PKG_VERSION")
            );
        }
        Some("bench") => {
            let dir = args
                .get(2)
                .map(PathBuf::from)
                .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));
            run_bench(&dir);
        }
        Some("check") => {
            let dir = args
                .get(2)
                .map(PathBuf::from)
                .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));
            run_check(&dir).await;
        }
        None | Some("lsp") => {
            // Log to stderr so stdout stays strictly clean for LSP JSON-RPC
            tracing_subscriber::fmt()
                .with_env_filter(
                    EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
                )
                .with_writer(std::io::stderr)
                .with_ansi(false)
                .init();

            let stdin = tokio::io::stdin();
            let stdout = tokio::io::stdout();
            let (service, socket) = LspService::new(JavaAnalyzerServer::new);
            Server::new(stdin, stdout, socket).serve(service).await;
            // Exit immediately after LSP `exit` without waiting on background indexing threads
            std::process::exit(0);
        }
        Some(other) => {
            eprintln!("Unknown argument: {other}\nRun `java-analyzer --help` for usage.");
            std::process::exit(2);
        }
    }
}

fn read_linux_rss_mb() -> Option<(f64, f64)> {
    let status = std::fs::read_to_string("/proc/self/status").ok()?;
    let mut rss_kb = 0.0;
    let mut hwm_kb = 0.0;
    for line in status.lines() {
        if let Some(rest) = line.strip_prefix("VmRSS:") {
            rss_kb = rest.split_whitespace().next()?.parse::<f64>().ok()?;
        } else if let Some(rest) = line.strip_prefix("VmHWM:") {
            hwm_kb = rest.split_whitespace().next()?.parse::<f64>().ok()?;
        }
    }
    Some((rss_kb / 1024.0, hwm_kb / 1024.0))
}

fn run_bench(root: &Path) {
    println!("=== java-analyzer benchmark: {} ===", root.display());
    let t_total = Instant::now();

    let t_proj = Instant::now();
    let model = ProjectModel::discover(root, None);
    let proj_ms = t_proj.elapsed().as_secs_f64() * 1000.0;
    println!(
        "Project discovery : {:.1} ms  (build={:?}, modules={}, jars={}, jdk={})",
        proj_ms,
        model.build_kind,
        model.modules.len(),
        model.classpath_jars.len(),
        model
            .jdk
            .as_ref()
            .map(|j| j.home.display().to_string())
            .unwrap_or_else(|| "none".to_string())
    );

    let vfs = Vfs::new();
    let index = WorkspaceIndex::new();
    let enable_lombok = model.config.enable_lombok;

    let t_src = Instant::now();
    let java_files = model.collect_java_files();
    let stubs: Vec<FileStub> = java_files
        .par_iter()
        .filter_map(|p| {
            let doc = vfs.get_or_read(p)?;
            let tree = parse_java(&doc.text)?;
            Some(extract_file_stub(p, &doc.text, &tree, enable_lombok))
        })
        .collect();
    index.update_files_batch(stubs);
    println!(
        "Source indexing   : {:.1} ms  ({} files)",
        t_src.elapsed().as_secs_f64() * 1000.0,
        java_files.len()
    );

    let t_jdk = Instant::now();
    if let Some(jdk) = &model.jdk {
        index.set_jdk_src_zip(jdk.src_zip.clone());
        if let Some(jmods) = &jdk.jmods_dir {
            if let Ok(bundle) = load_or_index_jmods(jmods) {
                index.add_external_archive_headers(vec![bundle]);
            }
        } else if let Some(rt) = &jdk.rt_jar {
            if let Ok(bundle) = load_or_index_archive(rt) {
                index.add_external_archive_headers(vec![bundle]);
            }
        }
    }
    println!(
        "JDK indexing      : {:.1} ms",
        t_jdk.elapsed().as_secs_f64() * 1000.0
    );

    let t_deps = Instant::now();
    let bundles: Vec<_> = model
        .classpath_jars
        .par_iter()
        .filter_map(|j| load_or_index_archive(j).ok())
        .collect();
    index.add_external_archive_headers(bundles);
    let dir_classes: Vec<ClassStub> = model
        .classpath_dirs
        .par_iter()
        .flat_map(|d| {
            parse_class_dir(d)
                .unwrap_or_default()
                .into_iter()
                .map(|m| ClassStub::from_bytecode(m, Some(d.clone())))
                .collect::<Vec<_>>()
        })
        .collect();
    index.add_external_classes(dir_classes);
    println!(
        "Deps indexing     : {:.1} ms",
        t_deps.elapsed().as_secs_f64() * 1000.0
    );

    let stats = index.stats();
    println!(
        "Total index time  : {:.1} ms  (workspace_classes={}, external_classes={}, loaded_bodies={}, packages={})",
        t_total.elapsed().as_secs_f64() * 1000.0,
        stats.workspace_classes,
        stats.external_classes,
        stats.loaded_external_bodies,
        stats.total_packages
    );

    // Sample completion latency on first Java file
    if let Some(first_file) = java_files.first() {
        if let (Some(doc), Some(stub)) = (vfs.get_or_read(first_file), index.get_file(first_file)) {
            if let Some(tree) = parse_java(&doc.text) {
                let t_comp = Instant::now();
                let items = compute_completions(
                    &index,
                    &stub,
                    &doc.text,
                    &tree,
                    LineCol {
                        line: (doc.line_index.line_count() / 2) as u32,
                        col: 0,
                    },
                );
                println!(
                    "Sample completion : {:.2} ms  ({} items)",
                    t_comp.elapsed().as_secs_f64() * 1000.0,
                    items.len()
                );
            }
        }
    }

    if let Some((rss, hwm)) = read_linux_rss_mb() {
        println!("Memory footprint  : RSS = {:.1} MB | Peak HWM = {:.1} MB", rss, hwm);
    }
}

async fn run_check(root: &Path) {
    let model = ProjectModel::discover(root, None);
    let java_files = model.collect_java_files();
    let vfs = Vfs::new();
    let mut native_errors = 0usize;

    for p in &java_files {
        if let Some(doc) = vfs.get_or_read(p) {
            if let Some(tree) = parse_java(&doc.text) {
                let stub = extract_file_stub(p, &doc.text, &tree, model.config.enable_lombok);
                for d in compute_native_diagnostics(&stub, &doc.text) {
                    if matches!(d.severity, ja_analysis::NativeSeverity::Error) {
                        native_errors += 1;
                    }
                    println!(
                        "[{}] {}:{}:{}: {}",
                        d.source,
                        p.display(),
                        d.range.start.line + 1,
                        d.range.start.col + 1,
                        d.message
                    );
                }
            }
        }
    }

    if model.config.enable_javac_diagnostics && !java_files.is_empty() {
        let javac = JavacService::new(root);
        if let Ok(map) = javac.check_files(&model, &java_files).await {
            for (path, diags) in map {
                for d in diags {
                    println!(
                        "[javac {:?}] {}:{}:{}: {}",
                        d.severity,
                        path.display(),
                        d.range.start.line + 1,
                        d.range.start.col + 1,
                        d.message
                    );
                }
            }
        }
        javac.shutdown().await;
    }

    println!(
        "Checked {} Java files (native syntax errors: {}).",
        java_files.len(),
        native_errors
    );
}
