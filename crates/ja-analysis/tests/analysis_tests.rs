use ja_analysis::{
    call_hierarchy_incoming, compute_code_actions, compute_completions, compute_hover,
    compute_inlay_hints, compute_native_diagnostics, compute_native_diagnostics_with_index,
    compute_semantic_tokens,
    compute_signature_help, find_references, goto_definition, goto_implementation, rename_symbol,
    type_hierarchy_subtypes, type_hierarchy_supertypes, NativeDiagnosticTag,
};
use ja_index::{load_or_index_jmods, WorkspaceIndex};
use ja_project::discover_jdk;
use ja_syntax::{extract_file_stub, parse_java};
use ja_vfs::{LineCol, TextRange, Vfs};
use std::path::PathBuf;

fn setup_workspace() -> (Vfs, WorkspaceIndex) {
    let vfs = Vfs::new();
    let index = WorkspaceIndex::new();

    if let Some(jdk) = discover_jdk(None) {
        index.set_jdk_src_zip(jdk.src_zip.clone());
        if let Some(jmods) = &jdk.jmods_dir {
            if let Ok(bundle) = load_or_index_jmods(jmods) {
                index.add_external_archive_headers(vec![bundle]);
            }
        }
    }

    let files = [
        (
            "/ws/src/main/java/com/demo/User.java",
            r#"package com.demo;

import lombok.Data;
import lombok.Builder;
import lombok.extern.slf4j.Slf4j;

/**
 * Domain user entity.
 */
@Slf4j
@Data
@Builder
public class User {
    /** User full name */
    private String name;
    private boolean active;
    private final Long id;

    public void greet(String prefix, int times) {
        log.info(prefix);
    }
}
"#,
        ),
        (
            "/ws/src/main/java/com/demo/Repository.java",
            r#"package com.demo;

import java.util.List;
import java.util.Optional;

public interface Repository<T, ID> {
    Optional<T> findById(ID id);
    List<T> findAll();
}
"#,
        ),
        (
            "/ws/src/main/java/com/demo/UserRepository.java",
            r#"package com.demo;

import java.util.List;
import java.util.Optional;

public class UserRepository implements Repository<User, Long> {
    @Override
    public Optional<User> findById(Long id) {
        return Optional.empty();
    }

    @Override
    public List<User> findAll() {
        return List.of();
    }
}
"#,
        ),
        (
            "/ws/src/main/java/com/demo/Point.java",
            r#"package com.demo;

public record Point(int x, int y) {}
"#,
        ),
    ];

    for (path_str, code) in files {
        let p = PathBuf::from(path_str);
        vfs.open_document(p.clone(), code.to_string(), 1);
        let tree = parse_java(code).unwrap();
        let stub = extract_file_stub(&p, code, &tree, true);
        index.update_file(stub);
    }

    (vfs, index)
}

#[test]
fn test_generic_chained_completion_and_lombok() {
    let (vfs, index) = setup_workspace();
    let svc_path = PathBuf::from("/ws/src/main/java/com/demo/UserService.java");
    let code = r#"package com.demo;

import java.util.List;

public class UserService {
    private UserRepository repo;

    public void demo(List<User> users) {
        var first = users.get(0);
        first.
    }
}
"#;
    vfs.open_document(svc_path.clone(), code.to_string(), 1);
    let tree = parse_java(code).unwrap();
    let stub = extract_file_stub(&svc_path, code, &tree, true);
    index.update_file(stub.clone());

    // Line 9: `        first.` -> col 14
    let items = compute_completions(&index, &stub, code, &tree, LineCol { line: 9, col: 14 });
    let labels: Vec<&str> = items.iter().map(|i| i.label.as_str()).collect();
    assert!(labels.iter().any(|l| l.starts_with("getName(")), "missing Lombok getName: {labels:?}");
    assert!(labels.iter().any(|l| l.starts_with("isActive(")), "missing Lombok isActive: {labels:?}");
    assert!(labels.iter().any(|l| l.starts_with("greet(")), "missing User.greet: {labels:?}");
}

#[test]
fn test_lombok_builder_chain_completion() {
    let (vfs, index) = setup_workspace();
    let path = PathBuf::from("/ws/src/main/java/com/demo/BuilderDemo.java");
    let code = r#"package com.demo;

public class BuilderDemo {
    public void build() {
        User.builder().name("Alice").
    }
}
"#;
    vfs.open_document(path.clone(), code.to_string(), 1);
    let tree = parse_java(code).unwrap();
    let stub = extract_file_stub(&path, code, &tree, true);
    index.update_file(stub.clone());

    // Line 4: `        User.builder().name("Alice").` -> col 37
    let items = compute_completions(&index, &stub, code, &tree, LineCol { line: 4, col: 37 });
    let labels: Vec<&str> = items.iter().map(|i| i.label.as_str()).collect();
    assert!(labels.iter().any(|l| l.starts_with("build(")), "missing build(): {labels:?}");
    assert!(labels.iter().any(|l| l.starts_with("active(")), "missing active(): {labels:?}");
}

#[test]
fn test_generic_interface_return_chain() {
    let (vfs, index) = setup_workspace();
    let path = PathBuf::from("/ws/src/main/java/com/demo/RepoDemo.java");
    let code = r#"package com.demo;

public class RepoDemo {
    private Repository<User, Long> repo;

    public void run() {
        repo.findById(1L).orElseThrow().getName().
    }
}
"#;
    vfs.open_document(path.clone(), code.to_string(), 1);
    let tree = parse_java(code).unwrap();
    let stub = extract_file_stub(&path, code, &tree, true);
    index.update_file(stub.clone());

    // Line 6: `        repo.findById(1L).orElseThrow().getName().` -> col 50
    let items = compute_completions(&index, &stub, code, &tree, LineCol { line: 6, col: 50 });
    let labels: Vec<&str> = items.iter().map(|i| i.label.as_str()).collect();
    assert!(
        labels.iter().any(|l| l.starts_with("toUpperCase(")),
        "expected String.toUpperCase on chained generic call, got: {labels:?}"
    );
}

#[test]
fn test_goto_definition_hover_signature_help_and_implementation() {
    let (vfs, index) = setup_workspace();
    let path = PathBuf::from("/ws/src/main/java/com/demo/NavDemo.java");
    let code = r#"package com.demo;

import java.util.ArrayList;

public class NavDemo {
    public void test(User u, Repository<User, Long> repo) {
        String n = u.getName();
        u.greet("hi", 3);
        repo.findById(1L);
        Point p = new Point(1, 2);
        int x = p.x();
    }
}
"#;
    vfs.open_document(path.clone(), code.to_string(), 1);
    let tree = parse_java(code).unwrap();
    let stub = extract_file_stub(&path, code, &tree, true);
    index.update_file(stub.clone());

    // 1. Go to definition on Lombok `getName` -> jumps to User.java `name` field
    let loc = goto_definition(&index, &stub, code, &tree, LineCol { line: 6, col: 22 }).unwrap();
    assert!(loc.path.ends_with("User.java"), "got {:?}", loc.path);

    // 2. Go to definition on JDK `ArrayList` in import -> materializes JDK source or stub
    let jdk_loc = goto_definition(&index, &stub, code, &tree, LineCol { line: 2, col: 20 }).unwrap();
    assert!(jdk_loc.path.exists(), "JDK source/stub should exist at {:?}", jdk_loc.path);

    // 3. Hover on `getName` shows Lombok badge + field Javadoc
    let hover = compute_hover(&index, &stub, code, &tree, LineCol { line: 6, col: 22 }).unwrap();
    assert!(hover.markdown.contains("Lombok"), "hover: {}", hover.markdown);
    assert!(hover.markdown.contains("User full name"), "hover: {}", hover.markdown);

    // 4. Signature help inside `u.greet("hi", |3)`
    let sig = compute_signature_help(&index, &stub, code, &tree, LineCol { line: 7, col: 22 }).unwrap();
    assert_eq!(sig.active_parameter, 1);
    assert!(sig.signatures[0].label.contains("greet(String prefix, int times)"));

    // 5. Go to implementation on `Repository` -> finds `UserRepository`
    let impls = goto_implementation(&index, &stub, code, &tree, LineCol { line: 5, col: 32 });
    assert!(impls.iter().any(|l| l.path.ends_with("UserRepository.java")));

    // 5b. Go to implementation directly from call site `repo.findById(1L)` -> jumps to `UserRepository.findById`!
    let call_impls = goto_implementation(&index, &stub, code, &tree, LineCol { line: 8, col: 15 });
    assert!(
        call_impls.iter().any(|l| l.path.ends_with("UserRepository.java") && l.range.start.line == 7),
        "expected UserRepository.findById at line 7, got: {call_impls:?}"
    );

    // 5c. Go to declaration from INSIDE an overriding method body (`UserRepository.findById` body line 8) -> jumps UP to `Repository.findById`!
    let repo_impl_path = PathBuf::from("/ws/src/main/java/com/demo/UserRepository.java");
    let repo_impl_doc = vfs.get(&repo_impl_path).unwrap();
    let repo_impl_tree = parse_java(&repo_impl_doc.text).unwrap();
    let repo_impl_stub = index.get_file(&repo_impl_path).unwrap();
    let super_decl = ja_analysis::goto_declaration(
        &index,
        &repo_impl_stub,
        &repo_impl_doc.text,
        &repo_impl_tree,
        LineCol { line: 8, col: 18 }, // on `Optional.empty()` inside method body!
    )
    .expect("expected super method declaration");
    assert!(
        super_decl.path.ends_with("Repository.java") && super_decl.range.start.line == 6,
        "expected Repository.findById at line 6, got: {super_decl:?}"
    );

    // 6. Type hierarchy
    let subs = type_hierarchy_subtypes(&index, "com.demo.Repository");
    assert!(subs.iter().any(|n| n.fqn == "com.demo.UserRepository"));
    let sups = type_hierarchy_supertypes(&index, "com.demo.UserRepository");
    assert!(sups.iter().any(|n| n.fqn == "com.demo.Repository"));

    // 7. Call hierarchy incoming calls to `greet`
    let callers = call_hierarchy_incoming(&vfs, &index, "greet");
    assert!(callers.iter().any(|c| c.caller_name == "test"));
}

#[test]
fn test_local_rename_isolation_code_actions_inlay_and_diagnostics() {
    let (vfs, index) = setup_workspace();
    let path = PathBuf::from("/ws/src/main/java/com/demo/RefactorDemo.java");
    let code = r#"package com.demo;

import java.util.Set;

public class RefactorDemo implements Repository<User, Long> {
    private int count;

    public void a() {
        int count = 1;
        System.out.println(count);
        var u = new User(1L);
        u.greet("hello", 2);
    }

    public void b() {
        this.count = 2;
        Map m;
    }
}
"#;
    vfs.open_document(path.clone(), code.to_string(), 1);
    let tree = parse_java(code).unwrap();
    let stub = extract_file_stub(&path, code, &tree, true);
    index.update_file(stub.clone());

    // 1. Local variable `count` at line 8 col 13: references must stay strictly inside method `a()`!
    let refs = find_references(&vfs, &index, &stub, code, &tree, LineCol { line: 8, col: 13 }, true);
    assert_eq!(refs.len(), 2, "local count should only have 2 refs inside a(), got {refs:?}");
    assert!(refs.iter().all(|r| r.range.start.line >= 8 && r.range.start.line <= 10));

    let edits = rename_symbol(&vfs, &index, &stub, code, &tree, LineCol { line: 8, col: 13 }, "localCount").unwrap();
    assert_eq!(edits.get(&path).unwrap().len(), 2);

    // 2. Native diagnostics catches unused import `java.util.Set` and tags it `Unnecessary` (for editor dimming)
    let diags = compute_native_diagnostics(&stub, code);
    assert!(diags.iter().any(|d| d.message.contains("Unused import")
        && d.tags.contains(&NativeDiagnosticTag::Unnecessary)));

    // 2a. Unused import detection ignores comments & string literals, keeps Javadoc @link, flags java.lang & same-pkg redundant imports
    let imp_code = r#"package com.demo;

import java.util.ArrayList;
import java.util.LinkedList;
import java.util.HashMap;
import java.lang.String;
import com.demo.SamePkgHelper;

/**
 * See {@link HashMap} for details.
 */
public class ImportCheck {
    // ArrayList was used before
    String s = "LinkedList";
}
"#;
    let imp_path = PathBuf::from("/ws/src/main/java/com/demo/ImportCheck.java");
    let imp_tree = parse_java(imp_code).unwrap();
    let imp_stub = extract_file_stub(&imp_path, imp_code, &imp_tree, true);
    let imp_diags = compute_native_diagnostics_with_index(None, &imp_stub, imp_code, Some(&imp_tree));
    assert!(
        imp_diags.iter().any(|d| d.message.contains("ArrayList") && d.tags.contains(&NativeDiagnosticTag::Unnecessary)),
        "comment mention should NOT mark ArrayList as used: {imp_diags:?}"
    );
    assert!(
        imp_diags.iter().any(|d| d.message.contains("LinkedList") && d.tags.contains(&NativeDiagnosticTag::Unnecessary)),
        "string literal mention should NOT mark LinkedList as used: {imp_diags:?}"
    );
    assert!(
        !imp_diags.iter().any(|d| d.message.contains("HashMap")),
        "Javadoc @link should keep HashMap marked as used: {imp_diags:?}"
    );
    assert!(
        imp_diags.iter().any(|d| d.message.contains("Redundant import `java.lang.String`")),
        "java.lang.String should be flagged redundant: {imp_diags:?}"
    );
    assert!(
        imp_diags.iter().any(|d| d.message.contains("Redundant import `com.demo.SamePkgHelper`")),
        "same-package import should be flagged redundant: {imp_diags:?}"
    );

    // 2b. Native diagnostics with index catches `@Deprecated` class, param/local method, field usages and respects @SuppressWarnings("deprecation")
    let dep_iface_path = PathBuf::from("/ws/src/main/java/com/demo/OldService.java");
    let dep_iface_code = "package com.demo;\n@Deprecated\npublic interface OldService {\n    @Deprecated\n    String OLD_KEY = \"k\";\n    @Deprecated\n    void oldRun();\n}\n";
    let dep_iface_tree = parse_java(dep_iface_code).unwrap();
    index.update_file(extract_file_stub(&dep_iface_path, dep_iface_code, &dep_iface_tree, true));

    let dep_use_path = PathBuf::from("/ws/src/main/java/com/demo/UseOld.java");
    let dep_use_code = r#"package com.demo;
public class UseOld {
    private OldService oldService;
    void f(OldService paramSvc) {
        paramSvc.oldRun();
        String k = OldService.OLD_KEY;
    }
    @SuppressWarnings("deprecation")
    void suppressed(OldService paramSvc) {
        paramSvc.oldRun();
    }
}
"#;
    let dep_use_tree = parse_java(dep_use_code).unwrap();
    let dep_use_stub = extract_file_stub(&dep_use_path, dep_use_code, &dep_use_tree, true);
    let dep_diags = compute_native_diagnostics_with_index(
        Some(&index),
        &dep_use_stub,
        dep_use_code,
        Some(&dep_use_tree),
    );
    assert!(
        dep_diags.iter().any(|d| d.range.start.line == 2
            && d.message.contains("OldService")
            && d.tags.contains(&NativeDiagnosticTag::Deprecated)),
        "expected @Deprecated class diagnostic on field type: {dep_diags:?}"
    );
    assert!(
        dep_diags.iter().any(|d| d.range.start.line == 4
            && d.message.contains("oldRun")
            && d.tags.contains(&NativeDiagnosticTag::Deprecated)),
        "expected @Deprecated method diagnostic on parameter call: {dep_diags:?}"
    );
    assert!(
        dep_diags.iter().any(|d| d.range.start.line == 5
            && d.message.contains("OLD_KEY")
            && d.tags.contains(&NativeDiagnosticTag::Deprecated)),
        "expected @Deprecated field diagnostic on constant access: {dep_diags:?}"
    );
    assert!(
        !dep_diags.iter().any(|d| d.range.start.line >= 7),
        "@SuppressWarnings(\"deprecation\") should suppress diagnostics inside suppressed(): {dep_diags:?}"
    );

    // 3. Code Actions on `Map` (line 16 col 9): offers `Import 'java.util.Map'`, `Organize Imports`, `Implement 2 missing method(s)`
    let actions = compute_code_actions(
        &index,
        &stub,
        code,
        TextRange::new(LineCol { line: 16, col: 9 }, LineCol { line: 16, col: 11 }),
    );
    let titles: Vec<&str> = actions.iter().map(|a| a.title.as_str()).collect();
    assert!(titles.iter().any(|t| t.contains("java.util.Map")), "actions: {titles:?}");
    assert!(titles.iter().any(|t| t.contains("Organize Imports")), "actions: {titles:?}");
    assert!(titles.iter().any(|t| t.contains("Implement")), "actions: {titles:?}");

    // 4. Inlay hints: `var u` -> `: User` and `u.greet("hello", 2)` -> `prefix:` & `times:`
    let hints = compute_inlay_hints(
        &index,
        &stub,
        code,
        &tree,
        TextRange::new(LineCol { line: 0, col: 0 }, LineCol { line: 20, col: 0 }),
    );
    let hint_labels: Vec<&str> = hints.iter().map(|h| h.label.as_str()).collect();
    assert!(hint_labels.iter().any(|h| h.contains("User")), "hints: {hint_labels:?}");
    assert!(hint_labels.contains(&"prefix:"), "hints: {hint_labels:?}");
    assert!(hint_labels.contains(&"times:"), "hints: {hint_labels:?}");

    // 5. Semantic tokens non-empty and sorted
    let tokens = compute_semantic_tokens(&index, &stub, code, &tree);
    assert!(tokens.len() > 10);
}

#[test]
fn test_semantic_references_excludes_unrelated_same_name_methods() {
    let (vfs, index) = setup_workspace();

    // Add an UNRELATED class that ALSO has a `findById(Long)` method!
    let other_path = PathBuf::from("/ws/src/main/java/com/other/OtherService.java");
    let other_code = r#"package com.other;

public class OtherService {
    public void findById(Long id) {}
    public void callOther() {
        findById(99L);
    }
}
"#;
    vfs.open_document(other_path.clone(), other_code.to_string(), 1);
    let other_tree = parse_java(other_code).unwrap();
    index.update_file(extract_file_stub(&other_path, other_code, &other_tree, true));

    // Caller calling `Repository.findById`
    let caller_path = PathBuf::from("/ws/src/main/java/com/demo/Caller.java");
    let caller_code = r#"package com.demo;

public class Caller {
    private Repository<User, Long> repo;
    public void go() {
        repo.findById(1L);
    }
}
"#;
    vfs.open_document(caller_path.clone(), caller_code.to_string(), 1);
    let caller_tree = parse_java(caller_code).unwrap();
    let caller_stub = extract_file_stub(&caller_path, caller_code, &caller_tree, true);
    index.update_file(caller_stub.clone());

    // Find references of `repo.findById` (include_declaration = false)
    let refs = find_references(
        &vfs,
        &index,
        &caller_stub,
        caller_code,
        &caller_tree,
        LineCol { line: 5, col: 15 },
        false,
    );
    assert!(
        refs.iter().all(|r| !r.path.ends_with("OtherService.java")),
        "Semantic references must NOT match unrelated OtherService.findById! Got: {refs:?}"
    );

    // Find references from `UserRepository.findById` declaration -> MUST find Caller.java line 5, NOT OtherService.java!
    let impl_path = PathBuf::from("/ws/src/main/java/com/demo/UserRepository.java");
    let impl_doc = vfs.get(&impl_path).unwrap();
    let impl_tree = parse_java(&impl_doc.text).unwrap();
    let impl_stub = index.get_file(&impl_path).unwrap();
    let impl_refs = find_references(
        &vfs,
        &index,
        &impl_stub,
        &impl_doc.text,
        &impl_tree,
        LineCol { line: 7, col: 28 },
        false,
    );
    assert!(
        impl_refs.iter().any(|r| r.path.ends_with("Caller.java") && r.range.start.line == 5),
        "Expected Caller.java line 5 usage, got: {impl_refs:?}"
    );
    assert!(
        impl_refs.iter().all(|r| !r.path.ends_with("OtherService.java")),
        "Must NOT include OtherService.java, got: {impl_refs:?}"
    );
}

#[test]
fn test_lombok_field_references_finds_getters_setters_builders_and_method_refs() {
    let (vfs, index) = setup_workspace();

    let use_path = PathBuf::from("/ws/src/main/java/com/demo/UserUsage.java");
    let use_code = r#"package com.demo;

import java.util.List;

public class UserUsage {
    public void use(User u, List<User> list) {
        String s = u.getName();
        u.setName("Bob");
        User u2 = User.builder().name("Alice").build();
        list.stream().map(User::getName).toList();
    }
}
"#;
    vfs.open_document(use_path.clone(), use_code.to_string(), 1);
    let use_tree = parse_java(use_code).unwrap();
    index.update_file(extract_file_stub(&use_path, use_code, &use_tree, true));

    // Press Find Usages (`<leader>gu`) on `private String name;` in User.java (line 14, col 20)
    let user_path = PathBuf::from("/ws/src/main/java/com/demo/User.java");
    let user_doc = vfs.get(&user_path).unwrap();
    let user_tree = parse_java(&user_doc.text).unwrap();
    let user_stub = index.get_file(&user_path).unwrap();

    let refs = find_references(
        &vfs,
        &index,
        &user_stub,
        &user_doc.text,
        &user_tree,
        LineCol { line: 14, col: 20 },
        false,
    );
    let lines: Vec<u32> = refs
        .iter()
        .filter(|r| r.path.ends_with("UserUsage.java"))
        .map(|r| r.range.start.line)
        .collect();
    assert!(lines.contains(&6), "missing u.getName() on line 6: {refs:?}");
    assert!(lines.contains(&7), "missing u.setName() on line 7: {refs:?}");
    assert!(lines.contains(&8), "missing User.builder().name() on line 8: {refs:?}");
    assert!(lines.contains(&9), "missing User::getName on line 9: {refs:?}");

    // Linked Lombok Rename: renaming `User.name` -> `displayName` must rename field + getName + setName + builder.name + User::getName!
    let rename_edits = rename_symbol(
        &vfs,
        &index,
        &user_stub,
        &user_doc.text,
        &user_tree,
        LineCol { line: 14, col: 20 },
        "displayName",
    )
    .expect("expected rename edits");

    let usage_edits = rename_edits.get(&use_path).expect("expected edits in UserUsage.java");
    let new_texts: Vec<&str> = usage_edits.iter().map(|(_, t)| t.as_str()).collect();
    assert!(new_texts.contains(&"getDisplayName"), "missing getDisplayName: {new_texts:?}");
    assert!(new_texts.contains(&"setDisplayName"), "missing setDisplayName: {new_texts:?}");
    assert!(new_texts.contains(&"displayName"), "missing builder displayName: {new_texts:?}");
    assert_eq!(usage_edits.len(), 4, "expected 4 linked edits in UserUsage.java: {usage_edits:?}");
}

#[test]
fn test_stream_lambda_method_ref_collectors_class_literal_instanceof_and_static_import() {
    let (vfs, index) = setup_workspace();

    // Add a helper class with static constant + generic Class<T> deserialization method + @Singular + @FieldNameConstants
    let helper_path = PathBuf::from("/ws/src/main/java/com/demo/JsonHelper.java");
    let helper_code = r#"package com.demo;

import java.util.List;
import lombok.Builder;
import lombok.Singular;
import lombok.experimental.FieldNameConstants;

@Builder
@FieldNameConstants
public class JsonHelper {
    public static final String FLOW_TYPE = "MEIYUN";
    @Singular
    private List<String> tags;

    public <T> T toJavaObject(Class<T> clazz) {
        return null;
    }
}
"#;
    vfs.open_document(helper_path.clone(), helper_code.to_string(), 1);
    let helper_tree = parse_java(helper_code).unwrap();
    index.update_file(extract_file_stub(&helper_path, helper_code, &helper_tree, true));

    let test_path = PathBuf::from("/ws/src/main/java/com/demo/ModernJavaDemo.java");
    let test_code = r#"package com.demo;

import java.util.List;
import java.util.Optional;
import java.util.stream.Collectors;
import static com.demo.JsonHelper.FLOW_TYPE;

public class ModernJavaDemo {
    public void demo(List<User> users, JsonHelper json, Object obj) {
        var names = users.stream().map(User::getName).collect(Collectors.toList());
        names.get(0).
        var fromLambda = users.stream().map(u -> u.getName()).toList();
        var mapped = json.toJavaObject(User.class);
        var opt = Optional.of(mapped);
        if (obj instanceof User matched) {
            matched.
        }
        String f = FLOW_TYPE;
    }
}
"#;
    vfs.open_document(test_path.clone(), test_code.to_string(), 1);
    let tree = parse_java(test_code).unwrap();
    let stub = extract_file_stub(&test_path, test_code, &tree, true);
    index.update_file(stub.clone());

    // 1. Stream + MethodRef + Collectors.toList() -> `names.get(0).` must suggest `String.toUpperCase`!
    let c1 = compute_completions(&index, &stub, test_code, &tree, LineCol { line: 10, col: 21 });
    assert!(
        c1.iter().any(|i| i.label.starts_with("toUpperCase(")),
        "expected String.toUpperCase on Stream.map(User::getName).collect(toList()): {:?}",
        c1.iter().take(10).map(|i| &i.label).collect::<Vec<_>>()
    );

    // 2. Class<T> unification (`json.toJavaObject(User.class)`) + Optional.of(mapped) -> Inlay hints show `: User` and `: Optional<User>`!
    let hints = compute_inlay_hints(
        &index,
        &stub,
        test_code,
        &tree,
        TextRange::new(LineCol { line: 9, col: 0 }, LineCol { line: 16, col: 0 }),
    );
    let hint_labels: Vec<&str> = hints.iter().map(|h| h.label.as_str()).collect();
    assert!(hint_labels.iter().any(|h| h.contains("List<String>")), "missing List<String> hint: {hint_labels:?}");
    assert!(hint_labels.iter().any(|h| *h == ": User"), "missing `: User` from Class<T> unification: {hint_labels:?}");
    assert!(hint_labels.iter().any(|h| h.contains("Optional<User>")), "missing Optional<User> hint: {hint_labels:?}");

    // 3. `instanceof User matched` pattern variable completion on `matched.` (line 15, col 20)
    let c2 = compute_completions(&index, &stub, test_code, &tree, LineCol { line: 15, col: 20 });
    assert!(
        c2.iter().any(|i| i.label.starts_with("getName(")),
        "expected Lombok User.getName on instanceof pattern var `matched`"
    );

    // 4. Static import Go-to-Definition & Hover on `FLOW_TYPE` (line 17, col 22)
    let loc = goto_definition(&index, &stub, test_code, &tree, LineCol { line: 17, col: 22 }).unwrap();
    assert!(loc.path.ends_with("JsonHelper.java"), "static import def: {:?}", loc.path);
    let hov = compute_hover(&index, &stub, test_code, &tree, LineCol { line: 17, col: 22 }).unwrap();
    assert!(hov.markdown.contains("FLOW_TYPE"), "static import hover: {}", hov.markdown);

    // 5. Lombok @Singular (`tag`, `clearTags`) and @FieldNameConstants (`JsonHelper.Fields.tags`)
    let builder_cls = index.get_class("com.demo.JsonHelper.JsonHelperBuilder").unwrap();
    assert!(builder_cls.methods.iter().any(|m| m.name == "tag"));
    assert!(builder_cls.methods.iter().any(|m| m.name == "clearTags"));
    let fields_cls = index.get_class("com.demo.JsonHelper.Fields").unwrap();
    assert!(fields_cls.fields.iter().any(|f| f.name == "tags"));
}

#[test]
fn test_refactor_code_actions_and_mybatis_bidirectional_jump() {
    let (vfs, index) = setup_workspace();

    // 1. MyBatis Mapper interface + XML + Service caller
    let mapper_path = PathBuf::from("/ws/src/main/java/com/demo/UserMapper.java");
    let mapper_code = r#"package com.demo;

import java.util.List;

public interface UserMapper {
    List<User> selectByProjectId(Long projectId);
}
"#;
    vfs.open_document(mapper_path.clone(), mapper_code.to_string(), 1);
    let mapper_tree = parse_java(mapper_code).unwrap();
    let mapper_stub = extract_file_stub(&mapper_path, mapper_code, &mapper_tree, true);
    index.update_file(mapper_stub.clone());

    let xml_path = PathBuf::from("/ws/src/main/resources/mapper/UserMapper.xml");
    let xml_code = r#"<?xml version="1.0" encoding="UTF-8"?>
<mapper namespace="com.demo.UserMapper">
    <select id="selectByProjectId" resultType="com.demo.User">
        SELECT * FROM t_user WHERE project_id = #{projectId}
    </select>
</mapper>
"#;
    let xml_stub = ja_index::parse_mybatis_xml(&xml_path, xml_code).unwrap();
    index.update_mybatis_xml(xml_stub);

    let svc_path = PathBuf::from("/ws/src/main/java/com/demo/MyBatisSvc.java");
    let svc_code = r#"package com.demo;

public class MyBatisSvc {
    private UserMapper userMapper;

    public void load(Long pid) {
        userMapper.selectByProjectId(pid);
    }
}
"#;
    vfs.open_document(svc_path.clone(), svc_code.to_string(), 1);
    let svc_tree = parse_java(svc_code).unwrap();
    let svc_stub = extract_file_stub(&svc_path, svc_code, &svc_tree, true);
    index.update_file(svc_stub.clone());

    // Java Service call site -> XML `<select id="selectByProjectId">` (line 2)
    let impls = goto_implementation(&index, &svc_stub, svc_code, &svc_tree, LineCol { line: 6, col: 22 });
    assert!(
        impls.iter().any(|l| l.path == xml_path && l.range.start.line == 2),
        "expected jump from service call to UserMapper.xml line 2, got: {impls:?}"
    );

    // Java Mapper interface method -> XML `<select id="selectByProjectId">` (line 2)
    let iface_impls = goto_implementation(&index, &mapper_stub, mapper_code, &mapper_tree, LineCol { line: 5, col: 20 });
    assert!(
        iface_impls.iter().any(|l| l.path == xml_path && l.range.start.line == 2),
        "expected jump from mapper interface to UserMapper.xml line 2, got: {iface_impls:?}"
    );

    // XML `<select id="selectByProjectId">` (line 3 inside SQL body!) -> back to UserMapper.java line 5!
    let back_to_java = ja_analysis::goto_mybatis_java_from_xml(&index, &xml_path, 3).unwrap();
    assert_eq!(back_to_java.path, mapper_path);
    assert_eq!(back_to_java.range.start.line, 5);

    // 2. Refactoring Code Actions on selected expression `"hello"` inside `MyBatisSvc.load`
    let actions = compute_code_actions(
        &index,
        &svc_stub,
        svc_code,
        TextRange::new(LineCol { line: 6, col: 8 }, LineCol { line: 6, col: 41 }),
    );
    let titles: Vec<&str> = actions.iter().map(|a| a.title.as_str()).collect();
    assert!(titles.contains(&"Extract local variable"), "actions: {titles:?}");
    assert!(titles.contains(&"Extract constant"), "actions: {titles:?}");
    assert!(titles.contains(&"Surround with try/catch"), "actions: {titles:?}");
    assert!(titles.iter().any(|t| t.contains("throws Exception")), "actions: {titles:?}");
    assert!(titles.contains(&"Generate toString()"), "actions: {titles:?}");
    assert!(titles.contains(&"Generate equals() and hashCode()"), "actions: {titles:?}");
}
