use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Read, Write};
use std::process::{Command, Stdio};
use url::Url;

fn send_lsp(stdin: &mut impl Write, payload: &Value) {
    let body = serde_json::to_string(payload).unwrap();
    let msg = format!("Content-Length: {}\r\n\r\n{}", body.len(), body);
    stdin.write_all(msg.as_bytes()).unwrap();
    stdin.flush().unwrap();
}

fn read_lsp(reader: &mut BufReader<impl Read>) -> Value {
    let mut content_length: usize = 0;
    loop {
        let mut line = String::new();
        let n = reader.read_line(&mut line).unwrap();
        assert!(n > 0, "unexpected EOF from java-analyzer");
        let trimmed = line.trim();
        if trimmed.is_empty() {
            break;
        }
        if let Some(rest) = trimmed.strip_prefix("Content-Length:") {
            content_length = rest.trim().parse().unwrap();
        }
    }
    let mut buf = vec![0u8; content_length];
    reader.read_exact(&mut buf).unwrap();
    serde_json::from_slice(&buf).unwrap()
}

fn read_until_id(reader: &mut BufReader<impl Read>, target_id: i64) -> Value {
    loop {
        let msg = read_lsp(reader);
        if msg.get("id").and_then(|v| v.as_i64()) == Some(target_id) {
            return msg;
        }
    }
}

#[test]
fn test_lsp_stdio_end_to_end() {
    let tmp = std::env::temp_dir().join(format!("ja-lsp-e2e-{}", std::process::id()));
    let pkg_dir = tmp.join("src/main/java/demo");
    std::fs::create_dir_all(&pkg_dir).unwrap();

    let model_file = pkg_dir.join("Item.java");
    let app_file = pkg_dir.join("App.java");

    std::fs::write(
        &model_file,
        "package demo;\nimport lombok.Data;\n@Data\npublic class Item {\n    private String title;\n}\n",
    )
    .unwrap();

    let app_code = "package demo;\npublic class App {\n    public void run(Item item) {\n        String t = item.getTitle();\n        item.\n    }\n}\n";
    std::fs::write(&app_file, app_code).unwrap();

    let bin = env!("CARGO_BIN_EXE_java-analyzer");
    let mut child = Command::new(bin)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .expect("spawn java-analyzer");

    let mut stdin = child.stdin.take().unwrap();
    let mut reader = BufReader::new(child.stdout.take().unwrap());

    let root_uri = Url::from_file_path(&tmp).unwrap().to_string();
    let app_uri = Url::from_file_path(&app_file).unwrap().to_string();

    // 1. Initialize
    send_lsp(
        &mut stdin,
        &json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "processId": null,
                "rootUri": root_uri,
                "capabilities": {},
                "initializationOptions": {
                    "enableJavacDiagnostics": false
                }
            }
        }),
    );
    let init_resp = read_until_id(&mut reader, 1);
    assert_eq!(init_resp["result"]["serverInfo"]["name"], "java-analyzer");

    // 2. Initialized
    send_lsp(
        &mut stdin,
        &json!({ "jsonrpc": "2.0", "method": "initialized", "params": {} }),
    );

    // 3. didOpen both files so workspace index has them immediately
    send_lsp(
        &mut stdin,
        &json!({
            "jsonrpc": "2.0",
            "method": "textDocument/didOpen",
            "params": {
                "textDocument": {
                    "uri": Url::from_file_path(&model_file).unwrap().to_string(),
                    "languageId": "java",
                    "version": 1,
                    "text": std::fs::read_to_string(&model_file).unwrap()
                }
            }
        }),
    );
    send_lsp(
        &mut stdin,
        &json!({
            "jsonrpc": "2.0",
            "method": "textDocument/didOpen",
            "params": {
                "textDocument": {
                    "uri": app_uri,
                    "languageId": "java",
                    "version": 1,
                    "text": app_code
                }
            }
        }),
    );

    // 4. Completion on `item.` (line 4, col 13) -> expects Lombok `getTitle()`
    send_lsp(
        &mut stdin,
        &json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "textDocument/completion",
            "params": {
                "textDocument": { "uri": app_uri },
                "position": { "line": 4, "character": 13 }
            }
        }),
    );
    let comp_resp = read_until_id(&mut reader, 2);
    let comp_items = comp_resp["result"].as_array().expect("completion array");
    assert!(
        comp_items.iter().any(|i| i["label"].as_str().unwrap_or("").starts_with("getTitle(")),
        "expected getTitle in completion items: {comp_items:?}"
    );

    // 5. Go to Definition on `getTitle` (line 3, col 27) -> jumps to Item.java
    send_lsp(
        &mut stdin,
        &json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "textDocument/definition",
            "params": {
                "textDocument": { "uri": app_uri },
                "position": { "line": 3, "character": 27 }
            }
        }),
    );
    let def_resp = read_until_id(&mut reader, 3);
    let target_uri = def_resp["result"]["uri"].as_str().expect("definition uri");
    assert!(target_uri.ends_with("Item.java"), "got {target_uri}");

    // 6. Document Symbols
    send_lsp(
        &mut stdin,
        &json!({
            "jsonrpc": "2.0",
            "id": 4,
            "method": "textDocument/documentSymbol",
            "params": {
                "textDocument": { "uri": app_uri }
            }
        }),
    );
    let sym_resp = read_until_id(&mut reader, 4);
    assert_eq!(sym_resp["result"][0]["name"], "App");

    // 7. Shutdown + Exit
    send_lsp(
        &mut stdin,
        &json!({ "jsonrpc": "2.0", "id": 5, "method": "shutdown", "params": null }),
    );
    let _ = read_until_id(&mut reader, 5);
    send_lsp(
        &mut stdin,
        &json!({ "jsonrpc": "2.0", "method": "exit", "params": null }),
    );
    drop(stdin);

    let status = child.wait().unwrap();
    assert!(status.success());
    let _ = std::fs::remove_dir_all(&tmp);
}
