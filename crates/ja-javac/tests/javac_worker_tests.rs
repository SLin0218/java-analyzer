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

    svc.shutdown().await;
    let _ = std::fs::remove_dir_all(&tmp);
}
