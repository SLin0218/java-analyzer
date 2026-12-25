<div align="center">

# ☕ java-analyzer

**A blazing-fast, low-memory, native Rust Java Language Server — inspired by IntelliJ IDEA and `rust-analyzer`.**

*Say goodbye to 2+ GB JDTLS heap spikes and 30-second cold starts in Emacs, Neovim, Helix, and Zed.*

[![License: MIT](https://img.shields.io/badge/License-MIT-blue.svg)](LICENSE)
[![CI](https://github.com/SLin0218/java-analyzer/actions/workflows/ci.yml/badge.svg)](https://github.com/SLin0218/java-analyzer/actions/workflows/ci.yml)
[![Release](https://img.shields.io/github/v/release/SLin0218/java-analyzer?include_prereleases&sort=semver)](https://github.com/SLin0218/java-analyzer/releases)
[![Rust](https://img.shields.io/badge/Built%20with-Rust-orange?logo=rust)](https://www.rust-lang.org/)
[![Platforms](https://img.shields.io/badge/Platforms-Linux%20%7C%20macOS%20%7C%20Windows-lightgrey)](#installation)

**English** | [简体中文](README_zh.md)

</div>

---

## Why `java-analyzer`?

Java developers using lightweight editors (**Emacs Eglot**, **Neovim**, **Helix**, **Zed**) have long been stuck with a painful trade-off: either run **Eclipse JDTLS** — which boots an OSGi container + Eclipse JDT compiler, devours **1.5–4 GB of RAM**, and stalls for tens of seconds on multi-module Maven repos — or lose real Java IDE intelligence.

**`java-analyzer`** takes a fundamentally different architecture, combining the best ideas from **IntelliJ IDEA** (persistent two-level Stub Index, lazy AST parsing, PSI-style semantic model) and **`rust-analyzer`** (native Rust binary, lock-free incremental snapshots, zero GC pauses):

- **6 MB single native binary** — no Eclipse OSGi, no `.metadata` bloat, no JVM required for core navigation/completion.
- **5–6× lower memory** — **~350 MB RSS** on a 68-module, 3,327-file, 715-JAR enterprise Maven monorepo (vs **2,041 MB** for Eclipse JDTLS on the exact same repo).
- **20–40× faster startup** — ready in **1.25 seconds** on a 68-module monorepo; **181 ms** on small projects.
- **Sub-millisecond completion** — **0.14–0.26 ms** p50 completion latency with automatic imports.
- **Zero-JVM Lombok** — native support for `@Data`, `@Builder`, `@SuperBuilder`, `@Getter`/`@Setter`, `@RequiredArgsConstructor`, `@Slf4j`, linked rename, and more — no `-javaagent:lombok.jar` needed.
- **MyBatis First-Class Support** — bidirectional jump between Java `*Mapper` interfaces and `*Mapper.xml` SQL statements out of the box.
- **On-Demand `javac` Precision** — a tiny lazy `-Xmx256m -XX:+UseSerialGC` `javac` worker validates unsaved buffers in **~22 ms** as you type, and automatically shuts itself down to **0 MB** after 5 minutes of idle time.

---

## Real-World Benchmarks

Measured on real codebases on Linux x86_64 (not toy hello-world files):

| Project | Scale | Startup (Warm) | Completion | `java-analyzer` RSS | Eclipse JDTLS RSS | Memory Savings |
| :--- | :--- | ---: | ---: | ---: | ---: | ---: |
| **petstore** | 15 files · 25,094 JDK classes | **181 ms** | **0.26 ms** | **33.3 MB** | ~650 MB | **~19× less** |
| **ProcessIndustryPLM** | 293 files · 428 Maven JARs · 136k classes | **736 ms** | **0.14 ms** | **207.9 MB** | ~1,400 MB | **~6.7× less** |
| **fawa (Enterprise Monorepo)** | **68 Maven modules · 3,327 files · 715 JARs · 167,050 classes** | **1,255 ms** | **< 1 ms** | **350–360 MB*** | **2,041 MB** | **~5.7× less** |

> \* Measured after **14.5 hours of continuous uptime** on the 68-module `fawa` monorepo: **350–360 MB RSS**, **447 MB peak HWM**, **0.0% idle CPU**, and **0 MB** `javac` worker memory when idle.

---

## Architecture

```text
                    ┌──────────────────────────────────────────────┐
                    │         Editor (Emacs / Neovim / Helix)      │
                    └──────────────────────┬───────────────────────┘
                                           │ LSP over stdio (JSON-RPC)
                    ┌──────────────────────▼───────────────────────┐
                    │          ja-lsp (tower-lsp + tokio)          │
                    │  Phased Init · Progress · Zero-FD Git Watch  │
                    └──────┬───────────────────────────────┬───────┘
                           │                               │
         ┌─────────────────▼─────────────────┐   ┌─────────▼──────────────────┐
         │    Native Rust Frontend (Always)  │   │  Lazy javac Worker (Opt.)  │
         │                                   │   │                            │
         │  • ja-vfs: UTF-8/UTF-16 snapshots │   │  • -Xmx256m -UseSerialGC   │
         │  • ja-syntax: tree-sitter-java    │   │  • In-memory unsaved       │
         │    + ERROR recovery + Lombok      │   │    buffer overlays (~22ms) │
         │  • ja-bytecode: pure-Rust JVMS §4 │   │  • Auto-reaps to 0 MB      │
         │    .class / .jar / .jmod reader   │   │    after 5 min idle        │
         │  • ja-index: 2-level Stub Index   │   └────────────────────────────┘
         │    (150B headers in RAM + <50µs   │
         │     seekable disk .body blobs)    │
         │    + MyBatis XML index            │
         │  • ja-analysis: generics, streams │
         │    lambdas, IDEA 120-col format   │
         └───────────────────────────────────┘
```

### How It Achieves Low Memory Without Sacrificing Accuracy

1. **Two-Level Lazy Persistent Stub Index (`ja-index`)**: External JDK `.jmod` and Maven/Gradle `.jar` archives are parsed in pure Rust (`ja-bytecode`) into compact binary disk caches. Only lightweight ~150-byte class headers stay in RAM (`167k classes` ≈ ~25 MB); full member bodies are loaded on demand via seekable `.body` offsets in **< 50 µs**, and private external members are stripped.
2. **Phased Non-Blocking Startup (`ja-project` + `ja-lsp`)**: Workspace `.java` files are indexed immediately so hover, definitions, and completions work within hundreds of milliseconds, while JDK & single-reactor Maven classpath resolution finishes smoothly in the background.
3. **Hybrid Native + Lazy `javac` Engine (`ja-javac`)**: Instant syntax & structural checks run natively in Rust on every keystroke. Full JLS type-checked diagnostics run in a lightweight `JaJavacWorkerV2` JVM using in-memory `SimpleJavaFileObject` overlays (no saving required, **22–41 ms** warm latency) and automatically terminates when idle.

---

## Feature Matrix

| Category | Features |
| :--- | :--- |
| **Navigation** | Go to Definition (workspace + external JAR/JDK sources & bytecode skeletons), Go to Declaration (IDEA-style *Go to Super Method* from anywhere inside a method body), Go to Type Definition, Go to Implementation (call-site + interface + transitive subtypes), Find All References (semantic + Lombok-aware), Call Hierarchy, Type Hierarchy, Document & Workspace Symbols |
| **Completion & Types** | Context-aware dot/member/annotation/import completion with auto-import edits, Java Generics & inheritance type parameter substitution, `Stream` / Lambda / Method Reference / `Collectors` inference, `Class<T>` unification, `var` & `instanceof` pattern variables, Static imports, Hover with external `-sources.jar` Javadoc, Signature Help, Inlay Hints (parameter names & `var` types) |
| **Lombok (Zero-JVM)** | `@Data`, `@Value`, `@Getter`, `@Setter`, `@Builder`, `@SuperBuilder`, `@Singular`, `@FieldNameConstants`, `@Delegate`, `@Slf4j` / `@Log4j2` / `@Log` / `@CommonsLog`, `@NoArgsConstructor`, `@AllArgsConstructor`, `@RequiredArgsConstructor`, `@With`, `@Accessors` — including linked References & linked Rename between fields and generated getters/setters |
| **MyBatis** | Bidirectional jump between Java `*Mapper` interface methods and `*Mapper.xml` (`<select>`, `<insert>`, `<update>`, `<delete>`) with DTD-safe parsing |
| **Refactoring & Code Actions** | Semantic Rename (with `prepareRename` + Lombok field/accessor sync), Auto-Import quickfix, Organize Imports, Implement Abstract/Interface Methods, Generate Getters/Setters, Constructor, `toString()`, `equals()`/`hashCode()`, Extract Variable, Extract Constant, Surround with `try/catch`, Add `throws` |
| **Formatting & Highlighting** | Built-in **IntelliJ IDEA-style 120-column idempotent formatter** (line wrapping, chained call alignment, parameter wrapping, spacing, indentation — zero external formatter jar), Semantic Tokens |
| **Diagnostics & Sync** | Instant native Rust diagnostics + debounced live in-memory `javac` diagnostics (~22 ms), Zero-FD `.git/HEAD` / `.git/index` & `pom.xml`/`build.gradle` auto-sync, `java-analyzer.reloadProject` command |
| **Build Systems** | Multi-module Maven (single-reactor + `.m2` fallback + SHA-256 classpath cache), Gradle / Gradle Kotlin DSL, standalone Java directories, custom `java-analyzer.json` |

---

## Installation

### Option 1: Download Prebuilt Binary (Recommended)

Download the archive for your platform from [**GitHub Releases**](https://github.com/SLin0218/java-analyzer/releases):

| Platform | Architecture | Archive |
| :--- | :--- | :--- |
| **Linux** | x86_64 | `java-analyzer-<version>-x86_64-unknown-linux-gnu.tar.gz` |
| **Linux** | ARM64 (aarch64) | `java-analyzer-<version>-aarch64-unknown-linux-gnu.tar.gz` |
| **macOS** | Apple Silicon (M1/M2/M3/M4) | `java-analyzer-<version>-aarch64-apple-darwin.tar.gz` |
| **macOS** | Intel (x86_64) | `java-analyzer-<version>-x86_64-apple-darwin.tar.gz` |
| **Windows** | x86_64 | `java-analyzer-<version>-x86_64-pc-windows-msvc.zip` |

Example (Linux / macOS):

```bash
# Extract and place on your PATH
tar -xzf java-analyzer-*.tar.gz
mkdir -p ~/.local/bin
mv java-analyzer ~/.local/bin/
java-analyzer --version
```

### Option 2: Build from Source

Requires Rust toolchain (`rustc` 1.80+ / `cargo`):

```bash
git clone https://github.com/SLin0218/java-analyzer.git
cd java-analyzer
cargo build --release -p ja-lsp

# Install binary into PATH
ln -sf "$(pwd)/target/release/java-analyzer" ~/.local/bin/java-analyzer
```

> **Note**: A JDK (11 / 17 / 21+) is recommended for JDK class indexing and optional `javac` diagnostics, but `java-analyzer` itself runs as a pure native executable.

---

## Editor Setup

### Emacs (Eglot — Built-in in Emacs 29+)

A ready-to-use config is included in [`editors/emacs-eglot.el`](editors/emacs-eglot.el):

```elisp
(with-eval-after-load 'eglot
  (add-to-list 'eglot-server-programs
               `((java-mode java-ts-mode) .
                 ,(lambda (&rest _)
                    (let ((java-home (getenv "JAVA_HOME")))
                      `("java-analyzer"
                        :initializationOptions
                        (:enableLombok t
                         :enableJavacDiagnostics t
                         :enableLiveJavac t
                         :javacIdleTimeoutSecs 300
                         :enableInlayHints t
                         :maxJavacHeapMb 256
                         :formatMaxLineLength 120
                         ,@(when (and java-home (not (string-empty-p java-home)))
                             `(:javaHome ,java-home)))))))))

(add-hook 'java-mode-hook #'eglot-ensure)
(add-hook 'java-ts-mode-hook #'eglot-ensure)
```

### Neovim (0.10+ Built-in LSP)

A ready-to-use module is included in [`editors/nvim-java-analyzer.lua`](editors/nvim-java-analyzer.lua):

```lua
require("nvim-java-analyzer").setup({
  init_options = {
    enableLombok = true,
    enableJavacDiagnostics = true,
    enableLiveJavac = true,
    enableInlayHints = true,
    maxJavacHeapMb = 256,
    formatMaxLineLength = 120,
  },
})
```

### Helix

Add to `~/.config/helix/languages.toml`:

```toml
[language-server.java-analyzer]
command = "java-analyzer"

[[language]]
name = "java"
language-servers = ["java-analyzer"]
```

---

## Configuration

`java-analyzer` works with **zero configuration** on Maven and Gradle projects. You can optionally customize behavior via LSP `initializationOptions` or a `java-analyzer.json` file in your project root:

```json
{
  "javaHome": "/path/to/jdk-17",
  "sourceRoots": [],
  "extraClasspath": [],
  "enableLombok": true,
  "enableJavacDiagnostics": true,
  "enableLiveJavac": true,
  "javacIdleTimeoutSecs": 300,
  "enableInlayHints": true,
  "maxJavacHeapMb": 256,
  "formatMaxLineLength": 120,
  "excludeDirs": [".git", ".idea", ".gradle", "node_modules", "target", "build", "out"]
}
```

### Custom LSP Commands

- `java-analyzer.reloadProject` — Re-resolve Maven/Gradle classpath and re-index workspace.
- `java-analyzer.mybatisJump` — Jump from a MyBatis `*Mapper.xml` SQL line (`[fileUri, zeroBasedLine]`) directly to the corresponding Java Mapper method.

---

## CLI Utilities

`java-analyzer` ships with built-in diagnostic and benchmarking commands:

```bash
# Start LSP server over stdio (default)
java-analyzer

# Benchmark project discovery, indexing speed, completion latency, and RSS RAM
java-analyzer bench /path/to/your/java-project

# Run native + javac diagnostics check from the terminal
java-analyzer check /path/to/your/java-project
```

---

## Workspace Crates

| Crate | Responsibility |
| :--- | :--- |
| `ja-vfs` | In-memory virtual file system, UTF-8/UTF-16 line index, atomic revisions |
| `ja-bytecode` | Pure-Rust JVMS §4 `.class` / `.jar` / `.jmod` parser, generic signatures, skeleton renderer |
| `ja-syntax` | `tree-sitter-java` CST parser, `ERROR`-node recovery, zero-JVM Lombok synthesis |
| `ja-index` | Two-level persistent disk Stub Index, identifier inverted index, Javadoc cache, MyBatis XML index |
| `ja-project` | Maven / Gradle / JDK discovery, SHA-256 classpath cache, `java-analyzer.json` config |
| `ja-analysis` | Type inference, completion, navigation, references, rename, code actions, inlay hints, IDEA formatter |
| `ja-javac` | Lazy in-memory `JaJavacWorkerV2` overlay compiler with idle auto-reclamation |
| `ja-lsp` | `tower-lsp` JSON-RPC server, phased background indexing, Git/build watcher, CLI |

---

## Roadmap

- [ ] Spring Boot bean / `@Autowired` / `@Value` navigation & property completion
- [ ] JUnit 4/5 test runner CodeLens & `executeCommand` integration
- [ ] Gradle daemon-free Tooling API fast-path & richer Kotlin DSL parsing
- [ ] Cross-file unused symbol diagnostics & deeper quickfix refactorings (Inline Variable, Change Signature)
- [ ] Built-in VS Code / Zed extension packages

---

## Contributing

Contributions, bug reports, and benchmarks on your real-world Java repositories are very welcome!

```bash
# Run full test suite (unit + integration + LSP E2E)
cargo test --workspace
```

## License

Licensed under the [MIT License](LICENSE).
