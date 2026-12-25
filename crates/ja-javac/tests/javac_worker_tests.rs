use ja_javac::{JavacService, JavacSeverity};
use ja_project::ProjectModel;
use std::time::Instant;

#[tokio::test]
async fn test_javac_worker_reports_and_clears_type_errors() {
    let tmp = std::env::temp_dir().join(format!("ja-javac-test-{}", std::process::id()));
    let src_dir = tmp.join("src/main/java/demo");
    std::fs::create_dir_all(&src_dir).unwrap();
    let file = src_dir.join("Broken.java");

    // 1. Write code with a type error
    std::fs::write(
        &file,
        "package demo;\npublic class Broken {\n    int x = \"not an int\";\n}\n",
    )
    .unwrap();

    let model = ProjectModel::discover(&tmp, None);
    if model.jdk.is_none() {
        let _ = std::fs::remove_dir_all(&tmp);
        return;
    }

    let svc = JavacService::new(&tmp);
    let t0 = Instant::now();
    let diags1 = svc.check_files(&model, &[file.clone()]).await.unwrap();
    let cold_ms = t0.elapsed().as_millis();
    let file_diags = diags1.get(&file).expect("expected javac diagnostic for Broken.java");
    assert!(
        file_diags.iter().any(|d| d.severity == JavacSeverity::Error && d.range.start.line == 2),
        "expected line-2 error, got: {file_diags:?}"
    );

    // 2. Fix the file and verify warm compile is fast and returns 0 errors
    std::fs::write(
        &file,
        "package demo;\npublic class Broken {\n    int x = 42;\n}\n",
    )
    .unwrap();

    let t1 = Instant::now();
    let diags2 = svc.check_files(&model, &[file.clone()]).await.unwrap();
    let warm_ms = t1.elapsed().as_millis();
    assert!(
        diags2.get(&file).is_none_or(|v| v.is_empty()),
        "expected 0 errors after fix, got: {diags2:?}"
    );
    eprintln!("JaJavacWorker cold={cold_ms}ms, warm={warm_ms}ms");

    // 3. In-memory unsaved overlay check (disk file is valid, unsaved RAM buffer has a type error!)
    let mut overlays = std::collections::HashMap::new();
    overlays.insert(
        file.clone(),
        "package demo;\npublic class Broken {\n    int x = true;\n}\n".to_string(),
    );
    let t2 = Instant::now();
    let diags3 = svc
        .check_files_with_overlays(&model, &[file.clone()], &overlays)
        .await
        .unwrap();
    let overlay_ms = t2.elapsed().as_millis();
    let ov_diags = diags3
        .get(&file)
        .expect("expected in-memory overlay diagnostic");
    assert!(
        ov_diags
            .iter()
            .any(|d| d.severity == JavacSeverity::Error && d.range.start.line == 2),
        "expected line-2 error from unsaved overlay, got: {ov_diags:?}"
    );
    eprintln!("JaJavacWorker in-memory overlay={overlay_ms}ms");

    // 4. Exact UTF-16 column check on a line with leading Tab + Chinese characters (no 8-space tab drift!)
    let mut tab_overlays = std::collections::HashMap::new();
    // Line 2: "\tString s = \"中文\"; int bad = \"oops\";"
    // UTF-16 index of "\"oops\"" = 1(\t) + 17(`String s = "中文"; `) + 10(`int bad = `) = 28
    tab_overlays.insert(
        file.clone(),
        "package demo;\npublic class Broken {\n\tString s = \"中文\"; int bad = \"oops\";\n}\n".to_string(),
    );
    let diags4 = svc
        .check_files_with_overlays(&model, &[file.clone()], &tab_overlays)
        .await
        .unwrap();
    let tab_diag = diags4
        .get(&file)
        .and_then(|v| v.iter().find(|d| d.severity == JavacSeverity::Error))
        .expect("expected error on tabbed+Chinese line");
    assert_eq!(tab_diag.range.start.line, 2);
    assert_eq!(
        tab_diag.range.start.col, 28,
        "expected exact UTF-16 col 28 (not tab-expanded 35): {tab_diag:?}"
    );
    assert_eq!(tab_diag.range.end.col, 34, "expected span covering \"oops\": {tab_diag:?}");

    svc.shutdown().await;
    let _ = std::fs::remove_dir_all(&tmp);
}
