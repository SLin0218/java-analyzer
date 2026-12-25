//! Hybrid lightweight `javac` diagnostics engine with in-memory unsaved buffer overlays
//! and automatic idle JVM reclamation.
//!
//! - Uses a lazy-started, memory-capped (`-Xmx256m -XX:+UseSerialGC`) resident `JaJavacWorker`
//!   for ~35–100ms warm incremental diagnostics.
//! - Supports compiling unsaved editor buffers directly from RAM via `SimpleJavaFileObject`
//!   (debounced live diagnostics while typing!) without writing temporary files to the workspace.
//! - Automatically shuts down the worker JVM after `javac_idle_timeout_secs` (default 5 min)
//!   of inactivity, returning 100% of JVM RAM to the OS.

use anyhow::{Context, Result};
use ja_project::ProjectModel;
use ja_vfs::{LineCol, TextRange};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Instant;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::sync::Mutex;
use tracing::{debug, info, warn};

const WORKER_JAVA_SOURCE: &str = r#"
import javax.tools.*;
import java.io.*;
import java.net.URI;
import java.nio.charset.StandardCharsets;
import java.util.*;

public class JaJavacWorkerV3 {
    static class InMemoryJavaFile extends SimpleJavaFileObject {
        private final String content;
        private final File diskFile;

        InMemoryJavaFile(File diskFile, String content) {
            super(diskFile.toURI(), Kind.SOURCE);
            this.diskFile = diskFile;
            this.content = content;
        }

        @Override
        public CharSequence getCharContent(boolean ignoreEncodingErrors) {
            return content;
        }

        public File getDiskFile() {
            return diskFile;
        }
    }

    static class NullOutputJavaFile extends SimpleJavaFileObject {
        private static final OutputStream NOOP_STREAM = new OutputStream() {
            @Override public void write(int b) {}
            @Override public void write(byte[] b, int off, int len) {}
        };

        NullOutputJavaFile(String className, Kind kind) {
            super(URI.create("mem:///discard/" + className.replace('.', '/') + kind.extension), kind);
        }

        @Override
        public OutputStream openOutputStream() {
            return NOOP_STREAM;
        }
    }

    private static int[] offsetToLineCol(CharSequence text, int offset) {
        int len = text.length();
        int limit = Math.max(0, Math.min(offset, len));
        int line = 0;
        int col = 0;
        for (int i = 0; i < limit; i++) {
            char c = text.charAt(i);
            if (c == '\n') {
                line++;
                col = 0;
            } else if (c != '\r') {
                col++;
            }
        }
        return new int[] { line, col };
    }

    private static int endOfLineCol(CharSequence text, int startOffset, int startCol) {
        int len = text.length();
        int col = startCol;
        for (int i = Math.max(0, Math.min(startOffset, len)); i < len; i++) {
            char c = text.charAt(i);
            if (c == '\n' || c == '\r') break;
            col++;
        }
        return Math.max(col, startCol + 1);
    }

    private static boolean isNoisySummaryNote(Diagnostic<? extends JavaFileObject> d, String code) {
        if (d.getKind() != Diagnostic.Kind.NOTE) return false;
        if (d.getPosition() == Diagnostic.NOPOS) return true;
        return code.startsWith("compiler.note.deprecated")
            || code.startsWith("compiler.note.unchecked")
            || code.startsWith("compiler.note.preview")
            || code.startsWith("compiler.note.recompile");
    }

    public static void main(String[] args) throws Exception {
        JavaCompiler compiler = ToolProvider.getSystemJavaCompiler();
        if (compiler == null) {
            System.err.println("NO_COMPILER");
            System.exit(2);
        }
        BufferedReader br = new BufferedReader(new InputStreamReader(System.in, StandardCharsets.UTF_8));
        PrintWriter pw = new PrintWriter(new OutputStreamWriter(System.out, StandardCharsets.UTF_8), true);
        String line;
        while ((line = br.readLine()) != null) {
            line = line.trim();
            if (line.isEmpty()) continue;
            if ("QUIT".equals(line)) break;
            try {
                // Protocol v3: TAB-separated fields:
                // outDir \t classpath \t sourcepath \t enableProc \t file1;file2... \t base64_overlay_count
                // followed by `overlay_count` lines of: absPath \t base64Utf8Content
                String[] parts = line.split("\t", -1);
                if (parts.length < 6) {
                    pw.println("[]");
                    continue;
                }
                String cp = parts[1];
                String sp = parts[2];
                boolean enableProc = "1".equals(parts[3]);
                String[] files = parts[4].split(";");
                int overlayCount = Integer.parseInt(parts[5].trim());

                Map<String, String> overlays = new HashMap<>();
                for (int i = 0; i < overlayCount; i++) {
                    String ovLine = br.readLine();
                    if (ovLine == null) break;
                    int tab = ovLine.indexOf('\t');
                    if (tab > 0) {
                        String ovPath = new File(ovLine.substring(0, tab)).getAbsolutePath();
                        byte[] decoded = Base64.getDecoder().decode(ovLine.substring(tab + 1));
                        overlays.put(ovPath, new String(decoded, StandardCharsets.UTF_8));
                    }
                }

                List<String> opts = new ArrayList<>();
                opts.add("-Xlint:deprecation");
                if (!enableProc) {
                    opts.add("-proc:none");
                }
                if (!cp.isEmpty()) {
                    opts.add("-classpath");
                    opts.add(cp);
                }
                if (!sp.isEmpty()) {
                    opts.add("-sourcepath");
                    opts.add(sp);
                }

                DiagnosticCollector<JavaFileObject> collector = new DiagnosticCollector<>();
                try (StandardJavaFileManager fm = compiler.getStandardFileManager(collector, Locale.ROOT, StandardCharsets.UTF_8)) {
                    List<JavaFileObject> units = new ArrayList<>();
                    for (String f : files) {
                        if (f.isEmpty()) continue;
                        File diskFile = new File(f);
                        String abs = diskFile.getAbsolutePath();
                        if (overlays.containsKey(abs)) {
                            units.add(new InMemoryJavaFile(diskFile, overlays.get(abs)));
                        } else if (diskFile.exists()) {
                            for (JavaFileObject u : fm.getJavaFileObjectsFromFiles(Collections.singletonList(diskFile))) {
                                units.add(u);
                            }
                        }
                    }

                    // Always wrap file manager: discard compiled .class output in memory (zero disk pollution)
                    // and serve unsaved in-memory overlays for secondary source lookups.
                    JavaFileManager overlayFm = new ForwardingJavaFileManager<StandardJavaFileManager>(fm) {
                        @Override
                        public JavaFileObject getJavaFileForOutput(Location location, String className, JavaFileObject.Kind kind, FileObject sibling) {
                            return new NullOutputJavaFile(className, kind);
                        }

                        @Override
                        public JavaFileObject getJavaFileForInput(Location location, String className, JavaFileObject.Kind kind) throws IOException {
                            JavaFileObject orig = super.getJavaFileForInput(location, className, kind);
                            if (!overlays.isEmpty() && orig != null && kind == JavaFileObject.Kind.SOURCE) {
                                try {
                                    String abs = new File(orig.toUri()).getAbsolutePath();
                                    if (overlays.containsKey(abs)) {
                                        return new InMemoryJavaFile(new File(abs), overlays.get(abs));
                                    }
                                } catch (Exception ignored) {}
                            }
                            return orig;
                        }
                    };

                    if (!units.isEmpty()) {
                        JavaCompiler.CompilationTask task = compiler.getTask(null, overlayFm, collector, opts, null, units);
                        task.call();
                    }
                }

                Map<String, CharSequence> contentCache = new HashMap<>();
                StringBuilder sb = new StringBuilder();
                sb.append('[');
                boolean first = true;
                for (Diagnostic<? extends JavaFileObject> d : collector.getDiagnostics()) {
                    if (d.getSource() == null) continue;
                    String code = d.getCode() == null ? "" : d.getCode();
                    if (isNoisySummaryNote(d, code)) continue;
                    if (d.getPosition() == Diagnostic.NOPOS && d.getLineNumber() == Diagnostic.NOPOS) continue;

                    String fpath;
                    try {
                        fpath = new File(d.getSource().toUri()).getAbsolutePath();
                    } catch (Exception e) {
                        continue;
                    }

                    CharSequence content = contentCache.get(fpath);
                    if (content == null) {
                        try {
                            content = overlays.containsKey(fpath)
                                ? overlays.get(fpath)
                                : d.getSource().getCharContent(true);
                        } catch (Exception ignored) {
                            content = null;
                        }
                        if (content != null) contentCache.put(fpath, content);
                    }

                    long startLine;
                    long startCol;
                    long endLine;
                    long endCol;
                    if (content != null && d.getPosition() != Diagnostic.NOPOS) {
                        int sPos = (int) (d.getStartPosition() != Diagnostic.NOPOS ? d.getStartPosition() : d.getPosition());
                        int ePos = (int) (d.getEndPosition() != Diagnostic.NOPOS && d.getEndPosition() > sPos
                            ? d.getEndPosition()
                            : sPos + 1);
                        int[] sLC = offsetToLineCol(content, sPos);
                        int[] eLC = offsetToLineCol(content, ePos);
                        startLine = sLC[0];
                        startCol = sLC[1];
                        if (eLC[0] > sLC[0]) {
                            endLine = sLC[0];
                            endCol = endOfLineCol(content, sPos, sLC[1]);
                        } else {
                            endLine = eLC[0];
                            endCol = Math.max(eLC[1], sLC[1] + 1);
                        }
                    } else {
                        startLine = Math.max(1, d.getLineNumber()) - 1;
                        startCol = Math.max(1, d.getColumnNumber()) - 1;
                        endLine = startLine;
                        endCol = startCol + 1;
                    }

                    if (!first) sb.append(',');
                    first = false;
                    String sev = d.getKind().name();
                    String msg = d.getMessage(Locale.ROOT);
                    sb.append("{\"file\":").append(jsonStr(fpath))
                      .append(",\"line\":").append(startLine)
                      .append(",\"col\":").append(startCol)
                      .append(",\"endLine\":").append(endLine)
                      .append(",\"endCol\":").append(endCol)
                      .append(",\"severity\":").append(jsonStr(sev))
                      .append(",\"code\":").append(jsonStr(code))
                      .append(",\"message\":").append(jsonStr(msg))
                      .append('}');
                }
                sb.append(']');
                pw.println(sb.toString());
            } catch (Throwable t) {
                pw.println("[]");
            }
        }
    }

    private static String jsonStr(String s) {
        if (s == null) return "\"\"";
        StringBuilder b = new StringBuilder(s.length() + 2);
        b.append('"');
        for (int i = 0; i < s.length(); i++) {
            char c = s.charAt(i);
            switch (c) {
                case '"': b.append("\\\""); break;
                case '\\': b.append("\\\\"); break;
                case '\n': b.append("\\n"); break;
                case '\r': b.append("\\r"); break;
                case '\t': b.append("\\t"); break;
                default:
                    if (c < 0x20) b.append(String.format("\\u%04x", (int) c));
                    else b.append(c);
            }
        }
        b.append('"');
        return b.toString();
    }
}
"#;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JavacSeverity {
    Error,
    Warning,
    Note,
}

#[derive(Debug, Clone)]
pub struct JavacDiagnostic {
    pub file: PathBuf,
    pub range: TextRange,
    pub severity: JavacSeverity,
    pub code: String,
    pub message: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawWorkerDiag {
    file: String,
    line: u32,
    col: u32,
    end_line: u32,
    end_col: u32,
    severity: String,
    code: String,
    message: String,
}

struct WorkerProcess {
    _child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    last_used: Instant,
}

/// Manages a lazy, memory-capped resident `JaJavacWorkerV2` process with in-memory overlays
/// and automatic idle shutdown.
pub struct JavacService {
    worker: Mutex<Option<WorkerProcess>>,
    out_dir: PathBuf,
}

impl JavacService {
    pub fn new(workspace_root: &Path) -> Self {
        let hash = simple_hash(&workspace_root.to_string_lossy());
        let out_dir = dirs::cache_dir()
            .unwrap_or_else(std::env::temp_dir)
            .join("java-analyzer/javac-out")
            .join(format!("{hash:016x}"));
        let _ = std::fs::create_dir_all(&out_dir);
        Self {
            worker: Mutex::new(None),
            out_dir,
        }
    }

    /// Compile-check one or more on-disk Java files.
    pub async fn check_files(
        &self,
        project: &ProjectModel,
        files: &[PathBuf],
    ) -> Result<HashMap<PathBuf, Vec<JavacDiagnostic>>> {
        self.check_files_with_overlays(project, files, &HashMap::new())
            .await
    }

    /// Compile-check Java files while substituting unsaved in-memory buffer contents (`overlays`)!
    pub async fn check_files_with_overlays(
        &self,
        project: &ProjectModel,
        files: &[PathBuf],
        overlays: &HashMap<PathBuf, String>,
    ) -> Result<HashMap<PathBuf, Vec<JavacDiagnostic>>> {
        if files.is_empty() || !project.config.enable_javac_diagnostics {
            return Ok(HashMap::new());
        }
        let Some(jdk) = &project.jdk else {
            return Ok(HashMap::new());
        };

        let cp_sep = if cfg!(windows) { ";" } else { ":" };
        let cp = project
            .full_classpath()
            .iter()
            .map(|p| p.to_string_lossy().into_owned())
            .collect::<Vec<_>>()
            .join(cp_sep);
        let sp = project
            .all_source_roots()
            .iter()
            .map(|p| p.to_string_lossy().into_owned())
            .collect::<Vec<_>>()
            .join(cp_sep);

        let has_lombok_jar = project.classpath_jars.iter().any(|p| {
            p.file_name()
                .and_then(|s| s.to_str())
                .is_some_and(|n| n.starts_with("lombok"))
        });

        let files_joined = files
            .iter()
            .map(|p| p.to_string_lossy().into_owned())
            .collect::<Vec<_>>()
            .join(";");

        let mut payload = format!(
            "{}\t{}\t{}\t{}\t{}\t{}\n",
            self.out_dir.display(),
            cp,
            sp,
            if has_lombok_jar { "1" } else { "0" },
            files_joined,
            overlays.len()
        );
        for (ov_path, content) in overlays {
            payload.push_str(&format!(
                "{}\t{}\n",
                ov_path.display(),
                base64_encode(content.as_bytes())
            ));
        }

        let mut guard = self.worker.lock().await;
        if guard.is_none() {
            match spawn_worker(&jdk.java_bin, &jdk.javac_bin, project.config.max_javac_heap_mb)
                .await
            {
                Ok(proc) => *guard = Some(proc),
                Err(e) => {
                    warn!("Failed to spawn JaJavacWorkerV2 ({e}); skipping javac diagnostics");
                    return Ok(HashMap::new());
                }
            }
        }

        let proc = guard.as_mut().unwrap();
        proc.last_used = Instant::now();
        if let Err(e) = proc.stdin.write_all(payload.as_bytes()).await {
            warn!("Javac worker write failed: {e}");
            *guard = None;
            return Ok(HashMap::new());
        }
        let _ = proc.stdin.flush().await;

        let mut resp_line = String::new();
        match tokio::time::timeout(
            std::time::Duration::from_secs(15),
            proc.stdout.read_line(&mut resp_line),
        )
        .await
        {
            Ok(Ok(n)) if n > 0 => {
                proc.last_used = Instant::now();
                let raw: Vec<RawWorkerDiag> =
                    serde_json::from_str(resp_line.trim()).unwrap_or_default();
                let mut grouped: HashMap<PathBuf, Vec<JavacDiagnostic>> = HashMap::new();
                for r in raw {
                    let path = PathBuf::from(&r.file);
                    let sev = match r.severity.as_str() {
                        "ERROR" => JavacSeverity::Error,
                        "WARNING" | "MANDATORY_WARNING" => JavacSeverity::Warning,
                        _ => JavacSeverity::Note,
                    };
                    let start = LineCol {
                        line: r.line,
                        col: r.col,
                    };
                    let end = LineCol {
                        line: r.end_line,
                        col: r.end_col.max(if r.end_line == r.line {
                            r.col.saturating_add(1)
                        } else {
                            0
                        }),
                    };
                    grouped.entry(path.clone()).or_default().push(JavacDiagnostic {
                        file: path,
                        range: TextRange::new(start, end),
                        severity: sev,
                        code: r.code,
                        message: r.message,
                    });
                }
                Ok(grouped)
            }
            _ => {
                warn!("Javac worker timed out or exited; resetting worker");
                *guard = None;
                Ok(HashMap::new())
            }
        }
    }

    /// Reclaim JVM memory if the worker has been idle longer than `max_idle_secs`.
    pub async fn reap_if_idle(&self, max_idle_secs: u64) -> bool {
        if max_idle_secs == 0 {
            return false;
        }
        let mut guard = self.worker.lock().await;
        if let Some(proc) = guard.as_ref() {
            if proc.last_used.elapsed().as_secs() >= max_idle_secs {
                if let Some(mut old) = guard.take() {
                    let _ = old.stdin.write_all(b"QUIT\n").await;
                    let _ = old.stdin.flush().await;
                    info!("Reclaimed idle JaJavacWorker JVM after {max_idle_secs}s inactivity");
                    return true;
                }
            }
        }
        false
    }

    /// Cleanly shut down the background worker JVM if running.
    pub async fn shutdown(&self) {
        let mut guard = self.worker.lock().await;
        if let Some(mut proc) = guard.take() {
            let _ = proc.stdin.write_all(b"QUIT\n").await;
            let _ = proc.stdin.flush().await;
        }
    }
}

async fn ensure_worker_compiled(javac_bin: &Path) -> Result<PathBuf> {
    let worker_dir = dirs::cache_dir()
        .unwrap_or_else(std::env::temp_dir)
        .join("java-analyzer/worker-v3");
    std::fs::create_dir_all(&worker_dir)?;

    let class_file = worker_dir.join("JaJavacWorkerV3.class");
    let src_file = worker_dir.join("JaJavacWorkerV3.java");
    if class_file.exists() {
        return Ok(worker_dir);
    }

    std::fs::write(&src_file, WORKER_JAVA_SOURCE)?;
    let output = Command::new(javac_bin)
        .arg("-d")
        .arg(&worker_dir)
        .arg(&src_file)
        .output()
        .await
        .context("failed to run javac to compile JaJavacWorkerV3")?;

    if !output.status.success() {
        anyhow::bail!(
            "javac worker v3 compilation failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    debug!("Compiled JaJavacWorkerV3 into {}", worker_dir.display());
    Ok(worker_dir)
}

async fn spawn_worker(java_bin: &Path, javac_bin: &Path, max_heap_mb: u32) -> Result<WorkerProcess> {
    let worker_dir = ensure_worker_compiled(javac_bin).await?;
    let heap_flag = format!("-Xmx{}m", max_heap_mb.clamp(64, 1024));

    let mut child = Command::new(java_bin)
        .args([
            &heap_flag,
            "-XX:+UseSerialGC",
            "-XX:TieredStopAtLevel=1",
            "-cp",
            &worker_dir.to_string_lossy(),
            "JaJavacWorkerV3",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .context("failed to spawn JaJavacWorkerV3")?;

    let stdin = child.stdin.take().context("missing stdin")?;
    let stdout = BufReader::new(child.stdout.take().context("missing stdout")?);
    Ok(WorkerProcess {
        _child: child,
        stdin,
        stdout,
        last_used: Instant::now(),
    })
}

fn base64_encode(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = *chunk.get(1).unwrap_or(&0) as u32;
        let b2 = *chunk.get(2).unwrap_or(&0) as u32;
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((n >> 18) & 0x3F) as usize] as char);
        out.push(TABLE[((n >> 12) & 0x3F) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[((n >> 6) & 0x3F) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(TABLE[(n & 0x3F) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

fn simple_hash(s: &str) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    for b in s.as_bytes() {
        h ^= *b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}

#[derive(Serialize, Deserialize)]
pub struct WorkerHealth {
    pub active: bool,
}
