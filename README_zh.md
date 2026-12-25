<div align="center">

# ☕ java-analyzer

**用 Rust 打造的现代、极速、低内存 Java 语言服务器 (LSP) —— 借鉴 IntelliJ IDEA 与 `rust-analyzer` 架构。**

*告别 Eclipse JDTLS 动辄 2GB+ 的内存黑洞与数十秒冷启动，让 Emacs、Neovim、Helix、Zed 也能拥有丝滑的 Java 开发体验。*

[![License: MIT](https://img.shields.io/badge/License-MIT-blue.svg)](LICENSE)
[![CI](https://github.com/SLin0218/java-analyzer/actions/workflows/ci.yml/badge.svg)](https://github.com/SLin0218/java-analyzer/actions/workflows/ci.yml)
[![Release](https://img.shields.io/github/v/release/SLin0218/java-analyzer?include_prereleases&sort=semver)](https://github.com/SLin0218/java-analyzer/releases)
[![Rust](https://img.shields.io/badge/Built%20with-Rust-orange?logo=rust)](https://www.rust-lang.org/)
[![Platforms](https://img.shields.io/badge/Platforms-Linux%20%7C%20macOS%20%7C%20Windows-lightgrey)](#安装方式)

[English](README.md) | **简体中文**

</div>

---

## 为什么做 `java-analyzer`？

在 **Emacs (Eglot)**、**Neovim**、**Helix**、**Zed** 等轻量编辑器里写 Java，长期以来几乎只有 **Eclipse JDTLS** 一个选择：每次打开项目都要启动沉重的 OSGi 容器与 Eclipse 编译器，多模块 Maven 工程动辄吃掉 **1.5–4 GB 内存**、冷启动卡顿几十秒，切个 Git 分支或改下 `pom.xml` 就容易触发全量重建。

**`java-analyzer`** 从零重新设计，深度融合了 **IntelliJ IDEA**（持久化两级 Stub 索引、按需 AST 解析、语义模型）与 **`rust-analyzer`**（纯原生 Rust 单二进制、无锁快照、零 GC 停顿）的核心思想：

- **6 MB 原生单文件** —— 零 Eclipse OSGi 依赖，无 `.metadata` 垃圾目录，核心补全与跳转不依赖 JVM。
- **内存降低 5–6 倍** —— 在 **68 个 Maven 模块、3,327 个 Java 文件、715 个依赖 JAR** 的真实企业单体仓库上，长跑稳定仅占 **~350 MB RSS**（同仓库 Eclipse JDTLS 为 **2,041 MB**）。
- **启动提速 20–40 倍** —— 68 模块大型企业项目 **1.25 秒** 就绪；中小型项目 **181 ms** 毫秒级启动。
- **亚毫秒级补全** —— P50 补全响应 **0.14–0.26 ms**，自带自动导包（Auto-Import）。
- **零 JVM 原生 Lombok** —— 内置合成 `@Data`、`@Builder`、`@SuperBuilder`、`@Getter`/`@Setter`、`@RequiredArgsConstructor`、`@Slf4j` 等常见注解，支持字段与 Getter/Setter 联动查找引用与联动重命名，无需配置 `-javaagent:lombok.jar`。
- **MyBatis 双向跳转** —— 开箱即用支持 Java `*Mapper` 接口与 `*Mapper.xml` SQL 语句双向互跳。
- **按需轻量 `javac` 精准诊断** —— 延迟拉起 `-Xmx256m -XX:+UseSerialGC` 的轻量 `javac` Worker，通过内存 Overlay 实现**无需保存即可实时报错（热编译 ~22 ms）**，空闲 5 分钟自动回收至 **0 MB**。

---

## 真实项目实测数据

以下数据均在真实 Java 项目（Linux x86_64）上实测，非玩具 Demo：

| 测试项目 | 项目规模 | 热启动耗时 | 补全延迟 | `java-analyzer` 内存 | Eclipse JDTLS 内存 | 内存节省 |
| :--- | :--- | ---: | ---: | ---: | ---: | ---: |
| **petstore** | 15 文件 · 25,094 JDK 类 | **181 ms** | **0.26 ms** | **33.3 MB** | ~650 MB | **约 19×** |
| **ProcessIndustryPLM** | 293 文件 · 428 个 JAR · 13.6 万外部类 | **736 ms** | **0.14 ms** | **207.9 MB** | ~1,400 MB | **约 6.7×** |
| **fawa（企业级多模块）** | **68 Maven 模块 · 3,327 文件 · 715 JAR · 167,050 外部类** | **1,255 ms** | **< 1 ms** | **350–360 MB*** | **2,041 MB** | **约 5.7×** |

> \* 在 68 模块 `fawa` 仓库持续运行 **14.5 小时** 后的真实进程监控数据：常驻内存 **350–360 MB RSS**，峰值 **447 MB HWM**，空闲 CPU **0.0%**，且空闲时 `javac` 子进程自动退出、占用 **0 MB**。

---

## 核心架构

```text
                    ┌──────────────────────────────────────────────┐
                    │      编辑器 (Emacs / Neovim / Helix / Zed)    │
                    └──────────────────────┬───────────────────────┘
                                           │ LSP over stdio (JSON-RPC)
                    ┌──────────────────────▼───────────────────────┐
                    │          ja-lsp (tower-lsp + tokio)          │
                    │  分阶段启动 · 进度上报 · 零 FD Git/构建监听    │
                    └──────┬───────────────────────────────┬───────┘
                           │                               │
         ┌─────────────────▼─────────────────┐   ┌─────────▼──────────────────┐
         │      纯 Rust 语义前端（常驻）       │   │    按需 javac 后端（可选）    │
         │                                   │   │                            │
         │  • ja-vfs: UTF-8/UTF-16 增量快照  │   │  • -Xmx256m -UseSerialGC   │
         │  • ja-syntax: tree-sitter-java    │   │  • 内存 Overlay 实时编译    │
         │    + 语法错误恢复 + 零 JVM Lombok  │   │    未保存代码 (~22 ms)      │
         │  • ja-bytecode: 纯 Rust 解析      │   │  • 空闲 5 分钟自动退出回收   │
         │    .class / .jar / .jmod 字节码   │   │    内存归零 (0 MB)          │
         │  • ja-index: 两级持久化 Stub 索引  │   └────────────────────────────┘
         │    (内存仅留 150B 类头 + 磁盘按需   │
         │     <50µs 随机读类体) + MyBatis    │
         │  • ja-analysis: 泛型/Stream 推导   │
         │    + IDEA 120列 格式化引擎        │
         └───────────────────────────────────┘
```

### 为什么既快又省内存？

1. **两级持久化 Stub 索引（`ja-index`）**：纯 Rust 字节码解析器直接读取 JDK `.jmod` 与 Maven/Gradle 依赖 `.jar` 并落盘缓存。内存中仅常驻约 ~150 字节/类的轻量索引头（16.7 万个外部类仅占 ~25 MB），过滤私有外部成员，查询类体时通过磁盘偏移在 **< 50 µs** 内按需加载。
2. **分阶段非阻塞初始化（`ja-project` + `ja-lsp`）**：优先扫描工作区 `.java` 源码，几百毫秒内即可开始补全和跳转；同时在后台并发索引 JDK 与执行单次 Reactor Maven 依赖解析（带 SHA-256 缓存）。
3. **混合引擎 + 内存 Overlay 诊断（`ja-javac`）**：日常语法和结构检查由 Rust 毫秒级完成；完整的 JLS 类型检查交给轻量 `JaJavacWorkerV2`，通过 `SimpleJavaFileObject` 直接编译未保存缓冲区，**22–41 ms** 返回精准红线，空闲自动释放 JVM 内存。

---

## 核心功能一览

| 类别 | 已实现能力 |
| :--- | :--- |
| **代码导航** | 跳转定义（源码 + 外部 JDK/Maven `-sources.jar` + 字节码骨架）、跳转声明（**IDEA 风格方法体内任意位置跳父方法**）、跳转类型定义、跳转实现（支持**调用点直跳实现类**、接口多态与传递子类）、精准查找引用（语义过滤 + Lombok 联动）、调用层级（Call Hierarchy）、类型层级（Type Hierarchy）、文档/工作区符号搜索 |
| **补全与类型推导** | 点号/成员/注解/导包补全（带自动 import）、Java 泛型与继承链类型参数替换、`Stream` / Lambda / 方法引用 / `Collectors` 链式推导、`Class<T>` 泛型归约、`var` 与 `instanceof` 模式变量、静态导入、Hover 悬停文档（自动提取外部 `-sources.jar` Javadoc）、签名提示（Signature Help）、Inlay Hints（参数名与 `var` 推导类型） |
| **零 JVM Lombok** | `@Data`、`@Value`、`@Getter`、`@Setter`、`@Builder`、`@SuperBuilder`、`@Singular`、`@FieldNameConstants`、`@Delegate`、`@Slf4j` / `@Log4j2` / `@Log` / `@CommonsLog`、`@NoArgsConstructor`、`@AllArgsConstructor`、`@RequiredArgsConstructor`、`@With`、`@Accessors`，并支持字段与 Getter/Setter **联动查引用 & 联动重命名** |
| **MyBatis 支持** | DTD 安全解析 `*Mapper.xml`，支持 Java Mapper 方法 ⇄ XML `<select>/<insert>/<update>/<delete>` 双向跳转 |
| **重构与代码操作** | 跨文件语义重命名（`prepareRename` + Lombok 字段/方法同步改名）、自动导包 QuickFix、整理导入（Organize Imports）、实现抽象/接口方法、生成 Getter/Setter、构造方法、`toString()`、`equals()`/`hashCode()`、提取局部变量、提取常量、生成 `try/catch`、添加 `throws` |
| **格式化与高亮** | 内置 **IntelliJ IDEA 风格 120 列幂等格式化器**（超长自动折行、链式调用对齐、参数列表换行、规范空格与缩进，无需外部 formatter jar）、语义高亮（Semantic Tokens） |
| **诊断与自动同步** | 原生毫秒级诊断 + 防抖实时内存 `javac` 诊断（未保存即报错）、零 FD 开销监听 `.git/HEAD` / `.git/index` 与 `pom.xml`/`build.gradle` 变更自动增量刷新、`java-analyzer.reloadProject` 手动重载命令 |
| **构建系统** | 多模块 Maven（单 Reactor 解析 + `.m2` 兜底 + SHA-256 Classpath 缓存）、Gradle / Kotlin DSL、普通 Java 目录、自定义 `java-analyzer.json` |

---

## 安装方式

### 方式一：直接下载预编译二进制（推荐）

前往 [**GitHub Releases**](https://github.com/SLin0218/java-analyzer/releases) 下载对应平台的压缩包：

| 操作系统 | 架构 | 发布包 |
| :--- | :--- | :--- |
| **Linux** | x86_64 | `java-analyzer-<version>-x86_64-unknown-linux-gnu.tar.gz` |
| **Linux** | ARM64 (aarch64) | `java-analyzer-<version>-aarch64-unknown-linux-gnu.tar.gz` |
| **macOS** | Apple Silicon (M1/M2/M3/M4) | `java-analyzer-<version>-aarch64-apple-darwin.tar.gz` |
| **macOS** | Intel (x86_64) | `java-analyzer-<version>-x86_64-apple-darwin.tar.gz` |
| **Windows** | x86_64 | `java-analyzer-<version>-x86_64-pc-windows-msvc.zip` |

Linux / macOS 安装示例：

```bash
tar -xzf java-analyzer-*.tar.gz
mkdir -p ~/.local/bin
mv java-analyzer ~/.local/bin/
java-analyzer --version
```

### 方式二：从源码编译

需要 Rust 工具链（`rustc` 1.80+ / `cargo`）：

```bash
git clone https://github.com/SLin0218/java-analyzer.git
cd java-analyzer
cargo build --release -p ja-lsp

# 链接到 PATH
ln -sf "$(pwd)/target/release/java-analyzer" ~/.local/bin/java-analyzer
```

> **提示**：建议本机安装 JDK（11 / 17 / 21+）用于索引 JDK 标准库类及启用 `javac` 深度类型诊断；`java-analyzer` 本身是纯原生可执行文件，不依赖 JVM 启动。

---

## 编辑器配置

### Emacs（内置 Eglot，Emacs 29+）

完整开箱配置见 [`editors/emacs-eglot.el`](editors/emacs-eglot.el)（含外部只读源码保护与 MyBatis XML 跳转命令）：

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

### Neovim（0.10+ 原生 LSP）

开箱模块见 [`editors/nvim-java-analyzer.lua`](editors/nvim-java-analyzer.lua)：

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

在 `~/.config/helix/languages.toml` 中添加：

```toml
[language-server.java-analyzer]
command = "java-analyzer"

[[language]]
name = "java"
language-servers = ["java-analyzer"]
```

---

## 项目配置

常规 Maven / Gradle 项目**零配置即可使用**。如需覆盖默认行为，可通过 LSP `initializationOptions` 或在项目根目录放置 `java-analyzer.json`：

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

### 扩展 LSP 命令

- `java-analyzer.reloadProject` —— 重新解析 Maven/Gradle 依赖并刷新索引。
- `java-analyzer.mybatisJump` —— 从 MyBatis `*Mapper.xml` 指定行（`[fileUri, zeroBasedLine]`）跳转到对应的 Java Mapper 接口方法。

---

## 命令行工具

内置性能压测与终端诊断子命令，方便验证实际工程的表现：

```bash
# 启动 stdio LSP 服务（默认）
java-analyzer

# 测试指定 Java 项目的冷/热索引耗时、补全延迟与真实 RSS 内存
java-analyzer bench /path/to/your/java-project

# 在终端运行原生 + javac 诊断检查
java-analyzer check /path/to/your/java-project
```

---

## 后续路线图（Roadmap）

- [ ] Spring Boot Bean / `@Autowired` / `@Value` 配置项跳转与补全
- [ ] JUnit 4/5 单元测试运行入口（CodeLens & `executeCommand`）
- [ ] 更快的 Gradle / Kotlin DSL 依赖解析
- [ ] 跨文件未使用符号检测与更多高级重构（内联变量、修改方法签名）
- [ ] 官方 VS Code / Zed 插件打包

---

## 参与贡献

欢迎提交 Issue、PR，或在你的真实企业 Java 项目上运行 `java-analyzer bench` 反馈性能与兼容性！

```bash
# 运行完整测试套件（单元测试 + 集成测试 + LSP 端到端测试）
cargo test --workspace
```

## 开源协议

基于 [MIT License](LICENSE) 开源。
